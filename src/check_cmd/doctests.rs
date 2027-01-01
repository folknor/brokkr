//! Running doctests: each library's own rustdoc, started with the command the
//! build's outcome has for it, so every library is a stream of its own.
//!
//! A `doc_only` lane, a derived doctest carrier and a serial lane under
//! `[test] doctests = true` all end up here. rustdoc runs libtest, so the
//! per-test cap and the reporting are those of any test binary.

use std::ffi::OsString;
use std::path::Path;

use brokkr_build_plan::Launch;

use super::cargo_call::run_test_build;
use super::prepare::{LaneEnv, PreparedLane};
use super::report::{
    UnitCounts, announce_sweep, close_passing_unit, failing_command, report_uncaptured_stderr,
    unit_label,
};
use super::reporter::describe_sweep;
use super::selection::{
    Attempt, CargoSelectionPurpose, ForwardedArgs, Resolution, ResolutionRun, cargo_selection_args,
};
use super::{JournalRecord, LaneTap, StreamOrigin, TestTiming};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;
use crate::test_runner::{self, LaneVerdict, ObsEvent};

/// What a lane's doctests are built and run with.
pub(super) struct DoctestLane<'a> {
    pub(super) project_root: &'a Path,
    pub(super) state_root: &'a Path,
    pub(super) sweep: &'a PlannedSweep,
    pub(super) attempt: &'a Attempt,
    pub(super) forwarded: &'a ForwardedArgs,
    pub(super) env: &'a LaneEnv,
    pub(super) prepared: Option<&'a PreparedLane>,
    pub(super) commands: bool,
    pub(super) tap: &'a LaneTap,
}

/// Run the doctests of every resolution the lane has. A red library doesn't
/// stop the ones after it; a timeout ends the run.
pub(super) fn run_doctests(
    console: &ConsoleSession,
    lane: &DoctestLane<'_>,
    mut timings: Option<&mut Vec<TestTiming>>,
) -> Result<bool, DevError> {
    let mut passed = true;
    for run in lane.attempt.runs() {
        let resolution = Resolution::from_option(run.resolution.as_deref());
        // A derived carrier runs only what owes doctests: a package without a
        // library has none, and cargo refuses to look for them.
        if lane.sweep.origin.is_derived_carrier()
            && lane
                .prepared
                .is_some_and(|p| !p.doc_required.contains(&resolution))
        {
            continue;
        }
        passed &= run_resolution(console, lane, run, &resolution, timings.as_deref_mut())?;
    }
    Ok(passed)
}

/// What one resolution's doctests ask cargo for.
pub(super) fn selection(
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    forwarded: &ForwardedArgs,
    config_args: &[String],
) -> Vec<String> {
    let mut selection = config_args.to_vec();
    selection.extend(cargo_selection_args(
        sweep,
        run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::Shape,
    ));
    let (_, rest) = forwarded.partition_targets();
    selection.extend(rest);
    selection.push("--doc".to_owned());
    selection
}

fn run_resolution(
    console: &ConsoleSession,
    lane: &DoctestLane<'_>,
    run: &ResolutionRun,
    resolution: &Resolution,
    mut timings: Option<&mut Vec<TestTiming>>,
) -> Result<bool, DevError> {
    let sweep = lane.sweep;
    let selection = selection(sweep, run, lane.forwarded, &lane.env.config_args);
    announce_sweep(
        console,
        &format!(
            "test {}: {}",
            sweep.label,
            describe_sweep(sweep, true, &run.selection, run.feature_args())
        ),
        None,
        lane.commands,
    );
    let unit = unit_label(&sweep.label, run.resolution.as_deref(), &run.selection);
    let owner = sweep.owner("check", run.resolution.as_deref());
    let built = run_test_build(
        console,
        lane.project_root,
        &selection,
        &lane.env.refs(),
        lane.commands,
        &owner,
        Some(&unit),
    )
    .inspect_err(|_| lane.tap.note_build_failure(resolution.clone()))?;

    let mut counts = UnitCounts::default();
    let mut passed = true;
    for launch in &built.outcome.doctests {
        if declined(lane, launch)? {
            continue;
        }
        let Some(library) = run_library(
            console,
            lane,
            resolution,
            &unit,
            launch,
            timings.as_deref_mut(),
        )?
        else {
            passed = false;
            continue;
        };
        counts.passed += library.passed;
        counts.ignored += library.ignored;
        counts.filtered_out += library.filtered_out;
    }
    if passed {
        close_passing_unit(
            console,
            &sweep.label,
            run.resolution.as_deref(),
            &run.selection,
            counts,
        );
    }
    Ok(passed)
}

