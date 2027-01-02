//! Planned work for gated integration tests and library test targets that
//! depend on another build of their package through a dev-dependency.

use super::{
    BTreeMap, BTreeSet, CargoPackage, DepKind, DevError, Graph, Members, Mode, Outputs, TargetKind,
    Unit, mode, record,
};
use crate::output::count;
use std::cmp::Reverse;

mod gates;

#[derive(Default)]
struct Pair<'a> {
    tests: Outputs<'a>,
    libraries: Outputs<'a, Witness>,
    label: &'static str,
}

#[derive(Default)]
struct Witness {
    length: usize,
    path: String,
}

type Pairs<'a> = BTreeMap<(&'a str, &'a str, &'a str), Pair<'a>>;

fn helpers<'a>(
    pairs: &mut Pairs<'a>,
    graph: &Graph<'a>,
    unit: &'a Unit,
    label: &'static str,
) -> Result<(), DevError> {
    for edge in &unit.deps {
        let dep = graph.units[&edge.unit];
        if !edge.kinds.contains(&DepKind::Dev) || dep.package_id == unit.package_id {
            continue;
        }
        for (lib, path) in graph.normal_paths(dep, &unit.package_id) {
            let pair = pairs
                .entry((&unit.package_id, &dep.package_id, &edge.name))
                .or_default();
            pair.label = label;
            record(&mut pair.tests, unit, graph.build)?;
            let witness = &mut record(&mut pair.libraries, lib, graph.build)?.extra;
            if witness.path.is_empty() || witness.length > path.len() {
                let kind = if edge.kinds == [DepKind::Dev] {
                    "dev"
                } else {
                    "mixed dev"
                };
                witness.length = path.len();
                witness.path = format!(
                    "{} --{kind} {}--> {}",
                    unit.package,
                    edge.name,
                    path.join(" -> ")
                );
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Row<'a> {
    outputs: Outputs<'a, Vec<String>>,
    label: String,
    named: BTreeSet<&'a str>,
}

impl<'a> Row<'a> {
    fn add(&mut self, graph: &Graph<'a>, unit: &'a Unit) -> Result<(), DevError> {
        record(&mut self.outputs, unit, graph.build)?;
        if graph
            .build
            .named_tests
            .iter()
            .any(|pattern| crate::profile::target_selector_matches(pattern, &unit.target))
        {
            self.named.insert(&graph.build.sweep);
        }
        Ok(())
    }
}

pub(super) fn report(
    graphs: &[Graph<'_>],
    members: &Members<'_>,
    profile: Option<&str>,
    details: bool,
) -> Result<String, DevError> {
    let mut roots = BTreeMap::new();
    let mut manifests = BTreeMap::new();
    let mut unknown = BTreeMap::<_, Row>::new();
    let mut pairs = Pairs::new();
    for graph in graphs {
        for unit in &graph.build.plan.units {
            if !matches!(unit.mode, Mode::CheckTest | Mode::Test)
                || !matches!(unit.kind, TargetKind::Lib | TargetKind::Test)
            {
                continue;
            }
            let Some(&package) = members.get(&unit.package_id) else {
                continue;
            };
            let manifest = manifests
                .entry(&unit.package_id)
                .or_insert_with(|| gates::manifest(package))
                .as_ref();
            if unit.kind == TargetKind::Lib {
                let label = match manifest {
                    None => "library test (harness unknown)",
                    Some(m) if m.disabled("lib", &unit.target) => "custom library test",
                    Some(_) => "library harness",
                };
                helpers(&mut pairs, graph, unit, label)?;
                continue;
            }
            let target = (unit.package.as_str(), unit.target.as_str());
            let (root, row) = roots
                .entry(target)
                .or_insert_with(|| (gates::inspect(package, unit, manifest), Row::default()));
            match root.finding(unit) {
                Ok(true) => row.add(graph, unit)?,
                Err(reason) => {
                    let row = unknown.entry(target).or_default();
                    row.label = reason.into();
                    row.add(graph, unit)?;
                }
                Ok(false) => {}
            }
        }
    }
    let mut text = format!(
        "Full check ({}) | distinct planned compiler outputs\n",
        profile.unwrap_or("unprofiled")
    );
    if !details {
        text.push_str("Integration tests | Cargo features only. Up to three per section. Use --details for all targets and requests.\n");
    }
    render_gates(&mut text, roots, details);
    if !unknown.is_empty() {
        render_tests(&mut text, "Unknown", unknown.into_iter().collect(), details);
    }
    if details {
        text.push_str("Only crate gates or gates on every top-level item. Mixed files and nested tests can be missed.\nNo macro expansion or test inventory. Filters can select none.\n");
    }
    render_helpers(&mut text, pairs, details);
    if details {
        text.push_str("Outputs can be shared. Per-output seconds and savings unknown. No compilation or test execution.\n");
    }
    Ok(text)
}

type Target<'a> = (&'a str, &'a str);

fn render_gates(
    text: &mut String,
    roots: BTreeMap<Target<'_>, (gates::Root, Row<'_>)>,
    details: bool,
) {
    let mut rows = Vec::new();
    let mut other = Vec::new();
    for (target, (root, mut row)) in roots {
        if !row.outputs.is_empty() {
            if let gates::Root::Gated {
                features, label, ..
            } = root
            {
                row.label = label;
                for hit in row.outputs.values_mut() {
                    hit.extra = features
                        .iter()
                        .filter(|name| !hit.unit.features.contains(name))
                        .cloned()
                        .collect();
                }
            } else {
                row.label = "no source items, possibly intentional".into();
            }
            rows.push((target, row));
        } else if let gates::Root::Gated {
            features,
            uncovered: true,
            label,
            ..
        } = root
        {
            other.push((target, features, label));
        }
    }
    if details {
        text.push_str("Integration tests | Cargo features only.\nFlags and build scripts can add cfgs, so no manifest edits are suggested.\n");
    } else if !rows.is_empty() {
        text.push_str("Keep feature requirements unchanged unless every supported build needs the gate. Cargo can silently skip tests.\n");
    }
    render_tests(
        text,
        "Possible exclusions or no source items",
        rows,
        details,
    );
    if !other.is_empty() {
        text.push_str(&format!(
            "Other feature gates: {}\n",
            count(other.len(), "target")
        ));
        if !details {
            other.truncate(3);
        }
        for ((package, target), features, label) in other {
            let mut terms = features.into_iter().collect::<Vec<_>>();
            if !label.is_empty() {
                terms.push(label);
            }
            text.push_str(&format!("  {package}/{target}  {}\n", terms.join(", ")));
        }
    }
}

fn render_tests(
    text: &mut String,
    heading: &str,
    mut rows: Vec<(Target<'_>, Row<'_>)>,
    details: bool,
) {
    rows.sort_by_key(|(_, r)| Reverse(r.outputs.len()));
    let outputs: usize = rows.iter().map(|(_, r)| r.outputs.len()).sum();
    let requests: usize = rows
        .iter()
        .flat_map(|(_, r)| r.outputs.values())
        .map(|hit| hit.requests.len())
        .sum();
    text.push_str(&format!(
        "{heading}: {}, {} across {}\n",
        count(rows.len(), "target"),
        count(outputs, "output"),
        count(requests, "request")
    ));
    if !details {
        rows.truncate(3);
    }
    let mut previous = String::new();
    for ((package, target), row) in rows {
        if !details {
            let group = sweeps(&row.outputs);
            if group != previous {
                text.push_str(&format!("  {group}\n"));
                previous = group;
            }
        }
        let deps: BTreeSet<_> = row
            .outputs
            .values()
            .flat_map(|hit| &hit.unit.deps)
            .filter(|edge| edge.kinds.contains(&DepKind::Dev))
            .map(|edge| &edge.name)
            .collect();
        let missing: BTreeSet<_> = row
            .outputs
            .values()
            .flat_map(|hit| &hit.extra)
            .map(String::as_str)
            .collect();
        let varies = row
            .outputs
            .values()
            .any(|hit| hit.extra.len() != missing.len());
        let mut reasons = Vec::new();
        if !row.label.is_empty() {
            reasons.push(row.label);
        }
        if !missing.is_empty() {
            reasons.push(format!(
                "missing {}{}",
                missing.into_iter().collect::<Vec<_>>().join(", "),
                if varies { " (varies)" } else { "" }
            ));
        }
        let indent = if details { "  " } else { "    " };
        text.push_str(&format!(
            "{indent}{package}/{target}  {}  {}  {}\n",
            counts(&row.outputs),
            count(deps.len(), "dev extern"),
            reasons.join(", ")
        ));
        if !row.named.is_empty() {
            text.push_str(&format!(
                "{indent}  Explicit --test in {} can fail with new feature requirements\n",
                row.named.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        if details {
            for hit in row.outputs.values() {
                let note = if varies && !hit.extra.is_empty() {
                    format!("missing {}", hit.extra.join(", "))
                } else {
                    String::new()
                };
                detail(text, hit, &note);
            }
        }
    }
}

fn render_helpers(text: &mut String, pairs: Pairs<'_>, details: bool) {
    let mut pairs: Vec<_> = pairs.into_values().collect();
    pairs.sort_by_key(|p| Reverse(p.libraries.len()));
    text.push_str(&format!(
        "Test helpers with a normal path back: {}\n",
        pairs.len()
    ));
    if !pairs.is_empty() {
        text.push_str("Separate builds can have separate types and statics.\n");
    }
    if !details {
        pairs.truncate(3);
    }
    for pair in pairs {
        let paths: BTreeSet<_> = pair.libraries.values().map(|hit| &hit.extra.path).collect();
        for witness in paths.iter().take(if details { paths.len() } else { 1 }) {
            text.push_str(&format!("  {witness}\n"));
        }
        text.push_str(&format!(
            "    {} {}  ordinary library {}\n",
            pair.label,
            counts(&pair.tests),
            counts(&pair.libraries)
        ));
        if details {
            for hit in pair.tests.values() {
                detail(text, hit, "");
            }
            for hit in pair.libraries.values() {
                detail(
                    text,
                    hit,
                    if paths.len() > 1 { &hit.extra.path } else { "" },
                );
            }
        }
    }
}

fn counts<T>(outputs: &Outputs<'_, T>) -> String {
    let mut counts = BTreeMap::new();
    for hit in outputs.values() {
        *counts.entry(mode(hit.unit.mode)).or_insert(0usize) += 1;
    }
    counts
        .into_iter()
        .map(|(name, n)| count(n, name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn detail<T>(text: &mut String, hit: &super::Output<'_, T>, note: &str) {
    let unit = hit.unit;
    let requests = hit
        .requests
        .iter()
        .map(|(s, o)| format!("{s}/{o}"))
        .collect::<Vec<_>>()
        .join(", ");
    let features = if unit.features.is_empty() {
        "none".into()
    } else {
        unit.features.join(", ")
    };
    text.push_str(&format!(
        "    {} {} {} features {features}  {requests}",
        mode(unit.mode),
        unit.platform,
        unit.hash
    ));
    if !note.is_empty() {
        text.push_str(&format!("  {note}"));
    }
    text.push('\n');
}

fn sweeps<T>(outputs: &Outputs<'_, T>) -> String {
    let names: BTreeSet<_> = outputs
        .values()
        .flat_map(|hit| hit.requests.iter().map(|(s, _)| *s))
        .collect();
    format!(
        "{} {}",
        if names.len() == 1 { "sweep" } else { "sweeps" },
        names.into_iter().collect::<Vec<_>>().join(", ")
    )
}

#[cfg(test)]
mod tests;
