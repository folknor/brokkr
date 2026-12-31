//! The state of one watched run: its clocks, the verdict that closes them, and
//! the per-run context the rest of the command reaches through
//! [`active_check_run`] - the run journal, the grouped report state and the
//! once-per-sweep notices.
//!
//! The state changes only through [`CheckRun`]'s own operations, so the single
//! atomic ordering of phase changes, expiry and verdict sealing stays in this
//! file.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::super::accounting::{AccountingPaths, AccountingPlan, JournalRecord, RunJournal};
use super::super::phase_type::Phase;
use super::super::report::ReportState;
use super::super::runtime_budget;
use super::CHECK_CLOCK_POLL;
use super::timing::WatchdogTiming;
use crate::error::DevError;
use crate::output::ConsoleSession;

/// The clock that expired, captured before the run can advance to another phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WatchdogDeadline {
    /// None for the whole-run ceiling.
    pub(in crate::check_cmd) phase: Option<Phase>,
    pub(in crate::check_cmd) at: Instant,
}

#[derive(Clone, Copy)]
struct PhaseClock {
    phase: Phase,
    started: Instant,
}

impl PhaseClock {
    fn deadline(self) -> Instant {
        self.started + self.phase.ceiling()
    }

    fn time_left(self, now: Instant) -> Duration {
        self.deadline().saturating_duration_since(now)
    }
}

// The low byte indexes Phase::ALL, with zero for no phase. The next bits
// retain expiry through unwind and close the clock at the verdict boundary.
// The high bits are monotonic microseconds since the run started. One atomic
// update orders expiry, phase transitions and the final verdict.
const PHASE_MASK: u64 = 0xff;
const PHASE_EXPIRED: u64 = 1 << 8;
const RUN_EXPIRED: u64 = 1 << 9;
const PHASE_CLOSED: u64 = 1 << 10;
const VERDICT_SEALED: u64 = 1 << 11;
const STOP_MASK: u64 = PHASE_EXPIRED | RUN_EXPIRED;
const CLOCK_SHIFT: u32 = 12;
const _: () = assert!(Phase::ALL.len() <= u8::MAX as usize);

#[derive(Clone, Copy)]
enum Transition {
    Enter(u64),
    Leave,
    Seal,
}

pub(in crate::check_cmd) struct CheckRun {
    pub(super) started: Instant,
    limit: Option<Duration>,
    clock: AtomicU64,
    pub(super) worker: std::sync::OnceLock<std::thread::Thread>,
    pub(super) disarm: AtomicBool,
    pub(super) journal: RunJournal,
    report: ReportState,
    /// Once-per-sweep notices already given, by notice kind and sweep label.
    /// A poisoned set recovers its contents: a repeated notice is noise, not
    /// a wrong answer.
    notices: Mutex<std::collections::HashSet<(&'static str, String)>>,
}

// Deep launch and reporting callers use a weak lookup for the CLI's one
// active command. The watchdog owns an Arc and never takes this lookup lock.
pub(super) static ACTIVE_CHECK_RUN: Mutex<Weak<CheckRun>> = Mutex::new(Weak::new());

pub(in crate::check_cmd) fn active_check_run() -> Option<Arc<CheckRun>> {
    ACTIVE_CHECK_RUN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .upgrade()
}

impl CheckRun {
    #[cfg(test)]
    pub(in crate::check_cmd) fn new(limit: Option<Duration>) -> Self {
        Self::new_at(limit, Instant::now())
    }

    pub(super) fn new_at(limit: Option<Duration>, started: Instant) -> Self {
        Self {
            started,
            limit,
            clock: AtomicU64::new(0),
            worker: std::sync::OnceLock::new(),
            disarm: AtomicBool::new(false),
            journal: RunJournal::default(),
            report: ReportState::default(),
            notices: Mutex::default(),
        }
    }

    /// The grouped report state the phases record into.
    pub(in crate::check_cmd) fn report(&self) -> &ReportState {
        &self.report
    }

    /// Whether `kind` has not yet been disclosed for sweep `label` in this run;
    /// records it as disclosed either way.
    fn first_notice(&self, kind: &'static str, label: &str) -> bool {
        self.notices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((kind, label.to_owned()))
    }

    /// Persist the plan and open the run's journal, before the first test runs.
    pub(in crate::check_cmd) fn open_journal(
        &self,
        console: &ConsoleSession,
        state_root: &Path,
        plan: &AccountingPlan,
    ) -> Result<AccountingPaths, DevError> {
        self.journal.open(console, state_root, plan)
    }

