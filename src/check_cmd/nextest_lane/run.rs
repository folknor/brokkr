//! An accepted engine lane's execution. Every engine event the journal needs
//! is recorded before the lane's report prints it, a per-test timeout's
//! termination wins over the cancellation it causes, and a SIGKILL seen after
//! shutdown began reads as an interruption (the zero grace period the
//! synthesized config sets makes shutdown use SIGKILL).

use nextest_runner::{
    config::elements::{MaxFail, TerminateMode, TestThreads},
    input::InputHandlerKind,
    reporter::events::{
        AbortDescription, CancelReason, ExecutionResultDescription, FailureDescription,
        ReporterEvent, RunFinishedStats, RunOutcome, RunStats, TestEventKind,
    },
    runner::{TestRunnerBuilder, configure_handle_inheritance},
    signal::SignalHandlerKind,
};

use super::report::LaneReport;
use super::{NEXTEST_MAX_FAILURES, NextestPrepared};
use crate::check_cmd::report::note_tests;
use crate::check_cmd::{
    ChargedTo, JournalRecord, LaneTap, StreamOrigin, Termination, TerminationCause,
    TerminationScope, TestTiming, stop_cause, termination_event,
};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::test_runner::{ObsEvent, TestResult};

/// How the lane schedules its tests, from its `LaneExec`.
#[derive(Clone, Copy)]
pub(super) struct EnginePolicy {
    /// Tests in flight; unset or zero uses the host's logical parallelism.
    pub(super) threads: Option<u32>,
    /// Stop at the first failed test of any kind.
    pub(super) fail_fast: bool,
}

/// The event callback's error: a test exceeded the per-test cap in a lane
/// that runs on after ordinary failures. Returning it is how the engine is
/// told to start nothing more.
#[derive(Debug)]
struct CapExceeded;

/// The terminal verdict and, for a Unix abort classified as failed, its signal.
fn engine_result(
    result: &ExecutionResultDescription,
    shutdown_requested: bool,
) -> (TestResult, Option<i32>) {
    use nextest_runner::config::elements::LeakTimeoutResult;
    match result {
        ExecutionResultDescription::Pass
        | ExecutionResultDescription::Leak {
            result: LeakTimeoutResult::Pass,
        } => (TestResult::Ok, None),
        ExecutionResultDescription::Timeout { .. } => (TestResult::TimedOut, None),
        ExecutionResultDescription::Fail {
            failure:
                FailureDescription::Abort {
                    abort: AbortDescription::UnixSignal { signal, .. },
                },
            ..
        } => {
            // Zero-grace shutdown sends SIGKILL. The finish event gives the
            // wait status without the sender, so an independent SIGKILL
            // reported after shutdown starts gets the same verdict.
            if shutdown_requested && *signal == libc::SIGKILL {
                (TestResult::Interrupted, None)
            } else {
                (TestResult::Failed, Some(*signal))
            }
        }
        _ => (TestResult::Failed, None),
    }
}

/// What an engine cancellation is, as a termination cause.
fn cancel_cause(reason: Option<CancelReason>) -> TerminationCause {
    match reason {
        // The callback's only error is `CapExceeded`.
        Some(CancelReason::ReportError) => TerminationCause::PerTestDeadline,
        Some(CancelReason::GlobalTimeout) => TerminationCause::RunDeadline,
        Some(CancelReason::Signal | CancelReason::Interrupt | CancelReason::SecondSignal) => {
            stop_cause()
        }
        _ => TerminationCause::FailFast,
    }
}

