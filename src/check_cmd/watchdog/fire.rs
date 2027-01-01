//! What a fired ceiling does: raise the shutdown flag, keep the subtree dead
//! while the main thread unwinds, and report the stop on workers that cannot
//! delay the kill.

use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use super::backstop::backstop_exit;
use super::in_flight::collect_in_flight;
use super::run::CheckRun;
use super::timing::WatchdogTiming;
use super::{
    KILL_SWEEP_POLL, REPORT_BUDGET, UNWIND_GRACE, WATCHDOG_EXIT_CODE, spawn_watchdog_worker,
};
use crate::output::{self, ConsoleSession};

/// Start best-effort diagnostics and stop the run after publishing expiry.
pub(super) fn fire(
    console: &ConsoleSession,
    why: String,
    run: &Arc<CheckRun>,
    timing: &impl WatchdogTiming,
) {
    let (unwind, finished) = std::sync::mpsc::channel();
    let started = timing.now();
    let backstop_timing = timing.clone();
    // The sweep discovers and verifies process identities via /proc.
    // A slow or stuck procfs read must not prevent the parent from exiting.
    // The hold's optional cgroup includes the parent and cannot replace the
    // sweep without also killing brokkr during cleanup.
    let exit_console = console.clone();
    let backstop = spawn_watchdog_worker("check-watchdog-backstop", move || {
        super::backstop::supervise(&exit_console, || {
            // On disconnect the sweep thread unwound and owns panic cleanup.
            if matches!(
                backstop_timing
                    .receive(&finished, backstop_timing.remaining(started, UNWIND_GRACE)),
                Ok(UnwindResult::Expired) | Err(RecvTimeoutError::Timeout)
            ) {
                backstop_exit(&exit_console, &backstop_timing);
            }
        });
    });
    let journal_run = Arc::clone(run);
    let journal_console = console.clone();
    let output_console = console.clone();
    let diagnostics = WatchdogDiagnostics::start(
        why,
        move || journal_run.journal.write_watchdog_marker(&journal_console),
        collect_in_flight,
        move |message| output_console.error_forced(message),
        timing.clone(),
    );
    let effects = FireEffects {
        now: &|| timing.now(),
        wait: &|wait| timing.park(wait),
        shutdown: &crate::shutdown::request_shutdown,
        kill: &|| crate::shutdown::kill_descendants(std::process::id()),
        backstop: &|| backstop_exit(console, timing),
    };
    if let Some(backstop) = backstop {
        if fire_with(
            &run.disarm,
            UNWIND_GRACE,
            &diagnostics,
            &FireEffects {
                backstop: &|| {
                    unwind.send(UnwindResult::Expired).ok();
                },
                ..effects
            },
        ) {
            unwind.send(UnwindResult::Complete).ok();
        }
        super::join_timer(backstop);
    } else {
        // Fall back to the timer on this thread if a worker cannot start.
        fire_with(&run.disarm, UNWIND_GRACE, &diagnostics, &effects);
    }
}

enum UnwindResult {
    Complete,
    Expired,
}

/// The clock, wait and process effects of the timer path, injectable in tests.
struct FireEffects<'a> {
    now: &'a dyn Fn() -> Instant,
    wait: &'a dyn Fn(Duration),
    shutdown: &'a dyn Fn(),
    kill: &'a dyn Fn() -> usize,
    backstop: &'a dyn Fn(),
}

fn fire_with(
    disarm: &std::sync::atomic::AtomicBool,
    unwind_grace: std::time::Duration,
    diagnostics: &WatchdogDiagnostics,
    fx: &FireEffects<'_>,
) -> bool {
    let grace = (fx.now)();
    // Runners polling the flag unwind with the published deadline and exit 124.
    (fx.shutdown)();
    // Two sweeps: a descendant killed mid-fork can leave a child that the
    // first walk did not see. Anything spawned after that is caught by the
    // grace loop below.
    let killed = (fx.kill)() + (fx.kill)();
    diagnostics.kill_count.send(killed).ok();
    loop {
        // A worker may hold a log or renderer lock that foreground teardown
        // still needs. Keep the backstop armed until those writes finish.
        if disarm.load(std::sync::atomic::Ordering::SeqCst) && diagnostics.is_finished() {
            return true;
        }
        if (fx.now)().saturating_duration_since(grace) >= unwind_grace {
            break;
        }
        // Catch processes started by runners that have yet to observe shutdown.
        (fx.kill)();
        let elapsed = (fx.now)().saturating_duration_since(grace);
        let remaining = unwind_grace.saturating_sub(elapsed);
        (fx.wait)(remaining.min(KILL_SWEEP_POLL));
    }
    (fx.backstop)();
    false
}

struct WatchdogDiagnostics {
    journal: Option<std::thread::JoinHandle<()>>,
    console: Option<std::thread::JoinHandle<()>>,
    kill_count: std::sync::mpsc::Sender<usize>,
}

