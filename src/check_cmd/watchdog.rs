// The time ceilings on `brokkr check`, `brokkr test` and `brokkr clippy`: one on
// the whole run (check only), one per phase.
//
// Every child `check` spawns already has a per-invocation deadline (the
// 20s hung-test watchdog, the captured runner's deadline), but nothing
// bounded a phase or the run as a whole: a clippy invocation that never
// returns (observed: 1h15m on `clippy threaded/default`), a linker that
// hangs, or a test binary that keeps forking could hold the global lock for
// hours. These are the outer bounds - clocks armed after the lock is taken,
// and a forceful `brokkr kill --hard` equivalent for the run's processes when
// one fires.
//
// Forceful towards the processes, cooperative towards brokkr. The cooperative
// kill (`SigtermGuard` + `Interrupted`) depends on whichever runner is
// currently polling the flag, and a run that has overrun by this much is
// exactly the one whose runner may not be polling - so the watchdog SIGKILLs
// every descendant of brokkr found in `/proc` itself (children of `check` are
// spawned into their own process groups, so a group signal at brokkr's PG
// would miss them, and not all of them are published to the lockfile), each
// identity-checked against its starttime.
//
// The watchdog raises the shutdown flag and keeps the subtree dead while
// the main thread unwinds through its normal exit path, which exits 124.
// Journal, report and console I/O run on workers. If unwind or diagnostic
// writes stall past [`UNWIND_GRACE`], the backstop gives tree restoration and
// history a bounded cleanup window, then exits directly.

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

/// The clock that expired, captured before the run can advance to another phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchdogDeadline {
    Run,
    Phase(Phase),
}

static WATCHDOG_FIRED: std::sync::Mutex<Option<WatchdogDeadline>> = std::sync::Mutex::new(None);
static WATCHDOG_FIRED_POISON_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Why the watchdog fired, if it has. A command that armed one checks this
/// on its way out and exits [`WATCHDOG_EXIT_CODE`] when it is set, whatever
/// error the kill surfaced as.
pub(crate) fn watchdog_fired() -> Option<WatchdogDeadline> {
    match WATCHDOG_FIRED.lock() {
        Ok(fired) => *fired,
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            let fired = *guard;
            WATCHDOG_FIRED.clear_poison();
            // The deadline publisher must never wait behind this warning.
            drop(guard);
            if !WATCHDOG_FIRED_POISON_REPORTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                crate::output::warn_forced(
                    "watchdog result mutex was poisoned; recovered its recorded result",
                );
            }
            fired
        }
    }
}

/// Mark `phase` as the phase in flight for foreground errors and restart its
/// clock. A watchdog verdict uses the clock recorded at expiry.
pub(crate) fn begin_phase(failing_phase: &mut Option<Phase>, phase: Phase) {
    begin_phase_with(failing_phase, phase, enter_phase);
    output::detail(&format!("phase {}: started", phase.as_str()));
    // The phase in flight as a holder activity: one per thread, replaced by
    // the next phase, so `brokkr lock` shows "phase test (3m)" with the
    // lane's status narration beneath it. The previous phase closes first,
    // so the new one is not opened as its child.
    PHASE_ACTIVITY.with(|slot| {
        drop(slot.borrow_mut().take());
        *slot.borrow_mut() = Some(crate::lockfile::activity::Activity::begin(format!(
            "phase {}",
            phase.as_str()
        )));
    });
    output::status(phase.as_str());
}

thread_local! {
    /// The open activity for the phase in flight on this thread.
    static PHASE_ACTIVITY: std::cell::RefCell<Option<crate::lockfile::activity::Activity>> =
        const { std::cell::RefCell::new(None) };
}

/// The two bookkeeping updates with an injected clock entry for unit tests.
fn begin_phase_with(failing_phase: &mut Option<Phase>, phase: Phase, enter: impl FnOnce(Phase)) {
    *failing_phase = Some(phase);
    enter(phase);
}

/// Restart the phase clock for `phase` alone - for the commands that borrow
/// check's ceilings without its summary (`brokkr test`, `brokkr clippy`).
pub(crate) fn enter_phase(phase: Phase) {
    crate::cargo_env::enter_phase(phase);
}

