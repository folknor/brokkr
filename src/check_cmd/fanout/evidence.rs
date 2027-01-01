//! Optional hints from rustc's unused_extern messages. Only inspect a
//! private compiler directory from the selected plan. No freshness check.

use super::{Exposure, Mode, TargetKind, Unit, kind, target_name};
use crate::fs_probe::{LeafSymlinks, read_regular};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

pub(super) type Cache = BTreeMap<std::path::PathBuf, Option<BTreeSet<String>>>;

/// Finish file access before releasing the planning lock. Only workspace
/// targets with direct dependencies can contribute hints to these rows.
pub(super) fn snapshot(builds: &[super::Build]) -> Cache {
    let mut cache = Cache::new();
    for unit in builds.iter().flat_map(|b| &b.plan.units) {
        if unit.package_id.starts_with("path+") && unit.deps.iter().any(|d| !d.kinds.is_empty()) {
            cache
                .entry(unit.dir.clone())
                .or_insert_with(|| cached(unit));
        }
    }
    cache
}

#[derive(Deserialize)]
struct Message {
    #[serde(rename = "$message_type")]
    kind: String,
    lint_level: Option<String>,
    unused_extern_names: Option<Vec<String>>,
}

fn parse(bytes: &[u8], unit: &Unit) -> Option<BTreeSet<String>> {
    let mut found = None;
    for line in bytes.strip_suffix(b"\n")?.split(|&b| b == b'\n') {
        let message: Message = serde_json::from_slice(line).ok()?;
        if message.kind == "unused_extern" {
            if message.lint_level.as_deref() != Some("force-warn") {
                return None;
            }
            let names = message.unused_extern_names?;
            if found.is_some()
                || names
                    .iter()
                    .any(|name| !unit.deps.iter().any(|d| d.name == *name))
            {
                return None;
            }
            found = Some(names.into_iter().collect());
        }
    }
    found
}

#[derive(Deserialize)]
struct Fingerprint {
    features: String,
    deps: Vec<(u64, String, bool, u64)>,
}

// Match the linked Cargo's fingerprint_file_path convention only when
// the private directory has a unique cache and a completed fingerprint.
fn cached(unit: &Unit) -> Option<BTreeSet<String>> {
    if unit.shared_dir {
        return None;
    }
    let test = if matches!(unit.mode, Mode::Test | Mode::CheckTest) {
        "test-"
    } else {
        ""
    };
    let kind = if unit.kind == TargetKind::Test {
        "integration-test"
    } else {
        kind(unit.kind)
    };
    let stem = format!("{test}{kind}-{}", unit.target);
    let dir = unit.dir.join("fingerprint");
    let mut cache = None;
    for (i, item) in std::fs::read_dir(&dir).ok()?.enumerate() {
        if i >= 64 {
            return None;
        }
        let item = item.ok()?;
        let file = item.file_name();
        if let Some(name) = file.to_str()?.strip_prefix("output-") {
            if name != stem || cache.is_some() {
                return None;
            }
            cache = Some(item.path());
        }
    }
    let cache = cache?;
    let stamp = read_regular(&dir.join(&stem), LeafSymlinks::Reject, 16).ok()??;
    if stamp.len() != 16 || !stamp.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let json = read_regular(
        &dir.join(format!("{stem}.json")),
        LeafSymlinks::Reject,
        1024 * 1024,
    )
    .ok()??;
    let fingerprint: Fingerprint = serde_json::from_slice(&json).ok()?;
    let features: BTreeSet<String> = serde_json::from_str(&fingerprint.features).ok()?;
    if features
        .iter()
        .ne(unit.features.iter().collect::<BTreeSet<_>>())
        || unit.deps.iter().filter(|d| !d.kinds.is_empty()).any(|d| {
            !fingerprint
                .deps
                .iter()
                .any(|(_, name, _, _)| name == &d.name)
        })
    {
        return None;
    }
    let bytes = read_regular(&cache, LeafSymlinks::Reject, 1024 * 1024).ok()??;
    parse(&bytes, unit)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Hint {
    Unused,
    Other,
    Unknown,
}

impl Hint {
    fn label(self) -> &'static str {
        match self {
            Self::Unused => "unused",
            Self::Other => "not flagged",
            Self::Unknown => "unknown",
        }
    }
}

