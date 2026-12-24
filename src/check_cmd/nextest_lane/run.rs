//! An accepted engine lane's execution: how it is scheduled, stopped,
//! journaled and judged.
//!
//! The engine runs on a thread of its own and calls back on its dispatcher,
//! which starts no test and handles no stop while the callback runs. So the
//! callback only journals, decides and hands on what the console should show
//! (`report`). The check's own thread renders that.
//!
//! [`Stops`] answers the two questions the record needs, which can have
//! different answers in one lane: what stopped further tests from starting,
//! and what killed the ones in flight. A test over its cap in a lane without
//! fail-fast closes the lane to new tests and leaves the rest running; an
//! interrupt after that is what killed them.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use nextest_runner::{
    config::elements::{MaxFail, TerminateMode, TestThreads},
    input::InputHandlerKind,
    list::TestInstanceId,
    output_spec::LiveSpec,
    reporter::events::{
        AbortDescription, CancelReason, ChildExecutionOutputDescription, ExecuteStatus,
        ExecutionResultDescription, FailureDescription, ReporterEvent, RunFinishedStats,
        RunOutcome, RunStats, TestEventKind,
    },
    runner::{TestRunnerBuilder, configure_handle_inheritance},
    signal::SignalHandlerKind,
};

use super::report::{Narrator, Presenter, error_chain, printable};
use super::{NEXTEST_MAX_FAILURES, NextestPrepared};
use crate::check_cmd::{
    ChargedTo, ExecutionEnd, JournalRecord, LaneTap, StreamOrigin, Termination, TerminationCause,
    TerminationScope, TestTiming, reduce_record, stop_cause,
};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::test_runner::{
    ExecutionOutcome, LaneVerdict, ObsEvent, StreamEnd, TestResult, lane_verdict, next_stream_id,
};

/// How the lane schedules its tests, from its `LaneExec`.
#[derive(Clone, Copy)]
pub(super) struct EnginePolicy {
    /// Tests in flight; unset or zero uses the host's logical parallelism.
    pub(super) threads: Option<u32>,
    /// Stop at the first failed test of any kind.
    pub(super) fail_fast: bool,
}

/// Brokkr's own request to stop, when there is one: an interrupt, or the
/// check watchdog, which kills the run's processes without telling the engine.
pub(super) fn observed_stop() -> Option<TerminationCause> {
    crate::shutdown::should_unwind().then(stop_cause)
}

/// The event callback's error, which tells the engine to start nothing more.
/// Why is on the record by then ([`Stops`]).
#[derive(Debug)]
struct LaneStopped;

/// What has stopped the lane so far, from events in the order they arrived.
/// Each method returns the cause to journal when the event began a stop.
#[derive(Default)]
struct Stops {
    /// The first stop of any kind: why the remaining tests never started.
    starts_ended_by: Option<TerminationCause>,
    /// The first stop that signals: what killed the tests in flight.
    killed_by: Option<TerminationCause>,
    /// Brokkr's own stop, whatever else had stopped the lane before it.
    run_stop: Option<TerminationCause>,
}

impl Stops {
    /// A test exceeded its cap. Both policies end the lane on it.
    fn timed_out(&mut self) -> Option<TerminationCause> {
        self.begin(TerminationCause::PerTestDeadline)
    }

    /// Brokkr's stop flag, or a signal the engine handled itself.
    fn stopped(&mut self, cause: TerminationCause) -> Option<TerminationCause> {
        if self.run_stop.is_some() {
            return None;
        }
        self.run_stop = Some(cause);
        self.starts_ended_by.get_or_insert(cause);
        self.killed_by.get_or_insert(cause);
        Some(cause)
    }

    /// The engine began cancelling. `signalled` names the stop behind a
    /// signal it received.
    fn cancelled(
        &mut self,
        reason: Option<CancelReason>,
        signalled: impl FnOnce() -> TerminationCause,
    ) -> Option<TerminationCause> {
        match reason {
            // An echo of the callback's own error, already on the record.
            Some(CancelReason::ReportError) => None,
            Some(CancelReason::Signal | CancelReason::Interrupt | CancelReason::SecondSignal) => {
                self.stopped(signalled())
            }
            Some(CancelReason::GlobalTimeout) => {
                self.killed_by.get_or_insert(TerminationCause::RunDeadline);
                self.begin(TerminationCause::RunDeadline)
            }
            _ => {
                let began = self.begin(TerminationCause::FailFast);
                // A timeout is a failure to the engine, so fail-fast follows
                // one; the timeout is then what killed the others.
                self.killed_by.get_or_insert(match self.starts_ended_by {
                    Some(TerminationCause::PerTestDeadline) => TerminationCause::SiblingTimeout,
                    _ => TerminationCause::FailFast,
                });
                began
            }
        }
    }

