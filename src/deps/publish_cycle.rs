//! `publish_cycle` phase.
//!
//! A workspace can happily build and test with a dependency cycle among
//! its own members, because `cargo build` resolves the whole graph at
//! once. `cargo publish` cannot: it uploads one crate at a time, and
//! every dependency named in the published manifest must already exist
//! on the registry. A cycle among publishable members therefore has no
//! valid publication order, and the failure only surfaces at release
//! time - long after the PR that introduced it merged.
//!
//! The subtlety is dev-dependencies. Cargo *strips* a dev-dependency
//! from the published manifest when it carries no version requirement
//! (the `{ path = "..." }`-only form), precisely so intra-workspace test
//! helpers can point back at their dependents. Such an edge exists for
//! the local build and vanishes on publish, so it must not count here.
//! A dev-dependency that also names a version does get published, and
//! does close the cycle - that is the one worth flagging, and deleting
//! the `version` key is usually enough, without restructuring crates.
//!
//! That last part is a claim about *cargo publish*, and the renderer says
//! so rather than stating it flat. A project whose release path is its own
//! planner may order the graph off local `path =` edges regardless of
//! dependency kind (nautilus_trader's `scripts/ci/publish-cargo-crates.sh`
//! does exactly this, deliberately), and such a planner still sees a
//! path-only dev-dep. The detection is unaffected either way - the edge
//! genuinely does vanish from the published manifest - but the advice is
//! consumer-specific, so it ships with its caveat attached.
//!
//! Members with `publish = false` are excluded entirely: they are never
//! uploaded, so no edge into or out of them can block a release.
//!
//! This phase uses declared dependency paths to identify workspace edges.
//! It reads the manifests when Cargo metadata cannot distinguish a
//! versionless dev-dependency from an explicit wildcard.
//! An unrecognized kind on a possible publication edge prevents a verdict
//! because the kind determines whether that edge survives publication.
//!
//! The enumeration is **not exhaustive**, by choice - see
//! [`INVENTORY_CAVEAT`], which every report prints. Exhaustiveness would
//! cost either the `visited` pruning (exponential worst case) or a
//! Johnson's-algorithm implementation, and buys nothing for gating; the
//! caveat covers the scoping case that the missing cycles would mislead.

use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};
use std::path::{Path, PathBuf};

use serde::Serialize;
use toml_edit::{DocumentMut, Item};

use super::CargoMetadata;
use crate::cargo::metadata::PackageDep;
use crate::error::DevError;
use crate::manifest::{ManifestDeps, read_manifest};

/// A dependency cycle among publishable workspace members. `members` is
/// the loop in walk order, rotated to start at its lexicographically
/// smallest member; `edges` has one entry per member, closing back to
/// `members[0]`.
#[derive(Serialize)]
pub(crate) struct PublishCycleEvent {
    pub(super) members: Vec<String>,
    pub(super) edges: Vec<CycleEdge>,
}

#[derive(Serialize)]
pub(super) struct CycleEdge {
    pub(super) from: String,
    pub(super) to: String,
    /// `normal`, `build`, or `dev` (a dev-dep carrying a version, the only
    /// kind that survives into the published manifest).
    pub(super) kind: PublishedEdge,
}

/// How a cycle edge got into the published manifest. `DevVersioned` is the
/// publish-specific refinement of an ordinary dev-dependency.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) enum PublishedEdge {
    #[serde(rename = "normal")]
    Normal,
    #[serde(rename = "build")]
    Build,
    #[serde(rename = "dev")]
    DevVersioned,
}

impl PublishedEdge {
    fn rank(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Build => 1,
            Self::DevVersioned => 2,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Build => "build",
            Self::DevVersioned => "dev",
        }
    }
}