/// The phase in flight, if any: the phase a cargo launch inside it names on
/// its spawn profile, so a `[cargo_env]` failure is attributed to it.
pub(crate) fn current_phase() -> Option<Phase> {
    crate::cargo_env::current_phase()
}

/// How long the phase in flight has been running - the wall time its grouped
/// green line reports. Zero outside a phase.
pub(crate) fn phase_elapsed() -> std::time::Duration {
    crate::cargo_env::phase_clock()
        .map(|(_, since)| since.elapsed())
        .unwrap_or_default()
}

/// How much of the phase in flight's ceiling is left, or `None` outside a
/// phase. What a child with its own deadline inside the phase (a script check)
/// should stay under, so its overrun fails that child rather than firing the
/// watchdog on the whole run.
pub(crate) fn phase_time_left() -> Option<std::time::Duration> {
    phase_time_left_at(crate::cargo_env::phase_clock())
}

/// [`phase_time_left`] over a given clock reading.
fn phase_time_left_at(
    clock: Option<(Phase, std::time::Instant)>,
) -> Option<std::time::Duration> {
    clock.map(|(phase, since)| crate::test_runner::ceilings::phase_ceiling(phase).saturating_sub(since.elapsed()))
}

/// Arms the ceilings; dropping it disarms. Hold it for the whole command.
pub(crate) struct CheckWatchdog {
    disarm: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CheckWatchdog {
    /// `check`'s ceilings: `limit` on the whole run, plus the phase clock.
    pub(crate) fn arm(limit: std::time::Duration) -> Result<Self, crate::error::DevError> {
        Self::arm_for("check", Some(limit))
    }

    /// Ceilings for `command`: an optional whole-run `limit`, plus the phase
    /// clock (which does nothing until a phase is entered). `brokkr test` arms
    /// no whole-run limit - a `-N` repeat run is bounded per iteration, not in
    /// total. Returns an error before command work begins if the watchdog
    /// thread cannot be started; these commands never run without their
    /// configured phase ceilings.
    pub(crate) fn arm_for(
        command: &'static str,
        limit: Option<std::time::Duration>,
    ) -> Result<Self, crate::error::DevError> {
        let disarm = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&disarm);
        let started = std::time::Instant::now();
        let thread = std::thread::Builder::new()
            .name("check-watchdog".into())
            .spawn(move || {
                // Parked rather than slept, so a disarm (which unparks) releases
                // the thread at once and the drop's join costs nothing.
                loop {
                    if flag.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    if let Some(limit) = limit
                        && started.elapsed() >= limit
                    {
                        fire(
                            WatchdogDeadline::Run,
                            format!(
                                "{command} exceeded its {} whole-run ceiling",
                                crate::output::format_duration(limit),
                            ),
                            &flag,
                        );
                        return;
                    }
                    let overrun = crate::cargo_env::phase_clock().and_then(|(phase, since)| {
                        let ceiling = crate::test_runner::ceilings::phase_ceiling(phase);
                        (since.elapsed() >= ceiling).then_some((phase, ceiling))
                    });
                    if let Some((phase, ceiling)) = overrun {
                        fire(
                            WatchdogDeadline::Phase(phase),
                            format!(
                                "{command}'s {} phase exceeded its {} ceiling",
                                phase.as_str(),
                                crate::output::format_duration(ceiling),
                            ),
                            &flag,
                        );
                        return;
                    }
                    std::thread::park_timeout(std::time::Duration::from_secs(1));
                }
            })
            .map_err(|error| crate::error::DevError::Spawn {
                program: format!("{command} time-limit watchdog thread"),
                error,
            })?;
        Ok(Self {
            disarm,
            thread: Some(thread),
        })
    }
}

impl Drop for CheckWatchdog {
    fn drop(&mut self) {
        self.disarm.store(true, std::sync::atomic::Ordering::SeqCst);
        crate::cargo_env::clear_phase();
        // Wait for the timed kill loop before later work (history's `git`,
        // say) spawns a process it would otherwise SIGKILL.
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            t.join().ok();
        }
    }
}

