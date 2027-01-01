//! Planned work for disabled integration tests and library harnesses that
//! depend on another build of their package through a dev-dependency.

use super::{
    BTreeMap, BTreeSet, CargoPackage, DepKind, DevError, Graph, Members, Mode, Report, TargetKind,
    Unit, mode,
};
use std::cmp::Reverse;

mod gates;

#[derive(Default)]
struct Pair<'a> {
    harnesses: Report<'a>,
    libraries: Report<'a>,
    paths: BTreeSet<String>,
}

type Pairs<'a> = BTreeMap<(&'a str, &'a str, &'a str), Pair<'a>>;

fn helpers<'a>(pairs: &mut Pairs<'a>, graph: &Graph<'a>, unit: &'a Unit) -> Result<(), DevError> {
    for edge in &unit.deps {
        let dep = graph.units[&edge.unit];
        if !edge.kinds.contains(&DepKind::Dev) || dep.package_id == unit.package_id {
            continue;
        }
        let Some(path) = graph.normal_path(dep, &unit.package_id) else {
            continue;
        };
        let Some(&lib) = path.last() else { continue };
        let pair = pairs
            .entry((&unit.package_id, &dep.package_id, &edge.name))
            .or_default();
        pair.harnesses.record(unit, graph.build)?;
        pair.libraries.record(lib, graph.build)?;
        let names = path
            .iter()
            .map(|u| u.package.as_str())
            .collect::<Vec<_>>()
            .join(" -> ");
        let kind = if edge.kinds == [DepKind::Dev] {
            "dev"
        } else {
            "mixed dev"
        };
        pair.paths.insert(format!(
            "{} --{kind} {}--> {names}",
            unit.package, edge.name
        ));
    }
    Ok(())
}

pub(super) fn report(
    graphs: &[Graph<'_>],
    members: &Members<'_>,
    profile: Option<&str>,
    details: bool,
) -> Result<String, DevError> {
    let mut roots = BTreeMap::new();
    let mut manifests = BTreeMap::new();
    let mut unknown = BTreeMap::<_, BTreeSet<_>>::new();
    let mut pairs = Pairs::new();
    for graph in graphs {
        for unit in &graph.build.plan.units {
            if !matches!(unit.mode, Mode::CheckTest | Mode::Test) {
                continue;
            }
            let Some(&package) = members.get(&unit.package_id) else {
                continue;
            };
            match unit.kind {
                TargetKind::Lib => helpers(&mut pairs, graph, unit)?,
                TargetKind::Test => {
                    let target = (unit.package.as_str(), unit.target.as_str());
                    let (root, row) = roots.entry(target).or_insert_with(|| {
                        let manifest = manifests
                            .entry(&unit.package_id)
                            .or_insert_with(|| gates::manifest(package));
                        (
                            gates::inspect(package, unit, manifest.as_ref()),
                            Report::default(),
                        )
                    });
                    match root.finding(unit) {
                        Ok(true) => {
                            row.record(unit, graph.build)?;
                        }
                        Err(reason) => {
                            unknown.entry(reason).or_default().insert(target);
                        }
                        Ok(false) => {}
                    }
                }
                _ => {}
            }
        }
    }
    let mut text = format!(
        "Full check ({}) | distinct planned compiler outputs\n",
        profile.unwrap_or("unprofiled")
    );
    render_tests(&mut text, roots, unknown, details);
    render_helpers(&mut text, pairs, details);
    text.push_str("Outputs can be shared. Per-output seconds and savings unknown. No compilation or test execution.\n");
    Ok(text)
}

type Target<'a> = (&'a str, &'a str);

fn render_tests(
    text: &mut String,
    roots: BTreeMap<Target<'_>, (gates::Root, Report<'_>)>,
    unknown: BTreeMap<&str, BTreeSet<Target<'_>>>,
    details: bool,
) {
    let mut rows = Vec::new();
    let mut other = Vec::new();
    for (target, (root, row)) in roots {
        if !row.outputs.is_empty() {
            rows.push((target, root, row));
        } else if let gates::Root::Gated {
            advice,
            uncovered: true,
            ..
        } = root
        {
            other.push((target, advice));
        }
    }
    rows.sort_by_key(|(_, _, r)| Reverse(r.outputs.len()));
    let count: usize = rows.iter().map(|(_, _, r)| r.outputs.len()).sum();
    let requests_count: usize = rows
        .iter()
        .flat_map(|(_, _, r)| r.outputs.values())
        .map(|hit| hit.requests.len())
        .sum();
    text.push_str(&format!(
        "Empty integration tests: {} targets, {count} outputs across {requests_count} requests\n",
        rows.len()
    ));
    for ((package, target), root, row) in rows {
        let reason = match &root {
            gates::Root::Gated { advice, .. } => advice,
            _ => "no items, possibly intentional",
        };
        let deps: BTreeSet<_> = row
            .outputs
            .values()
            .flat_map(|hit| &hit.unit.deps)
            .filter(|edge| edge.kinds.contains(&DepKind::Dev))
            .map(|edge| &edge.name)
            .collect();
        text.push_str(&format!(
            "  {package}/{target}  {}  {} dev externs  {reason}\n",
            counts(&row),
            deps.len()
        ));
        requests(text, &row, details);
    }
    if !other.is_empty() {
        text.push_str(&format!(
            "Other feature gates: {} targets with no proven empty output in this profile\n",
            other.len()
        ));
        for ((package, target), reason) in other {
            text.push_str(&format!("  {package}/{target}  {reason}\n"));
        }
    }
    for (reason, targets) in unknown {
        text.push_str(&format!(
            "  Unknown ({reason}): {} targets\n",
            targets.len()
        ));
        if details {
            for (package, target) in targets {
                text.push_str(&format!("    {package}/{target}\n"));
            }
        }
    }
    text.push_str("Assuming Cargo supplies all feature flags. Test counts unknown until a check lists tests. Filters can select none.\n");
}