pub(super) fn run(metadata: &CargoMetadata) -> Result<Vec<PublishCycleEvent>, DevError> {
    let mut manifests = HashMap::new();
    let mut workspace = None;
    analyze(metadata, |pkg, dep| {
        let manifest = match manifests.entry(pkg.manifest_path.as_str()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let doc = read_manifest(Path::new(&pkg.manifest_path)).map_err(DevError::Config)?;
                entry.insert(doc)
            }
        };
        let key = dep.rename.as_deref().unwrap_or(&dep.name);
        // Metadata lists one entry per declaration, all with the same
        // normalized selector. Cargo publishes the versioned ones, so one
        // version among them keeps the edge.
        let mut versioned = None;
        for spec in dev_specs(manifest, dep.target.as_deref(), key) {
            let declared = if spec
                .as_table_like()
                .and_then(|table| table.get("workspace"))
                .and_then(Item::as_bool)
                == Some(true)
            {
                let path = Path::new(&metadata.workspace_root).join("Cargo.toml");
                if workspace.is_none() {
                    workspace = Some(read_manifest(&path).map_err(DevError::Config)?);
                }
                // A missing declaration cannot distinguish an explicit wildcard
                // from a versionless dependency in the earlier metadata.
                let Some(inherited) = workspace
                    .as_ref()
                    .and_then(|doc| ManifestDeps::workspace_table(doc.as_table()))
                    .and_then(|table| table.get(key))
                else {
                    return Err(DevError::ContractViolation(format!(
                        "cargo metadata dev-dependency {key:?} inherited by {} missing from {}",
                        crate::output::path(Path::new(&pkg.manifest_path)),
                        crate::output::path(&path)
                    )));
                };
                inherited
            } else {
                spec
            };
            if names_local(declared, key, &dep.name) {
                versioned = Some(versioned == Some(true) || has_version(declared));
            }
        }
        versioned.ok_or_else(|| {
            DevError::ContractViolation(format!(
                "cargo metadata dev-dependency {key:?} missing from {}",
                crate::output::path(Path::new(&pkg.manifest_path))
            ))
        })
    })
}

fn dev_specs<'a>(manifest: &'a DocumentMut, target: Option<&str>, key: &str) -> Vec<&'a Item> {
    let mut specs = Vec::new();
    // Cargo reads the underscored table only when the other is absent.
    let mut collect = |table: &'a Item| {
        let deps = table
            .get("dev-dependencies")
            .or_else(|| table.get("dev_dependencies"));
        specs.extend(deps.and_then(|deps| deps.get(key)));
    };
    if let Some(target) = target {
        if let Some(targets) = manifest
            .as_item()
            .get("target")
            .and_then(Item::as_table_like)
        {
            let normalized = compact_cfg(target);
            for (selector, table) in targets.iter() {
                if compact_cfg(selector) == normalized {
                    collect(table);
                }
            }
        }
    } else {
        collect(manifest.as_item());
    }
    specs
}

fn compact_cfg(selector: &str) -> String {
    // Spaces inside quoted cfg values are significant.
    let mut compact = String::new();
    let mut quoted = false;
    for ch in selector.chars() {
        if ch == '"' {
            quoted = !quoted;
        }
        if !quoted && ch == ')' && compact.ends_with(',') {
            let _trailing_comma = compact.pop();
        }
        if quoted || !ch.is_ascii_whitespace() {
            compact.push(ch);
        }
    }
    compact
}

/// Whether a declaration under `key` is a local dependency on `package`.
/// Equivalent target tables can give one key to different packages, or to
/// a registry release beside the local path.
fn names_local(spec: &Item, key: &str, package: &str) -> bool {
    spec.as_table_like().is_some_and(|table| {
        let named = table.get("package").and_then(Item::as_str).unwrap_or(key);
        table.contains_key("path") && named == package
    })
}

fn has_version(spec: &Item) -> bool {
    spec.as_str().is_some()
        || spec
            .as_table_like()
            .is_some_and(|table| table.contains_key("version"))
}

fn same_directory<'a>(
    left: &'a Path,
    right: &'a Path,
    canonical_paths: &mut HashMap<&'a Path, PathBuf>,
) -> Result<bool, DevError> {
    if left == right {
        return Ok(true);
    }
    for path in [left, right] {
        if let Entry::Vacant(entry) = canonical_paths.entry(path) {
            let resolved = path.canonicalize().map_err(|err| {
                DevError::ContractViolation(format!(
                    "cannot compare dependency {} with workspace member {}: resolving {} failed: {err}",
                    crate::output::path(left),
                    crate::output::path(right),
                    crate::output::path(path)
                ))
            })?;
            entry.insert(resolved);
        }
    }
    Ok(canonical_paths[left] == canonical_paths[right])
}