/// Execute a prepared engine lane under the lane's own policy, returning
/// whether it passed.
#[allow(clippy::too_many_lines)]
pub(super) fn run_nextest_engine(
    console: &ConsoleSession,
    label: &str,
    policy: EnginePolicy,
    np: &NextestPrepared,
    tap: &LaneTap,
    timings: Option<&mut Vec<TestTiming>>,
) -> Result<bool, DevError> {
    let mut runner_builder = TestRunnerBuilder::default();
    // The engine delivers a timeout as a failed test, so its own failure
    // limit cannot stop on one and run on after the other.
    //
    // Fail-fast stops at the first failure of any kind. `Immediate`, not
    // `Wait`: tests still running are killed rather than left to burn wall
    // time after the run is decided.
    //
    // Otherwise the engine gets no limit and the event callback stops the
    // lane on a timeout by returning `CapExceeded`. That starts no more
    // tests, except one the engine may already have queued, and lets those in
    // flight finish, each under the same cap.
    runner_builder.set_max_fail(if policy.fail_fast {
        MaxFail::Count {
            max_fail: NEXTEST_MAX_FAILURES,
            terminate: TerminateMode::Immediate,
        }
    } else {
        MaxFail::All
    });
    // Zero and unset keep the OS logical default used by existing sweeps.
    // Use the same snapshot as listing so the engine skips its own probe.
    let count = match policy.threads.filter(|&n| n > 0) {
        Some(n) => usize::try_from(n).map_err(|_| {
            DevError::Config(format!(
                "test_threads = {n} does not fit the engine's count"
            ))
        })?,
        None => crate::cpu_topology::current().os_logical_parallelism(),
    };
    runner_builder.set_test_threads(TestThreads::Count(count));
    console.detail(&format!(
        "nextest sweep {label:?} uses {count} test threads"
    ));
    let run_id = nextest_runner::helpers::force_or_new_run_id();
    let runner = runner_builder
        .build(
            run_id,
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

    let mut report = LaneReport::new(console, label, np.test_list.run_count(), timings);
    // The binary is part of a test's name here: names repeat across targets.
    let display_name = |unit_id: &str, test: &str| match np.by_id.get(unit_id) {
        Some(unit) => format!("{} [{} {}]::{test}", unit.package, unit.kind, unit.target),
        None => format!("{unit_id}::{test}"),
    };

    configure_handle_inheritance(false)
        .map_err(|e| DevError::Build(format!("nextest handle setup: {e}")))?;
    // Give each binary its own stream so repeated test names in different
    // targets stay distinct in the shared outcome reduction.
    let mut streams = std::collections::HashMap::<String, u64>::new();
    let mut execution = crate::test_runner::ExecutionOutcome::default();
    let mut observe = |unit_id: String, event: ObsEvent, signal: Option<i32>| {
        let stream = *streams
            .entry(unit_id.clone())
            .or_insert_with(crate::test_runner::next_stream_id);
        let origin = match np.by_id.get(&unit_id) {
            Some(unit) => StreamOrigin::Engine {
                resolution: None,
                unit: unit.clone(),
            },
            None => StreamOrigin::Unattributed {
                detail: format!("engine binary {unit_id}"),
            },
        };
        execution.observe_event(stream, crate::test_runner::StreamSource::Engine, &event);
        let lane = tap.lane();
        tap.record(match signal {
            Some(signal) => JournalRecord::ObservedWithSignal {
                lane,
                stream,
                origin,
                event,
                signal,
            },
            None => JournalRecord::Observed {
                lane,
                stream,
                origin,
                event,
            },
        });
    };
    // The run's outcome carries no counts; they ride the engine's own
    // `RunFinished` event, which every completed run emits once.
    let mut finished: Option<RunStats> = None;
    let mut shutdown_requested = false;
    let mut lane_cancel_cause = None;
    let mut timed_out_test = None;
    let outcome = runner.try_execute(|event| {
        let ReporterEvent::Test(e) = &event else {
            return Ok(());
        };
        match &e.kind {
            TestEventKind::TestStarted { test_instance, .. }
            | TestEventKind::TestRetryStarted { test_instance, .. } => {
                let unit_id = test_instance.binary_id.to_string();
                let name = test_instance.test_name.to_string();
                let shown = display_name(&unit_id, &name);
                observe(unit_id, ObsEvent::Started { name }, None);
                report.started(&shown);
            }
            TestEventKind::TestFinished {
                test_instance,
                run_statuses,
                ..
            } => {
                let status = run_statuses.last_status();
                let (result, signal) = engine_result(&status.result, shutdown_requested);
                let unit_id = test_instance.binary_id.to_string();
                let test_name = test_instance.test_name.to_string();
                let shown = display_name(&unit_id, &test_name);
                let timed_out = result == TestResult::TimedOut;
                if timed_out {
                    timed_out_test.get_or_insert_with(|| shown.clone());
                    // Keep the timeout charge on its binary: test names
                    // can repeat in another target in the same lane.
                    tap.record(JournalRecord::Terminated(Termination {
                        scope: TerminationScope::Lane,
                        lane: Some(tap.lane()),
                        stream: None,
                        cause: TerminationCause::PerTestDeadline,
                        test: Some(test_name.clone()),
                        charged: np.by_id.get(&unit_id).cloned().map(|unit| ChargedTo {
                            resolution: None,
                            unit,
                        }),
                    }));
                }
                // Recorded before it is printed: a stalled console must not
                // take the evidence with it.
                observe(
                    unit_id,
                    ObsEvent::Finished {
                        name: test_name.clone(),
                        result,
                    },
                    signal,
                );
                report.finished(&shown, &test_name, result, status);
                if timed_out && !policy.fail_fast {
                    return Err(CapExceeded);
                }
            }
            TestEventKind::RunBeginCancel { current_stats, .. }
            | TestEventKind::RunBeginKill { current_stats, .. } => {
                let reason = current_stats.cancel_reason;
                lane_cancel_cause.get_or_insert_with(|| cancel_cause(reason));
                // The callback's own stop leaves running tests alone. A
                // later escalation can signal them.
                shutdown_requested |= matches!(
                    reason,
                    Some(
                        CancelReason::TestFailureImmediate
                            | CancelReason::GlobalTimeout
                            | CancelReason::Signal
                            | CancelReason::Interrupt
                            | CancelReason::SecondSignal
                    )
                );
            }
            TestEventKind::RunFinished {
                run_stats: RunFinishedStats::Single(s),
                ..
            } => {
                finished = Some(*s);
            }
            _ => {}
        }
        Ok(())
    });
    report.close();
    let mut engine_error = None;
    let succeeded = match outcome {
        Ok(outcome) => matches!(outcome, RunOutcome::Success),
        // `CapExceeded` alone is the lane's own stop, already on the record.
        Err(error) => {
            if !error.join_errors.is_empty() {
                let tasks: Vec<String> =
                    error.join_errors.iter().map(ToString::to_string).collect();
                engine_error = Some(format!("engine tasks failed: {}", tasks.join(", ")));
            }
            false
        }
    };
    if !succeeded
        && timed_out_test.is_none()
        && execution.failed_tests().is_empty()
        && lane_cancel_cause.is_none()
    {
        engine_error.get_or_insert_with(|| {
            "the engine ended without a test failure or cancellation event".into()
        });
    }
    if succeeded && finished.is_none() {
        engine_error
            .get_or_insert_with(|| "nextest reported success without a run-finished event".into());
    }
    if let Some(detail) = &engine_error {
        let stream = crate::test_runner::next_stream_id();
        let event = termination_event(TerminationCause::EngineError, None);
        execution.observe_event(stream, crate::test_runner::StreamSource::Engine, &event);
        tap.record(JournalRecord::Observed {
            lane: tap.lane(),
            stream,
            origin: StreamOrigin::Unattributed {
                detail: "the nextest engine run".into(),
            },
            event,
        });
        tap.terminate(TerminationScope::Lane, TerminationCause::EngineError, None);
        console.error(&format!("nextest run failed to execute: {detail}"));
    }

    // A timeout's per-test termination is already on its test event and wins
    // over the engine's ensuing cancellation.
    if timed_out_test.is_none()
        && engine_error.is_none()
        && let Some(cause) = lane_cancel_cause
    {
        tap.terminate(TerminationScope::Lane, cause, None);
        let stream = crate::test_runner::next_stream_id();
        let event = termination_event(cause, None);
        execution.observe_event(stream, crate::test_runner::StreamSource::Engine, &event);
        tap.record(JournalRecord::Observed {
            lane: tap.lane(),
            stream,
            origin: StreamOrigin::Unattributed {
                detail: "the nextest lane cancellation".into(),
            },
            event,
        });
    }

    let end = if engine_error.is_some() {
        crate::test_runner::StreamEnd::ReadError
    } else {
        crate::test_runner::StreamEnd::Eof
    };
    for (unit_id, stream) in &streams {
        let origin = match np.by_id.get(unit_id) {
            Some(unit) => StreamOrigin::Engine {
                resolution: None,
                unit: unit.clone(),
            },
            None => StreamOrigin::Unattributed {
                detail: format!("engine binary {unit_id}"),
            },
        };
        let event = ObsEvent::StreamEnded { end };
        execution.observe_event(*stream, crate::test_runner::StreamSource::Engine, &event);
        tap.record(JournalRecord::Observed {
            lane: tap.lane(),
            stream: *stream,
            origin,
            event,
        });
    }

    let verdict = crate::test_runner::lane_verdict(&execution);
    if verdict == crate::test_runner::LaneVerdict::BudgetBlown {
        let message = match &timed_out_test {
            Some(test) => format!(
                "test `{test}` exceeded its {} budget in sweep '{label}' - stopping",
                output::format_duration(np.per_test_timeout),
            ),
            None => format!("sweep '{label}' exceeded its run budget - stopping"),
        };
        return Err(DevError::ReportedDiagnostic(console.report_error(message)));
    }
    if verdict == crate::test_runner::LaneVerdict::Stopped {
        return Err(DevError::Interrupted);
    }

    if verdict == crate::test_runner::LaneVerdict::Pass {
        // A success with no `RunFinished` would be a run brokkr cannot count,
        // so it is not passed off as one with zero tests. The missing event is
        // already a typed engine failure above.
        let Some(run_stats) = finished else {
            return Ok(false);
        };
        // Into the grouped test line like every other lane. The engine's
        // `skipped` folds filtered-out and ignored tests into one number, so
        // it goes to the log rather than being passed off as either.
        note_tests(console, run_stats.passed, 0, 0);
        console.detail(&format!(
            "test {label}: {} passed, {} skipped by the engine",
            run_stats.passed, run_stats.skipped
        ));
    }
    Ok(verdict == crate::test_runner::LaneVerdict::Pass)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn only_sigkill_during_shutdown_can_be_an_interruption() {
        use nextest_runner::config::elements::SlowTimeoutResult;
        let aborted = |signal| ExecutionResultDescription::Fail {
            failure: FailureDescription::Abort {
                abort: AbortDescription::UnixSignal { signal, name: None },
            },
            leaked: false,
        };
        assert_eq!(
            engine_result(&aborted(libc::SIGKILL), true),
            (TestResult::Interrupted, None)
        );
        assert_eq!(
            engine_result(&aborted(libc::SIGKILL), false),
            (TestResult::Failed, Some(libc::SIGKILL)),
        );
        assert_eq!(
            engine_result(&aborted(libc::SIGABRT), true),
            (TestResult::Failed, Some(libc::SIGABRT)),
        );
        assert_eq!(
            engine_result(&aborted(libc::SIGSEGV), true),
            (TestResult::Failed, Some(libc::SIGSEGV)),
        );
        let exited = ExecutionResultDescription::Fail {
            failure: FailureDescription::ExitCode { code: 101 },
            leaked: false,
        };
        assert_eq!(engine_result(&exited, true), (TestResult::Failed, None));
        let lenient = ExecutionResultDescription::Timeout {
            result: SlowTimeoutResult::Pass,
        };
        assert_eq!(engine_result(&lenient, false), (TestResult::TimedOut, None));
        assert_eq!(
            engine_result(&ExecutionResultDescription::Pass, true),
            (TestResult::Ok, None)
        );
        assert_eq!(
            cancel_cause(Some(CancelReason::TestFailureImmediate)),
            TerminationCause::FailFast
        );
        assert_eq!(
            cancel_cause(Some(CancelReason::ReportError)),
            TerminationCause::PerTestDeadline
        );
    }
}
