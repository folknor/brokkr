//! The deadline model shared by direct, cargo, parallel, and shim lanes:
//! the typed `Expiry`, the timeout cause and its attribution, and the one
//! collect, stop, collect, kill sequence every watchdog enforces a verdict by.

use crate::output::ConsoleSession;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::evidence::{self, LIVE_ALLOWANCE, Pass, Presampler, Root, STOP_ALLOWANCE};
use super::hung::{Candidate, Filed, Gathered, record_hung_test};
use super::leader::LeaderHandle;
use super::{KillCause, Leader, ObsEvent, StreamTap};
use crate::process::owned_child::SignalOutcome;

/// Why the shared deadline machinery declared a run over budget. This carries
/// the clock that fired; test naming and confidence live in `Attribution`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TimeoutReason {
    Watched,
    NoCompletion,
    Idle,
    /// The shared run wall expired; in-flight names are unverified context.
    Wall {
        blamed: Vec<String>,
    },
    /// The caller resolved one test and its authoritative wall expired.
    OneTestWall,
}

/// How confidently a deadline verdict can name a test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Attribution {
    /// A caller resolved the only test this process could execute.
    Exact { name: String },
    /// A stream reported this name, but its records can be missing or forged.
    Suspect { name: String },
    /// No test can be named from the available evidence.
    None,
}

impl Attribution {
    pub(crate) fn test_name(&self) -> Option<&str> {
        match self {
            Self::Exact { name } | Self::Suspect { name, .. } => Some(name),
            Self::None => None,
        }
    }
}

/// What the tracker says expired. The timer identity never travels through a
/// test-name string, so a test may use any name without colliding with a clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Expiry {
    Watched { test: String, elapsed: Duration },
    NoCompletion { elapsed: Duration },
    Idle { elapsed: Duration },
}

pub(crate) fn kill_of(reason: &TimeoutReason) -> KillCause {
    match reason {
        TimeoutReason::Watched | TimeoutReason::OneTestWall => KillCause::PerTest,
        TimeoutReason::NoCompletion => KillCause::NoCompletion,
        TimeoutReason::Idle => KillCause::Idle,
        TimeoutReason::Wall { .. } => KillCause::Wall,
    }
}

use super::ceilings::SWEEP_WALL_TIMEOUT;
pub(super) use super::ceilings::WATCHDOG_POLL;
pub(crate) use super::ceilings::{IDLE_TIMEOUT, TEST_TIMEOUT};

/// What the caller knows about the run's shape, and therefore what a wall expiry
/// means.
///
/// This exists so the *reason* for a kill comes from the caller rather than from
/// the tracker. Deriving it from the tracker was a real defect: at a shared
/// sweep's 1800s wall deadline an empty tracker made the verdict read "idle
/// ceiling", and a one-test invocation with a ceiling above `IDLE_TIMEOUT` whose
/// start event was never observed reported an idle timeout even though only the
/// per-test wall clock had killed it. The untrusted stream did not pull the
/// trigger, but it still wrote the explanation.
#[derive(Clone)]
pub(crate) enum WallShape {
    /// Many tests in one process. A wall expiry names no offender, because none
    /// is knowable.
    SharedHarness,
    /// One process running exactly one test, resolved by the caller. A wall
    /// expiry *is* that test's ceiling, and the name comes from the caller - not
    /// from anything the process printed.
    OneTest { name: String },
}

/// The ceilings one libtest run is subject to.
///
/// `per_test` is the hard cap and it terminates. `wall` is a backstop for a wedge
/// the cap cannot charge to any test. `shape` says only what a kill may be
/// *called*, which is the one thing a corrupted stream can take away: with a
/// caller-resolved single test the name is exact, and on a shared harness it is
/// the tracker's best-known suspect.
#[derive(Clone)]
pub(crate) struct Ceilings {
    /// Hard per-test ceiling, aged from announced starts or missing progress.
    pub(crate) per_test: Duration,
    /// Wall-clock ceiling for the whole run. Authoritative; unreachable by test
    /// output. `None` leaves the run bounded only by the phase watchdog above
    /// it.
    pub(crate) wall: Option<Duration>,
    /// What a wall expiry means here.
    pub(crate) shape: WallShape,
}