/// Whether a derived carrier leaves this library out, because its manifest
/// says `doctest = false`. A configured lane asked for `--doc`, which tests
/// such a library too.
fn declined(lane: &DoctestLane<'_>, launch: &Launch) -> Result<bool, DevError> {
    let Some(libraries) = lane.prepared.and_then(|p| p.rustdoc_admission.as_ref()) else {
        return Ok(false);
    };
    let library = launch
        .env
        .get("CARGO_MANIFEST_DIR")
        .and_then(Option::as_ref)
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .and_then(|dir| libraries.get(&dir))
        .ok_or_else(|| {
            DevError::Build(format!(
                "the build has doctests of {}, which is no library of this workspace",
                output::path(&launch.subject)
            ))
        })?;
    if library.doctested {
        return Ok(false);
    }
    lane.tap.record(JournalRecord::Observed {
        lane: lane.tap.lane(),
        stream: test_runner::next_stream_id(),
        origin: StreamOrigin::Doctest { resolution: None },
        event: ObsEvent::DoctestDeclined {
            package: library.package.clone(),
        },
    });
    Ok(true)
}

/// Run one library's doctests. `None` when they failed, which is then
/// reported.
fn run_library(
    console: &ConsoleSession,
    lane: &DoctestLane<'_>,
    resolution: &Resolution,
    unit: &str,
    launch: &Launch,
    timings: Option<&mut Vec<TestTiming>>,
) -> Result<Option<UnitCounts>, DevError> {
    let sweep = lane.sweep;
    let args = super::parallel::harness_args(
        sweep,
        sweep.lane_exec().threads().unwrap_or_default(),
        &super::prepare::forwarded_harness_args(lane.forwarded),
    )?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let how = test_runner::Launch::Command {
        argv: &launch.argv,
        doctest: true,
    };
    let libtest = test_runner::LibtestArgs::from_argv(&arg_refs)?;
    let env = super::direct_runtime::launch_env(launch, &lane.env.refs());
    let env: Vec<(&str, &std::ffi::OsStr)> = env
        .iter()
        .map(|(key, value): &(String, OsString)| (key.as_str(), value.as_os_str()))
        .collect();
    let origin = StreamOrigin::Doctest {
        resolution: resolution.as_option().map(str::to_owned),
    };
    let observe = test_runner::Observe {
        sink: Some(lane.tap.sink(move |_| origin.clone(), false)),
    };
    let run = test_runner::run_libtest(
        console,
        how,
        test_runner::LibtestInvocation {
            args: libtest,
            cwd: &launch.cwd,
            state_root: lane.state_root,
            env: &env,
            context: test_runner::RunContext::process(),
            abort: None,
        },
        test_runner::Ceilings::shared_harness(),
        &observe,
        |_| {},
        |_| {},
    );
    lane.tap.report_failures(console);
    let run = run?;
    if let Some(out) = timings {
        out.extend(run.completed.iter().map(|(name, elapsed)| TestTiming {
            sweep: sweep.label.clone(),
            name: name.clone(),
            elapsed: *elapsed,
        }));
    }
    let command = output::CommandLine {
        program: launch
            .argv
            .first()
            .map_or("rustdoc", String::as_str)
            .as_ref(),
        args: launch.argv.get(1..).unwrap_or_default(),
        cwd: &launch.cwd,
    };
    let failing = || failing_command(console, &format!("failing command: {command}"), "");
    if let Some(hung) = &run.hung {
        return Err(DevError::ReportedDiagnostic(console.report_errors([
            format!("a doctest exceeded its deadline in sweep '{unit}' - stopping"),
            test_runner::format_hung_test(hung, lane.project_root),
            failing(),
        ])));
    }
    let stdout = String::from_utf8_lossy(&run.captured.stdout);
    let stderr = String::from_utf8_lossy(&run.captured.stderr);
    if run.uncaptured_failure {
        report_uncaptured_stderr(console, unit, "these doctests", &stderr);
    }
    match test_runner::lane_verdict(&run.outcome) {
        LaneVerdict::Stopped => Err(DevError::Interrupted),
        LaneVerdict::Pass if run.captured.success() => {
            let (passed, _, ignored) = run.outcome.counts();
            let (_, filtered_out) = run.outcome.summary_counts();
            let count = |n: u64| {
                usize::try_from(n)
                    .map_err(|_| DevError::Build("doctest count exceeds usize".into()))
            };
            Ok(Some(UnitCounts {
                passed: count(passed)?,
                ignored: count(ignored)?,
                filtered_out: count(filtered_out)?,
            }))
        }
        _ => {
            // Ahead of the heading: a compacted run log keeps the first error.
            let failing = failing();
            console.error(&format!(
                "doctests of {} failed:",
                output::path(&launch.subject)
            ));
            console.error(&failing);
            console.error(&test_runner::filter_test(&stdout, &stderr).text);
            for reason in run.outcome.structural_reasons() {
                console.error(&format!("test record: {reason}"));
            }
            Ok(None)
        }
    }
}
