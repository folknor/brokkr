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
//! [`CheckRun`] is also the per-run context the rest of the command reaches
//! through [`active_check_run`]: the phase clock, the run journal, the grouped
//! report state and the once-per-sweep notices. Its state changes only through
//! its own operations, so the single atomic ordering of phase changes, expiry
//! and verdict sealing stays in this file.

use std::path::Path;

use super::accounting::{AccountingPaths, AccountingPlan, JournalRecord, RunJournal};
use super::phase_type::Phase;
use super::report::ReportState;
use super::runtime_budget;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};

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

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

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

// Keep channel wakeups and the disarm unpark in production. Tests can advance
// the monotonic clock and expire either type of wait without sleeping.
trait WatchdogTiming: Clone + Send + 'static {
    fn now(&self) -> Instant;
    fn park(&self, wait: Duration);
    fn receive<T>(&self, receiver: &Receiver<T>, wait: Duration) -> Result<T, RecvTimeoutError>;

    fn remaining(&self, started: Instant, budget: Duration) -> Duration {
        budget.saturating_sub(self.now().saturating_duration_since(started))
    }
}

#[derive(Clone, Copy)]
struct SystemWatchdogTiming;

impl WatchdogTiming for SystemWatchdogTiming {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn park(&self, wait: Duration) {
        std::thread::park_timeout(wait);
    }

    fn receive<T>(&self, receiver: &Receiver<T>, wait: Duration) -> Result<T, RecvTimeoutError> {
        receiver.recv_timeout(wait)
    }
}

/// The clock that expired, captured before the run can advance to another phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WatchdogDeadline {
    /// None for the whole-run ceiling.
    pub(super) phase: Option<Phase>,
    pub(super) at: Instant,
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

pub(super) struct CheckRun {
    started: Instant,
    limit: Option<Duration>,
    clock: AtomicU64,
    worker: std::sync::OnceLock<std::thread::Thread>,
    disarm: AtomicBool,
    journal: RunJournal,
    report: ReportState,
    /// Once-per-sweep notices already given, by notice kind and sweep label.
    /// A poisoned set recovers its contents: a repeated notice is noise, not
    /// a wrong answer.
    notices: Mutex<std::collections::HashSet<(&'static str, String)>>,
}

// Deep launch and reporting callers use a weak lookup for the CLI's one
// active command. The watchdog owns an Arc and never takes this lookup lock.
static ACTIVE_CHECK_RUN: Mutex<Weak<CheckRun>> = Mutex::new(Weak::new());

pub(super) fn active_check_run() -> Option<Arc<CheckRun>> {
    ACTIVE_CHECK_RUN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .upgrade()
}

impl CheckRun {
    #[cfg(test)]
    pub(super) fn new(limit: Option<Duration>) -> Self {
        Self::new_at(limit, Instant::now())
    }