impl Ceilings {
    /// A shared-harness sweep: many tests in one process, so the per-test clock
    /// can only ever name a suspect, and the wall clock is the real bound.
    pub(crate) fn shared_harness() -> Self {
        Self {
            per_test: TEST_TIMEOUT,
            wall: Some(SWEEP_WALL_TIMEOUT),
            shape: WallShape::SharedHarness,
        }
    }

    /// A shared harness with a caller-chosen per-test ceiling for blame.
    pub(crate) fn shared_harness_with(per_test: Duration) -> Self {
        Self {
            per_test,
            wall: Some(SWEEP_WALL_TIMEOUT),
            shape: WallShape::SharedHarness,
        }
    }

    /// One process running exactly one test, named by the caller.
    pub(crate) fn one_test(ceiling: Duration, name: impl Into<String>) -> Self {
        Self {
            per_test: ceiling,
            wall: Some(ceiling),
            shape: WallShape::OneTest { name: name.into() },
        }
    }
}

// Tracker readings are collected under their own locks; the decision below is
// shared by direct, shared-stream and shim watchdogs. Idle is supplied by the
// caller because a shim session owns the gap between successive harnesses.
pub(super) struct DeadlineReading {
    pub(super) expiry: Option<Expiry>,
    pub(super) in_flight: Vec<String>,
    /// The verified process this tracker's stream belongs to, by pid and
    /// start time, when brokkr knows it: a direct test binary, or a shim peer
    /// admitted by identity. `None` for cargo's shared stream, which maps to
    /// no one process.
    pub(super) harness: Option<Root>,
}

impl DeadlineReading {
    pub(super) fn at(t: &TestTracker, timeout: Duration, now: Instant) -> Self {
        Self {
            expiry: t.expiry_at(timeout, now),
            in_flight: t.current.keys().cloned().collect(),
            harness: None,
        }
    }

    pub(super) fn of(mut self, harness: Option<Root>) -> Self {
        self.harness = harness;
        self
    }
}

pub(super) struct DeadlineVerdict {
    pub(super) reason: TimeoutReason,
    pub(super) attribution: Attribution,
    pub(super) elapsed: Duration,
    pub(super) ceiling: Duration,
    /// Index of the tracker whose stream owns a per-test expiry.
    pub(super) charged: Option<usize>,
}

impl Ceilings {
    pub(super) fn verdict(
        &self,
        readings: &[DeadlineReading],
        idle: Option<Duration>,
        elapsed: Duration,
    ) -> Option<DeadlineVerdict> {
        for (index, reading) in readings.iter().enumerate() {
            let Some(expiry) = reading.expiry.as_ref() else {
                continue;
            };
            match expiry {
                Expiry::Watched { test, elapsed } => {
                    let attribution = match &self.shape {
                        WallShape::OneTest { name } => Attribution::Exact { name: name.clone() },
                        WallShape::SharedHarness => Attribution::Suspect { name: test.clone() },
                    };
                    return Some(DeadlineVerdict {
                        reason: TimeoutReason::Watched,
                        attribution,
                        elapsed: *elapsed,
                        ceiling: self.per_test,
                        charged: Some(index),
                    });
                }
                Expiry::NoCompletion { elapsed } => {
                    let attribution = match &self.shape {
                        WallShape::OneTest { name } => Attribution::Exact { name: name.clone() },
                        WallShape::SharedHarness => Attribution::None,
                    };
                    return Some(DeadlineVerdict {
                        reason: TimeoutReason::NoCompletion,
                        attribution,
                        elapsed: *elapsed,
                        ceiling: self.per_test,
                        charged: Some(index),
                    });
                }
                // The run-level idle clock below owns this expiry, because an
                // isolated session must measure the gaps between harnesses too.
                Expiry::Idle { .. } => {}
            }
        }
        if let Some(idle) = idle.filter(|idle| *idle >= IDLE_TIMEOUT) {
            return Some(DeadlineVerdict {
                reason: TimeoutReason::Idle,
                attribution: Attribution::None,
                elapsed: idle,
                ceiling: IDLE_TIMEOUT,
                charged: None,
            });
        }
        let wall = self.wall.filter(|wall| elapsed >= *wall)?;
        let (reason, attribution) = match &self.shape {
            WallShape::OneTest { name } => (
                TimeoutReason::OneTestWall,
                Attribution::Exact { name: name.clone() },
            ),
            WallShape::SharedHarness => {
                let mut blamed: Vec<_> = readings
                    .iter()
                    .flat_map(|reading| reading.in_flight.iter().cloned())
                    .collect();
                blamed.sort();
                blamed.dedup();
                (TimeoutReason::Wall { blamed }, Attribution::None)
            }
        };
        Some(DeadlineVerdict {
            reason,
            attribution,
            elapsed,
            ceiling: wall,
            charged: None,
        })
    }
}