    /// Append one record to the run's journal; whether it was written.
    pub(in crate::check_cmd) fn append_journal(&self, record: &JournalRecord) -> bool {
        self.journal.append(record)
    }

    /// The run's journal itself, for the journal's own tests.
    #[cfg(test)]
    pub(in crate::check_cmd) fn journal(&self) -> &RunJournal {
        &self.journal
    }

    /// Run `work` as `phase`: its runtime-budget timer, the phase clock and
    /// the lock holder's activity, in that order, all closed on every exit.
    pub(in crate::check_cmd) fn in_phase<T, E>(
        &self,
        console: &ConsoleSession,
        phase: Phase,
        work: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let _timer = runtime_budget::measure(runtime_budget::Work::Phase, phase, "");
        self.enter_phase(phase);
        let _phase = PhaseGuard {
            run: self,
            _activity: crate::lockfile::activity::Activity::begin(format!(
                "phase {}",
                phase.as_str(),
            )),
        };
        console.detail(&format!("phase {}: started", phase.as_str()));
        console.status(phase.as_str());
        work()
    }

    fn decode_clock(&self, state: u64) -> Option<PhaseClock> {
        let index = u8::try_from(state & PHASE_MASK).ok()?.checked_sub(1)?;
        Some(PhaseClock {
            phase: *Phase::ALL.get(usize::from(index))?,
            started: self.started + Duration::from_micros(state >> CLOCK_SHIFT),
        })
    }

    fn phase_clock(&self) -> Option<PhaseClock> {
        let state = self.clock.load(Ordering::Acquire);
        if state & (PHASE_CLOSED | VERDICT_SEALED) != 0 {
            return None;
        }
        self.decode_clock(state)
    }

    fn enter_phase(&self, phase: Phase) {
        self.enter_phase_with_clock(phase, Instant::now);
    }

    fn enter_phase_with_clock(&self, phase: Phase, now: impl FnOnce() -> Instant) {
        let Some(index) = Phase::ALL.iter().position(|p| *p == phase) else {
            return;
        };
        // Round up so encoding the start cannot shorten the ceiling.
        // The timestamp saturates after more than 140 years.
        let now = now();
        let elapsed = now
            .saturating_duration_since(self.started)
            .as_nanos()
            .div_ceil(1_000);
        let micros = u64::try_from(elapsed)
            .unwrap_or(u64::MAX)
            .min(u64::MAX >> CLOCK_SHIFT);
        let word = (micros << CLOCK_SHIFT) | (index as u64 + 1);
        self.transition(now, Transition::Enter(word));
    }

    fn leave_phase(&self) {
        self.transition(Instant::now(), Transition::Leave);
    }

    // Only the foreground changes phases. A worker racing the boundary can
    // publish a stop, which pins the outgoing clock even after scope exit.
    fn transition(&self, now: Instant, change: Transition) {
        let mut state = self.clock.load(Ordering::Acquire);
        loop {
            if state & VERDICT_SEALED != 0 {
                return;
            }
            let expiry = if state & STOP_MASK == 0 {
                self.expiry_flag(state, now)
            } else {
                0
            };
            let outgoing = state | expiry;
            let stopped = outgoing & STOP_MASK != 0;
            let updated = match change {
                Transition::Enter(_) if stopped => outgoing,
                Transition::Enter(word) => word,
                Transition::Leave if stopped => outgoing | PHASE_CLOSED,
                Transition::Leave => 0,
                Transition::Seal => outgoing | VERDICT_SEALED,
            };
            match self
                .clock
                .compare_exchange(state, updated, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if expiry != 0
                        && let Some(worker) = self.worker.get()
                    {
                        worker.unpark();
                    }
                    return;
                }
                Err(actual) => state = actual,
            }
        }
    }

    fn watchdog_deadline(&self, state: u64) -> Option<WatchdogDeadline> {
        if state & RUN_EXPIRED != 0 {
            return self.limit.map(|limit| WatchdogDeadline {
                phase: None,
                at: self.started + limit,
            });
        }
        if state & PHASE_EXPIRED == 0 {
            return None;
        }
        self.decode_clock(state).map(|clock| WatchdogDeadline {
            phase: Some(clock.phase),
            at: clock.deadline(),
        })
    }

    pub(in crate::check_cmd) fn fired(&self) -> Option<WatchdogDeadline> {
        self.watchdog_deadline(self.clock.load(Ordering::Acquire))
    }