    fn new_at(limit: Option<Duration>, started: Instant) -> Self {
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
    pub(super) fn report(&self) -> &ReportState {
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
    pub(super) fn open_journal(
        &self,
        console: &ConsoleSession,
        state_root: &Path,
        plan: &AccountingPlan,
    ) -> Result<AccountingPaths, DevError> {
        self.journal.open(console, state_root, plan)
    }

    /// Append one record to the run's journal; whether it was written.
    pub(super) fn append_journal(&self, record: &JournalRecord) -> bool {
        self.journal.append(record)
    }

    /// The run's journal itself, for the journal's own tests.
    #[cfg(test)]
    pub(super) fn journal(&self) -> &RunJournal {
        &self.journal
    }

    /// Run `work` as `phase`: its runtime-budget timer, the phase clock and
    /// the lock holder's activity, in that order, all closed on every exit.
    pub(super) fn in_phase<T, E>(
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

    pub(super) fn fired(&self) -> Option<WatchdogDeadline> {
        self.watchdog_deadline(self.clock.load(Ordering::Acquire))
    }

    /// Close the run's journal; whether the watchdog's stop marker went
    /// unconfirmed, which reconciliation reports.
    pub(super) fn close_journal(&self, console: &ConsoleSession) -> bool {
        self.journal.close(console, || self.fired().is_some())
    }

    pub(super) fn seal_check_verdict(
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

    pub(super) fn seal_verdict(&self, now: Instant) -> Option<WatchdogDeadline> {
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

    /// Join before reading the verdict when all timed work has finished.
    fn finish(&mut self) -> Option<WatchdogDeadline> {
        self.run.seal_verdict(Instant::now());
        self.run.disarm.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            t.join().ok();
        }
        self.run.fired()
    }
}

impl Drop for CheckWatchdog {
    fn drop(&mut self) {
        let _ = self.finish();
        let mut active = ACTIVE_CHECK_RUN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if std::ptr::eq(active.as_ptr(), Arc::as_ptr(&self.run)) {
            *active = Weak::new();
        }
    }
}

fn wait_for_check_deadline(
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

/// Start best-effort diagnostics and stop the run after publishing expiry.
fn fire(console: &ConsoleSession, why: String, run: &Arc<CheckRun>, timing: &impl WatchdogTiming) {
    let (unwind, finished) = std::sync::mpsc::channel();
    let started = timing.now();
    let backstop_timing = timing.clone();
    // The sweep discovers and verifies process identities via /proc.
    // A slow or stuck procfs read must not prevent the parent from exiting.
    // The hold's optional cgroup includes the parent and cannot replace the
    // sweep without also killing brokkr during cleanup.
    let exit_console = console.clone();
    let backstop = spawn_watchdog_worker("check-watchdog-backstop", move || {
        if !matches!(
            backstop_timing.receive(&finished, backstop_timing.remaining(started, UNWIND_GRACE)),
            Ok(UnwindResult::Complete)
        ) {
            backstop_exit(&exit_console, &backstop_timing);
        }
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
        backstop.join().ok();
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

fn spawn_watchdog_worker(
    name: &str,
    work: impl FnOnce() + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(work)
        .ok()
}

/// Collect a best-effort snapshot alongside shutdown. Killing can race this
/// scan, so some descendants or file-lock waits may already be gone.
fn collect_in_flight() -> String {
    let (rows, own_waits) = crate::process::inflight::subtree(std::process::id());
    render_in_flight(&rows, &own_waits)
}

fn render_in_flight(
    rows: &[crate::process::inflight::InFlight],
    own_waits: &[crate::process::inflight::LockWait],
) -> String {
    let mut out = if rows.is_empty() {
        "in flight during watchdog shutdown: no child process found".to_owned()
    } else {
        format!(
            "in flight during watchdog shutdown, {}:",
            output::count(rows.len(), "process")
        )
    };
    for wait in own_waits {
        out.push_str(&format!("\n  brokkr itself {}", render_wait(wait)));
    }
    for row in rows {
        // Bound each row's indentation even for a deliberately deep tree.
        let indent = "  ".repeat((row.depth + 1).min(16));
        let age = row
            .age_secs
            .map(|secs| {
                format!(
                    " {}",
                    output::format_duration(std::time::Duration::from_secs(secs))
                )
            })
            .unwrap_or_default();
        out.push_str(&format!("\n{indent}{}{age} {}", row.pid, row.command));
        for wait in &row.waits_on {
            out.push_str(&format!("\n{indent}  {}", render_wait(wait)));
        }
    }
    out
}

fn render_wait(wait: &crate::process::inflight::LockWait) -> String {
    let path = wait.path.as_deref().map_or_else(
        || "an unnamed file".to_owned(),
        |path| output::path(path).to_string(),
    );
    match &wait.blocker {
        Some(blocker) => {
            let role = if blocker.queued {
                "queued blocker"
            } else {
                "holder"
            };
            format!(
                "waits on a file lock on {path}, reported {role} PID {} ({})",
                blocker.pid, blocker.command
            )
        }
        None => format!("waits on a file lock on {path}"),
    }
}

/// Exit directly after a best-effort cleanup. The kernel releases the flock,
/// and lockfile readers fail closed on the stale record.
fn backstop_exit(console: &ConsoleSession, timing: &impl WatchdogTiming) -> ! {
    let ended_at = std::time::SystemTime::now();
    let ending = timing.now();
    let cleanup_timing = timing.clone();
    let notice_console = console.clone();
    let cleanup_console = console.clone();
    run_backstop_cleanup(
        console,
        BACKSTOP_CLEANUP_BUDGET,
        timing,
        move || {
            notice_console.error_forced(&format!(
                "watchdog shutdown did not finish within {}s; exiting {WATCHDOG_EXIT_CODE} directly",
                UNWIND_GRACE.as_secs(),
            ));
        },
        move || {
            crate::tree_policy::restore_active_hold(&cleanup_console);
            // History timing can block in procfs. Restore the hold first and
            // leave these reads inside the bounded cleanup worker.
            let delay = cleanup_timing.now().saturating_duration_since(ending);
            let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
            // The command history requires a numeric elapsed time.
            let elapsed_ms = process_age_ms()
                .unwrap_or_default()
                .saturating_sub(delay_ms);
            let raw_args = crate::startup::cli_argv()
                .and_then(|argv| argv.get(1..))
                .unwrap_or_default();
            crate::history_cmd::record_history(
                &cleanup_console,
                raw_args,
                ended_at,
                elapsed_ms,
                WATCHDOG_EXIT_CODE,
                None,
            );
        },
    );
    // SAFETY: _exit takes only the status code. It bypasses exit hooks and
    // stdio flushing, which could wait behind the same blocked writes.
    unsafe { libc::_exit(WATCHDOG_EXIT_CODE) }
}

fn run_backstop_cleanup(
    console: &ConsoleSession,
    budget: Duration,
    timing: &impl WatchdogTiming,
    notice: impl FnOnce() + Send + 'static,
    cleanup: impl FnOnce() + Send + 'static,
) {
    let started = timing.now();
    drop(spawn_watchdog_worker("check-watchdog-exit-notice", notice));
    let (done, finished) = std::sync::mpsc::channel();
    drop(spawn_watchdog_worker("check-watchdog-cleanup", move || {
        cleanup();
        done.send(()).ok();
    }));
    // Tree restoration and history may also block in filesystem I/O or
    // logging. Never join the worker on the timed exit path. A worker that
    // could not start, or did not finish, is said on a worker of its own, best
    // effort: the exit follows at once, and stderr may be what is blocked.
    if timing
        .receive(&finished, timing.remaining(started, budget))
        .is_err()
    {
        let console = console.clone();
        drop(spawn_watchdog_worker(
            "check-watchdog-cleanup-notice",
            move || {
                console.error_forced(
                    "watchdog cleanup did not finish; the next locked command in the tree \
                 recovers any tree edit left in place",
                );
            },
        ));
    }
}

/// How long this process has been running, from `/proc/self/stat`'s starttime
/// against `/proc/uptime` - the backstop's stand-in for `main`'s own clock,
/// which lives on the thread that did not unwind.
fn process_age_ms() -> Option<u64> {
    use crate::process;
    let ticks = process::ProcStat::read_self().ok()?.start();
    let start = process::ticks_duration(ticks.get(), process::clock_ticks_per_second()?);
    let age = process::uptime()?.saturating_sub(start);
    Some(u64::try_from(age.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod watchdog_tests {
    use super::super::*;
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

    const TEST_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    #[derive(Clone)]
    struct ManualTiming {
        now: std::cell::Cell<Instant>,
        read_step: Duration,
        waited: std::sync::mpsc::Sender<Duration>,
    }

    impl WatchdogTiming for ManualTiming {
        fn now(&self) -> Instant {
            let now = self.now.get();
            self.now.set(now + self.read_step);
            now
        }

        fn park(&self, wait: Duration) {
            self.waited.send(wait).expect("poll wait");
            self.now.set(self.now.get() + wait);
        }

        fn receive<T>(
            &self,
            _receiver: &Receiver<T>,
            wait: Duration,
        ) -> Result<T, RecvTimeoutError> {
            self.waited.send(wait).ok();
            Err(RecvTimeoutError::Timeout)
        }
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

    #[test]
    fn blocked_backstop_notice_and_cleanup_leave_exit_runnable() {
        let console = &crate::output::ConsoleSession::new();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_notice, notice) = blocked_watchdog_task(started_tx.clone(), "notice");
        let (release_cleanup, cleanup) = blocked_watchdog_task(started_tx, "cleanup");
        let (waited, waits) = std::sync::mpsc::channel();
        let setup = BACKSTOP_CLEANUP_BUDGET / 2;
        let (exiting, exit) = std::sync::mpsc::channel();
        let console = console.clone();
        let timer = std::thread::spawn(move || {
            let timing = ManualTiming {
                now: std::cell::Cell::new(Instant::now()),
                read_step: setup,
                waited,
            };
            run_backstop_cleanup(&console, BACKSTOP_CLEANUP_BUDGET, &timing, notice, cleanup);
            exiting.send(()).expect("exiting");
        });
        let mut started =
            [(); 2].map(|()| started_rx.recv_timeout(TEST_WAIT).expect("sink started"));
        started.sort_unstable();
        assert_eq!(started, ["cleanup", "notice"]);
        assert_eq!(
            waits.recv_timeout(TEST_WAIT).expect("cleanup wait"),
            BACKSTOP_CLEANUP_BUDGET - setup
        );
        exit.recv_timeout(TEST_WAIT).expect("ready to exit");
        drop((release_notice, release_cleanup));
        timer.join().expect("timer exits");
    }

    fn blocked_watchdog_task(
        started: std::sync::mpsc::Sender<&'static str>,
        name: &'static str,
    ) -> (std::sync::mpsc::Sender<()>, impl Fn() + Send + 'static) {
        let (release, blocked) = std::sync::mpsc::channel();
        (release, move || {
            started.send(name).ok();
            blocked.recv().ok();
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_age_is_plausible() {
        // This test binary has been running for less than a day; a wrong
        // field or unit (ticks read as seconds, say) overshoots that by
        // orders of magnitude.
        let age = process_age_ms();
        assert!(
            age.is_some_and(|age| age < 24 * 3600 * 1000),
            "age {age:?}ms"
        );
    }

    /// The report nests children under their parents and puts a lock wait
    /// under the process blocked on it, naming the file and the holder.
    #[test]
    fn in_flight_report_names_the_waiter_the_lock_and_its_holder() {
        use crate::process::inflight::{InFlight, LockBlocker, LockWait};
        let rows = vec![
            InFlight {
                depth: 0,
                pid: 10,
                age_secs: Some(120),
                command: "cargo metadata --no-deps".into(),
                waits_on: vec![LockWait {
                    path: Some("/c/.package-cache".into()),
                    blocker: Some(LockBlocker {
                        pid: 20,
                        command: "cargo miri test".into(),
                        queued: false,
                    }),
                }],
            },
            InFlight {
                depth: 0,
                pid: 11,
                age_secs: None,
                command: "sh -c cargo miri test".into(),
                waits_on: Vec::new(),
            },
            InFlight {
                depth: 1,
                pid: 20,
                age_secs: Some(119),
                command: "cargo miri test".into(),
                waits_on: Vec::new(),
            },
        ];
        let text = render_in_flight(&rows, &[]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "in flight during watchdog shutdown, 3 processes:");
        assert!(
            lines[1].starts_with("  10 ") && lines[1].ends_with(" cargo metadata --no-deps"),
            "{text}"
        );
        assert_eq!(
            lines[2],
            "    waits on a file lock on /c/.package-cache, reported holder PID 20 (cargo miri test)"
        );
        assert_eq!(lines[3], "  11 sh -c cargo miri test");
        assert!(lines[4].starts_with("    20 "), "{text}");
        assert_eq!(
            render_in_flight(&[], &[]),
            "in flight during watchdog shutdown: no child process found"
        );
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