fn render_helpers(text: &mut String, pairs: Pairs<'_>, details: bool) {
    let mut pairs: Vec<_> = pairs.into_values().collect();
    pairs.sort_by_key(|p| Reverse(p.libraries.outputs.len()));
    text.push_str(&format!(
        "Test helpers with a normal path back: {}\n",
        pairs.len()
    ));
    if !pairs.is_empty() {
        text.push_str("The two builds can have separate types and statics.\n");
    }
    for pair in pairs {
        for path in pair.paths {
            text.push_str(&format!("  {path}\n"));
        }
        text.push_str(&format!(
            "    harness {}  ordinary library {}\n",
            counts(&pair.harnesses),
            counts(&pair.libraries)
        ));
        requests(text, &pair.harnesses, details);
        if details {
            requests(text, &pair.libraries, true);
        }
    }
}

fn counts(report: &Report<'_>) -> String {
    let mut counts = BTreeMap::new();
    for hit in report.outputs.values() {
        *counts.entry(mode(hit.unit.mode)).or_insert(0usize) += 1;
    }
    counts
        .into_iter()
        .map(|(name, n)| format!("{n} {name}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn requests(text: &mut String, report: &Report<'_>, details: bool) {
    if details {
        for hit in report.outputs.values() {
            let unit = hit.unit;
            let requests = hit
                .requests
                .iter()
                .map(|(s, o)| format!("{s}/{o}"))
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(
                "    {} {} {} features {:?}  {requests}\n",
                mode(unit.mode),
                unit.platform,
                unit.hash,
                unit.features
            ));
        }
    } else {
        let sweeps: BTreeSet<_> = report
            .outputs
            .values()
            .flat_map(|hit| hit.requests.iter().map(|(s, _)| *s))
            .collect();
        text.push_str(&format!(
            "    sweeps {}\n",
            sweeps.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
}

#[cfg(test)]
mod tests;
