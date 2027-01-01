//! Optional hints from rustc's unused_extern messages. Only inspect a
//! private compiler directory from the selected plan. No freshness check.

use super::{Exposure, Mode, TargetKind, Unit, kind, target_name};
use crate::fs_probe::{LeafSymlinks, read_regular};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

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

pub(super) fn summarize(text: &mut String, group: &[&Exposure<'_>], details: bool) -> Vec<String> {
    let mut annotations = Vec::with_capacity(group.len());
    let mut by_name = BTreeMap::new();
    for hit in group {
        let mut cache = None;
        let mut annotation = String::new();
        let mut seen = BTreeSet::new();
        for route in super::render::visible(hit, details)
            .into_iter()
            .filter(|r| r.declared)
        {
            if !seen.insert(route.name) {
                continue;
            }
            let names = cache.get_or_insert_with(|| cached(hit.unit));
            let hint = match names {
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
    for (name, items) in by_name {
        summarize_extern(text, name, &items, details);
    }
    annotations
}

fn summarize_extern(text: &mut String, name: &str, items: &[(&Exposure<'_>, Hint)], details: bool) {
    let mut targets = BTreeMap::<_, BTreeSet<_>>::new();
    let mut requests = BTreeMap::<_, Vec<_>>::new();
    for &(hit, hint) in items {
        targets
            .entry(target_name(hit.unit))
            .or_default()
            .insert(hint);
        for &request in &hit.requests {
            requests.entry(request).or_default().push(hint);
        }
    }
    let mut others = Vec::new();
    let mut unused = 0;
    let mut unknown = 0;
    for (target, hints) in &targets {
        if hints.len() > 1 {
            let labels = hints
                .iter()
                .map(|h| h.label())
                .collect::<Vec<_>>()
                .join("/");
            others.push(format!("{target} ({labels})"));
        } else if hints.contains(&Hint::Unused) {
            unused += 1;
        } else if hints.contains(&Hint::Unknown) {
            unknown += 1;
        } else {
            others.push(target.clone());
        }
    }
    text.push_str(&format!(
        "        {name}: {unused}/{} unused, {unknown} unknown",
        targets.len()
    ));
    if !others.is_empty() {
        let n = if details {
            others.len()
        } else {
            others.len().min(6)
        };
        text.push_str(&format!(", exceptions: {}", others[..n].join(", ")));
        if n < others.len() {
            text.push_str(&format!(" +{} more", others.len() - n));
        }
    }
    text.push('\n');
    if unused < targets.len() {
        for ((sweep, op), hints) in requests {
            if hints.iter().all(|h| *h == Hint::Unused) {
                text.push_str(&format!(
                    "          {sweep} {op}: all {} unused\n",
                    hints.len()
                ));
            }
        }
    }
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
        let text = render::reports(&[report], "edit", &crate::cli::FanoutCmd::default());
        assert!(text.contains("test:app (unused/not flagged)"), "{text}");
        fs::write(a.dir.join("fingerprint/output-other"), EMPTY)?;
        assert!(cached(&a).is_none());
        Ok(())
    }
}