fn analyze<'a>(
    metadata: &'a CargoMetadata,
    mut explicit_version: impl FnMut(&'a super::CargoPackage, &PackageDep) -> Result<bool, DevError>,
) -> Result<Vec<PublishCycleEvent>, DevError> {
    // Publishable workspace members, by package name. `publish` is
    // `Some([])` for `publish = false`, `Some([registry, ...])` for an
    // allow-list, `None` for the unrestricted default.
    let mut publishable: BTreeMap<&str, &super::CargoPackage> = BTreeMap::new();
    for pkg in &metadata.packages {
        if !metadata.is_member(&pkg.id) {
            continue;
        }
        if pkg.publish.as_ref().is_some_and(Vec::is_empty) {
            continue;
        }
        publishable.insert(pkg.name.as_str(), pkg);
    }

    // Adjacency over publishable members only, keyed by name. Parallel
    // edges (the same pair declared as both normal and dev, say) collapse
    // to the first one seen in kind order, so the report names the edge
    // that would actually have to change.
    let mut edges: HashMap<&str, Vec<(&str, PublishedEdge)>> = HashMap::new();
    let mut canonical_paths = HashMap::new();
    // Published edges whose local target could not be identified.
    let mut unresolved: Vec<(&str, &str, DevError)> = Vec::new();
    for (&name, &pkg) in &publishable {
        let mut out: Vec<(&str, PublishedEdge)> = Vec::new();
        for dep in &pkg.dependencies {
            let Some((target, member)) = publishable.get_key_value(dep.name.as_str()) else {
                continue;
            };
            if *target == name {
                continue;
            }
            // The local dependency directory identifies the workspace member.
            // A registry-only declaration can also name a future release of
            // this member. Tying it to this checkout requires information
            // beyond its name and version requirement. Git declarations have
            // the same ambiguity.
            let (Some(path), Some(member_dir)) = (
                dep.path.as_deref(),
                Path::new(&member.manifest_path).parent(),
            ) else {
                continue;
            };
            let identity = same_directory(path, member_dir, &mut canonical_paths);
            if matches!(identity, Ok(false)) {
                continue;
            }
            let kind = match dep.kind {
                super::DependencyKind::Normal => PublishedEdge::Normal,
                super::DependencyKind::Build => PublishedEdge::Build,
                super::DependencyKind::Dev if dep.req == "*" && !explicit_version(pkg, dep)? => {
                    continue;
                }
                super::DependencyKind::Dev => PublishedEdge::DevVersioned,
                super::DependencyKind::Unknown => {
                    return Err(dep.unknown_kind_error(name, "checking publication cycles"));
                }
            };
            if let Err(error) = identity {
                unresolved.push((name, *target, error));
                continue;
            }
            if let Some(slot) = out.iter_mut().find(|(t, _)| t == target) {
                // Prefer the structural kind in the report: a normal edge
                // can't be fixed by deleting a version key.
                if kind.rank() < slot.1.rank() {
                    slot.1 = kind;
                }
            } else {
                out.push((*target, kind));
            }
        }
        out.sort_by(|a, b| a.0.cmp(b.0));
        edges.insert(name, out);
    }

    let mut seen: HashSet<Vec<&str>> = HashSet::new();
    let mut events = Vec::new();
    let mut stack: Vec<&str> = Vec::new();
    let mut on_stack: HashSet<&str> = HashSet::new();
    let mut visited: HashSet<&str> = HashSet::new();
    for root in publishable.keys().copied() {
        walk(
            root,
            &edges,
            &mut stack,
            &mut on_stack,
            &mut visited,
            &mut seen,
            &mut events,
        );
    }
    // An established cycle is a verdict whatever the unresolved edges are.
    // Without one, an unresolved edge matters only if it could close a cycle.
    if events.is_empty()
        && let Some(at) = unresolved
            .iter()
            .position(|(from, to, _)| reaches(to, from, &edges, &unresolved))
    {
        return Err(unresolved.swap_remove(at).2);
    }
    events.sort_by(|a, b| a.members.cmp(&b.members));
    Ok(events)
}

