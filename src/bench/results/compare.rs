//! Two commits' script-bench results side by side. Runs pair on their stored
//! pairing key alone (`reference/bench-store.md`): the latest run per key on
//! each side is compared, and what the key leaves out (the config, the
//! build, the host, the captured environment, the verdict, the record) is
//! named under the pair rather than splitting it, the external executables
//! each side ran and the brokkr version among it. The key paired on is the
//! resolved name and `MarkView::comparison_key`; the stored key is never
//! rewritten.
//!
//! Each side's stored config is read on its own, under the name that side
//! was stored as, and an unreadable side is named. Every compared run is
//! read whole, so captures diff by stage and occurrence and each
//! child's executable and page-cache preparation are seen whatever the
//! run's class.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::super::config_snapshot::{Snapshot, Table};
use super::super::run_ids::RunIds;
use super::changes::{Policy, Summary, between};
use super::selection::{Row, Runs};
use super::{
    config_diff, imported_record, ms, params_summary, result_record, result_verdict, result_wall,
    stored_as, verdict,
};
use brokkr_bench_store::{
    Build, CaptureOutcome, ChildEnding, MarkView, RunSummary, StoredRun, imported,
};

fn change(a: Option<i64>, b: Option<i64>) -> String {
    match (a, b) {
        (Some(a), Some(b)) if a != 0 => {
            #[allow(clippy::cast_precision_loss)]
            let pct = (b - a) as f64 / a as f64 * 100.0;
            if pct >= 0.0 {
                format!("+{pct:.1}%")
            } else {
                format!("{pct:.1}%")
            }
        }
        _ => "--".to_owned(),
    }
}

fn wall(run: Option<&StoredRun>) -> String {
    run.and_then(result_wall)
        .map_or_else(|| "--".to_owned(), ms)
}

fn opt(value: Option<&String>) -> &str {
    value.map_or("(unknown)", String::as_str)
}

/// A compared run whose `--commit` worktree held Git LFS pointers: its
/// numbers may be of a build or script that read pointer text. Silent for an
/// empty list and for a run that did not record one. The stored path is a
/// lossy label (see `worktree_lfs::Pointer::path`), so the preview may show a
/// replacement character where the file name had invalid UTF-8; the line
/// never compares paths across sides.
fn lfs_line(run: &StoredRun, side: &str, ids: &RunIds) -> Option<String> {
    let pointers = run.doc.build.lfs_pointers.as_ref()?;
    let first = pointers.first()?;
    let rest = pointers.len() - 1;
    Some(format!(
        "  lfs pointers on {side}, {}: {}{}",
        ids.short(&run.doc.uuid),
        crate::worktree_lfs::pointer_path_preview(&first.path),
        if rest == 0 {
            String::new()
        } else {
            format!(" and {rest} more")
        }
    ))
}

/// The sides' brokkr versions differ: two releases, or an imported run
/// (`legacy-import (results.db)`) against a script bench's, whose walls two
/// different harnesses measured.
fn brokkr_line(a: &StoredRun, b: &StoredRun) -> Option<String> {
    let (x, y) = (&a.doc.brokkr_version, &b.doc.brokkr_version);
    (x != y).then(|| format!("  brokkr differs: A {x} -> B {y}"))
}

/// A bench `rustflags` recipe or its placement that differs between the
/// sides: a layout pin against no pin, say. Pairing stays on params, since a
/// flags change can be the treatment itself; this names it. A side without
/// a recipe is the plain build, which the line says, so it never reads as
/// an empty recipe.
fn rustflags_line(a: &StoredRun, b: &StoredRun) -> Option<String> {
    let (x, y) = (
        a.doc.build.rustflags.as_ref(),
        b.doc.build.rustflags.as_ref(),
    );
    if x == y {
        return None;
    }
    let shown = |flags: Option<&brokkr_bench_store::Rustflags>| match flags {
        None => "none (plain build)".to_owned(),
        Some(f) => format!(
            "[{}] {}",
            f.additions.join(" "),
            f.placement.as_ref().map_or_else(
                || "(not placed)".to_owned(),
                brokkr_bench_store::Placement::describe
            )
        ),
    };
    Some(format!(
        "  rustflags differ: A {} -> B {}",
        shown(x),
        shown(y)
    ))
}