/// Publish the expired clock, start best-effort diagnostics, and stop the run.
fn fire(deadline: WatchdogDeadline, why: String, disarm: &std::sync::atomic::AtomicBool) {
    *WATCHDOG_FIRED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(deadline);
    let (unwind, finished) = std::sync::mpsc::channel();
    let started = std::time::Instant::now();
    // The sweep discovers and verifies process identities via /proc.
    // A slow or stuck procfs read must not prevent the parent from exiting.
    // The hold's optional cgroup includes the parent and cannot replace the
    // sweep without also killing brokkr during cleanup.
    let backstop = spawn_watchdog_worker("check-watchdog-backstop", move || {
        if !matches!(
            finished.recv_timeout(UNWIND_GRACE.saturating_sub(started.elapsed())),
            Ok(UnwindResult::Complete)
        ) {
            backstop_exit();
        }
    });
    let diagnostics = WatchdogDiagnostics::start(
        why,
        journal_watchdog_fired,
        collect_in_flight,
        output::error_forced,
    );
    if let Some(backstop) = backstop {
        if fire_with(disarm, UNWIND_GRACE, &diagnostics, &FireEffects {
            backstop: &|| {
                unwind.send(UnwindResult::Expired).ok();
            },
            ..FireEffects::REAL
        }) {
            unwind.send(UnwindResult::Complete).ok();
        }
        backstop.join().ok();
    } else {
        // Fall back to the timer on this thread if a worker cannot start.
        fire_with(disarm, UNWIND_GRACE, &diagnostics, &FireEffects::REAL);
    }
}

enum UnwindResult {
    Complete,
    Expired,
}

/// The process-wide effects of the timer path, injectable in tests.
struct FireEffects<'a> {
    shutdown: &'a dyn Fn(),
    kill: &'a dyn Fn() -> usize,
    backstop: &'a dyn Fn(),
}

impl FireEffects<'static> {
    const REAL: Self = Self {
        shutdown: &crate::shutdown::request_shutdown,
        kill: &|| crate::shutdown::kill_descendants(std::process::id()),
        backstop: &|| {
            backstop_exit();
        },
    };
}

fn fire_with(
    disarm: &std::sync::atomic::AtomicBool,
    unwind_grace: std::time::Duration,
    diagnostics: &WatchdogDiagnostics,
    fx: &FireEffects<'_>,
) -> bool {
    let grace = std::time::Instant::now();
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
        if grace.elapsed() >= unwind_grace {
            break;
        }
        // Catch processes started by runners that have yet to observe shutdown.
        (fx.kill)();
        let remaining = unwind_grace.saturating_sub(grace.elapsed());
        std::thread::park_timeout(remaining.min(std::time::Duration::from_millis(100)));
    }
    (fx.backstop)();
    false
}

/// How long the console worker waits for the separate process report.
const REPORT_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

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
            emit(&format!("{why} - stopping the run and signalling its live descendants"));
            match report_rx.recv_timeout(REPORT_BUDGET) {
                Ok(report) => emit(&report),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => emit(&format!(
                    "the processes in flight could not be listed within {}s",
                    REPORT_BUDGET.as_secs()
                )),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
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
    std::thread::Builder::new().name(name.into()).spawn(work).ok()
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
        format!("in flight during watchdog shutdown, {}:", output::count(rows.len(), "process"))
    };
    for wait in own_waits {
        out.push_str(&format!("\n  brokkr itself {}", render_wait(wait)));
    }
    for row in rows {
        // Bound each row's indentation even for a deliberately deep tree.
        let indent = "  ".repeat((row.depth + 1).min(16));
        let age = row
            .age_secs
            .map(|secs| format!(" {}", output::format_duration(std::time::Duration::from_secs(secs))))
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
            let role = if blocker.queued { "queued blocker" } else { "holder" };
            format!(
                "waits on a file lock on {path}, reported {role} PID {} ({})",
                blocker.pid, blocker.command
            )
        }
        None => format!("waits on a file lock on {path}"),
    }
}