/// Whether `from` leads to `to` if every unresolved edge is a real one.
fn reaches(
    from: &str,
    to: &str,
    edges: &HashMap<&str, Vec<(&str, PublishedEdge)>>,
    unresolved: &[(&str, &str, DevError)],
) -> bool {
    let mut seen = HashSet::new();
    let mut pending = vec![from];
    while let Some(node) = pending.pop() {
        if node == to {
            return true;
        }
        if !seen.insert(node) {
            continue;
        }
        let known = edges.get(node).into_iter().flatten().map(|(next, _)| *next);
        let possible = unresolved
            .iter()
            .filter(|(start, _, _)| *start == node)
            .map(|(_, next, _)| *next);
        pending.extend(known.chain(possible));
    }
    false
}

/// Lower binds tighter when two edges join the same pair.
/// Depth-first walk that reports one cycle per back edge. `visited`
/// keeps the walk linear in the common acyclic case; a node is only
/// marked visited once its whole subtree is explored, so a cycle
/// reachable from two roots is still found from the first.
fn walk<'a>(
    node: &'a str,
    edges: &HashMap<&'a str, Vec<(&'a str, PublishedEdge)>>,
    stack: &mut Vec<&'a str>,
    on_stack: &mut HashSet<&'a str>,
    visited: &mut HashSet<&'a str>,
    seen: &mut HashSet<Vec<&'a str>>,
    events: &mut Vec<PublishCycleEvent>,
) {
    if visited.contains(node) {
        return;
    }
    stack.push(node);
    on_stack.insert(node);
    for (next, kind) in edges.get(node).map(Vec::as_slice).unwrap_or_default() {
        if on_stack.contains(next) {
            let start = stack.iter().position(|n| n == next).unwrap_or(0);
            let cycle: Vec<&str> = stack[start..].to_vec();
            let mut kinds: Vec<PublishedEdge> = cycle
                .windows(2)
                .map(|pair| edge_kind(edges, pair[0], pair[1]))
                .collect();
            kinds.push(*kind);
            record(&cycle, &kinds, seen, events);
        } else {
            walk(next, edges, stack, on_stack, visited, seen, events);
        }
    }
    on_stack.remove(node);
    stack.pop();
    visited.insert(node);
}

fn edge_kind<'a>(
    edges: &HashMap<&'a str, Vec<(&'a str, PublishedEdge)>>,
    from: &str,
    to: &str,
) -> PublishedEdge {
    edges
        .get(from)
        .and_then(|outs| outs.iter().find(|(t, _)| *t == to))
        .map(|(_, k)| *k)
        .unwrap_or(PublishedEdge::Normal)
}

/// Rotate the cycle to start at its lexicographically smallest member so
/// the same loop discovered from different roots dedups to one event.
fn record<'a>(
    cycle: &[&'a str],
    kinds: &[PublishedEdge],
    seen: &mut HashSet<Vec<&'a str>>,
    events: &mut Vec<PublishCycleEvent>,
) {
    let Some(offset) = (0..cycle.len()).min_by_key(|i| cycle[*i]) else {
        return;
    };
    let members: Vec<&str> = cycle[offset..]
        .iter()
        .chain(cycle[..offset].iter())
        .copied()
        .collect();
    if !seen.insert(members.clone()) {
        return;
    }
    let rotated_kinds: Vec<PublishedEdge> = kinds[offset..]
        .iter()
        .chain(kinds[..offset].iter())
        .copied()
        .collect();
    let edge_list = members
        .iter()
        .enumerate()
        .map(|(i, from)| CycleEdge {
            from: (*from).to_string(),
            to: members[(i + 1) % members.len()].to_string(),
            kind: rotated_kinds[i],
        })
        .collect();
    events.push(PublishCycleEvent {
        members: members.into_iter().map(str::to_string).collect(),
        edges: edge_list,
    });
}

/// Printed once per report whenever any cycle is found, by both `deps`
/// and the `check` phase.
///
/// The walk reports one cycle per back edge and prunes on `visited`, so a
/// back edge into an already-finished node is never examined: several
/// loops through one member can surface one at a time. That is harmless
/// for gating - any cycle fails the run - but actively misleading for
/// *scoping*, which is the decision this output actually feeds. Reading a
/// lone finding as the complete inventory is how you pick "delete this
/// edge" when the answer was "restructure the crate". So the report says
/// what it is rather than implying an exhaustiveness it doesn't have.
///
/// Deliberately command-neutral: `deps` prints it while the reader is
/// already in `deps`, so naming that command here would be noise. The
/// `check` phase appends its own pointer to `deps` instead - that is the
/// investigative command, and a `check` reader is one step further away.
pub const INVENTORY_CAVEAT: &str = "this inventory may be partial - cycles sharing a member can surface one at a time, so re-run after each fix rather than scoping the fix to what is listed here";

