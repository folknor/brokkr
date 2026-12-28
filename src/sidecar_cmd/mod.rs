//! Implementation of the `sidecar` command - per-phase summary, raw
//! sample/marker export, START/END durations, counters, single-field
//! stats, and two-result phase compare. Each invocation picks exactly
//! one view; clap enforces the mutual exclusion.
//!
//! A uuid prefix resolves against the project's script-bench runs in the
//! bench store. This file resolves the validated `--compare` operands into
//! their selected runs. A run is read one child of each selected iteration
//! at a time (`bench.rs`), and the views (`views.rs`) are written over it
//! (`source.rs`).

use crate::output::ConsoleSession;
mod bench;
mod source;
mod views;

use std::sync::OnceLock;

use crate::bench::results::{BenchReader, Resolved};
use crate::bench::run_ids::RunIds;
use crate::config::DevConfig;
use crate::error::DevError;
use crate::request::{CompareOperand, SidecarQuery, SidecarView};
use crate::sidecar_fmt::{CompareSide, print_compare_timeline, stopped_apart};
use brokkr_bench_store::StoredRun;
use source::Source;

/// A compact, current list of sidecar view selectors for results output.
/// Selectors are the options whose clap conflict set contains the other view
/// choices; command modifiers such as `--run`, `--phase` and `--human` stay out
/// of the hint automatically.
pub(crate) fn view_selector_hint() -> &'static str {
    static HINT: OnceLock<String> = OnceLock::new();
    HINT.get_or_init(|| {
        use clap::CommandFactory;

        let mut cli = crate::cli::Cli::command();
        let Some(command) = cli.find_subcommand_mut("sidecar") else {
            return "see `brokkr sidecar --help` for available views".to_owned();
        };
        let selectors = command
            .get_arguments()
            .filter(|arg| arg.get_long().is_some())
            .filter(|arg| {
                command
                    .get_arg_conflicts_with(arg)
                    .iter()
                    .filter(|other| other.get_long().is_some())
                    .count()
                    >= 3
            })
            .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
            .collect::<Vec<_>>();
        if selectors.is_empty() {
            "see `brokkr sidecar --help` for available views".to_owned()
        } else {
            format!("views: {}", selectors.join(", "))
        }
    })
}

pub(crate) fn cmd_sidecar(
    console: &ConsoleSession,
    dev_config: &DevConfig,
    project: &str,
    q: &SidecarQuery,
) -> Result<(), DevError> {
    // An unreadable bench store, or an unreachable server, fails the query as
    // it fails `brokkr results`: an unanswerable history is not an empty one.
    let Some(bench) = BenchReader::open(project, dev_config.results_server.as_ref())? else {
        console.result_msg("no script-bench runs yet (run a benchmark first)");
        return Ok(());
    };
    let uuid = match &q.view {
        SidecarView::Compare { operands: (a, b) } => {
            return run_compare(console, &bench, a, b, q.human);
        }
        SidecarView::Summary { uuid }
        | SidecarView::Samples { uuid }
        | SidecarView::Markers { uuid }
        | SidecarView::Durations { uuid }
        | SidecarView::Counters { uuid }
        | SidecarView::Stalls { uuid }
        | SidecarView::Stat { uuid, .. } => uuid,
    };
    let Some((run, ids)) = resolve(console, &bench, uuid, "no sidecar data for this result")?
    else {
        return Ok(());
    };
    let run = bench::select(*run, &ids, q.run.as_deref(), q.child)?;
    if !run.has_child() {
        run.print_header(console);
        console.result_msg(&run.no_child_message());
        return Ok(());
    }
    let src = Source(Box::new(run));
    match &q.view {
        SidecarView::Summary { .. } => views::phase_summary(console, &src, q),
        SidecarView::Samples { .. } => views::samples(console, &src, q),
        SidecarView::Markers { .. } => views::markers(console, &src, q),
        SidecarView::Durations { .. } => views::durations(console, &src, q),
        SidecarView::Counters { .. } => views::counters(console, &src, q),
        SidecarView::Stalls { .. } => views::stalls(console, &src, q),
        SidecarView::Stat { field, .. } => views::stat(console, &src, field, q),
        SidecarView::Compare { .. } => Ok(()),
    }
}

/// The run `prefix` names, or why there is none, printed with `missing` as
/// the plain answer. An ambiguous prefix is an error.
fn resolve(
    console: &ConsoleSession,
    bench: &BenchReader,
    prefix: &str,
    missing: &str,
) -> Result<Option<(Box<StoredRun>, RunIds)>, DevError> {
    match bench.resolve(prefix)? {
        Resolved::One(run, ids) => Ok(Some((run, ids))),
        Resolved::Ambiguous(uuids) => Err(ambiguous(prefix, &uuids)),
        Resolved::Missing { elsewhere } => {
            if elsewhere.is_empty() {
                console.result_msg(missing);
            }
            for (uuid, project) in &elsewhere {
                console.result_msg(&format!(
                    "script-bench run {uuid} belongs to project {project}; `brokkr sidecar` reads \
                     the current project's runs"
                ));
            }
            Ok(None)
        }
    }
}

