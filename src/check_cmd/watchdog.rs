//! The time ceilings on `brokkr check`, `brokkr test` and `brokkr clippy`: one on
//! the whole run (check only), one per phase.
//!
//! Every child `check` spawns already has a per-invocation deadline (the
//! 20s hung-test watchdog, the captured runner's deadline), but nothing
//! bounded a phase or the run as a whole: a clippy invocation that never
//! returns (observed: 1h15m on `clippy threaded/default`), a linker that
//! hangs, or a test binary that keeps forking could hold the global lock for
//! hours. These are the outer bounds - clocks armed after the lock is taken,
//! and a forceful `brokkr kill --hard` equivalent for the run's processes when
//! one fires.
//!
//! Forceful towards the processes, cooperative towards brokkr. The cooperative
//! kill (`SigtermGuard` + `Interrupted`) depends on whichever runner is
//! currently polling the flag, and a run that has overrun by this much is
//! exactly the one whose runner may not be polling - so the watchdog SIGKILLs
//! every descendant of brokkr found in `/proc` itself (children of `check` are
//! spawned into their own process groups, so a group signal at brokkr's PG
//! would miss them, and not all of them are published to the lockfile), each
//! identity-checked against its starttime.
//!
//! The watchdog raises the shutdown flag and keeps the subtree dead while
//! the main thread unwinds through its normal exit path, which exits 124.
//! Journal, report and console I/O run on workers. If unwind or diagnostic
//! writes stall past [`UNWIND_GRACE`], the backstop gives tree restoration and
//! history a bounded cleanup window, then exits directly. A console or journal
//! write still blocked at that point is abandoned, not awaited. Discovering and
//! verifying descendants needs `/proc`; a kill path without it would need the
//! hold cgroup to survive teardown.
//!
//! This file holds the guard that arms and joins the watchdog. `run` is the
//! state of the watched run, `fire` the stop, `in_flight` the listing it
//! prints, `backstop` the direct exit, `timing` the clock tests replace.

mod backstop;
mod fire;
mod in_flight;
mod run;
#[cfg(test)]
mod test_support;
mod timing;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use fire::fire;
use run::{ACTIVE_CHECK_RUN, wait_for_check_deadline};
pub(super) use run::{CheckRun, active_check_run, phase_elapsed, phase_time_left};
pub(crate) use run::{
    WatchdogDeadline, close_run_journal, current_phase, enter_phase, first_cfg_reading_notice,
    first_rustdoc_guess_notice,
};
use timing::{SystemWatchdogTiming, WatchdogTiming as _};

/// How long a `brokkr check` run may hold the lock before the watchdog
/// kills it. Measured from lock acquisition, so a wait behind another brokkr
/// command does not count.
pub(crate) use crate::test_runner::ceilings::CHECK_CEILING;

/// Exit status of a run the watchdog killed. `timeout(1)`'s convention.
pub(crate) const WATCHDOG_EXIT_CODE: i32 = 124;

/// How long the main thread gets to unwind after a ceiling fired before the
/// watchdog exits the process itself. Descendant sweeps continue while the
/// foreground unwinds and the diagnostic workers finish.
use crate::test_runner::ceilings::UNWIND_GRACE;

// The per-phase ceilings are `Phase::ceiling` (`phase_type.rs`), the one
// source: the source-reading phases finish in seconds, so two minutes is
// already generous; the build phases get what a cold store plausibly needs and
// no more. Clippy's five minutes is set against the observed hang, not against
// its normal cost (about 20s warm on the largest consuming workspace).
// `prepare` gets the test phase's fifteen: it does the test phase's builds -
// every lane's `cargo test --no-run`, cold on a fresh store - plus every
// listing.

brokkr_policy::declare! {
    pub(crate) WATCHDOG_POLICIES in "src/check_cmd/watchdog.rs" {
        const CHECK_CLOCK_POLL: Seconds = 1;
            "Check watchdog deadline poll interval";
        const KILL_SWEEP_POLL: Milliseconds = 100;
            "Check watchdog descendant sweep interval during unwind";
        const REPORT_BUDGET: Seconds = 2;
            "Check watchdog console wait for the process report";
        const BACKSTOP_CLEANUP_BUDGET: Seconds = 5;
            "Check watchdog backstop budget for tree restoration and history";
    }
}

/// Arms the ceilings. Hold it for the whole command so the watchdog joins
/// before lock teardown or history can start new children.
pub(crate) struct CheckWatchdog {
    run: Arc<CheckRun>,
    thread: Option<std::thread::JoinHandle<()>>,
    // A watchdog stop remains scoped through its last sweep. Dropping the
    // guard after the join reopens child admission for normal cleanup.
    _interrupts: crate::shutdown::SigtermGuard,
}

impl CheckWatchdog {
    pub(crate) fn arm(console: &ConsoleSession, limit: Duration) -> Result<Self, DevError> {
        Self::arm_for(console, "check", Some(limit))
    }