/// Render one cycle as the chain line, followed by the one-line fix for
/// each versioned dev-dep edge - that edge is removable without
/// restructuring anything, so it is the actionable part of the report.
///
/// Returned unindented, so each caller supplies its own: `deps` prefixes
/// two spaces per section convention, the `check` phase folds the lines
/// into one error block.
pub fn render_lines(c: &PublishCycleEvent) -> Vec<String> {
    let mut chain = String::new();
    for edge in &c.edges {
        chain.push_str(&edge.from);
        if edge.kind == PublishedEdge::Normal {
            chain.push_str(" -> ");
        } else {
            chain.push_str(&format!(" -[{}]-> ", edge.kind.as_str()));
        }
    }
    // Close the loop back onto its first member: `edges` has one entry per
    // member, so the last edge's `to` is `edges[0].from`.
    chain.push_str(&c.edges[0].from);

    let mut lines = vec![chain];
    for edge in c
        .edges
        .iter()
        .filter(|e| e.kind == PublishedEdge::DevVersioned)
    {
        lines.push(format!(
            "  dev-dependency {} -> {} names a version, so cargo publish keeps it; dropping the version key leaves a path-only dev-dep that publish strips",
            edge.from, edge.to,
        ));
        lines.push(
            "  that fix only helps a consumer that keys on the published manifest - a release planner ordering every `path =` edge regardless of kind still sees this one, and needs the dependency removed outright"
                .to_string(),
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;
    use crate::cargo::metadata::CargoResolve;
    use crate::deps::{CargoMetadata, CargoPackage};

    fn pkg(name: &str, deps: Vec<PackageDep>) -> CargoPackage {
        CargoPackage {
            name: name.to_string(),
            version: "0.1.0".to_string(),
            id: format!("path+file:///{name}#0.1.0").into(),
            source: None,
            manifest_path: format!("/ws/{name}/Cargo.toml"),
            links: None,
            publish: None,
            dependencies: deps,
            targets: Vec::new(),
            features: Default::default(),
            authors: Vec::new(),
            description: None,
            homepage: None,
            license: None,
            license_file: None,
            repository: None,
            rust_version: None,
        }
    }

    fn dep(name: &str, kind: Option<&str>, req: &str) -> PackageDep {
        use crate::deps::DependencyKind;
        let kind = kind.map_or(DependencyKind::Normal, |value| {
            DependencyKind::from_metadata(Some(value))
        });
        PackageDep {
            name: name.to_string(),
            rename: None,
            kind,
            target: None,
            optional: false,
            features: Vec::new(),
            path: Some(format!("/ws/{name}").into()),
            req: req.to_string(),
        }
    }

    fn meta(packages: Vec<CargoPackage>) -> CargoMetadata {
        let members: Vec<_> = packages.iter().map(|p| p.id.clone()).collect();
        CargoMetadata::new(
            packages,
            &members,
            &CargoResolve {
                root: None,
                nodes: Vec::new(),
            },
            "/ws".to_string(),
        )
    }

    fn run(metadata: &CargoMetadata) -> Vec<PublishCycleEvent> {
        analyze(metadata, |_, _| Ok(false)).expect("fixture analysis")
    }

    #[test]
    fn same_name_at_another_source_does_not_close_a_cycle() {
        let mut external = dep("b", None, "0.1");
        external.path = None;
        let m = meta(vec![
            pkg("a", vec![external]),
            pkg("b", vec![dep("a", None, "0.1")]),
        ]);
        assert!(run(&m).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_dependency_with_inline_workspace_version_closes_the_cycle() {
        let root = crate::test_scratch::SCRATCH.dir("publish_cycle", "inline_workspace_symlink");
        for member in ["a", "b"] {
            std::fs::create_dir_all(root.join(member)).expect("member directory");
        }
        let alias = root.join("alias");
        std::os::unix::fs::symlink("b", &alias).expect("dependency symlink");
        std::fs::write(
            root.join("Cargo.toml"),
            r#"workspace = { members = ["a", "b"], dependencies = { b = { path = "alias", version = "*" } } }"#,
        )
        .expect("workspace manifest");
        let manifest_a = root.join("a/Cargo.toml");
        std::fs::write(
            &manifest_a,
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n[dev-dependencies]\nb = { workspace = true }\n",
        )
        .expect("member manifest");

        let mut dependency_b = dep("b", Some("dev"), "*");
        dependency_b.path = Some(alias.clone());
        let mut dependency_a = dep("a", None, "0.1");
        dependency_a.path = Some(root.join("a"));
        let mut a = pkg("a", vec![dependency_b]);
        a.manifest_path = manifest_a.to_string_lossy().into_owned();
        let mut b = pkg("b", vec![dependency_a]);
        b.manifest_path = root.join("b/Cargo.toml").to_string_lossy().into_owned();
        let mut metadata = meta(vec![a, b]);
        metadata.workspace_root = root.to_string_lossy().into_owned();

        let events = super::run(&metadata).expect("publication analysis");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].edges[0].kind, PublishedEdge::DevVersioned);

        std::fs::remove_file(&alias).expect("remove alias after metadata");
        let Err(error) = super::run(&metadata) else {
            panic!("missing alias must prevent a verdict");
        };
        let message = error.to_string();
        assert!(message.contains("alias"));
        assert!(message.contains(&crate::output::path(&root.join("b")).to_string()));

        // Without the way back, the unresolved edge can close nothing.
        let returning = std::mem::take(&mut metadata.packages[1].dependencies);
        assert!(super::run(&metadata).expect("no possible cycle").is_empty());
        metadata.packages[1].dependencies = returning;

        std::fs::create_dir(&alias).expect("distinct dependency directory");
        assert!(super::run(&metadata).expect("distinct path").is_empty());
    }

    #[test]
    fn explicit_wildcard_on_a_renamed_target_dev_dep_closes_the_cycle() {
        let mut wildcard = dep("b", Some("dev"), "*");
        wildcard.rename = Some("alias".into());
        wildcard.target = Some("cfg(any(unix, windows))".into());
        let mut m = meta(vec![
            pkg("a", vec![wildcard]),
            pkg("b", vec![dep("a", None, "0.1")]),
        ]);
        let root = crate::test_scratch::SCRATCH.dir("publish_cycle", "equivalent_targets");
        let path = root.join("Cargo.toml");
        m.packages[0].manifest_path = path.to_string_lossy().into_owned();
        // The way back must name the directory the manifest now lives in.
        m.packages[1].dependencies[0].path = Some(root);
        let manifest = r#"
[target.'cfg(any(unix, windows))'.dev-dependencies]
other = "1"
[target.'cfg(any(unix,windows,))'.dev-dependencies]
alias = { package = "b", path = "../b", version = "*" }
"#;
        std::fs::write(&path, manifest).expect("fixture manifest");
        let events = super::run(&m).expect("normalized selector");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].edges[0].kind, PublishedEdge::DevVersioned);

        // Cargo publishes the versioned declaration whatever its twin says.
        let versionless = r#"alias = { package = "b", path = "../b" }"#;
        let doc = manifest.replace("other = \"1\"", versionless);
        std::fs::write(&path, doc).expect("overlapping declarations");
        assert_eq!(super::run(&m).expect("one is published").len(), 1);

        // A version on another package, or on a registry release, under the
        // same key says nothing about the local dependency.
        let versioned = r#"alias = { package = "b", path = "../b", version = "*" }"#;
        for other in [
            r#"alias = { package = "c", path = "../c", version = "*" }"#,
            r#"alias = { package = "b", version = "1" }"#,
        ] {
            let doc = manifest
                .replace("other = \"1\"", other)
                .replace(versioned, versionless);
            std::fs::write(&path, doc).expect("unrelated declaration");
            assert!(super::run(&m).expect("versionless").is_empty());
        }
    }

    #[test]
    fn acyclic_workspace_is_clean() {
        let m = meta(vec![
            pkg("a", vec![dep("b", None, "0.1")]),
            pkg("b", vec![]),
        ]);
        assert!(run(&m).is_empty());
    }

    #[test]
    fn versionless_dev_dep_does_not_close_a_cycle() {
        let m = meta(vec![
            pkg("exec", vec![dep("testkit", Some("dev"), "*")]),
            pkg("testkit", vec![dep("trading", None, "0.1")]),
            pkg("trading", vec![dep("exec", None, "0.1")]),
        ]);
        assert!(run(&m).is_empty());
    }

    #[test]
    fn versioned_dev_dep_closes_the_cycle() {
        let m = meta(vec![
            pkg("exec", vec![dep("testkit", Some("dev"), "0.1")]),
            pkg("testkit", vec![dep("trading", None, "0.1")]),
            pkg("trading", vec![dep("exec", None, "0.1")]),
        ]);
        let events = run(&m);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].members, vec!["exec", "testkit", "trading"]);
        let kinds: Vec<&str> = events[0]
            .edges
            .iter()
            .map(|edge| edge.kind.as_str())
            .collect();
        assert_eq!(kinds, vec!["dev", "normal", "normal"]);
    }

    #[test]
    fn unpublished_member_cannot_be_in_a_cycle() {
        let mut packages = vec![
            pkg("exec", vec![dep("testkit", Some("dev"), "0.1")]),
            pkg("testkit", vec![dep("trading", None, "0.1")]),
            pkg("trading", vec![dep("exec", None, "0.1")]),
        ];
        packages[1].publish = Some(Vec::new());
        assert!(run(&meta(packages)).is_empty());
    }

    #[test]
    fn overlapping_cycles_are_why_the_caveat_exists() {
        // `a -> b -> a` and `a -> c -> b -> a` both exist. The walk
        // finishes `b` while exploring the first, so the second's back
        // edge is never examined and only one cycle is reported. Pinned
        // as the documented shape of the limitation, not as desired
        // behaviour - if this ever reports two, the caveat can go.
        let m = meta(vec![
            pkg("a", vec![dep("b", None, "0.1"), dep("c", None, "0.1")]),
            pkg("b", vec![dep("a", None, "0.1")]),
            pkg("c", vec![dep("b", None, "0.1")]),
        ]);
        let events = run(&m);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].members, vec!["a", "b"]);
        assert!(INVENTORY_CAVEAT.contains("re-run after each fix"));
    }

    #[test]
    fn cycle_dedups_across_roots() {
        let m = meta(vec![
            pkg("z", vec![dep("a", None, "0.1")]),
            pkg("a", vec![dep("b", None, "0.1")]),
            pkg("b", vec![dep("a", None, "0.1")]),
        ]);
        let events = run(&m);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].members, vec!["a", "b"]);
    }

    #[test]
    fn self_dev_dep_is_not_a_cycle() {
        let m = meta(vec![pkg("a", vec![dep("a", Some("dev"), "0.1")])]);
        assert!(run(&m).is_empty());
    }

    #[test]
    fn render_names_the_chain_and_the_removable_edge() {
        let m = meta(vec![
            pkg("exec", vec![dep("testkit", Some("dev"), "0.1")]),
            pkg("testkit", vec![dep("trading", None, "0.1")]),
            pkg("trading", vec![dep("exec", None, "0.1")]),
        ]);
        let events = run(&m);
        let lines = render_lines(&events[0]);
        assert_eq!(lines[0], "exec -[dev]-> testkit -> trading -> exec");
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("dev-dependency exec -> testkit names a version"));
        // The caveat travels with the fix, never alone: a planner keying on
        // local `path =` edges is unmoved by deleting a version key.
        assert!(lines[2].contains("keys on the published manifest"));
    }

    #[test]
    fn render_of_an_all_normal_cycle_is_the_chain_alone() {
        let m = meta(vec![
            pkg("a", vec![dep("b", None, "0.1")]),
            pkg("b", vec![dep("a", None, "0.1")]),
        ]);
        let lines = render_lines(&run(&m)[0]);
        assert_eq!(lines, vec!["a -> b -> a"]);
    }

    #[test]
    fn build_dep_closes_a_cycle() {
        let m = meta(vec![
            pkg("a", vec![dep("b", Some("build"), "0.1")]),
            pkg("b", vec![dep("a", None, "0.1")]),
        ]);
        let events = run(&m);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].edges[0].kind.as_str(), "build");
    }
}