/// The processes whose threads the report may name for a verdict: the
/// harness behind a charged expiry, else every reading's verified harness,
/// each with its own in-flight names and the attributed name.
pub(super) fn candidates(
    verdict: &DeadlineVerdict,
    readings: &[DeadlineReading],
) -> Vec<Candidate> {
    let attributed = verdict.attribution.test_name();
    let of = |reading: &DeadlineReading| {
        let root = reading.harness?;
        let mut names = reading.in_flight.clone();
        if let Some(name) = attributed
            && !names.iter().any(|n| n == name)
        {
            names.push(name.to_owned());
        }
        names.sort();
        Some(Candidate { root, names })
    };
    match verdict.charged {
        Some(index) => readings.get(index).and_then(of).into_iter().collect(),
        None => readings.iter().filter_map(of).collect(),
    }
}

/// What a watchdog hands the deadline owner beside the verdict.
pub(super) struct Enforcement<'a> {
    /// When the watchdog reached the verdict: both allowances count from here.
    pub(super) verdict_at: Instant,
    /// The waiter has already seen the leader exit: the overrun is recorded
    /// and neither signal is sent.
    pub(super) exited: bool,
    pub(super) state_root: &'a Path,
    pub(super) leader: &'a LeaderHandle,
    pub(super) kind: Leader,
    pub(super) candidates: Vec<Candidate>,
    pub(super) live_harnesses: Option<usize>,
    pub(super) presampler: Presampler,
    pub(super) hung: &'a Mutex<Option<HungTest>>,
    pub(super) tap: Option<&'a StreamTap>,
}