impl WatchdogDiagnostics {
    fn start(
        why: String,
        append_journal: impl FnOnce() + Send + 'static,
        collect_report: impl FnOnce() -> String + Send + 'static,
        emit: impl Fn(&str) + Send + 'static,
        timing: impl WatchdogTiming,
    ) -> Self {
        // The deadline marker can stall in the filesystem. Start its write
        // separately so a blocked report or console cannot suppress it.
        let journal = spawn_watchdog_worker("check-watchdog-journal", append_journal);
        let (report_tx, report_rx) = std::sync::mpsc::channel();
        drop(spawn_watchdog_worker("check-watchdog-report", move || {
            report_tx.send(collect_report()).ok();
        }));
        let (kill_count, killed) = std::sync::mpsc::channel();
        let console = spawn_watchdog_worker("check-watchdog-output", move || {
            emit(&format!(
                "{why} - stopping the run and signalling its live descendants"
            ));
            match timing.receive(&report_rx, REPORT_BUDGET) {
                Ok(report) => emit(&report),
                Err(RecvTimeoutError::Timeout) => emit(&format!(
                    "the processes in flight could not be listed within {}s",
                    REPORT_BUDGET.as_secs()
                )),
                Err(RecvTimeoutError::Disconnected) => {}
            }
            if let Ok(killed) = killed.recv() {
                emit(&format!(
                    "SIGKILL sent to {} in the initial sweeps; brokkr exits {WATCHDOG_EXIT_CODE}",
                    output::count(killed, "process"),
                ));
            }
        });
        Self {
            journal,
            console,
            kill_count,
        }
    }

    fn is_finished(&self) -> bool {
        [&self.journal, &self.console]
            .into_iter()
            .flatten()
            .all(std::thread::JoinHandle::is_finished)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{TEST_WAIT, blocked_watchdog_task};
    use super::super::timing::SystemWatchdogTiming;
    use super::super::timing::manual::ManualTiming;
    use super::*;

    #[test]
    fn blocked_report_expires_through_the_injected_receive() {
        let (waited, waits) = std::sync::mpsc::channel();
        let timing = ManualTiming {
            now: std::cell::Cell::new(Instant::now()),
            read_step: Duration::ZERO,
            waited,
        };
        let (started, _report_started) = std::sync::mpsc::channel();
        let (release_report, report) = blocked_watchdog_task(started, "report");
        let (emit, lines) = std::sync::mpsc::channel();
        let diagnostics = WatchdogDiagnostics::start(
            "phase expired".into(),
            || {},
            move || {
                report();
                String::new()
            },
            move |line| emit.send(line.to_owned()).expect("diagnostic"),
            timing,
        );
        diagnostics.kill_count.send(0).expect("send kill count");
        assert_eq!(
            waits.recv_timeout(TEST_WAIT).expect("report wait"),
            REPORT_BUDGET
        );
        diagnostics
            .console
            .expect("output thread")
            .join()
            .expect("output finished");
        drop(release_report);
        let lines: Vec<_> = lines.into_iter().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("the processes in flight could not be listed"));
    }

    #[test]
    fn blocked_firing_diagnostics_leave_shutdown_kills_and_backstop_runnable() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_journal, journal) = blocked_watchdog_task(started_tx.clone(), "journal");
        let (release_report, report) = blocked_watchdog_task(started_tx.clone(), "report");
        let (release_output, emit) = blocked_watchdog_task(started_tx, "output");
        let (control_tx, control_rx) = std::sync::mpsc::channel();
        let timer = std::thread::spawn(move || {
            let diagnostics = WatchdogDiagnostics::start(
                "test's phase exceeded its ceiling".into(),
                journal,
                move || {
                    report();
                    String::new()
                },
                move |_| emit(),
                SystemWatchdogTiming,
            );
            // Model Drop already waiting in join. Blocked diagnostics must
            // keep the kill sweeps and backstop active through the grace.
            let now = std::cell::Cell::new(Instant::now());
            let last_wait = KILL_SWEEP_POLL / 2;
            fire_with(
                &std::sync::atomic::AtomicBool::new(true),
                KILL_SWEEP_POLL + last_wait,
                &diagnostics,
                &FireEffects {
                    now: &|| now.get(),
                    wait: &|delay| {
                        control_tx.send(("wait", delay)).expect("send wait");
                        now.set(now.get() + delay);
                    },
                    shutdown: &|| {
                        control_tx
                            .send(("shutdown", Duration::ZERO))
                            .expect("send shutdown");
                    },
                    kill: &|| {
                        control_tx
                            .send(("kill", Duration::ZERO))
                            .expect("send kill");
                        1
                    },
                    backstop: &|| {
                        control_tx
                            .send(("backstop", Duration::ZERO))
                            .expect("send backstop");
                    },
                },
            );
        });
        let mut started =
            [(); 3].map(|()| started_rx.recv_timeout(TEST_WAIT).expect("sink started"));
        started.sort_unstable();
        assert_eq!(started, ["journal", "output", "report"]);
        for event in [
            ("shutdown", Duration::ZERO),
            ("kill", Duration::ZERO),
            ("kill", Duration::ZERO),
            ("kill", Duration::ZERO),
            ("wait", KILL_SWEEP_POLL),
            ("kill", Duration::ZERO),
            ("wait", KILL_SWEEP_POLL / 2),
            ("backstop", Duration::ZERO),
        ] {
            assert_eq!(
                control_rx
                    .recv_timeout(TEST_WAIT)
                    .expect("timer progressed"),
                event
            );
        }
        drop((release_journal, release_report, release_output));
        timer.join().expect("timer exits");
    }
}
