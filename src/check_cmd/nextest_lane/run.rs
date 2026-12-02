//! An accepted engine lane's execution. Every engine event the journal needs
//! is recorded before the reporter sees it, a per-test timeout's termination
//! wins over the fail-fast cancellation it causes, and a SIGKILL seen after
//! shutdown began reads as an interruption (the zero grace period the
//! synthesized config sets makes shutdown use SIGKILL).

use nextest_runner::{
    helpers::ShowTerminalProgress,
    input::InputHandlerKind,
    reporter::{
        ReporterBuilder, ReporterOutput,
        events::{
            AbortDescription, CancelReason, ExecutionResultDescription, FailureDescription,
            ReporterEvent, RunFinishedStats, RunOutcome, RunStats, TestEventKind,
        },
        structured::StructuredReporter,
    },
    runner::{TestRunnerBuilder, configure_handle_inheritance},
    signal::SignalHandlerKind,
};

use super::{NEXTEST_MAX_FAILURES, NextestPrepared};
use crate::check_cmd::report::note_tests;
use crate::check_cmd::{
    ChargedTo, JournalRecord, LaneTap, StreamOrigin, Termination, TerminationCause,
    TerminationScope, stop_cause, termination_event,
};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::test_runner::{ObsEvent, TestResult};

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
        Some(CancelReason::ReportError) => TerminationCause::EngineError,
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
    threads: Option<u32>,
    np: &NextestPrepared,
    tap: &LaneTap,
) -> Result<bool, DevError> {
    let mut runner_builder = TestRunnerBuilder::default();
    // Fail-fast, and this is a trade rather than a preference.
    //
    // Every other brokkr lane enumerates all failures in one run (the libtest
    // lanes' `--no-fail-fast`). But in this engine a timeout is delivered as a
    // failed test, and `MaxFail::All` means "run everything regardless of
    // failures" - so it would run later tests after one exceeded its cap. The
    // engine offers no way to cancel on a timeout without cancelling on an
    // ordinary failure too.
    //
    // So this lane stops at the first failure of any kind. The cost is real: a
    // nextest sweep no longer lists every failing test in one run. A timeout's
    // typed terminal event is promoted to a run-stopping error below; the cap is
    // not negotiable and the failure list is, so the cap wins.
    // `Immediate`, not `Wait`: once the lane is stopping, tests still running are
    // signalled rather than allowed to finish. Waiting would let a sibling keep
    // burning wall time after brokkr has already decided the run is over.
    runner_builder.set_max_fail(nextest_runner::config::elements::MaxFail::Count {
        max_fail: NEXTEST_MAX_FAILURES,
        terminate: nextest_runner::config::elements::TerminateMode::Immediate,
    });
    // Zero and unset keep the OS logical default used by existing sweeps.
    // Use the same snapshot as listing so the engine skips its own probe.
    let count = match threads.filter(|&n| n > 0) {
        Some(n) => usize::try_from(n).map_err(|_| {
            DevError::Config(format!(
                "test_threads = {n} does not fit the engine's count"
            ))
        })?,
        None => crate::cpu_topology::current().os_logical_parallelism(),
    };
    runner_builder.set_test_threads(nextest_runner::config::elements::TestThreads::Count(count));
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

    // The terminal reporter owns its live progress display and writes to
    // stderr. Nextest's writer mode drops that display. brokkr records the
    // typed events before forwarding them to the reporter.
    let mut reporter = ReporterBuilder::default().build(
        &np.test_list,
        &np.profile,
        ShowTerminalProgress::from_cargo_configs(&np.cargo_configs, false),
        ReporterOutput::Terminal,
        StructuredReporter::new(),
    );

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
        // Recorded BEFORE the reporter sees it: a reporter that fails must not
        // take the evidence with it.
        if let ReporterEvent::Test(e) = &event {
            match &e.kind {
                TestEventKind::TestStarted { test_instance, .. }
                | TestEventKind::TestRetryStarted { test_instance, .. } => observe(
                    test_instance.binary_id.to_string(),
                    ObsEvent::Started {
                        name: test_instance.test_name.to_string(),
                    },
                    None,
                ),
                TestEventKind::TestFinished {
                    test_instance,
                    run_statuses,
                    ..
                } => {
                    let (result, signal) =
                        engine_result(&run_statuses.last_status().result, shutdown_requested);
                    let unit_id = test_instance.binary_id.to_string();
                    let test_name = test_instance.test_name.to_string();
                    if result == TestResult::TimedOut {
                        let unit = np.by_id.get(&unit_id).cloned();
                        if timed_out_test.is_none() {
                            let binary = unit.as_ref().map_or_else(
                                || unit_id.clone(),
                                |unit| format!("{} [{} {}]", unit.package, unit.kind, unit.target),
                            );
                            timed_out_test = Some(format!("{binary}::{test_name}"));
                        }
                        // Keep the timeout charge on its binary: test names
                        // can repeat in another target in the same lane.
                        tap.record(JournalRecord::Terminated(Termination {
                            scope: TerminationScope::Lane,
                            lane: Some(tap.lane()),
                            stream: None,
                            cause: TerminationCause::PerTestDeadline,
                            test: Some(test_name.clone()),
                            charged: unit.map(|unit| ChargedTo {
                                resolution: None,
                                unit,
                            }),
                        }));
                    }
                    observe(
                        unit_id,
                        ObsEvent::Finished {
                            name: test_name,
                            result,
                        },
                        signal,
                    );
                }
                TestEventKind::RunBeginCancel { current_stats, .. }
                | TestEventKind::RunBeginKill { current_stats, .. } => {
                    let reason = current_stats.cancel_reason;
                    lane_cancel_cause.get_or_insert_with(|| cancel_cause(reason));
                    // A reporter error or a non-immediate cancellation leaves
                    // running tests alone. A later escalation can signal them.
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
        }
        reporter.report_event(event)
    });
    // `Reporter::finish` is infallible and returns only `ReporterStats`, which
    // this lane does not use.
    let _ = reporter.finish();
    let mut engine_error = None;
    let succeeded = match outcome {
        Ok(outcome) => matches!(outcome, RunOutcome::Success),
        Err(error) => {
            engine_error = Some(error.to_string());
            false
        }
    };
    if lane_cancel_cause == Some(TerminationCause::EngineError) {
        engine_error.get_or_insert_with(|| "the engine reporter failed".into());
    }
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
    // over the engine's ensuing fail-fast cancellation.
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
            TerminationCause::EngineError
        );
    }
}