/// Collect, stop, collect, kill, then record. Once the verdict fires both
/// signals are attempted while the group has a safe target, whether or not
/// any collector starts, finishes or publishes: the owner only drains
/// channels against absolute cutoffs, so its deliberate waiting ends
/// [`STOP_ALLOWANCE`] after the verdict. Every `/proc` read is a
/// collector's; the observation event and the snapshot come after the kill.
/// The runner joins this watchdog before it reports the exit, so the kill
/// event still precedes it.
pub(super) fn enforce_deadline(
    console: &ConsoleSession,
    verdict: DeadlineVerdict,
    e: Enforcement<'_>,
) {
    let verdict_at = e.verdict_at;
    let unreaped_leaders = super::leader::unreaped_leaders();
    let dir = if e.exited { None } else { e.leader.dir() };
    let live = evidence::run_pass(dir, Pass::Live, verdict_at + LIVE_ALLOWANCE);
    let stop = if e.exited {
        SignalOutcome::SkippedReaped
    } else {
        e.leader.signal_group(libc::SIGSTOP)
    };
    let stop_at = verdict_at.elapsed();
    let post = evidence::run_pass(dir, Pass::PostStop, verdict_at + STOP_ALLOWANCE);
    let kill = if e.exited {
        SignalOutcome::SkippedReaped
    } else {
        e.leader.kill(console)
    };
    let kill_at = verdict_at.elapsed();

    if let Some(tap) = e.tap {
        tap.emit(ObsEvent::Killed {
            cause: kill_of(&verdict.reason),
            test: verdict.attribution.test_name().map(str::to_owned),
        });
    }
    let gathered = Gathered {
        verdict_at,
        baseline: e.presampler.baseline(live.requested),
        live,
        stop,
        stop_at,
        post,
        kill,
        kill_at,
        unreaped_leaders,
        live_harnesses: e.live_harnesses,
        candidates: e.candidates,
    };
    let report = record_hung_test(
        console,
        e.state_root,
        Filed {
            leader: e.kind,
            leader_pid: e.leader.pgid(),
            reason: verdict.reason,
            attribution: verdict.attribution,
            elapsed: verdict.elapsed,
            ceiling: verdict.ceiling,
        },
        &gathered,
    );
    if let Ok(mut slot) = e.hung.lock() {
        *slot = Some(report);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct HungTest {
    pub(crate) reason: TimeoutReason,
    pub(crate) attribution: Attribution,
    pub(crate) leader: Leader,
    pub(crate) elapsed: Duration,
    pub(crate) ceiling: Duration,
    pub(crate) snapshot_dir: PathBuf,
    pub(crate) leader_pid: u32,
    pub(crate) test_pids: Vec<u32>,
    /// Whether the kernel accepted the group SIGKILL.
    pub(crate) killed: bool,
    /// The report's observation lines: candidate threads, host, signals.
    pub(crate) evidence: Vec<String>,
    pub(crate) snapshot_error: Option<String>,
}

/// One quiet window across all streams. Readers publish under their tracker
/// lock, so a whole harness between watchdog samples still counts.
pub(super) struct Activity {
    since: Instant,
    active: usize,
    expired: Option<Duration>,
    timeout: Duration,
    exit: Option<Instant>,
}

impl Activity {
    pub(super) fn shared(since: Instant, timeout: Duration) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::new(since, timeout)))
    }

    fn new(since: Instant, timeout: Duration) -> Self {
        Self {
            since,
            active: 0,
            expired: None,
            timeout,
            exit: None,
        }
    }

    fn progress(&mut self, now: Instant, entering: bool) {
        if let Some(idle) = self.idle(now).filter(|d| *d >= IDLE_TIMEOUT) {
            self.expired = Some(idle);
        }
        if entering {
            self.active += 1;
        }
        self.since = self.since.max(now);
    }

    pub(super) fn idle(&self, now: Instant) -> Option<Duration> {
        self.expired
            .or_else(|| (self.active == 0).then(|| now.saturating_duration_since(self.since)))
    }
}

pub(super) struct TestTracker {
    pub(super) activity: Arc<Mutex<Activity>>,
    pub(super) expired: Option<Expiry>,
    pub(super) retired_at: Option<Instant>,
    pub(super) current: HashMap<String, Instant>,
    pub(super) completed: Vec<(String, Duration)>,
    /// Whether this stream has reported that execution began. From then
    /// until the runner retires its tracker, the no-completion clock covers
    /// tests whose start events might have been lost.
    pub(super) executing: bool,
    /// The last accepted suite start, test start or terminal record.
    pub(super) last_progress: Instant,
}

impl Default for TestTracker {
    fn default() -> Self {
        Self::tracking(Activity::shared(Instant::now(), TEST_TIMEOUT))
    }
}

impl TestTracker {
    pub(super) fn tracking(activity: Arc<Mutex<Activity>>) -> Self {
        Self {
            activity,
            expired: None,
            retired_at: None,
            current: HashMap::new(),
            completed: Vec::new(),
            executing: false,
            last_progress: Instant::now(),
        }
    }

