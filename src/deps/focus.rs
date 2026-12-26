//! `brokkr deps <pkg>` - metadata + chain trace for one package.
//!
//! Given a spec like `"indexmap"` or `"hashbrown@0.17.1"`, prints a
//! one-line metadata header (`source=...  manifest=...`) and every
//! distinct chain from a workspace member down to the target. Uses
//! host-filtered metadata by default so we don't surface chains that
//! only exist for inactive targets. If the spec doesn't resolve in
//! the host-filtered graph, falls back to the unfiltered graph and
//! says so. If it doesn't resolve there either, falls back to a
//! substring search across all package names so `brokkr deps mime`
//! enumerates `mime`, `mime_guess`, ... instead of erroring out -
//! matches what people kept hand-rolling against `cargo metadata`.

use crate::output::ConsoleSession;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use super::{CargoMetadata, CargoPackage, PackageId, load_metadata, project_metadata, render};
use crate::cargo::metadata::Projection;
use crate::error::DevError;
use crate::output;
use crate::shutdown::check_stop;

pub(super) fn run_focus(
    console: &ConsoleSession,
    project_root: &Path,
    spec: &str,
    target: Option<&str>,
    json: bool,
) -> Result<(), DevError> {
    let (name, version) = parse_spec(spec)?;
    let unfiltered = load_metadata(console, project_root)?;
    let (projected, projection) = project_metadata(console, project_root, &unfiltered, target)?;

    if has_exact_match(&projected, name, version) {
        return emit_traces(
            console,
            &projected,
            &exact_predicate(name, version),
            None,
            Some(&projection),
            json,
        );
    }

    if has_exact_match(&unfiltered, name, version) {
        let view = if target.is_some() { "target" } else { "host" };
        let note = format!("{spec}: not in {view}-filtered graph; showing all-target chains");
        return emit_traces(
            console,
            &unfiltered,
            &exact_predicate(name, version),
            Some(&note),
            None,
            json,
        );
    }

    // Substring fallback: case-insensitive `contains` on package name.
    // Honours the optional `@version` suffix if the user supplied one.
    let needle = name.to_ascii_lowercase();
    let predicate: Box<dyn Fn(&CargoPackage) -> bool> = Box::new(move |p| {
        p.name.to_ascii_lowercase().contains(&needle) && version.is_none_or(|v| p.version == v)
    });
    let match_count = unfiltered.packages.iter().filter(|p| predicate(p)).count();
    if match_count == 0 {
        return Err(DevError::Refused(format!(
            "no package matching {spec:?} in this workspace's resolve graph"
        )));
    }
    let note = format!(
        "no exact match for {spec:?}; showing {match_count} substring match{}",
        if match_count == 1 { "" } else { "es" }
    );
    emit_traces(console, &unfiltered, &predicate, Some(&note), None, json)
}

fn emit_traces(
    console: &ConsoleSession,
    md: &CargoMetadata,
    predicate: &dyn Fn(&CargoPackage) -> bool,
    prefix_note: Option<&str>,
    projection: Option<&Projection>,
    json: bool,
) -> Result<(), DevError> {
    let mut targets: Vec<&CargoPackage> = md.packages.iter().filter(|p| predicate(p)).collect();
    targets.sort_unstable_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then(a.version.cmp(&b.version))
            .then(a.id.cmp(&b.id))
    });

    let reachable = md.normal_reachable_from_members();
    if !json {
        if let Some(note) = prefix_note {
            console.try_deps_msg(note)?;
        }
        if let Some(projection) = projection {
            render::render_projection(console, projection)?;
        }
    }
    for p in targets {
        check_stop()?;
        let source = md.source(&p.id).ok_or_else(|| {
            DevError::Internal(format!("dependency focus found no source for {}", p.id))
        })?;
        let source = source.label();
        let manifest_path = Path::new(&p.manifest_path);
        let chains = chains_to_workspace(md, &p.id, &reachable)?;
        if json {
            let t = ChainTrace {
                krate: &p.name,
                version: &p.version,
                package_id: &p.id,
                source: &source,
                manifest_path,
                prefix_note,
                projection,
                chains: chains.iter().map(|chain| chain.labels.as_slice()).collect(),
                chain_package_ids: chains
                    .iter()
                    .map(|chain| chain.package_ids.as_slice())
                    .collect(),
            };
            let line = serde_json::to_string(&t).map_err(|error| {
                DevError::Internal(format!(
                    "could not serialize dependency focus result: {error}"
                ))
            })?;
            check_stop()?;
            console.try_data_stdout(&line)?;
            continue;
        }
        // Keep the source and manifest complete. Long URLs and paths remain
        // distinguishable in redirected reports without a terminal width.
        let chain_label = output::count(chains.len(), "chain");
        console.try_deps_msg(&format!(
            "{} {}  source={}  manifest={}  ({chain_label})",
            p.name,
            p.version,
            source,
            output::path(manifest_path),
        ))?;
        if chains.is_empty() {
            console.try_deps_msg("  (no Normal-kind path from a workspace member)")?;
        }
        render_chains(console, &chains)?;
    }
    check_stop()
}