pub(super) fn summarize(
    text: &mut String,
    report: &super::Report<'_>,
    group: &[&Exposure<'_>],
    details: bool,
) -> Vec<String> {
    let mut annotations = Vec::with_capacity(group.len());
    let mut by_name = BTreeMap::new();
    for hit in group {
        let mut annotation = String::new();
        let mut seen = BTreeSet::new();
        for route in hit.extra.routes.iter().filter(|r| r.declared) {
            if !seen.insert(route.name) {
                continue;
            }
            let hint = match hit.extra.unused {
                None => Hint::Unknown,
                Some(unused) if unused.contains(route.name) => Hint::Unused,
                Some(_) => Hint::Other,
            };
            if details {
                annotation.push_str(&format!("   {} {}", route.name, hint.label()));
            }
            by_name
                .entry(route.name)
                .or_insert_with(Vec::new)
                .push((*hit, hint));
        }
        annotations.push(annotation);
    }
    if super::render::cut(group[0]) {
        for (name, items) in by_name {
            // An extern can occur in several groups of this same consumer.
            // Never present a clean sweep here as a manifest-level finding.
            if items.iter().all(|(_, hint)| *hint == Hint::Unused)
                && let Some(other) = report.outputs.values().find(|hit| {
                    hit.unit.package_id == group[0].unit.package_id
                        && hit
                            .extra
                            .routes
                            .iter()
                            .any(|r| r.declared && r.name == name)
                        && hit.extra.unused.is_none_or(|set| !set.contains(name))
                })
            {
                let why = if other.extra.unused.is_some() {
                    "not flagged"
                } else {
                    "missing report"
                };
                text.push_str(&format!(
                    "        {name}: {why} for {} elsewhere in this package\n",
                    target_name(other.unit)
                ));
            } else {
                summarize_extern(text, name, &items, details);
            }
        }
    }
    annotations
}

fn summarize_extern(text: &mut String, name: &str, items: &[(&Exposure<'_>, Hint)], details: bool) {
    let mut targets = BTreeMap::<_, BTreeSet<_>>::new();
    for &(hit, hint) in items {
        targets
            .entry(target_name(hit.unit))
            .or_default()
            .insert(hint);
    }
    let mut others = Vec::new();
    let mut unused = 0;
    let mut unknown = 0;
    for (target, hints) in &targets {
        if hints.contains(&Hint::Unknown) {
            unknown += 1;
        }
        if hints.len() > 1 {
            let labels = hints
                .iter()
                .map(|h| h.label())
                .collect::<Vec<_>>()
                .join("/");
            others.push(format!("{target} ({labels})"));
        } else if hints.contains(&Hint::Unused) {
            unused += 1;
        } else if hints.contains(&Hint::Other) {
            others.push(target.clone());
        }
    }
    text.push_str(&format!("        {name}: "));
    if unused > 0 {
        text.push_str(&format!("{unused}/{} unused", targets.len()));
    } else if unknown == targets.len() && others.is_empty() {
        text.push_str("unknown (no reports)\n");
        return;
    } else {
        text.push_str("no target consistently flagged");
    }
    if unknown > 0 {
        text.push_str(&format!(", {unknown} with missing reports"));
    }
    if !others.is_empty() {
        let n = if details {
            others.len()
        } else {
            others.len().min(2)
        };
        text.push_str(&format!(", exceptions: {}", others[..n].join(", ")));
        if n < others.len() {
            text.push_str(&format!(" +{} more", others.len() - n));
        }
    }
    text.push('\n');
}

#[cfg(test)]
mod tests {
    use super::super::tests::{edge, unit};
    use super::*;
    use crate::error::DevError;
    use crate::test_scratch::SCRATCH;
    use brokkr_build_plan::DepKind;

    const EMPTY: &[u8]=b"{\"$message_type\":\"unused_extern\",\"lint_level\":\"force-warn\",\"unused_extern_names\":[]}\n";
    const UNUSED: &[u8]=b"{\"$message_type\":\"unused_extern\",\"lint_level\":\"force-warn\",\"unused_extern_names\":[\"alias_3\"]}\n";

    #[test]
    fn require_one_complete_matching_message() {
        let u = unit(1, "app", TargetKind::Test, vec![edge(3, &[DepKind::Dev])]);
        assert_eq!(parse(EMPTY, &u), Some(BTreeSet::new()));
        assert_eq!(
            parse(UNUSED, &u),
            Some(BTreeSet::from(["alias_3".to_owned()]))
        );
        assert_eq!(parse(&[EMPTY, UNUSED].concat(), &u), None);
        assert_eq!(parse(&[EMPTY, b"truncated"].concat(), &u), None);
        assert_eq!(parse(b"{\"$message_type\":\"diagnostic\"}\n", &u), None);
        let other = unit(2, "app", TargetKind::Test, vec![edge(4, &[DepKind::Dev])]);
        assert_eq!(parse(UNUSED, &other), None);
    }

    #[test]
    fn private_cache_and_mixed_variants() -> Result<(), DevError> {
        use super::super::tests::build;
        use super::super::{Graph, Members, Report, render};
        use std::fs;
        let root = SCRATCH.dir("fanout", "messages");
        let mut a = unit(1, "app", TargetKind::Test, vec![edge(3, &[DepKind::Dev])]);
        a.mode = Mode::Test;
        a.dir = root.join("a");
        let mut b = a.clone();
        b.dir = root.join("b");
        let stem = "test-integration-test-app";
        for (u, message) in [(&a, EMPTY), (&b, UNUSED)] {
            let dir = u.dir.join("fingerprint");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join(format!("output-{stem}")), message)?;
            assert!(cached(u).is_none());
            fs::write(dir.join(stem), "0123456789abcdef")?;
            let json = dir.join(format!("{stem}.json"));
            fs::write(&json, br#"{"features":"[]","deps":[]}"#)?;
            assert!(cached(u).is_none());
            fs::write(
                &json,
                br#"{"features":"[]","deps":[[0,"alias_3",false,1]]}"#,
            )?;
            assert!(cached(u).is_some());
        }
        let dep = unit(3, "leaf", TargetKind::Lib, vec![]);
        let plans = [build(vec![a.clone(), dep.clone()]), build(vec![b, dep])];
        let mut report = Report::default();
        for plan in &plans {
            Graph::new(plan)?.trace(&mut report, &Members::new(), |u| u.index == 3)?;
        }
        let hints = snapshot(&plans);
        for (dir, hit) in &mut report.outputs {
            hit.extra.unused = hints.get(*dir).and_then(Option::as_ref);
        }
        let text = render::reports(
            &[report],
            "edit",
            &crate::cli::FanoutCmd {
                details: true,
                ..Default::default()
            },
        );
        assert!(text.contains("test:app (unused/not flagged)"), "{text}");
        let mut report = Report::default();
        for plan in &plans {
            Graph::new(plan)?.trace(&mut report, &Members::new(), |u| u.index == 3)?;
        }
        for (dir, hit) in &mut report.outputs {
            if *dir != a.dir {
                hit.extra.unused = hints.get(*dir).and_then(Option::as_ref);
            }
        }
        let text = render::reports(
            &[report],
            "edit",
            &crate::cli::FanoutCmd {
                package: Some("leaf".into()),
                ..Default::default()
            },
        );
        assert!(text.contains("1 with missing reports"), "{text}");
        fs::write(a.dir.join("fingerprint/output-other"), EMPTY)?;
        assert!(cached(&a).is_none());
        Ok(())
    }
}