/// Both sides recorded a root `Cargo.lock` digest and the bytes differ. Says
/// only that the file differs: a workspace package entry changes it as well
/// as a dependency version does.
fn lockfile_line(a: &StoredRun, b: &StoredRun) -> Option<String> {
    let (x, y) = (
        a.doc.build.lockfile.as_ref()?,
        b.doc.build.lockfile.as_ref()?,
    );
    let (dx, dy) = (x.digest.as_deref()?, y.digest.as_deref()?);
    (dx != dy).then(|| {
        format!(
            "  root Cargo.lock differs: A {} ({}) -> B {} ({})",
            &dx[..dx.len().min(8)],
            x.source.as_str(),
            &dy[..dy.len().min(8)],
            y.source.as_str()
        )
    })
}

fn build_line(a: &Build, b: &Build) -> Option<String> {
    let mut parts = Vec::new();
    if a.target != b.target {
        parts.push(format!(
            "target {} -> {}",
            a.target.as_deref().unwrap_or("(default bin)"),
            b.target.as_deref().unwrap_or("(default bin)")
        ));
    }
    if a.profile != b.profile {
        parts.push(format!("profile {} -> {}", a.profile, b.profile));
    }
    if a.features != b.features {
        parts.push(format!(
            "features [{}] -> [{}]",
            a.features.join(","),
            b.features.join(",")
        ));
    }
    if a.default_features != b.default_features {
        parts.push(format!(
            "default features {} -> {}",
            a.default_features, b.default_features
        ));
    }
    let resolved = |b: &Build| {
        b.resolved
            .as_ref()
            .map(|r| format!("{} [{}]", r.bin, r.features.join(",")))
    };
    if resolved(a) != resolved(b) {
        parts.push(format!(
            "resolved {} -> {}",
            resolved(a).unwrap_or_else(|| "(none)".to_owned()),
            resolved(b).unwrap_or_else(|| "(none)".to_owned())
        ));
    }
    (!parts.is_empty()).then(|| format!("  build differs: {}", parts.join(", ")))
}

fn host_line(a: &StoredRun, b: &StoredRun, ids: &RunIds) -> Option<String> {
    let (ca, cb) = (&a.doc.conditions, &b.doc.conditions);
    let mut parts = Vec::new();
    if a.doc.hostname != b.doc.hostname {
        parts.push(format!("host {} vs {}", a.doc.hostname, b.doc.hostname));
    }
    match (ca.avail_memory_mb, cb.avail_memory_mb) {
        (Some(x), Some(y)) if x != y => {
            let delta = y - x;
            #[allow(clippy::cast_precision_loss)]
            let pct = if x == 0 {
                0.0
            } else {
                delta as f64 / x as f64 * 100.0
            };
            parts.push(format!(
                "memory {x} MB vs {y} MB ({delta:+} MB, {pct:+.1}%)"
            ));
        }
        (Some(x), None) => parts.push(format!("memory {x} MB vs (unknown)")),
        (None, Some(y)) => parts.push(format!("memory (unknown) vs {y} MB")),
        _ => {}
    }
    if ca.cpu_governor != cb.cpu_governor {
        parts.push(format!(
            "governor {} vs {}",
            opt(ca.cpu_governor.as_ref()),
            opt(cb.cpu_governor.as_ref())
        ));
    }
    if ca.kernel != cb.kernel {
        parts.push(format!(
            "kernel {} vs {}",
            opt(ca.kernel.as_ref()),
            opt(cb.kernel.as_ref())
        ));
    }
    // Each side's result iteration: the state the result itself ran under.
    let (ra, rb) = (
        a.best_iteration.and_then(|i| a.doc.iterations.get(i)),
        b.best_iteration.and_then(|i| b.doc.iterations.get(i)),
    );
    if let (Some(ia), Some(ib)) = (ra, rb) {
        parts.extend(super::host::compare_parts(ia, ib, ids));
    }
    (!parts.is_empty()).then(|| format!("  host: {}", parts.join(", ")))
}