/// The candidates of an ambiguous prefix.
fn ambiguous(prefix: &str, uuids: &[String]) -> DevError {
    const SHOWN: usize = 10;
    let more = uuids.len().saturating_sub(SHOWN);
    let tail = if more > 0 {
        format!(", and {more} more")
    } else {
        String::new()
    };
    let listed: Vec<&str> = uuids.iter().take(SHOWN).map(String::as_str).collect();
    DevError::Config(format!(
        "uuid prefix '{prefix}' is ambiguous - it matches {} runs: {}{tail}",
        uuids.len(),
        listed.join(", "),
    ))
}

/// Resolve an operand to its run's selected child, or print why there is
/// none: its result iteration unless `/ITER` names another, and the
/// iteration's sole child unless `/CHILD` names one. A run without a result
/// never compares, whatever the operand says. The runs its id was shortened
/// among come with it.
fn compare_side(
    console: &ConsoleSession,
    bench: &BenchReader,
    operand: &CompareOperand,
) -> Result<Option<(bench::BenchRun, RunIds)>, DevError> {
    let CompareOperand { value, prefix, .. } = operand;
    let Some((run, ids)) = resolve(
        console,
        bench,
        prefix,
        "one or both results have no sidecar data",
    )?
    else {
        return Ok(None);
    };
    let Some(best) = run.best_iteration else {
        return Err(DevError::Config(format!(
            "--compare: bench run {} has no result; only a run with a result compares",
            ids.short(&run.doc.uuid)
        )));
    };
    let iteration = operand.iteration.unwrap_or(best).to_string();
    let run = bench::select(*run, &ids, Some(&iteration), operand.child)?;
    if !run.has_child() {
        return Err(DevError::Config(format!(
            "--compare: '{value}': {}",
            run.no_child_message()
        )));
    }
    Ok(Some((run, ids)))
}

/// One side's evidence: its samples, markers and process.
struct SideData {
    uuid: String,
    iteration: usize,
    child: usize,
    samples: Vec<crate::sidecar::Sample>,
    markers: Vec<crate::sidecar::Marker>,
    process: crate::sidecar_fmt::Process,
}

fn side_data(console: &ConsoleSession, run: &bench::BenchRun) -> Result<SideData, DevError> {
    let (iteration, child) = run
        .one()
        .ok_or_else(|| DevError::Config("--compare reads one child of one iteration".into()))?;
    Ok(SideData {
        uuid: run.uuid().to_owned(),
        iteration,
        child,
        samples: run.samples(Some(iteration)).0,
        markers: run.markers(Some(iteration)),
        process: run.process(console, iteration),
    })
}

/// Two children's process streams, phase-aligned. Call streams, their
/// boundaries and sink ends are not compared here, deliberately: the view is
/// process-only (`docs/commands/measure.md`, Marker and counter rules).
fn run_compare(
    console: &ConsoleSession,
    bench: &BenchReader,
    a: &CompareOperand,
    b: &CompareOperand,
    human: bool,
) -> Result<(), DevError> {
    // The request checked both operands' syntax. If A is missing, skip B's
    // lookup since there can be no timeline to compare.
    let Some((mut a, _)) = compare_side(console, bench, a)? else {
        return Ok(());
    };
    let Some((b, ids)) = compare_side(console, bench, b)? else {
        return Ok(());
    };
    // B may have been published after A was read, sharing A's short form.
    a.reshorten(&ids);
    for side in [&a, &b] {
        side.print_header(console);
        side.warn_capture(console);
    }
    let data_a = side_data(console, &a)?;
    let data_b = side_data(console, &b)?;
    let (side_a, side_b) = (data_a.side(&a), data_b.side(&b));
    if stopped_apart(&side_a, &side_b) {
        console.query_warn(
            "an older brokkr stopped one of the two children and may have let it run on past its \
             stop marker: only phases whose markers arrived by the stop get a delta",
        );
    }
    print_compare_timeline(&side_a, &side_b, human);
    Ok(())
}

impl SideData {
    fn side<'s>(&'s self, from: &'s bench::BenchRun) -> CompareSide<'s> {
        CompareSide {
            uuid: &self.uuid,
            shown: from.shown(),
            child: Some((self.iteration, self.child)),
            samples: &self.samples,
            markers: &self.markers,
            process: self.process,
            host: from.host(self.iteration),
            cpu_tick_hz: from.cpu_tick_hz(self.iteration),
            stop: from.stop(self.iteration),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn blank_uuid_operands_are_refused_at_request_construction() {
        use crate::cli::{Cli, Command};
        use clap::Parser;

        for operands in [
            &["  "][..],
            &["--compare", "/0", "abc"],
            &["--compare", "abc", " /0/1"],
        ] {
            let argv = ["brokkr", "sidecar"]
                .into_iter()
                .chain(operands.iter().copied());
            let cli = Cli::try_parse_from(argv).unwrap();
            let Command::Sidecar(args) = cli.command else {
                unreachable!();
            };
            let Err(error) = SidecarQuery::try_from(args) else {
                unreachable!();
            };
            assert!(error.to_string().contains("empty uuid prefix"), "{error}");
        }
    }
}