/// The backstop gives tree restoration and history a shared cleanup window.
const BACKSTOP_CLEANUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Exit directly after a best-effort cleanup. The kernel releases the flock,
/// and lockfile readers fail closed on the stale record.
fn backstop_exit() -> ! {
    let ended_at = std::time::SystemTime::now();
    let elapsed_ms = process_age_ms();
    run_backstop_cleanup(
        BACKSTOP_CLEANUP_BUDGET,
        || {
            output::error_forced(&format!(
                "watchdog shutdown did not finish within {}s; exiting {WATCHDOG_EXIT_CODE} directly",
                UNWIND_GRACE.as_secs(),
            ));
        },
        move || {
            crate::tree_policy::restore_active_hold();
            let raw_args: Vec<String> = std::env::args().skip(1).collect();
            crate::history_cmd::record_history(
                &raw_args,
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
    budget: std::time::Duration,
    notice: impl FnOnce() + Send + 'static,
    cleanup: impl FnOnce() + Send + 'static,
) {
    let started = std::time::Instant::now();
    drop(spawn_watchdog_worker("check-watchdog-exit-notice", notice));
    let (done, finished) = std::sync::mpsc::channel();
    drop(spawn_watchdog_worker("check-watchdog-cleanup", move || {
        cleanup();
        done.send(()).ok();
    }));
    // Tree restoration and history may also block in filesystem I/O or
    // logging. Never join the worker on the timed exit path.
    finished.recv_timeout(budget.saturating_sub(started.elapsed())).ok();
}

/// How long this process has been running, from `/proc/self/stat`'s starttime
/// against `/proc/uptime` - the backstop's stand-in for `main`'s own clock,
/// which lives on the thread that did not unwind. Zero when unreadable.
// Float seconds to whole milliseconds: the value is clamped non-negative and a
// process age is nowhere near u64's range, so neither cast can bite.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn process_age_ms() -> u64 {
    let ticks = crate::process::ProcStat::read_self()
        .ok()
        .map(|stat| stat.start().get() as f64);
    let uptime = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|u| u.parse::<f64>().ok()));
    // SAFETY: sysconf takes no pointers.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    match (ticks, uptime) {
        (Some(ticks), Some(uptime)) if hz > 0 => {
            let started = ticks / hz as f64;
            ((uptime - started).max(0.0) * 1000.0) as u64
        }
        _ => 0,
    }
}

#[cfg(test)]
mod watchdog_tests {
    use super::*;

    #[test]
    fn every_phase_uses_the_shared_ceilings_table() {
        for phase in Phase::ALL {
            assert_eq!(phase.ceiling(), crate::test_runner::ceilings::phase_ceiling(phase));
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
    fn begin_phase_sets_both_bookkeepings() {
        let mut failing = None;
        let mut entered = None;
        begin_phase_with(&mut failing, Phase::Gremlins, |phase| entered = Some(phase));
        assert_eq!(failing, Some(Phase::Gremlins));
        assert_eq!(entered, failing);
    }

    /// The watchdog's append can record why the run stopped while an ordinary
    /// writer holds the journal mutex.
    #[test]
    fn watchdog_records_its_deadline_without_the_journal_lock() {
        let _journal = JOURNAL_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = crate::test_scratch::scratch("watchdog", "firing_journal");
        let unit = BinaryUnit::of(&test_binary_for_tests("core", "lib", "core"));
        let pair = PairId { shape: "s".into(), resolution: Resolution::Combined, unit, test: "queued".into() };
        let plan = AccountingPlan {
            run_id: new_run_id(),
            complete: true,
            // A lane index no other test's tap uses: the journal is process-wide,
            // and a concurrently running test's records may land in it too.
            lanes: vec![LaneRecord {
                inventory: Inventory::Prepared {
                    executions: vec![pair],
                    ignored_selected: Vec::new(),
                    outside_claim: Vec::new(),
                    artifacts: Vec::new(),
                    unlisted: Vec::new(),
                },
                ..LaneRecord::empty(LaneIdx::new(7_777), "lane".into(), LaneKind::Parallel, "s".into())
            }],
            ..AccountingPlan::default()
        };
        let paths = accounting_open(&root, &plan).expect("open the journal");

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let wedged = std::thread::spawn(move || {
            with_journal_locked(|| {
                locked_tx.send(()).expect("signal");
                release_rx.recv().ok();
            });
        });
        locked_rx.recv().expect("the wedged thread holds the lock");
        let (written, completed) = std::sync::mpsc::channel();
        let append = spawn_watchdog_worker("check-watchdog-journal", move || {
            journal_watchdog_fired();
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
        journal_close();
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
        let queued = r.accounted.iter().find(|a| a.id.pair.test == "queued").expect("planned");
        assert_eq!((queued.outcome, queued.detail), (Outcome::Unobserved, Some(Detail::PhaseDeadline)));
    }

    const TEST_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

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
            );
            // Model Drop already waiting in join. Pending output must keep
            // the backstop armed even when the foreground has disarmed.
            fire_with(
                &std::sync::atomic::AtomicBool::new(true),
                std::time::Duration::ZERO,
                &diagnostics,
                &FireEffects {
                    shutdown: &|| control_tx.send("shutdown").expect("send shutdown"),
                    kill: &|| {
                        control_tx.send("kill").expect("send kill");
                        1
                    },
                    backstop: &|| control_tx.send("backstop").expect("send backstop"),
                },
            );
        });
        let mut started = [(); 3].map(|()| started_rx.recv_timeout(TEST_WAIT).expect("sink started"));
        started.sort_unstable();
        assert_eq!(started, ["journal", "output", "report"]);
        for event in ["shutdown", "kill", "kill", "backstop"] {
            assert_eq!(
                control_rx.recv_timeout(TEST_WAIT).expect("timer progressed"),
                event
            );
        }
        drop((release_journal, release_report, release_output));
        timer.join().expect("timer exits");
    }