    /// Close the run's journal; whether the watchdog's stop marker went
    /// unconfirmed, which reconciliation reports.
    pub(in crate::check_cmd) fn close_journal(&self, console: &ConsoleSession) -> bool {
        self.journal.close(console, || self.fired().is_some())
    }

    pub(in crate::check_cmd) fn seal_check_verdict(
        &self,
        console: &ConsoleSession,
        now: Instant,
    ) -> Option<WatchdogDeadline> {
        let deadline = self.seal_verdict(now);
        if deadline.is_some() {
            self.journal.write_watchdog_marker(console);
        }
        deadline
    }

    pub(in crate::check_cmd) fn seal_verdict(&self, now: Instant) -> Option<WatchdogDeadline> {
        // An expiry already published wins and keeps its unwind backstop.
        // Check the deadline here as well in case the worker is between polls.
        // Once sealed, the result can be exposed to readers of either stream.
        self.transition(now, Transition::Seal);
        self.fired()
    }

    fn expiry_flag(&self, state: u64, now: Instant) -> u64 {
        if self.limit.is_some_and(|limit| now >= self.started + limit) {
            RUN_EXPIRED
        } else if self
            .decode_clock(state)
            .is_some_and(|clock| now >= clock.deadline())
        {
            PHASE_EXPIRED
        } else {
            0
        }
    }

    fn poll_deadline(&self, now: Instant) -> Option<WatchdogDeadline> {
        let mut state = self.clock.load(Ordering::Acquire);
        loop {
            if state & STOP_MASK != 0 {
                return self.watchdog_deadline(state);
            }
            if state & VERDICT_SEALED != 0 {
                return None;
            }
            let flag = self.expiry_flag(state, now);
            if flag == 0 {
                return None;
            }
            let expired = state | flag;
            match self
                .clock
                .compare_exchange(state, expired, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return self.watchdog_deadline(expired),
                Err(updated) => state = updated,
            }
        }
    }
}

/// Closes the live clock and holder activity on every exit from a phase.
struct PhaseGuard<'a> {
    run: &'a CheckRun,
    _activity: crate::lockfile::activity::Activity,
}

impl Drop for PhaseGuard<'_> {
    fn drop(&mut self) {
        self.run.leave_phase();
    }
}

/// Close the active run's journal and pass its marker result to
/// reconciliation.
pub(crate) fn close_run_journal(console: &ConsoleSession) -> bool {
    active_check_run().is_some_and(|run| run.close_journal(console))
}

/// A placement guess is disclosed once per sweep in a watched command.
pub(crate) fn first_rustdoc_guess_notice(label: &str) -> bool {
    active_check_run().is_none_or(|run| run.first_notice("placement guess", label))
}

/// An inexact cfg reading of a sweep's rustflags is disclosed once per sweep
/// in a watched command, apart from the placement guess.
pub(crate) fn first_cfg_reading_notice(label: &str) -> bool {
    active_check_run().is_none_or(|run| run.first_notice("cfg reading", label))
}

/// Start a fresh window for the commands that borrow check's ceilings
/// without its grouped phase report.
pub(crate) fn enter_phase(phase: Phase) {
    if let Some(run) = active_check_run() {
        run.enter_phase(phase);
    }
}

/// The phase in flight for Cargo failure attribution.
pub(crate) fn current_phase() -> Option<Phase> {
    Some(active_check_run()?.phase_clock()?.phase)
}

/// How long the phase in flight has been running. Zero outside a phase.
pub(crate) fn phase_elapsed() -> Duration {
    active_check_run()
        .and_then(|run| run.phase_clock())
        .map(|clock| clock.started.elapsed())
        .unwrap_or_default()
}

/// How much of the phase in flight's ceiling is left. Foreground script
/// checks reserve time within this ceiling.
pub(crate) fn phase_time_left() -> Option<Duration> {
    let clock = active_check_run()?.phase_clock()?;
    Some(clock.time_left(Instant::now()))
}