#[derive(serde::Serialize)]
struct ChainTrace<'a> {
    #[serde(rename = "crate")]
    krate: &'a str,
    version: &'a str,
    package_id: &'a PackageId,
    source: &'a str,
    /// Manifest path in cargo metadata's spelling.
    manifest_path: &'a Path,
    /// Why focus mode fell back from an exact projected-graph match.
    /// Included in JSON so consumers can distinguish an exact result from a
    /// result selected by an all-target or substring fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix_note: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection: Option<&'a Projection>,
    /// Chains ordered workspace member first, target last.
    chains: Vec<&'a [String]>,
    /// Cargo's opaque IDs, in the same chain and hop order as `chains`.
    chain_package_ids: Vec<&'a [&'a PackageId]>,
}

fn parse_spec(spec: &str) -> Result<(&str, Option<&str>), DevError> {
    let (name, version) = spec
        .split_once('@')
        .map_or((spec, None), |(name, version)| (name, Some(version)));
    if name.is_empty() || version == Some("") {
        return Err(DevError::Usage(
            "expected a package name or NAME@VERSION".into(),
        ));
    }
    Ok((name, version))
}

fn has_exact_match(md: &CargoMetadata, name: &str, version: Option<&str>) -> bool {
    md.packages
        .iter()
        .any(|p| p.name == name && version.is_none_or(|v| p.version == v))
}

fn exact_predicate<'a>(
    name: &'a str,
    version: Option<&'a str>,
) -> impl Fn(&CargoPackage) -> bool + 'a {
    move |p: &CargoPackage| p.name == name && version.is_none_or(|v| p.version == v)
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Chain<'a> {
    labels: Vec<String>,
    package_ids: Vec<&'a PackageId>,
}

/// Buffer one package's routes for sorting. The graph visits each sequence
/// of package IDs once. Repeated labels can still describe distinct routes.
fn chains_to_workspace<'a>(
    metadata: &'a CargoMetadata,
    target_id: &'a PackageId,
    reachable: &HashSet<&PackageId>,
) -> Result<Vec<Chain<'a>>, DevError> {
    // Keep ordering incremental so a stop never waits for a whole route sort.
    let mut chains = BTreeSet::new();
    metadata.visit_normal_paths_to_members(target_id, reachable, check_stop, |path| {
        chains.insert(Chain {
            labels: path.iter().rev().map(|id| metadata.label(id)).collect(),
            package_ids: path.iter().rev().copied().collect(),
        });
        Ok(())
    })?;
    chains
        .into_iter()
        .map(|chain| {
            check_stop()?;
            Ok(chain)
        })
        .collect()
}