    /// Inspect the old clocks before any accepted record can replace them.
    fn progress(&mut self) -> Instant {
        let mut clock = self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = match (self.retired_at, clock.exit) {
            (Some(peer), Some(cargo)) => peer.min(cargo),
            (peer, cargo) => peer.or(cargo).unwrap_or_else(Instant::now),
        };
        if self.expired.is_none() && self.executing {
            self.expired = self.execution_expiry(clock.timeout, now);
        }
        // An exited peer can still have validated records in the drain.
        // Credit them without adding the peer back to the live set.
        clock.progress(now, self.retired_at.is_none() && !self.executing);
        now
    }

    pub(super) fn observed_live(&self, now: Instant) {
        if self.executing && self.retired_at.is_none() {
            let mut clock = self
                .activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            clock.since = clock.since.max(now);
        }
    }

    /// Freeze this peer alone. Its pipe may outlive it and its last result
    /// must still check the preceding interval against the execution budget.
    pub(super) fn retire(&mut self) {
        if self.retired_at.is_some() {
            return;
        }
        if self.executing {
            let mut clock = self
                .activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            clock.active -= 1;
        }
        self.retired_at = Some(Instant::now());
    }

    /// The protocol reducer has admitted the start. Age the test from the
    /// observation even if it took the suite time to reach its first test.
    pub(super) fn observe_start(&mut self, name: String) {
        let now = self.progress();
        self.current.insert(name, now);
        self.last_progress = now;
        self.executing = true;
    }

    /// A test finished. `ran` is false for an `ignored` result: libtest emits
    /// `started` for an `#[ignore]`d test too, immediately followed by
    /// `ignored`, so the start alone does not mean the test body executed.
    /// Such a test leaves the in-flight set (it is no longer running) but is
    /// kept out of `completed`, which callers sum as the pass count and feed to
    /// timing history - counting it there reported ignored tests as passed and
    /// made an all-`#[ignore]` binary look like it had run something.
    pub(super) fn observe_result(&mut self, name: &str, ran: bool) {
        let now = self.progress();
        if let Some(started) = self.current.remove(name)
            && ran
        {
            self.completed
                .push((name.to_owned(), now.saturating_duration_since(started)));
        }
        self.executing = true;
        self.last_progress = now;
    }

    /// A suite began. The no-completion clock applies until this process
    /// exits, including the period between its final summary and exit.
    pub(super) fn observe_suite_start(&mut self) {
        let now = self.progress();
        self.executing = true;
        self.last_progress = now;
    }

    /// How long until the soonest thing this tracker bounds comes due, so the
    /// watchdog can wake exactly then rather than one poll interval late.
    pub(super) fn next_deadline(&self, timeout: Duration) -> Option<Duration> {
        if self.expired.is_some() {
            return Some(Duration::ZERO);
        }
        let now = Instant::now();
        let oldest_in_flight = self
            .current
            .values()
            .map(|started| timeout.saturating_sub(now.saturating_duration_since(*started)))
            .min();
        let no_progress = self
            .executing
            .then(|| timeout.saturating_sub(now.saturating_duration_since(self.last_progress)));
        let idle = self
            .idle_elapsed_at(now)
            .map(|elapsed| IDLE_TIMEOUT.saturating_sub(elapsed));
        [oldest_in_flight, no_progress, idle]
            .into_iter()
            .flatten()
            .min()
    }

    fn idle_elapsed_at(&self, now: Instant) -> Option<Duration> {
        self.activity.lock().ok()?.idle(now)
    }

    /// What has blown its budget, if anything.
    ///
    /// Two clocks, because a test can burn wall time in two ways brokkr sees
    /// differently:
    ///
    /// 1. **A test we are watching** runs past `timeout`. The obvious case.
    /// 2. **Nothing completes** for `timeout` while execution is under way. This
    ///    is the case a lost *start* record produces, and it used to escape
    ///    entirely: with no start, `current` stayed empty, so the per-test clock
    ///    had nothing to age and the only remaining bound was the five-minute
    ///    idle ceiling - a test could run for nearly five minutes under a
    ///    twenty-second contract. Once a suite has announced itself, brokkr must
    ///    see a completion at least every `timeout`; if it does not, either a test
    ///    is over budget or its records were lost, and the budget is blown either
    ///    way.
    ///
    /// Before any suite announces itself there is no test to bill, so the idle
    /// ceiling covers that window instead (cargo wedged on a build-directory
    /// lock, say).
    #[cfg(test)]
    pub(super) fn timed_out(&self, timeout: Duration) -> Option<Expiry> {
        self.expiry_at(timeout, Instant::now())
    }