pub(super) fn wait_for_check_deadline(
    run: &CheckRun,
    timing: &impl WatchdogTiming,
) -> Option<WatchdogDeadline> {
    loop {
        // Drop can follow a foreground expiry before the worker's next poll.
        // A published stop still belongs to this worker.
        if run.disarm.load(Ordering::Acquire) {
            return run.fired();
        }
        if let Some(deadline) = run.poll_deadline(timing.now()) {
            return Some(deadline);
        }
        if run.clock.load(Ordering::Acquire) & (STOP_MASK | VERDICT_SEALED) == VERDICT_SEALED {
            return None;
        }
        // Drop unparks the worker so a normal join skips the wait.
        timing.park(CHECK_CLOCK_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::*;
    use super::super::spawn_watchdog_worker;
    use super::super::test_support::TEST_WAIT;
    use super::super::timing::manual::ManualTiming;
    use super::*;

    #[test]
    fn outgoing_clock_is_checked_between_polls() {
        let tick = Duration::from_nanos(1);
        for close in [true, false] {
            for offset in [Duration::ZERO, tick, tick * 2] {
                let run = CheckRun::new(None);
                run.enter_phase_with_clock(Phase::Prepare, || run.started);
                let at = run.phase_clock().expect("prepare").deadline();
                let now = at - tick + offset;
                if close {
                    run.transition(now, Transition::Leave);
                }
                run.enter_phase_with_clock(Phase::Test, || now);
                let expected = (now >= at).then_some(WatchdogDeadline {
                    phase: Some(Phase::Prepare),
                    at,
                });
                assert_eq!(run.fired(), expected);
                assert_eq!(run.seal_verdict(now), expected);
                assert_eq!(run.poll_deadline(now + Phase::Test.ceiling()), expected);
            }
        }
    }

    #[test]
    fn expiry_and_verdict_keep_their_order() {
        let first = CheckRun::new(None);
        first.enter_phase_with_clock(Phase::Gremlins, || first.started);
        let at = first.phase_clock().expect("phase in flight").deadline();
        let stop = WatchdogDeadline {
            phase: Some(Phase::Gremlins),
            at,
        };
        assert_eq!(first.poll_deadline(at), Some(stop));
        first.leave_phase();
        assert!(first.phase_clock().is_none());
        assert_eq!(first.seal_verdict(at), Some(stop));

        let limit = Duration::from_secs(1);
        let second = CheckRun::new(Some(limit));
        assert!(second.fired().is_none());
        assert!(second.phase_clock().is_none());
        second.enter_phase_with_clock(Phase::ScriptCheck, || second.started);
        assert_eq!(
            second.phase_clock().expect("phase in flight").phase,
            Phase::ScriptCheck
        );
        assert!(second.seal_verdict(second.started).is_none());
        second.leave_phase();
        assert!(second.poll_deadline(second.started + limit).is_none());

        let third = CheckRun::new(Some(limit));
        let at = third.started + limit;
        let stop = WatchdogDeadline { phase: None, at };
        assert_eq!(third.seal_verdict(at), Some(stop));
        assert_eq!(third.poll_deadline(at), Some(stop));
    }

    #[test]
    fn late_check_deadlines_are_replayed_from_the_sealed_run() {
        let console = &crate::output::ConsoleSession::new();
        let limit = Duration::from_secs(1);
        // Coverage includes replay. The unlabelled case covers replay with
        // coverage disabled, background join, timings and final status I/O.
        for (index, phase) in [
            Some(Phase::Coverage),
            Some(Phase::ScriptCheck),
            Some(Phase::MemberCheck),
            Some(Phase::FixtureLint),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            let run = CheckRun::new(phase.is_none().then_some(limit));
            let root = crate::test_scratch::SCRATCH.dir("watchdog", &format!("late_{index}"));
            let plan = AccountingPlan {
                run_id: new_run_id(console),
                ..AccountingPlan::default()
            };
            let paths = run
                .journal
                .open(console, &root, &plan)
                .expect("open journal");
            assert!(!run.close_journal(console));
            let (_, closed, errors) = read_journal(&paths.journal);
            assert!(closed && errors.is_empty(), "{errors:?}");

            let at = if let Some(phase) = phase {
                run.enter_phase_with_clock(phase, || run.started);
                let at = run.phase_clock().expect("phase in flight").deadline();
                assert_eq!(
                    run.poll_deadline(at),
                    Some(WatchdogDeadline {
                        phase: Some(phase),
                        at
                    })
                );
                run.journal.write_watchdog_marker(console);
                run.leave_phase();
                at
            } else {
                // The foreground can discover expiry before the worker does.
                run.started + limit
            };
            assert_eq!(
                run.seal_check_verdict(console, at),
                Some(WatchdogDeadline { phase, at })
            );
            assert_eq!(
                std::fs::read(paths.journal.with_file_name("watchdog.stop")).expect("marker"),
                b"1"
            );
            let (records, closed, errors) = read_journal(&paths.journal);
            assert!(closed && errors.is_empty(), "{errors:?}");
            assert_eq!(records.iter().filter(|record| matches!(
                record,
                JournalRecord::Terminated(t)
                    if t.scope == TerminationScope::Run && t.cause == TerminationCause::PhaseDeadline
            )).count(), 1, "{records:?}");
        }
    }

    /// The watchdog's append can record why the run stopped while an ordinary
    /// writer holds the journal mutex.
    #[test]
    fn watchdog_records_its_deadline_without_the_journal_lock() {
        let console = &crate::output::ConsoleSession::new();
        let run = Arc::new(CheckRun::new(None));
        let root = crate::test_scratch::SCRATCH.dir("watchdog", "firing_journal");
        let unit = BinaryUnit::of(&test_binary_for_tests("core", "lib", "core"));
        let pair = PairId {
            shape: "s".into(),
            resolution: Resolution::Combined,
            unit,
            test: "queued".into(),
        };
        let plan = AccountingPlan {
            run_id: new_run_id(console),
            complete: true,
            lanes: vec![LaneRecord {
                inventory: Inventory::Prepared {
                    executions: vec![pair],
                    ignored_selected: Vec::new(),
                    outside_claim: Vec::new(),
                    artifacts: Vec::new(),
                    unlisted: Vec::new(),
                },
                ..LaneRecord::empty(
                    LaneIdx::new(0),
                    "lane".into(),
                    LaneKind::Parallel,
                    "s".into(),
                )
            }],
            ..AccountingPlan::default()
        };
        let paths = run
            .journal
            .open(console, &root, &plan)
            .expect("open the journal");

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let writer_run = Arc::clone(&run);
        let wedged = std::thread::spawn(move || {
            writer_run.journal.with_writer_locked(|| {
                locked_tx.send(()).expect("signal");
                release_rx.recv().ok();
            });
        });
        locked_rx.recv().expect("the wedged thread holds the lock");
        let (written, completed) = std::sync::mpsc::channel();
        let journal_run = Arc::clone(&run);
        let journal_console = console.clone();
        let append = spawn_watchdog_worker("check-watchdog-journal", move || {
            journal_run.journal.write_watchdog_marker(&journal_console);
            written.send(()).ok();
        });
        let result = completed.recv_timeout(TEST_WAIT);
        release_tx.send(()).expect("release");
        wedged.join().expect("wedged thread");
        append
            .expect("append worker started")
            .join()
            .expect("append worker");
        let (records, closed, errors) = read_journal(&paths.journal);
        run.close_journal(console);
        result.expect("append completed while the journal mutex was held");
        assert!(!closed);
        let r = reconcile(&plan, &records, closed, errors);
        assert!(
            records.iter().any(|rec| matches!(
                rec,
                JournalRecord::Terminated(t)
                    if t.scope == TerminationScope::Run && t.cause == TerminationCause::PhaseDeadline
            )),
            "the firing is on the record: {records:?}"
        );
        let queued = r
            .accounted
            .iter()
            .find(|a| a.id.pair.test == "queued")
            .expect("planned");
        assert_eq!(
            (queued.outcome, queued.detail),
            (Outcome::Unobserved, Some(Detail::PhaseDeadline))
        );
    }

    #[test]
    fn watchdog_polls_the_injected_clock_to_expiry() {
        let (waited, waits) = std::sync::mpsc::channel();
        let started = Instant::now();
        let timing = ManualTiming {
            now: std::cell::Cell::new(started),
            read_step: Duration::ZERO,
            waited,
        };
        let limit = CHECK_CLOCK_POLL * 2;
        let run = CheckRun::new_at(Some(limit), started);
        assert_eq!(
            wait_for_check_deadline(&run, &timing),
            Some(WatchdogDeadline {
                phase: None,
                at: started + limit
            })
        );
        assert_eq!(waits.try_iter().collect::<Vec<_>>(), [CHECK_CLOCK_POLL; 2]);
    }

    #[test]
    fn phase_time_left_counts_down_from_the_ceiling() {
        let ceiling = Phase::ScriptCheck.ceiling();
        let started = Instant::now();
        let clock = PhaseClock {
            phase: Phase::ScriptCheck,
            started,
        };
        assert_eq!(clock.time_left(started), ceiling);
        assert_eq!(clock.time_left(started + ceiling / 2), ceiling / 2);
        assert_eq!(
            clock.time_left(started + ceiling + Duration::from_secs(1)),
            Duration::ZERO
        );
    }
}