    fn begin(&mut self, cause: TerminationCause) -> Option<TerminationCause> {
        if self.starts_ended_by.is_some() {
            return None;
        }
        self.starts_ended_by = Some(cause);
        Some(cause)
    }
}

/// A finished test's verdict and, beyond a plain pass or failure, how it ended.
fn engine_result(
    status: &ExecuteStatus<LiveSpec>,
    killed_by: Option<TerminationCause>,
) -> (TestResult, Option<ExecutionEnd>) {
    match &status.result {
        ExecutionResultDescription::Timeout { .. } => (TestResult::TimedOut, None),
        ExecutionResultDescription::Fail {
            failure:
                FailureDescription::Abort {
                    abort: AbortDescription::UnixSignal { signal, .. },
                },
            ..
        } => match killed_by {
            // Every kill here is a SIGKILL: the engine's grace period is zero
            // and the watchdog sends nothing else. The event does not say who
            // sent it, so an unrelated SIGKILL during a stop reads the same;
            // the record keeps the signal.
            Some(cause) if *signal == libc::SIGKILL => (
                TestResult::Interrupted,
                Some(ExecutionEnd::Stopped {
                    cause,
                    signal: Some(*signal),
                }),
            ),
            _ => (
                TestResult::Failed,
                Some(ExecutionEnd::Signal { signal: *signal }),
            ),
        },
        ExecutionResultDescription::ExecFail => {
            let end = match &status.output {
                ChildExecutionOutputDescription::StartError(error) => ExecutionEnd::SpawnError {
                    detail: error_chain(error),
                },
                ChildExecutionOutputDescription::Output { errors, .. } => {
                    ExecutionEnd::ObservationError {
                        detail: errors.as_ref().map_or_else(
                            || "the engine could not observe the test".into(),
                            |errors| error_chain(errors),
                        ),
                    }
                }
            };
            (TestResult::Failed, Some(end))
        }
        result if result.is_success() => (TestResult::Ok, None),
        _ => (TestResult::Failed, None),
    }
}

/// The lane's record as it grows. Every record goes to the journal and to the
/// reduction the verdict is read from, the same one a replay uses.
struct Evidence<'a> {
    np: &'a NextestPrepared,
    tap: &'a LaneTap,
    execution: ExecutionOutcome,
    /// Binary id -> stream. One each, so repeated test names in different
    /// targets stay distinct.
    streams: HashMap<String, u64>,
}

impl Evidence<'_> {
    fn record(&mut self, record: JournalRecord) {
        reduce_record(&mut self.execution, &record);
        self.tap.record(record);
    }

    fn origin(&self, binary: &str) -> StreamOrigin {
        match self.np.by_id.get(binary) {
            Some(unit) => StreamOrigin::Engine {
                resolution: None,
                unit: unit.clone(),
            },
            None => StreamOrigin::Unattributed {
                detail: format!("engine binary {binary}"),
            },
        }
    }

    fn observe(&mut self, binary: &str, event: ObsEvent, end: Option<ExecutionEnd>) {
        let lane = self.tap.lane();
        let stream = *self
            .streams
            .entry(binary.to_owned())
            .or_insert_with(next_stream_id);
        let origin = self.origin(binary);
        self.record(match end {
            Some(end) => JournalRecord::ObservedEnd {
                lane,
                stream,
                origin,
                event,
                end,
            },
            None => JournalRecord::Observed {
                lane,
                stream,
                origin,
                event,
            },
        });
    }

    /// A stop began. `timed_out` is the (binary, test) a cap is charged to:
    /// names repeat across targets.
    fn stop(&mut self, cause: TerminationCause, timed_out: Option<(&str, &str)>) {
        let charged = timed_out
            .and_then(|(binary, _)| self.np.by_id.get(binary))
            .map(|unit| ChargedTo {
                resolution: None,
                unit: unit.clone(),
            });
        self.record(JournalRecord::Terminated(Termination {
            scope: TerminationScope::Lane,
            lane: Some(self.tap.lane()),
            stream: None,
            cause,
            test: timed_out.map(|(_, test)| test.to_owned()),
            charged,
        }));
    }

    fn close_streams(&mut self, end: StreamEnd) {
        let binaries: Vec<String> = self.streams.keys().cloned().collect();
        for binary in binaries {
            self.observe(&binary, ObsEvent::StreamEnded { end }, None);
        }
    }
}