    /// An optional whole-run limit plus the ceiling on each entered phase.
    pub(crate) fn arm_for(
        console: &ConsoleSession,
        command: &'static str,
        limit: Option<Duration>,
    ) -> Result<Self, DevError> {
        let timing = SystemWatchdogTiming;
        let run = Arc::new(CheckRun::new_at(limit, timing.now()));
        let interrupts = crate::shutdown::SigtermGuard::install(console);
        let worker = Arc::clone(&run);
        let console = console.clone();
        let thread = std::thread::Builder::new()
            .name("check-watchdog".into())
            .spawn(move || {
                backstop::supervise(&console, || {
                    if let Some(deadline) = wait_for_check_deadline(&worker, &timing) {
                        let why = match deadline.phase {
                            None => format!(
                                "{command} exceeded its {} whole-run ceiling",
                                output::format_duration(deadline.at.duration_since(worker.started)),
                            ),
                            Some(phase) => format!(
                                "{command}'s {} phase exceeded its {} ceiling",
                                phase.as_str(),
                                output::format_duration(phase.ceiling()),
                            ),
                        };
                        fire(&console, why, &worker, &timing);
                    }
                });
            })
            .map_err(|error| DevError::Spawn {
                program: format!("{command} time-limit watchdog thread").into(),
                error,
            })?;
        run.worker.set(thread.thread().clone()).ok();
        *ACTIVE_CHECK_RUN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(&run);
        Ok(Self {
            run,
            thread: Some(thread),
            _interrupts: interrupts,
        })
    }

    /// The verdict boundary of a standalone command, once its timed work and
    /// reporting are done and whatever they returned: a deadline that fired
    /// as the last child exited can leave an `Ok` behind it, and neither a
    /// killed nor an interrupted run is a pass. The watchdog has already said
    /// why it fired, so its exit code is the whole error.
    pub(crate) fn settle(&mut self) -> Result<(), DevError> {
        if self.finish().is_some() {
            return Err(DevError::ExitCode(WATCHDOG_EXIT_CODE));
        }
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        Ok(())
    }

    /// `result` of a command that seals and reports its own verdict, unless a
    /// ceiling fired on a path that ended before that verdict: a plan refused
    /// because its child was killed would otherwise exit as an ordinary error
    /// or an interrupt. An interrupt after the verdict leaves it standing.
    pub(crate) fn conclude(&mut self, result: Result<(), DevError>) -> Result<(), DevError> {
        if self.finish().is_some() {
            return Err(DevError::ExitCode(WATCHDOG_EXIT_CODE));
        }
        result
    }

    /// Join before reading the verdict when all timed work has finished.
    fn finish(&mut self) -> Option<WatchdogDeadline> {
        self.join();
        self.run.fired()
    }

    fn join(&mut self) {
        self.run.seal_verdict(Instant::now());
        self.run.disarm.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            join_timer(t);
        }
    }
}

impl Drop for CheckWatchdog {
    /// Only joins: a drop cannot change what the command returns, so every
    /// caller takes the verdict through [`Self::settle`] or
    /// [`Self::conclude`] first.
    fn drop(&mut self) {
        self.join();
        let mut active = ACTIVE_CHECK_RUN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if std::ptr::eq(active.as_ptr(), Arc::as_ptr(&self.run)) {
            *active = Weak::new();
        }
    }
}

// Also propagate a failure outside the supervised body, e.g. in cleanup.
fn join_timer(timer: std::thread::JoinHandle<()>) {
    if let Err(panic) = timer.join() {
        std::panic::resume_unwind(panic);
    }
}

fn spawn_watchdog_worker(
    name: &str,
    work: impl FnOnce() + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(work)
        .ok()
}

#[cfg(test)]
mod watchdog_tests {
    use super::super::phase_type::Phase;
    use super::*;

    #[test]
    fn every_phase_uses_the_shared_ceilings_table() {
        for phase in Phase::ALL {
            assert_eq!(
                phase.ceiling(),
                crate::test_runner::ceilings::phase_ceiling(phase)
            );
        }
    }

    #[test]
    fn clippy_ceiling_is_five_minutes() {
        assert_eq!(Phase::Clippy.ceiling(), std::time::Duration::from_secs(300));
        assert!(Phase::Test.ceiling() > Phase::Clippy.ceiling());
        assert_eq!(Phase::Prepare.ceiling(), Phase::Test.ceiling());
        assert!(CHECK_CEILING > Phase::Test.ceiling());
    }

    #[test]
    fn a_fired_ceiling_outranks_a_result_that_reached_no_verdict() {
        let console = &ConsoleSession::new();
        let limit = Duration::from_secs(60);
        let results = || {
            [
                Ok(()),
                Err(DevError::Interrupted),
                Err(DevError::Internal("cargo metadata was killed".into())),
            ]
        };
        for expired in [true, false] {
            for result in results() {
                let started = if expired {
                    Instant::now().checked_sub(limit).expect("a past instant")
                } else {
                    Instant::now()
                };
                let mut watchdog = CheckWatchdog {
                    run: Arc::new(CheckRun::new_at(Some(limit), started)),
                    thread: None,
                    _interrupts: crate::shutdown::SigtermGuard::install(console),
                };
                let given = format!("{result:?}");
                let concluded = watchdog.conclude(result);
                if expired {
                    assert!(
                        matches!(concluded, Err(DevError::ExitCode(WATCHDOG_EXIT_CODE))),
                        "{given} became {concluded:?}"
                    );
                } else {
                    assert_eq!(format!("{concluded:?}"), given);
                }
            }
        }
    }
}