    #[test]
    fn blocked_backstop_notice_and_cleanup_leave_exit_runnable() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_notice, notice) = blocked_watchdog_task(started_tx.clone(), "notice");
        let (release_cleanup, cleanup) = blocked_watchdog_task(started_tx, "cleanup");
        let (exiting, exit) = std::sync::mpsc::channel();
        let timer = std::thread::spawn(move || {
            run_backstop_cleanup(std::time::Duration::ZERO, notice, cleanup);
            exiting.send(()).expect("exiting");
        });
        let mut started = [(); 2].map(|()| started_rx.recv_timeout(TEST_WAIT).expect("sink started"));
        started.sort_unstable();
        assert_eq!(started, ["cleanup", "notice"]);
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
        assert!(age < 24 * 3600 * 1000, "age {age}ms");
    }

    /// The report nests children under their parents and puts a lock wait
    /// under the process blocked on it, naming the file and the holder.
    #[test]
    fn in_flight_report_names_the_waiter_the_lock_and_its_holder() {
        use crate::process::inflight::{InFlight, LockBlocker, LockWait};
        let rows = vec![
            InFlight { depth: 0, pid: 10, age_secs: Some(120), command: "cargo metadata --no-deps".into(),
                waits_on: vec![LockWait {
                    path: Some("/c/.package-cache".into()),
                    blocker: Some(LockBlocker { pid: 20, command: "cargo miri test".into(), queued: false }),
                }] },
            InFlight { depth: 0, pid: 11, age_secs: None, command: "sh -c cargo miri test".into(), waits_on: Vec::new() },
            InFlight { depth: 1, pid: 20, age_secs: Some(119), command: "cargo miri test".into(), waits_on: Vec::new() },
        ];
        let text = render_in_flight(&rows, &[]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "in flight during watchdog shutdown, 3 processes:");
        assert!(lines[1].starts_with("  10 ") && lines[1].ends_with(" cargo metadata --no-deps"), "{text}");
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
        assert_eq!(phase_time_left_at(None), None);
        let fresh = phase_time_left_at(Some((Phase::ScriptCheck, std::time::Instant::now())))
            .expect("in flight");
        assert!(fresh <= ceiling && fresh > ceiling - std::time::Duration::from_secs(5));
        // A phase already past its ceiling has nothing left, not a wrapped value.
        if let Some(overdue) =
            std::time::Instant::now().checked_sub(ceiling + std::time::Duration::from_secs(1))
        {
            let spent = phase_time_left_at(Some((Phase::ScriptCheck, overdue))).expect("in flight");
            assert_eq!(spent, std::time::Duration::ZERO);
        }
    }
}