/// What the engine thread hands back.
struct EngineRun {
    stops: Stops,
    verdict: LaneVerdict,
    /// Display name of the test whose cap ended the lane.
    timed_out: Option<String>,
    stats: Option<RunStats>,
    engine_error: Option<String>,
}

/// Execute a prepared engine lane under the lane's own policy. `Some(passed)`
/// is a green lane, `None` a failed one, already reported. `stop` answers
/// whether brokkr wants the run stopped.
pub(super) fn run_nextest_engine(
    console: &ConsoleSession,
    label: &str,
    policy: EnginePolicy,
    np: &NextestPrepared,
    tap: &LaneTap,
    timings: Option<&mut Vec<TestTiming>>,
    stop: &(dyn Fn() -> Option<TerminationCause> + Sync),
) -> Result<Option<usize>, DevError> {
    let count = thread_count(policy)?;
    console.detail(&format!(
        "nextest sweep {label:?} uses {count} test threads"
    ));
    let mut presenter = Presenter::new(console, label, np.test_list.run_count(), timings);
    let presenter_gone = AtomicBool::new(false);
    let run = std::thread::scope(|scope| {
        let (sender, screen) = mpsc::channel();
        let gone = &presenter_gone;
        let engine = std::thread::Builder::new()
            .name("nextest-lane".into())
            .spawn_scoped(scope, move || {
                let narrator = Narrator {
                    console,
                    label,
                    screen: sender,
                };
                execute(&narrator, policy, count, np, tap, stop, gone)
            })?;
        // A panic here must reach the engine before the join waits for it: a
        // failed send alone goes unnoticed while no test starts or ends.
        let shown = catch_unwind(AssertUnwindSafe(|| presenter.run(&screen)));
        if shown.is_err() {
            presenter_gone.store(true, Ordering::Release);
        }
        drop(screen);
        let run = engine.join();
        if let Err(panic) = shown {
            resume_unwind(panic);
        }
        run.unwrap_or_else(|panic| resume_unwind(panic))
    })?;
    presenter.close();

    if let Some(detail) = &run.engine_error {
        console.error(&format!("nextest run failed to execute: {detail}"));
    }
    if run.stops.run_stop.is_some() {
        return Err(DevError::Interrupted);
    }
    if run.stops.starts_ended_by == Some(TerminationCause::PerTestDeadline) {
        return Err(DevError::ReportedDiagnostic(console.report_error(format!(
            "test `{}` exceeded its {} budget in sweep '{label}' - stopping",
            run.timed_out.as_deref().unwrap_or("unknown"),
            output::format_duration(np.per_test_timeout),
        ))));
    }
    if run.verdict != LaneVerdict::Pass {
        return Ok(None);
    }
    // A pass with no `RunFinished` is already an engine error above.
    Ok(run.stats.map(|stats| stats.passed))
}

/// Zero and unset keep the OS logical default, from the same snapshot as
/// listing so the engine skips its own probe.
fn thread_count(policy: EnginePolicy) -> Result<usize, DevError> {
    match policy.threads.filter(|&n| n > 0) {
        Some(n) => usize::try_from(n).map_err(|_| {
            DevError::Config(format!(
                "test_threads = {n} does not fit the engine's count"
            ))
        }),
        None => Ok(crate::cpu_topology::current().os_logical_parallelism()),
    }
}

