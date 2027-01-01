//! Rank disjoint sets of exposed outputs within a change. A row gives
//! all the direct branches together so a joint cut never adds them twice.

use super::{BTreeMap, BTreeSet, Exposure, FanoutCmd, Report, mode, target_name};
use std::cmp::Reverse;

type Group<'a> = Vec<&'a Exposure<'a>>;

fn branches(hit: &Exposure<'_>) -> String {
    let routes = &hit.routes;
    if routes.is_empty() {
        return "own targets".into();
    }
    let mut labels = Vec::new();
    for route in routes {
        let mut label = route.label.clone();
        if route.declared
            && !route.witness.contains(" -> ")
            && route.witness.replace('-', "_") != route.name
        {
            label.push_str(&format!(" = {}", route.witness));
        }
        if route.witness.contains(" -> ") {
            label.push_str(&format!(" via {}", route.witness));
        }
        labels.push(label);
    }
    let mut result = labels.join(" | ");
    if routes.iter().all(|r| r.dev_only) {
        result.push_str(if routes.len() == 1 {
            " (single cut)"
        } else {
            " (joint cut)"
        });
    } else if routes.iter().any(|r| r.dev) {
        result.push_str(" (survives dev cut)");
    }
    result
}

pub(super) fn reports(reports: &[Report<'_>], profile: &str, query: &FanoutCmd) -> String {
    let mut text = format!(
        "Full Rust check [{profile}]   exposed compiles, fixed features   Git: src/ commits in 90 days\n"
    );
    let mut ranked: Vec<_> = reports.iter().collect();
    ranked.sort_by_key(|r| (Reverse(r.outputs.len()), r.source));
    let mut rows = Vec::new();
    let focused = query.package.is_some();
    let limit = if focused || query.details {
        usize::MAX
    } else {
        12
    };
    if !focused {
        text.push_str(
            "One change per library or bin-only package. Counts overlap across changes.\n",
        );
    }
    for (i, report) in ranked.iter().enumerate() {
        if i < limit {
            let commits = report
                .commits
                .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
            let scenario = if focused {
                format!("   one change in its {}", report.seed)
            } else {
                String::new()
            };
            text.push_str(&format!(
                "{:5}  {}{scenario}   Git {commits}",
                report.outputs.len(),
                report.source
            ));
            if focused && (report.docs + report.doctests + report.scripts.len() > 0) {
                text.push_str(&format!(
                    "   apart: {} script runs, {} doc and {} doctest nodes",
                    report.scripts.len(),
                    report.docs,
                    report.doctests
                ));
            }
            text.push('\n');
        }
        let mut groups: BTreeMap<_, Group<'_>> = BTreeMap::new();
        for hit in report.outputs.values() {
            let own = hit.unit.package == report.source && hit.routes.iter().all(|r| !r.declared);
            let ids = hit
                .routes
                .iter()
                .filter(|_| !own)
                .map(|r| (r.id, r.name))
                .collect::<Vec<_>>();
            groups
                .entry((
                    hit.unit.package.as_str(),
                    hit.unit.package_id.as_str(),
                    if own {
                        "own targets".to_owned()
                    } else {
                        branches(hit)
                    },
                    ids,
                ))
                .or_default()
                .push(hit);
        }
        for ((consumer, _, via, _), group) in groups {
            rows.push((report.source, consumer, via, group));
        }
    }
    rows.sort_by_key(|(source, consumer, via, group)| {
        (Reverse(group.len()), *source, *consumer, via.clone())
    });
    if !focused {
        text.push_str("Largest groups   change -> consumer\n");
    }
    for (source, consumer, via, group) in rows.iter().take(limit) {
        render_group(&mut text, source, consumer, via, group, query);
    }
    if rows.len() > limit || ranked.len() > limit {
        text.push_str("Top 12 per list. Use --details for all outputs.\n");
    }
    text.push_str(
        "Cuts remove paths in this graph only. Features can change. Counts are not savings.\n",
    );
    text
}

fn render_group(
    text: &mut String,
    source: &str,
    consumer: &str,
    via: &str,
    group: &Group<'_>,
    query: &FanoutCmd,
) {
    let targets: BTreeSet<_> = group.iter().map(|h| target_name(h.unit)).collect();
    let mut resolutions = BTreeSet::new();
    let mut operations = BTreeSet::new();
    for &(sweep, op) in group.iter().flat_map(|h| &h.requests) {
        let (verb, part) = op.split_once(' ').unwrap_or((op, ""));
        operations.insert(verb);
        resolutions.insert((sweep, part));
    }
    let who = if query.package.is_some() {
        consumer.to_owned()
    } else {
        format!("{source} -> {consumer}")
    };
    let ops = operations.into_iter().collect::<Vec<_>>().join("/");
    let target_noun = if targets.len() == 1 {
        "target"
    } else {
        "targets"
    };
    let resolution_noun = if resolutions.len() == 1 {
        "resolution"
    } else {
        "resolutions"
    };
    text.push_str(&format!(
        "  {:4}  {who}   {via}   {} {target_noun}, {} {resolution_noun}, {ops}\n",
        group.len(),
        targets.len(),
        resolutions.len()
    ));
    if query.details {
        for hit in group {
            let u = hit.unit;
            let builds = hit
                .requests
                .iter()
                .map(|(s, o)| format!("{s} {o}"))
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(
                "        {} {} {} {}   {builds}\n",
                target_name(u),
                mode(u.mode),
                u.platform,
                u.hash
            ));
        }
    }
}
