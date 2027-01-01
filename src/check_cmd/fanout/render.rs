//! Rank disjoint sets of exposed outputs within a change. A row gives
//! all the direct branches together so a joint cut never adds them twice.

use super::{BTreeMap, BTreeSet, Exposure, FanoutCmd, Report, evidence, mode, target_name};
use std::cmp::Reverse;

type Group<'a> = Vec<&'a Exposure<'a>>;

pub(super) fn cut(hit: &Exposure<'_>) -> bool {
    !hit.extra.routes.is_empty() && hit.extra.routes.iter().all(|r| r.dev_only)
}

fn branches(hit: &Exposure<'_>) -> String {
    let routes = &hit.extra.routes;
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
    if cut(hit) {
        let cuts: BTreeSet<_> = routes.iter().map(|r| (r.id, r.name)).collect();
        result.push_str(if cuts.len() == 1 {
            " (single cut)"
        } else {
            " (joint cut)"
        });
    } else if routes.iter().any(|r| r.dev) {
        result.push_str(" (survives dev cut)");
    }
    result
}

fn rank(text: &mut String, reports: &[Report<'_>], limit: usize) {
    let mut ranking = Vec::new();
    for report in reports {
        let hits = report.outputs.values().filter(|h| cut(h));
        let consumers: BTreeSet<_> = hits.clone().map(|h| &h.unit.package_id).collect();
        let dev = hits.count();
        let score = dev as u128 * u128::from(report.commits.unwrap_or(1));
        ranking.push((score, dev, consumers.len(), report));
    }
    ranking.sort_by_key(|&(score, dev, _, report)| {
        (
            Reverse(score),
            Reverse(dev),
            Reverse(report.outputs.len()),
            report.source,
        )
    });
    text.push_str("One change per library or bin-only package. Counts overlap across changes.\n");
    text.push_str(" Dev-only      Git      Score  Consumers  All compiles  Package\n");
    for &(score, dev, count, report) in ranking.iter().take(limit) {
        text.push_str(&format!(
            "{dev:9}  {:>7}  {score:9}  {count:9}  {:12}  {}{}\n",
            commits(report),
            report.outputs.len(),
            report.source,
            if report.script { " *" } else { "" }
        ));
    }
    if ranking.iter().take(limit).any(|row| row.3.script) {
        text.push_str("* Excludes rebuilds triggered by build script file watches.\n");
    }
    text.push_str("Score is Dev-only times Git, or Dev-only when Git is unknown.\n");
    text.push_str("Dev-only counts compiles with only dev-dependency paths in the consumer.\n");
}

pub(super) fn reports(reports: &[Report<'_>], profile: &str, query: &FanoutCmd) -> String {
    let mut text = format!(
        "Full Rust check [{profile}]   exposed compiles, fixed features   Git: src/ commits in 90 days\n"
    );
    let focused = query.package.is_some();
    let limit = if query.details { usize::MAX } else { 8 };
    if !focused {
        rank(&mut text, reports, limit);
        if !query.details {
            text.push_str("Pass a package for cuts and compiler hints or --details for all paths and outputs.\n");
            return text;
        }
    }
    let mut rows = Vec::new();
    for report in reports {
        if focused {
            text.push_str(&format!(
                "{:5}  {}   one change in its {}   Git {}\n",
                report.outputs.len(),
                report.source,
                report.seed,
                commits(report)
            ));
            if report.script {
                text.push_str("Excludes rebuilds triggered by build script file watches.\n");
            }
            if report.docs + report.doctests + report.scripts.len() > 0 {
                text.push_str(&format!(
                    "       Separately, {} script runs, {} doc and {} doctest nodes\n",
                    report.scripts.len(),
                    report.docs,
                    report.doctests
                ));
            }
        }
        let mut groups: BTreeMap<_, Group<'_>> = BTreeMap::new();
        for hit in report.outputs.values() {
            let own =
                hit.unit.package == report.source && hit.extra.routes.iter().all(|r| !r.declared);
            let ids = hit
                .extra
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
            rows.push((report, consumer, via, group));
        }
    }
    rows.sort_by_key(|(report, consumer, via, group)| {
        (
            !cut(group[0]),
            Reverse(group.len()),
            report.source,
            *consumer,
            via.clone(),
        )
    });
    let mut other = 0;
    let mut omitted = 0;
    for (report, consumer, via, group) in &rows {
        if !cut(group[0]) {
            other += 1;
            if other > limit {
                omitted += 1;
                continue;
            }
        }
        render_group(&mut text, report, consumer, via, group, query);
    }
    if omitted > 0 {
        text.push_str(&format!(
            "{omitted} other groups omitted. Use --details for all paths and outputs.\n"
        ));
    }
    if query.details || rows.iter().any(|row| cut(row.3[0])) {
        text.push_str("Cached rustc hints can be stale. Not flagged does not prove use.\n");
        text.push_str(
            "Cuts remove paths in this graph only. Features can change. Counts are not savings.\n",
        );
    } else {
        text.push_str("No compiles depend on this change through dev-dependencies alone.\n");
    }
    text
}

fn commits(report: &Report<'_>) -> String {
    report
        .commits
        .map_or_else(|| "unknown".into(), |n| n.to_string())
}

fn summary(report: &Report<'_>, hit: &Exposure<'_>) -> String {
    if cut(hit) {
        let names: BTreeSet<_> = hit.extra.routes.iter().map(|r| (r.id, r.name)).collect();
        let how = if names.len() == 1 { "single" } else { "joint" };
        return format!(
            "{how} cut   dev {}",
            names
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>()
                .join(",\n                    ")
        );
    }
    let Some(route) = hit
        .extra
        .routes
        .iter()
        .filter(|r| !r.dev_only)
        .min_by_key(|r| (!r.dev, !r.declared, r.witness.len()))
    else {
        return "own targets".into();
    };
    let reason = if hit.extra.routes.iter().any(|r| r.dev) {
        "survives dev cut"
    } else if hit.extra.routes.len() > 1 {
        "other paths remain"
    } else {
        "no dev cut"
    };
    let library = hit.unit.kind != super::TargetKind::Lib
        && route.declared
        && report.outputs.values().any(|other| {
            other.unit.package_id == hit.unit.package_id
                && other.unit.kind == super::TargetKind::Lib
                && matches!(other.unit.mode, super::Mode::Build | super::Mode::Check)
                && other
                    .extra
                    .routes
                    .iter()
                    .any(|r| r.id == route.id && r.name == route.name && r.declared)
        });
    let extra = if library { ", also on library" } else { "" };
    let label = route.label.split_once(" requests ").map_or_else(
        || route.label.clone(),
        |(base, _)| format!("{base} +features"),
    );
    format!("{label}   {reason}{extra}")
}

fn render_group(
    text: &mut String,
    report: &Report<'_>,
    consumer: &str,
    via: &str,
    group: &Group<'_>,
    query: &FanoutCmd,
) {
    let compact;
    let via = if query.details || via == "own targets" {
        via
    } else {
        compact = summary(report, group[0]);
        &compact
    };
    let targets: BTreeSet<_> = group.iter().map(|h| target_name(h.unit)).collect();
    let source = report.source;
    let who = if query.package.is_some() {
        consumer.to_owned()
    } else {
        format!("{source} -> {consumer}")
    };
    let noun = if targets.len() == 1 {
        "target"
    } else {
        "targets"
    };
    text.push_str(&format!(
        "  {:4}  {who}   {} {noun}   {via}\n",
        group.len(),
        targets.len()
    ));
    if !query.details && !cut(group[0]) {
        return;
    }
    let hints = evidence::summarize(text, report, group, query.details);
    if query.details {
        for (hit, hint) in group.iter().zip(hints) {
            let u = hit.unit;
            let builds = hit
                .requests
                .iter()
                .map(|(s, o)| format!("{s} {o}"))
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(
                "        {} {} {} {}   {builds}{hint}\n",
                target_name(u),
                mode(u.mode),
                u.platform,
                u.hash
            ));
        }
    }
}