    fn expiry_at(&self, timeout: Duration, now: Instant) -> Option<Expiry> {
        if self.retired_at.is_some() || self.expired.is_some() {
            return self.expired.clone();
        }
        self.execution_expiry(timeout, now).or_else(|| {
            self.idle_elapsed_at(now)
                .filter(|elapsed| *elapsed >= IDLE_TIMEOUT)
                .map(|elapsed| Expiry::Idle { elapsed })
        })
    }

    /// Also called while publishing progress under the activity lock.
    fn execution_expiry(&self, timeout: Duration, now: Instant) -> Option<Expiry> {
        // 1. A test we can see, over budget. Prefer this: it can be named.
        let watched = self
            .current
            .iter()
            .filter_map(|(name, started)| {
                let elapsed = now.saturating_duration_since(*started);
                (elapsed >= timeout).then(|| (name.clone(), elapsed))
            })
            .max_by_key(|(_, elapsed)| *elapsed);
        if let Some((test, elapsed)) = watched {
            return Some(Expiry::Watched { test, elapsed });
        }

        // 2. Execution under way and nothing completing.
        if self.executing {
            let elapsed = now.saturating_duration_since(self.last_progress);
            if elapsed >= timeout {
                return Some(Expiry::NoCompletion { elapsed });
            }
        }
        None
    }
}

/// The waiter publishes the observed exit and wakes the watchdog. The last
/// sample uses this timestamp, so neither a delayed wake nor teardown time
/// decides whether the run exceeded its wall.
#[derive(Default)]
pub(super) struct Doorbell {
    rung: Mutex<Option<Instant>>,
    bell: Condvar,
}

impl Doorbell {
    /// Freeze reader timestamps and publish the exit as one step: both locks
    /// are held before the clock is read. A watchdog reads its own clock
    /// before it asks for the exit, so if it finds none, its reading is the
    /// earlier one and no verdict can charge the run for time after its exit.
    /// Lock order: the activity, then the bell. The first call stands.
    pub(super) fn finish(&self, activity: &Mutex<Activity>) {
        self.finish_with(activity, Instant::now);
    }

    fn finish_with(&self, activity: &Mutex<Activity>, now: impl FnOnce() -> Instant) {
        let mut clock = activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rung = self.rung();
        let exit = *clock.exit.get_or_insert_with(now);
        rung.get_or_insert(exit);
        self.bell.notify_all();
    }