fn env_line(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> Option<String> {
    let names: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    let parts: Vec<String> = names
        .into_iter()
        .filter(|n| a.get(*n) != b.get(*n))
        .map(|n| {
            format!(
                "{}={} vs {}",
                super::one_line(n),
                a.get(n)
                    .map_or_else(|| "(unset)".to_owned(), |v| super::one_line(v)),
                b.get(n)
                    .map_or_else(|| "(unset)".to_owned(), |v| super::one_line(v))
            )
        })
        .collect();
    (!parts.is_empty()).then(|| format!("  env: {}", parts.join(", ")))
}

fn verdict_line(a: &StoredRun, b: &StoredRun) -> Option<String> {
    let (va, vb) = (result_verdict(a)?, result_verdict(b)?);
    (va != vb).then(|| {
        format!(
            "  verdict: {} -> {} (the sides measured different answers)",
            verdict(va),
            verdict(vb)
        )
    })
}

/// Each captured report of a run's result iteration, by stage and
/// occurrence (`decode #1`).
fn result_captures(run: &StoredRun) -> BTreeMap<String, &serde_json::Value> {
    let Some(iteration) = run.best_iteration.and_then(|i| run.doc.iterations.get(i)) else {
        return BTreeMap::new();
    };
    iteration
        .children
        .iter()
        .filter_map(|child| {
            let capture = child.hotpath.as_ref()?;
            match &capture.outcome {
                CaptureOutcome::Captured { report } => {
                    Some((format!("{} #{}", capture.stage, capture.occurrence), report))
                }
                _ => None,
            }
        })
        .collect()
}

/// A readable report can contain only thread data. Keep any loss counts
/// the formatter prints even when there's no function diff.
fn report_diff(
    label: &str,
    x: &serde_json::Value,
    y: &serde_json::Value,
    top: usize,
    lines: &mut Vec<String>,
) -> Option<String> {
    use crate::hotpath::hotpath_data_from_json;
    use crate::hotpath_fmt::{HotpathView, format_hotpath_diff};

    let a = hotpath_data_from_json(x);
    let b = hotpath_data_from_json(y);
    for (side, report) in [("A", &a), ("B", &b)] {
        if report.is_none() {
            lines.push(format!("  {label}: unreadable on {side}"));
        }
    }
    let (a, b) = (
        HotpathView::from(a.as_ref()?),
        HotpathView::from(b.as_ref()?),
    );
    if a.data.functions.is_empty() && b.data.functions.is_empty() {
        lines.push(format!("  {label}: no function rows on A or B"));
    }
    format_hotpath_diff(a, b, top)
}

/// Compare the record separately from captures. Captures correspond by
/// stage and occurrence, so a conditional call shifts later occurrences.
fn hotpath_diffs(
    a: &StoredRun,
    b: &StoredRun,
    heading: &str,
    top: usize,
    lines: &mut Vec<String>,
    diffs: &mut Vec<String>,
) {
    match (
        result_record(a).and_then(|r| r.get("hotpath")),
        result_record(b).and_then(|r| r.get("hotpath")),
    ) {
        (Some(x), Some(y)) => {
            if let Some(diff) = report_diff("record.hotpath", x, y, top, lines) {
                diffs.push(format!("{heading}\n{diff}"));
            }
        }
        (Some(_), None) => lines.push("  record.hotpath: on A only".to_owned()),
        (None, Some(_)) => lines.push("  record.hotpath: on B only".to_owned()),
        (None, None) => {}
    }
    let (ca, cb) = (result_captures(a), result_captures(b));
    let mut unmatched = Vec::new();
    let names: BTreeSet<&String> = ca.keys().chain(cb.keys()).collect();
    for name in names {
        match (ca.get(name), cb.get(name)) {
            (Some(x), Some(y)) => {
                let label = format!("hotpath {name}");
                if let Some(diff) = report_diff(&label, x, y, top, lines) {
                    diffs.push(format!("{heading}, {label}\n{diff}"));
                }
            }
            (Some(_), None) => unmatched.push(format!("{name} on A only")),
            (None, Some(_)) => unmatched.push(format!("{name} on B only")),
            (None, None) => {}
        }
    }
    if !unmatched.is_empty() {
        lines.push(format!(
            "  hotpath captures unpaired: {}",
            unmatched.join(", ")
        ));
    }
}

/// Every external executable a run's children ran, by path, with each
/// identity observed for it across every iteration: one path observed twice
/// differently keeps both.
fn executables(run: &StoredRun) -> BTreeMap<&str, BTreeSet<String>> {
    let mut seen: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for iteration in &run.doc.iterations {
        for child in &iteration.children {
            if let Some(executable) = &child.executable {
                seen.entry(executable.path.as_str())
                    .or_default()
                    .insert(super::single::executable_identity(&executable.identity));
            }
        }
    }
    seen
}

/// The external executables whose observed identities differ between the
/// sides, or that only one side ran: provenance the pairing key leaves out,
/// as it leaves out the build.
fn executables_line(a: &StoredRun, b: &StoredRun) -> Option<String> {
    let (ea, eb) = (executables(a), executables(b));
    let paths: BTreeSet<&&str> = ea.keys().chain(eb.keys()).collect();
    let shown = |ids: Option<&BTreeSet<String>>| {
        ids.map_or_else(
            || "(not run)".to_owned(),
            |ids| ids.iter().cloned().collect::<Vec<_>>().join(" and "),
        )
    };
    // An identity that was not read is no evidence the file stayed the same,
    // so a path either side could not read is named even when both read
    // the same failure.
    let unread = |ids: Option<&BTreeSet<String>>| {
        ids.is_some_and(|ids| ids.iter().any(|id| !id.starts_with("digest ")))
    };
    let parts: Vec<String> = paths
        .into_iter()
        .filter(|p| ea.get(**p) != eb.get(**p) || unread(ea.get(**p)) || unread(eb.get(**p)))
        .map(|p| format!("{p} {} vs {}", shown(ea.get(*p)), shown(eb.get(*p))))
        .collect();
    (!parts.is_empty()).then(|| {
        format!(
            "  executables differ or were not read: {}",
            parts.join(", ")
        )
    })
}

/// Each distinct sequence of page-cache preparations a run's iterations
/// made: per child in launch order, the measured mark and each file's mode
/// and paths, or nothing for a child brokkr prepared none for. Counts and
/// times are observations, never compared.
fn preparations(run: &StoredRun) -> BTreeSet<Vec<ChildPreparation>> {
    run.doc
        .iterations
        .iter()
        .map(|iteration| {
            iteration
                .children
                .iter()
                .map(|child| {
                    let files = child.cache.as_ref().map(|cache| {
                        cache
                            .files
                            .iter()
                            .map(|f| (f.mode, f.paths.clone()))
                            .collect()
                    });
                    (child.measured, files)
                })
                .collect()
        })
        .collect()
}

/// One child's part of a sequence: its measured mark and each prepared
/// file's mode and paths, `None` for no preparation. Compared as values,
/// so no path spelling can make two different preparations read alike.
/// The paths are exact for a runner-made document: preparation stores a
/// bound input's UTF-8 spelling and refuses any other, so equal strings name
/// equal paths, not equal files or contents. The store cannot tell how a
/// directly published document got its strings; nothing here claims more.
type ChildPreparation = (
    bool,
    Option<Vec<(brokkr_bench_store::CacheMode, Vec<String>)>>,
);

/// A sequence as shown: each child by launch position.
fn shown_sequence(sequence: &[ChildPreparation]) -> String {
    sequence
        .iter()
        .enumerate()
        .map(|(idx, (measured, files))| {
            let mark = if *measured { " (measured)" } else { "" };
            let prepared = files.as_ref().map_or_else(
                || "none".to_owned(),
                |files| {
                    files
                        .iter()
                        .map(|(mode, paths)| format!("{} {:?}", mode.name(), paths))
                        .collect::<Vec<_>>()
                        .join(" ")
                },
            );
            format!("child {idx}{mark} {prepared}")
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The page-cache preparations, when the sides made different ones:
/// provenance the pairing key leaves out, as it leaves out each call's argv.
fn preparations_line(a: &StoredRun, b: &StoredRun) -> Option<String> {
    let (pa, pb) = (preparations(a), preparations(b));
    let any = |run: &StoredRun| {
        run.doc
            .iterations
            .iter()
            .flat_map(|i| &i.children)
            .any(|c| c.cache.is_some())
    };
    if pa == pb || !(any(a) || any(b)) {
        return None;
    }
    let shown = |p: &BTreeSet<Vec<ChildPreparation>>| {
        p.iter()
            .map(|s| shown_sequence(s))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    Some(format!(
        "  page-cache preparations differ: [{}] vs [{}]",
        shown(&pa),
        shown(&pb)
    ))
}

/// How each of a run's stopped calls was timed; `None` for one an older
/// brokkr stopped.
fn stop_procedures(run: &StoredRun) -> BTreeSet<Option<&str>> {
    run.doc
        .iterations
        .iter()
        .flat_map(|i| &i.children)
        .filter(|c| matches!(c.ending, ChildEnding::StopMarker { .. }))
        .map(|c| c.ending.stop().map(|stop| stop.procedure.as_str()))
        .collect()
}

/// Both sides stopped calls, and by different procedures. In a pair these
/// can only be calls around the measured one, or the key would differ.
fn stops_line(a: &StoredRun, b: &StoredRun) -> Option<String> {
    let (x, y) = (stop_procedures(a), stop_procedures(b));
    if x.is_empty() || y.is_empty() || x == y {
        return None;
    }
    let shown = |procedures: &BTreeSet<Option<&str>>| {
        procedures
            .iter()
            .map(|p| p.unwrap_or("an older brokkr's way"))
            .collect::<Vec<_>>()
            .join(" and ")
    };
    Some(format!(
        "  unmeasured calls stopped differently: A {} -> B {}",
        shown(&x),
        shown(&y)
    ))
}

/// The `record:` entries shown before the rest are counted. A script's record
/// commonly holds a few dozen measurements, and timings among them always
/// move.
const RECORD_SHOWN: usize = 40;

/// The result records' entries that moved, `hotpath` aside: what turns "12%
/// faster" into "12% faster on 8% less work". Each member of a table is a
/// measurement of its own, so one that only one side has is listed by its
/// members.
fn record_line(a: &StoredRun, b: &StoredRun) -> Option<Summary> {
    let empty = serde_json::Map::new();
    let read = |run| Cow::Borrowed(result_record(run).unwrap_or(&empty));
    let (mut ra, mut rb) = (read(a), read(b));
    let row_ids = imported_record::prepare([
        imported(&a.doc.brokkr_version).then(|| ra.to_mut()),
        imported(&b.doc.brokkr_version).then(|| rb.to_mut()),
    ]);
    let moved = between(
        Table::Json(&ra),
        Table::Json(&rb),
        Policy {
            shown: RECORD_SHOWN,
            members: true,
            without: Some("hotpath"),
        },
    );
    let mut partial = row_ids > 0;
    let mut parts = Vec::new();
    if let Some(moved) = moved {
        partial |= moved.partial;
        parts.push(moved.text);
    }
    if row_ids > 0 {
        parts.push(format!("old row ids differ ({row_ids})"));
    }
    (!parts.is_empty()).then(|| Summary {
        text: format!("  record: {}", parts.join(", ")),
        partial,
    })
}

/// Names the pair when a line above shows only part of what differs. A run
/// published later can take a side's place under the same prefixes, so the
/// comparison itself says which runs it read.
fn partial_line(a: &StoredRun, b: &StoredRun, ids: &RunIds) -> String {
    format!(
        "  shown in part, whole under brokkr results UUID --json: A {}, B {}",
        ids.short(&a.doc.uuid),
        ids.short(&b.doc.uuid)
    )
}

/// What each side the key has runs on says of them.
fn by_side(runs: &[Runs; 2], say: impl Fn(&Runs) -> String) -> String {
    ["A", "B"]
        .into_iter()
        .zip(runs)
        .filter(|(_, runs)| runs.total > 0)
        .map(|(side, runs)| format!("{side} {}", say(runs)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// That a wall above is one run's, when its side has more under the key, and
/// where medians of them may be. No median is pooled here: runs of several
/// invocations, hosts or configs can share a key, and a median across them
/// can show a change that no round of any of them measured.
fn single_run_lines(
    Row {
        runs,
        invocations,
        more_invocations: more,
        ..
    }: &Row,
) -> Vec<String> {
    if runs.iter().all(|side| side.total < 2) {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "  newest single run under this key: {}",
        by_side(runs, |side| format!("1 of {}", side.total))
    )];
    if !invocations.is_empty() {
        let mut shown = invocations.clone();
        if *more > 0 {
            shown.push(format!("+{more} more"));
        }
        lines.push(format!(
            "  recent --rounds invocations with results on both sides (brokkr results \
             --invocation ID): {}",
            shown.join(", ")
        ));
    }
    lines
}

/// Runs under the key other than the shown one whose captured environment,
/// requested build or origin (imported or a script bench's) differ from it:
/// arms the row collapsed.
fn collapsed_line(runs: &[Runs; 2], ids: &RunIds) -> Option<String> {
    if runs.iter().all(|side| side.other == 0) {
        return None;
    }
    let shown = by_side(runs, |side| match &side.newest_other {
        Some(uuid) => format!("{} (newest {})", side.other, ids.short(uuid)),
        None => "0".to_owned(),
    });
    Some(format!(
        "  other runs under this key with a different env, build or origin: {shown}"
    ))
}

/// When the shown pair differs in captured environment, requested build or
/// origin: the pair under the key whose older run is newest among pairs equal
/// in all three, with its own walls and remaining differences. Its origin is
/// named when it is imported or a shown run is. A pointer, never substituted
/// for the shown pair.
fn pointer_line((x, y): &(StoredRun, StoredRun), shown: [&StoredRun; 2], ids: &RunIds) -> String {
    let origin = if imported(&x.doc.brokkr_version) {
        ", both imported"
    } else if shown.iter().any(|run| imported(&run.doc.brokkr_version)) {
        ", both script runs"
    } else {
        ""
    };
    let mut line = format!(
        "  older pair with equal captured env and requested build{origin}: {} vs {} ({} -> {}, {})",
        ids.short(&x.doc.uuid),
        ids.short(&y.doc.uuid),
        wall(Some(x)),
        wall(Some(y)),
        change(result_wall(x), result_wall(y))
    );
    let differences = [
        unresolved_line(Some(x), "A", ids),
        unresolved_line(Some(y), "B", ids),
        brokkr_line(x, y),
        build_line(&x.doc.build, &y.doc.build),
        rustflags_line(x, y),
        host_line(x, y, ids),
    ];
    for difference in differences.into_iter().flatten() {
        line.push_str(&format!("; {}", difference.trim_start()));
    }
    line
}

/// Why a one-sided run may have no partner: every identity difference from
/// the run of the other side it was set against (`selection::Row::opposite`),
/// resolved through `marks` whatever name either was stored under. That run
/// is a candidate, not proof of the cause.
fn unpaired_line(
    marks: &MarkView,
    pair: Option<&(RunSummary, RunSummary)>,
    other_side: &str,
    ids: &RunIds,
) -> Option<String> {
    let (run, latest) = pair?;
    let name = marks.name(&run.bench);
    let (tag, other_tag) = (run.pairing_algorithm(), latest.pairing_algorithm());
    let mut parts = Vec::new();
    let (class, other_class) = (run.pairing_description(), latest.pairing_description());
    if class != other_class {
        parts.push(format!("measured {class} vs {other_class}"));
    }
    let (stop, other_stop) = (run.stop_procedure(), latest.stop_procedure());
    if stop != other_stop {
        let how = |stop: Option<&str>| {
            stop.map_or_else(
                || "an older brokkr's way, or not at all".to_owned(),
                |procedure| format!("as brokkr recognizes the marker ({procedure})"),
            )
        };
        // The stop ends a measured call's wall, and only adds to a block's.
        let what = if run.pairing_class().is_some_and(|(_, child)| child) {
            "the measured call"
        } else {
            "a call in the block"
        };
        parts.push(format!(
            "the walls do not compare: {what} was stopped {} here, {} there",
            how(stop.as_deref()),
            how(other_stop.as_deref())
        ));
    } else if class == other_class && tag != other_tag {
        parts.push(format!(
            "pairing algorithm {} vs {}",
            tag.unwrap_or("(opaque historical key)"),
            other_tag.unwrap_or("(opaque historical key)")
        ));
    }
    if tag.is_none() && other_tag.is_none() && run.pairing_key != latest.pairing_key {
        parts.push("opaque historical pairing keys differ".to_owned());
    }
    let names: BTreeSet<&String> = run.params.keys().chain(latest.params.keys()).collect();
    let values = |p: &brokkr_bench_store::BoundParam| {
        p.values
            .iter()
            .map(|v| match &v.digest {
                Some(d) => format!(
                    "{}@{}",
                    super::one_line(&v.key),
                    d.chars().take(8).collect::<String>()
                ),
                None => super::one_line(&v.key),
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    for name in names {
        match (run.params.get(name), latest.params.get(name)) {
            (Some(_), None) => parts.push(format!("{name} bound here, unbound there")),
            (None, Some(_)) => parts.push(format!("{name} unbound here, bound there")),
            (Some(p), Some(q)) => {
                if p.many != q.many {
                    let shape = |many: bool| if many { "collection" } else { "scalar" };
                    parts.push(format!("{name} {} vs {}", shape(p.many), shape(q.many)));
                }
                if p.values != q.values {
                    parts.push(format!("{name} {} vs {}", values(p), values(q)));
                }
            }
            (None, None) => {}
        }
    }
    if parts.is_empty() && tag == other_tag && class == other_class {
        parts.push("equal identity but a different stored key (an inconsistent key)".to_owned());
    }
    let stored =
        stored_as(marks, &latest.bench).map_or_else(String::new, |s| format!(" (stored as {s})"));
    // The one difference a run is looked up across (`selection::select`).
    let alike = if stop != other_stop && parts.len() == 1 {
        "otherwise equal "
    } else {
        ""
    };
    Some(format!(
        "  latest {alike}{name} run on {other_side}, {}{stored}: {}",
        ids.short(&latest.uuid),
        parts.join("; ")
    ))
}

/// The names the compared runs were stored under, when a rename makes
/// either differ from the name the row shows: their configs, and so the
/// annotations and config paths, are read under the stored names.
fn stored_line(marks: &MarkView, a: Option<&StoredRun>, b: Option<&StoredRun>) -> Option<String> {
    let renamed =
        |run: Option<&StoredRun>| run.is_some_and(|r| stored_as(marks, &r.doc.bench).is_some());
    if !renamed(a) && !renamed(b) {
        return None;
    }
    let sides: Vec<String> = [("A", a), ("B", b)]
        .into_iter()
        .filter_map(|(side, run)| Some(format!("{side} {}", run?.doc.bench)))
        .collect();
    Some(format!("  stored as: {}", sides.join(", ")))
}

/// What hides the compared run on one side, one line per mark: only under
/// `--hidden` does a selection hold such a run.
fn hidden_lines(
    marks: &MarkView,
    run: Option<&StoredRun>,
    side: &str,
    ids: &RunIds,
) -> Vec<String> {
    run.map(|run| {
        super::hidden_by(marks, &run.doc.uuid, &run.doc.bench)
            .into_iter()
            .map(|(kind, origin)| {
                format!(
                    "  hidden on {side}, {}: {}",
                    ids.short(&run.doc.uuid),
                    super::hidden_detail(kind, origin)
                )
            })
            .collect()
    })
    .unwrap_or_default()
}

/// A compared run that a side's prefix matched on an imported commit no
/// repository resolved, so nothing confirms it is the commit asked for.
fn unresolved_line(run: Option<&StoredRun>, side: &str, ids: &RunIds) -> Option<String> {
    let run = run?;
    (!super::build_evidence(&run.doc).commit_resolved).then(|| {
        format!(
            "  imported commit on {side}, {}: {}",
            ids.short(&run.doc.uuid),
            super::short_commit(run)
        )
    })
}

/// Render the selected pairs and report how many keys fell past the cap.
#[allow(clippy::too_many_lines)]
pub(crate) fn format_compare(
    commit_a: &str,
    commit_b: &str,
    comparison: &super::Comparison,
    top: usize,
) -> String {
    let (marks, ids) = (&comparison.marks, &comparison.ids);
    let total = comparison.total;
    if total == 0 {
        return "(no results)".to_owned();
    }
    let rows = comparison.rows.iter().map(|row| {
        let x = row.a.map(|index| &comparison.a[index]);
        let y = row.b.map(|index| &comparison.b[index]);
        (row, x, y)
    });

    let mut table: Vec<[String; 5]> = vec![[
        "bench".to_owned(),
        "params".to_owned(),
        commit_a.to_owned(),
        commit_b.to_owned(),
        "change".to_owned(),
    ]];
    for (_, x, y) in rows.clone() {
        // Every key came from a run on some side.
        let Some(any) = x.or(y) else { continue };
        table.push([
            marks.name(&any.doc.bench).to_owned(),
            params_summary(&any.doc.params),
            wall(x),
            wall(y),
            change(x.and_then(result_wall), y.and_then(result_wall)),
        ]);
    }
    let widths: Vec<usize> = (0..5)
        .map(|c| {
            table
                .iter()
                .map(|r| r[c].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let render = |row: &[String; 5]| {
        let pad = |c: usize, right: bool| {
            let fill = " ".repeat(widths[c].saturating_sub(row[c].chars().count()));
            if right {
                format!("{fill}{}", row[c])
            } else {
                format!("{}{fill}", row[c])
            }
        };
        format!(
            "{}  {}  {}  {}  {}",
            pad(0, false),
            pad(1, false),
            pad(2, true),
            pad(3, true),
            pad(4, true)
        )
    };

    let mut out = render(&table[0]);
    out.push('\n');
    let mut diffs = Vec::new();
    for (i, (row, x, y)) in rows.enumerate() {
        out.push_str(render(&table[i + 1]).trim_end());
        out.push('\n');
        let mut lines = single_run_lines(row);
        lines.extend(hidden_lines(marks, x, "A", ids));
        lines.extend(hidden_lines(marks, y, "B", ids));
        lines.extend(stored_line(marks, x, y));
        lines.extend(unresolved_line(x, "A", ids));
        lines.extend(unresolved_line(y, "B", ids));
        match (x, y) {
            (Some(x), Some(y)) => {
                // Ahead of the config line, which is long for an imported run.
                lines.extend(brokkr_line(x, y));
                let a = Snapshot::decode(&x.doc.config);
                let b = Snapshot::decode(&y.doc.config);
                let config = config_diff::describe(&x.config_digest, &a, &y.config_digest, &b);
                let record = record_line(x, y);
                let partial = [&config, &record]
                    .into_iter()
                    .flatten()
                    .any(|line| line.partial);
                lines.extend(config.map(|line| line.text));
                // A rename can leave the annotations under different names.
                lines.extend(super::annotations::line(
                    (&x.doc.bench, &a),
                    (&y.doc.bench, &b),
                ));
                lines.extend(build_line(&x.doc.build, &y.doc.build));
                lines.extend(lfs_line(x, "A", ids));
                lines.extend(lfs_line(y, "B", ids));
                lines.extend(lockfile_line(x, y));
                lines.extend(rustflags_line(x, y));
                lines.extend(executables_line(x, y));
                lines.extend(preparations_line(x, y));
                lines.extend(stops_line(x, y));
                lines.extend(host_line(x, y, ids));
                lines.extend(env_line(
                    &x.doc.conditions.captured_env,
                    &y.doc.conditions.captured_env,
                ));
                lines.extend(verdict_line(x, y));
                lines.extend(record.map(|line| line.text));
                lines.extend(partial.then(|| partial_line(x, y, ids)));
                lines.extend(collapsed_line(&row.runs, ids));
                lines.extend(row.pointer.as_ref().map(|p| pointer_line(p, [x, y], ids)));
                let heading = format!(
                    "{} {} - {commit_a} vs {commit_b}",
                    table[i + 1][0],
                    table[i + 1][1]
                );
                hotpath_diffs(x, y, &heading, top, &mut lines, &mut diffs);
            }
            (Some(_), None) => {
                lines.extend(unpaired_line(marks, row.opposite.as_ref(), "B", ids));
                lines.extend(collapsed_line(&row.runs, ids));
            }
            (None, Some(_)) => {
                lines.extend(unpaired_line(marks, row.opposite.as_ref(), "A", ids));
                lines.extend(collapsed_line(&row.runs, ids));
            }
            (None, None) => {}
        }
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
    }
    for diff in diffs {
        out.push('\n');
        out.push_str(diff.trim_end());
        out.push('\n');
    }
    let withheld = total.saturating_sub(comparison.rows.len());
    if withheld > 0 {
        out.push_str(&format!(
            "\n({withheld} more pair{} not shown - raise --limit)\n",
            if withheld == 1 { "" } else { "s" }
        ));
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}