/// The engine thread's body. Everything it learns is journaled before it
/// returns, whatever the console is doing.
#[allow(clippy::too_many_lines)]
// One callback over one engine run: its captures are the run's whole state.
fn execute(
    narrator: &Narrator<'_>,
    policy: EnginePolicy,
    count: usize,
    np: &NextestPrepared,
    tap: &LaneTap,
    stop: &(dyn Fn() -> Option<TerminationCause> + Sync),
    presenter_gone: &AtomicBool,
) -> Result<EngineRun, DevError> {
    let mut builder = TestRunnerBuilder::default();
    // The engine delivers a timeout as a failed test, so its own failure
    // limit cannot stop on one and run on after the other.
    //
    // Fail-fast stops at the first failure of any kind. `Immediate`, not
    // `Wait`: tests still running are killed rather than left to burn wall
    // time after the run is decided.
    //
    // Otherwise the engine gets no limit, and the callback ends the lane on a
    // timeout by returning an error. The tests in flight then finish, each
    // under its own cap, with their cleanup, which is what running on is for.
    // The engine learns of the error through a channel it polls beside its
    // other events, so tests it had already queued may still start.
    builder.set_max_fail(if policy.fail_fast {
        MaxFail::Count {
            max_fail: NEXTEST_MAX_FAILURES,
            terminate: TerminateMode::Immediate,
        }
    } else {
        MaxFail::All
    });
    builder.set_test_threads(TestThreads::Count(count));
    let runner = builder
        .build(
            nextest_runner::helpers::force_or_new_run_id(),
            np.version_env_vars.clone(),
            &np.test_list,
            &np.profile,
            crate::startup::cli_argv().unwrap_or_default().to_vec(),
            // The engine's signal handling is process-global and permanent;
            // a unit test that drives a real engine run must not leave it in
            // the test binary.
            if cfg!(test) {
                SignalHandlerKind::Noop
            } else {
                SignalHandlerKind::Standard
            },
            InputHandlerKind::Noop,
            np.double_spawn.clone(),
            np.target_runner.clone(),
        )
        .map_err(|e| DevError::Build(format!("nextest runner: {e}")))?;
    configure_handle_inheritance(false)
        .map_err(|e| DevError::Build(format!("nextest handle setup: {e}")))?;

    // The binary is part of a test's name here: names repeat across targets.
    let display_name = |test: &TestInstanceId<'_>| {
        let name = match np.by_id.get(test.binary_id.as_str()) {
            Some(unit) => format!(
                "{} [{} {}]::{}",
                unit.package, unit.kind, unit.target, test.test_name
            ),
            None => format!("{}::{}", test.binary_id, test.test_name),
        };
        printable(&name)
    };
    let mut evidence = Evidence {
        np,
        tap,
        execution: ExecutionOutcome::default(),
        streams: HashMap::new(),
    };
    let mut stops = Stops::default();
    let mut timed_out = None;
    let mut presenter_failed = false;
    // The run's outcome carries no counts; they ride the engine's own
    // `RunFinished` event, which every completed run emits once.
    let mut stats: Option<RunStats> = None;
    let outcome = runner.try_execute(|event| {
        // Asked on every event, the engine's regular ticks included, and
        // before the event is read: the watchdog's kills arrive as ordinary
        // finishes.
        if let Some(cause) = stop().and_then(|cause| stops.stopped(cause)) {
            evidence.stop(cause, None);
        }
        if presenter_gone.load(Ordering::Acquire) && !presenter_failed {
            presenter_failed = true;
            if stops.begin(TerminationCause::EngineError).is_some() {
                evidence.stop(TerminationCause::EngineError, None);
            }
        }
        if let ReporterEvent::Test(event) = &event {
            match &event.kind {
                TestEventKind::TestStarted { test_instance, .. }
                | TestEventKind::TestRetryStarted { test_instance, .. } => {
                    evidence.observe(
                        test_instance.binary_id.as_str(),
                        ObsEvent::Started {
                            name: test_instance.test_name.to_string(),
                        },
                        None,
                    );
                    narrator.started(&display_name(test_instance));
                }
                TestEventKind::TestFinished {
                    test_instance,
                    run_statuses,
                    ..
                } => {
                    let status = run_statuses.last_status();
                    let (result, end) = engine_result(status, stops.killed_by);
                    let binary = test_instance.binary_id.as_str();
                    let name = test_instance.test_name.to_string();
                    let shown = display_name(test_instance);
                    if result == TestResult::TimedOut
                        && let Some(cause) = stops.timed_out()
                    {
                        timed_out = Some(shown.clone());
                        evidence.stop(cause, Some((binary, &name)));
                    }
                    evidence.observe(binary, ObsEvent::Finished { name, result }, end);
                    narrator.finished(&shown, result, status);
                }
                TestEventKind::RunBeginCancel { current_stats, .. }
                | TestEventKind::RunBeginKill { current_stats, .. } => {
                    if let Some(cause) = stops.cancelled(current_stats.cancel_reason, stop_cause) {
                        evidence.stop(cause, None);
                    }
                }
                TestEventKind::RunFinished {
                    run_stats: RunFinishedStats::Single(s),
                    ..
                } => stats = Some(*s),
                _ => {}
            }
        }
        // Fail-fast's own cancellation follows the event that caused it, so
        // the callback asks only for the stops the engine does not know of.
        let ours = match stops.starts_ended_by {
            Some(TerminationCause::PerTestDeadline) => !policy.fail_fast,
            Some(TerminationCause::FailFast) | None => false,
            Some(_) => true,
        };
        if ours || stops.run_stop.is_some() {
            Err(LaneStopped)
        } else {
            Ok(())
        }
    });

    let mut engine_error = None;
    let succeeded = match outcome {
        Ok(outcome) => matches!(outcome, RunOutcome::Success),
        // `LaneStopped` alone is the lane's own stop, already on the record.
        Err(error) => {
            if !error.join_errors.is_empty() {
                let tasks: Vec<String> =
                    error.join_errors.iter().map(ToString::to_string).collect();
                engine_error = Some(format!("engine tasks failed: {}", tasks.join(", ")));
            }
            false
        }
    };
    if !succeeded && stops.starts_ended_by.is_none() && evidence.execution.failed_tests().is_empty()
    {
        engine_error.get_or_insert_with(|| {
            "the engine ended without a test failure or cancellation event".into()
        });
    }
    if succeeded && stats.is_none() {
        engine_error
            .get_or_insert_with(|| "nextest reported success without a run-finished event".into());
    }
    if engine_error.is_some() {
        evidence.stop(TerminationCause::EngineError, None);
    }
    evidence.close_streams(if engine_error.is_some() {
        StreamEnd::ReadError
    } else {
        StreamEnd::Eof
    });
    Ok(EngineRun {
        verdict: lane_verdict(&evidence.execution),
        stops,
        timed_out,
        stats,
        engine_error,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::nextest_lane_tests::{
        run_engine_lane, run_engine_lane_until, started_marker,
    };
    use super::*;
    use TerminationCause::{FailFast, Interrupt, PerTestDeadline, PhaseDeadline, SiblingTimeout};

    fn cancel(stops: &mut Stops, reason: CancelReason) -> Option<TerminationCause> {
        stops.cancelled(Some(reason), || Interrupt)
    }

    /// Without fail-fast a timeout leaves the others running, so a later
    /// interrupt is what kills them, and both stops are on the record.
    #[test]
    fn an_interrupt_after_a_timeout_is_what_killed_the_rest() {
        let mut stops = Stops::default();
        assert_eq!(stops.timed_out(), Some(PerTestDeadline));
        assert_eq!(cancel(&mut stops, CancelReason::ReportError), None);
        assert_eq!(stops.killed_by, None, "the drain kills nothing");
        assert_eq!(cancel(&mut stops, CancelReason::Interrupt), Some(Interrupt));
        assert_eq!(stops.killed_by, Some(Interrupt));
        assert_eq!(stops.starts_ended_by, Some(PerTestDeadline));
        assert_eq!(cancel(&mut stops, CancelReason::SecondSignal), None);
    }

    /// A timeout that arrives after fail-fast began stopped nothing.
    #[test]
    fn a_late_timeout_does_not_take_over_a_fail_fast() {
        let mut stops = Stops::default();
        assert_eq!(
            cancel(&mut stops, CancelReason::TestFailureImmediate),
            Some(FailFast)
        );
        assert_eq!(stops.timed_out(), None);
        assert_eq!(stops.killed_by, Some(FailFast));
        assert_eq!(stops.starts_ended_by, Some(FailFast));
    }

    #[test]
    fn a_timeout_that_trips_fail_fast_is_a_siblings_timeout_to_the_rest() {
        let mut stops = Stops::default();
        assert_eq!(stops.timed_out(), Some(PerTestDeadline));
        assert_eq!(cancel(&mut stops, CancelReason::TestFailureImmediate), None);
        assert_eq!(stops.killed_by, Some(SiblingTimeout));
    }

    fn cause(tap: &LaneTap) -> Option<TerminationCause> {
        tap.decisive_termination().map(|t| t.cause)
    }

    /// Without fail-fast the REAL engine runs every test. Each failure's
    /// whole output is in the run log once, a pass is narration, a leak is a
    /// warning, and every finished test is timed under its binary.
    #[test]
    fn without_fail_fast_every_failure_is_reported() {
        let (result, log, tap, timed) =
            run_engine_lane("runs_on", &["bad_a", "bad_b", "good", "leak"], false);
        assert_eq!(result.unwrap(), None, "{log}");
        assert_eq!(cause(&tap), None, "nothing was stopped");
        for test in ["bad_a", "bad_b"] {
            let line = format!("[error]   FAIL engine: core [test suite]::{test} (");
            assert_eq!(log.matches(&line).count(), 1, "{log}");
        }
        assert_eq!(log.matches("exited with code 101").count(), 2, "{log}");
        assert_eq!(log.matches("[error]   second line\n").count(), 2, "{log}");
        assert_eq!(log.matches("printed by the test").count(), 2, "{log}");
        assert!(
            log.contains("[run]     PASS core [test suite]::good ("),
            "{log}"
        );
        assert!(
            log.contains(" LEAK engine: core [test suite]::leak ("),
            "{log}"
        );
        assert!(
            log.contains("test engine: 2 of 4 finished tests failed\n"),
            "{log}"
        );
        let named = ["bad_a", "bad_b", "good", "leak"].map(|t| format!("core [test suite]::{t}"));
        assert_eq!(timed, named);
    }

    #[test]
    fn fail_fast_names_the_failure_and_counts_the_rest() {
        let (result, log, tap, timed) =
            run_engine_lane("stops", &["bad_a", "good_b", "good_c"], true);
        assert_eq!(result.unwrap(), None, "{log}");
        assert_eq!(cause(&tap), Some(FailFast));
        assert!(log.contains("second line"), "{log}");
        assert!(
            log.contains("test engine: 1 of 1 finished test failed, 2 not run\n"),
            "{log}"
        );
        assert_eq!(timed.len(), 1);
    }

    /// Running on after failures is not running on after the cap. How many
    /// queued tests still start is the engine's race, so none is asserted.
    #[test]
    fn without_fail_fast_the_cap_still_ends_the_lane() {
        let (result, log, tap, _) = run_engine_lane("cap", &["bad_a", "slow", "tail"], false);
        assert!(matches!(result, Err(DevError::ReportedDiagnostic(_))));
        assert_eq!(cause(&tap), Some(PerTestDeadline));
        assert!(log.contains("::bad_a ("), "{log}");
        assert!(log.contains("::slow ("), "{log}");
        assert!(log.contains("exceeded its time budget"), "{log}");
        assert!(log.contains("::slow` exceeded its 1.0s budget"), "{log}");
        assert!(!log.contains("nextest run failed to execute"), "{log}");
    }

    /// The check watchdog sets brokkr's stop flag and SIGKILLs the tests, and
    /// tells the engine nothing. The kill is the watchdog's, not a failure,
    /// and the lane ends as a stop in both modes.
    #[test]
    fn a_kill_behind_brokkrs_own_stop_is_not_a_failure() {
        for fail_fast in [true, false] {
            let (result, log, tap, _) = run_engine_lane_until(
                &format!("watchdog_{fail_fast}"),
                &["dies"],
                fail_fast,
                &|root| started_marker(root).exists().then_some(PhaseDeadline),
            );
            assert!(matches!(result, Err(DevError::Interrupted)), "{log}");
            assert_eq!(cause(&tap), Some(PhaseDeadline));
            assert!(
                log.contains("INTERRUPTED core [test suite]::dies ("),
                "{log}"
            );
            assert!(!log.contains("FAIL"), "{log}");
        }
    }

    /// The same death with no stop behind it is the test's own.
    #[test]
    fn a_kill_nobody_asked_for_is_a_failure() {
        let (result, log, tap, _) = run_engine_lane("killed", &["dies"], false);
        assert_eq!(result.unwrap(), None, "{log}");
        assert_eq!(cause(&tap), None);
        assert!(log.contains("signal 9 (SIGKILL)"), "{log}");
    }

    /// The first stop to signal keeps the kills; a later one is still recorded.
    #[test]
    fn an_interrupt_after_fail_fast_does_not_reclaim_its_kills() {
        let mut stops = Stops::default();
        cancel(&mut stops, CancelReason::TestFailureImmediate);
        assert_eq!(stops.stopped(PhaseDeadline), Some(PhaseDeadline));
        assert_eq!(stops.killed_by, Some(FailFast));
        assert_eq!(stops.run_stop, Some(PhaseDeadline));
    }
}