    fn rung(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.rung
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(super) fn ring(&self) {
        self.ring_at(Instant::now());
    }

    pub(super) fn ring_at(&self, at: Instant) {
        self.rung().get_or_insert(at);
        self.bell.notify_all();
    }

    pub(super) fn exit(&self) -> Option<Instant> {
        *self.rung()
    }

    /// Sleep up to `wait`, returning early when rung.
    pub(super) fn sleep(&self, wait: Duration) {
        let rung = self.rung();
        drop(
            self.bell
                .wait_timeout_while(rung, wait, |rung| rung.is_none()),
        );
    }
}

/// Neither a reader nor a watchdog can look between the exit's clock reading
/// and its publication, and a later call moves nothing.
#[cfg(test)]
#[test]
fn an_exit_is_timed_and_published_as_one_step() {
    let activity = Activity::shared(Instant::now(), TEST_TIMEOUT);
    let done = Doorbell::default();
    let at = Instant::now();
    done.finish_with(&activity, || {
        assert!(activity.try_lock().is_err());
        assert!(done.rung.try_lock().is_err());
        at
    });
    done.finish(&activity);
    assert_eq!(done.exit(), Some(at));
    assert_eq!(activity.lock().expect("activity").exit, Some(at));
}

#[allow(clippy::needless_pass_by_value)] // The Arcs are moved into a spawned thread.
#[allow(clippy::too_many_arguments)]
pub(super) fn watchdog_loop(
    console: &ConsoleSession,
    state_root: PathBuf,
    leader: Arc<LeaderHandle>,
    kind: Leader,
    tracker: Arc<Mutex<TestTracker>>,
    done: Arc<Doorbell>,
    hung: Arc<Mutex<Option<HungTest>>>,
    ceilings: Ceilings,
    started: Instant,
    tap: Option<StreamTap>,
    abort: Option<super::ParallelAbort>,
) {
    watchdog_loop_with_timing(
        console,
        state_root,
        leader,
        kind,
        tracker,
        done,
        hung,
        ceilings,
        WATCHDOG_POLL,
        started,
        tap.as_ref(),
        abort.as_ref(),
    );
}

#[allow(clippy::needless_pass_by_value)] // The Arcs are moved into a spawned thread.
#[allow(clippy::too_many_arguments)]
pub(super) fn watchdog_loop_with_timing(
    console: &ConsoleSession,
    state_root: PathBuf,
    leader: Arc<LeaderHandle>,
    kind: Leader,
    tracker: Arc<Mutex<TestTracker>>,
    done: Arc<Doorbell>,
    hung: Arc<Mutex<Option<HungTest>>>,
    ceilings: Ceilings,
    poll: Duration,
    // `started` is the run's start, captured by the CALLER before it spawned the
    // child. Passed in rather than taken here: a fresh `Instant::now()` inside
    // this thread begins after the child and the reader threads are already
    // running, so the bound would silently exclude spawn and thread-start
    // latency while the comments claimed it ran "from spawn".
    started: Instant,
    // Where the verdict is reported, before the kill it causes.
    tap: Option<&StreamTap>,
    abort: Option<&super::ParallelAbort>,
) {
    let timeout = ceilings.per_test;
    evidence::ensure_dispatcher();
    let mut presampler = Presampler::default();
    // A direct test binary is the harness itself, so its stream maps to it.
    let harness = (kind == Leader::TestBinary).then_some(leader.root());
    loop {
        // Sleep to the nearest known deadline rather than a flat interval, so the
        // wake-up lands ON the ceiling instead of up to one poll past it. A flat
        // 250ms poll meant every cap was really "the ceiling plus up to 250ms",
        // which is not what a hard cap means. Capped by `poll` so a test that
        // starts mid-sleep has its deadline read promptly; the end of the run
        // rings `done` and wakes the sleep at once.
        let tracked = tracker.lock().ok().and_then(|t| t.next_deadline(timeout));
        let until_deadline = tracked
            .into_iter()
            .chain(ceilings.wall.map(|w| w.saturating_sub(started.elapsed())))
            .min();
        presampler.tick(leader.dir(), until_deadline);
        done.sleep(until_deadline.map_or(poll, |d| d.min(poll)));
        let sample = Instant::now();
        let exit = done.exit();
        let now = exit.unwrap_or(sample);

        let (readings, idle) = tracker.lock().ok().map_or_else(
            || (Vec::new(), None),
            |t| {
                (
                    vec![DeadlineReading::at(&t, timeout, now).of(harness)],
                    t.idle_elapsed_at(now),
                )
            },
        );
        let elapsed = now.saturating_duration_since(started);
        let Some(verdict) = ceilings.verdict(&readings, idle, elapsed) else {
            if exit.is_some() {
                return;
            }
            continue;
        };
        let verdict_at = Instant::now();
        if let Some(lane) = abort {
            lane.publish(&verdict.reason);
        }
        let candidates = candidates(&verdict, &readings);
        enforce_deadline(
            console,
            verdict,
            Enforcement {
                verdict_at,
                exited: done.exit().is_some(),
                state_root: &state_root,
                leader: &leader,
                kind,
                candidates,
                live_harnesses: None,
                presampler,
                hung: &hung,
                tap,
            },
        );
        return;
    }
}