fn render_chains(console: &ConsoleSession, chains: &[Chain<'_>]) -> Result<(), DevError> {
    for group in chains.chunk_by(|a, b| a.labels == b.labels) {
        check_stop()?;
        let [first, rest @ ..] = group else { continue };
        if rest.is_empty() {
            console.try_deps_msg(&format!("  {}", first.labels.join(" -> ")))?;
            continue;
        }

        // Add IDs only at the hops that distinguish these otherwise identical
        // lines. A source label alone cannot distinguish two local paths.
        let differing: Vec<_> = first
            .package_ids
            .iter()
            .enumerate()
            .map(|(i, id)| rest.iter().any(|chain| chain.package_ids[i] != *id))
            .collect();
        for chain in group {
            check_stop()?;
            let labels: Vec<_> = chain
                .labels
                .iter()
                .zip(&chain.package_ids)
                .zip(&differing)
                .map(|((label, id), &differs)| {
                    if differs {
                        format!("{label} [{id}]")
                    } else {
                        label.clone()
                    }
                })
                .collect();
            console.try_deps_msg(&format!("  {}", labels.join(" -> ")))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::cargo::metadata::PackageSource;

    #[test]
    fn focus_requires_a_nonempty_name_and_version_suffix() {
        for spec in ["", "@1.0.0", "sample@"] {
            assert!(matches!(parse_spec(spec), Err(DevError::Usage(_))));
        }
        assert_eq!(
            parse_spec("sample@1.0.0").unwrap(),
            ("sample", Some("1.0.0"))
        );
    }

    #[test]
    fn focus_reports_both_converging_routes_even_with_a_back_edge() {
        let md: CargoMetadata = serde_json::from_value(serde_json::json!({
            "packages": [
                {"id": "member", "name": "member", "version": "1"},
                {"id": "shared", "name": "shared", "version": "1"},
                {"id": "left", "name": "left", "version": "1"},
                {"id": "right", "name": "right", "version": "1"},
                {"id": "leaf", "name": "leaf", "version": "1"}
            ],
            "workspace_members": ["member"],
            "resolve": {"nodes": [
                {"id": "member", "deps": [{"pkg": "shared", "dep_kinds": [{}]}]},
                {"id": "shared", "deps": [
                    {"pkg": "left", "dep_kinds": [{}]},
                    {"pkg": "right", "dep_kinds": [{}]}
                ]},
                {"id": "left", "deps": [
                    {"pkg": "leaf", "dep_kinds": [{}]},
                    {"pkg": "shared", "dep_kinds": [{}]}
                ]},
                {"id": "right", "deps": [{"pkg": "leaf", "dep_kinds": [{}]}]}
            ]}
        }))
        .unwrap();
        let reachable = md.normal_reachable_from_members();
        let mut visits = 0;
        let stopped = md.visit_normal_paths_to_members(
            &PackageId::from("leaf"),
            &reachable,
            || Ok(()),
            |_| {
                visits += 1;
                Err(DevError::Interrupted)
            },
        );
        assert!(matches!(stopped, Err(DevError::Interrupted)));
        assert_eq!(visits, 1);

        let mut polls = 0;
        let stopped = md.visit_normal_paths_to_members(
            &PackageId::from("leaf"),
            &reachable,
            || {
                polls += 1;
                if polls == 2 {
                    return Err(DevError::Interrupted);
                }
                Ok(())
            },
            |_| panic!("stop before the first completed route"),
        );
        assert!(matches!(stopped, Err(DevError::Interrupted)));
        assert_eq!(
            chains_to_workspace(&md, &PackageId::from("leaf"), &reachable)
                .unwrap()
                .into_iter()
                .map(|chain| chain.labels)
                .collect::<Vec<_>>(),
            vec![
                vec!["member 1", "shared 1", "left 1", "leaf 1"],
                vec!["member 1", "shared 1", "right 1", "leaf 1"],
            ]
        );
    }

    #[test]
    fn format_source_normalises_both_registry_protocols() {
        let label = |s| PackageSource::parse(Some(s), false).label();
        assert_eq!(
            label("registry+https://github.com/rust-lang/crates.io-index"),
            "crates.io"
        );
        assert_eq!(label("sparse+https://index.crates.io/"), "crates.io");
        assert_eq!(
            label("registry+https://example.com/index"),
            "registry=https://example.com/index"
        );
        assert_eq!(
            label("sparse+https://example.com/index/"),
            "registry=https://example.com/index/"
        );
        assert_eq!(
            label("git+https://example.com/r#abc"),
            "git+https://example.com/r#abc"
        );
        assert_eq!(PackageSource::parse(None, false).label(), "path");
        assert_eq!(PackageSource::parse(None, true).label(), "workspace");
    }

    #[test]
    fn focus_json_keeps_the_fallback_note() {
        let trace = ChainTrace {
            krate: "x",
            version: "1.0.0",
            package_id: &PackageId::from("x"),
            source: "crates.io",
            manifest_path: Path::new("/home/folk/Cargo.toml"),
            prefix_note: Some("x: not in host-filtered graph; showing all-target chains"),
            projection: None,
            chains: Vec::new(),
            chain_package_ids: Vec::new(),
        };
        let value = serde_json::to_value(trace).unwrap();
        assert_eq!(value["manifest_path"], "/home/folk/Cargo.toml");
        assert_eq!(
            value["prefix_note"],
            "x: not in host-filtered graph; showing all-target chains"
        );
    }

    #[test]
    fn exact_focus_json_omits_an_absent_note() {
        let trace = ChainTrace {
            krate: "x",
            version: "1.0.0",
            package_id: &PackageId::from("x"),
            source: "crates.io",
            manifest_path: Path::new("/home/folk/Cargo.toml"),
            prefix_note: None,
            projection: None,
            chains: Vec::new(),
            chain_package_ids: Vec::new(),
        };
        let value = serde_json::to_value(trace).unwrap();
        assert!(value.get("prefix_note").is_none());
    }
}
