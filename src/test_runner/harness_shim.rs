//! Cargo runner shim for isolated harness and rustdoc output.
//!
//! brokkr installs itself as cargo's host target runner and as rustdoc. Each
//! harness cargo launches is then this binary first: it connects to the run's
//! unix socket, receives the write end of a fresh pipe over `SCM_RIGHTS`, puts
//! it on fd 1 and execs the real program - same pid, same parent, no extra
//! process. brokkr drains every pipe into its own reconstructor and tracker, so
//! a harness that dies mid-test ends its own stream instead of leaving the one
//! stream every harness shares with an open suite that bills the next harness
//! for the dead test.
//!
//! The listener authenticates from the kernel, not from anything a test can
//! print: `SO_PEERCRED`'s pid, whose parent must be the root cargo and whose
//! executable must be this binary at connect time, once per process identity.
//! The threat model is accidents and misbehaving tests, not project code that
//! deliberately attacks this IPC. A connection that fails those checks gets a
//! passthrough verdict and runs unisolated: that is the doctest runtool (a
//! child of rustdoc, whose output rustdoc captures itself) and anything nested.
//!
//! A pidfd per harness decides liveness, so a dead harness stops being billed
//! even when a descendant inherited its stdout and holds the pipe open, while a
//! live test that merely closed stdout is still billed.
//!
//! Before it gets a pipe, the shim says what it is: a one-message handshake
//! carrying its role (harness or rustdoc) and, for a harness, the executable
//! cargo asked it to run. The parent attributes the stream to that executable,
//! since the runner argv is the only place cargo states which test binary a
//! harness process is. A strict session (a `certifies = "complete"` gate)
//! refuses an executable it did not plan, and refuses any cargo child it cannot
//! authenticate, instead of letting it run on the shared stream. The shim fails
//! closed on a refusal: it exits rather than exec'ing a harness no one can
//! account for.

use crate::output::ConsoleSession;
use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, symlink};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::deadline::Activity;
#[cfg(test)]
use super::hash_file;
use super::plan::FileHash;
use super::procgroup::Drain;
use super::{
    AttributionRefusal, BuildGate, Ceilings, Doorbell, GATE_PENDING_BOUND, GateState, HashSite,
    HungTest, JsonReconstructor, ObsEvent, ObservationSink, RunContext, StreamEnd, StreamSource,
    StreamTap, StrictPlan, TestTracker, WATCHDOG_POLL,
};
use crate::error::DevError;
use crate::maintenance::{Candidate, Location, Scan};
use crate::process::pidfd::{self, PidfdWait};
use crate::process::pipe_capture::{self, PipeRead};
use crate::process::{Pid, PidfdRefusal, ProcIdentity, ProcStat, VerifiedProcess};
use brokkr_child_env::{
    HARNESS_EXEC_UNSET, HARNESS_GATED_ENV, HARNESS_SOCKET_ENV, HARNESS_STRICT_ENV,
    RUNNER_ENV_PREFIX, RUNNER_ENV_SUFFIX,
};

pub(super) struct Harness {
    pidfd: Mutex<Option<OwnedFd>>,
    admitted: AtomicBool,
    /// The verified peer's pid and start time, bound to `pidfd` at admission.
    /// A timeout report names its threads only where a reading's process
    /// start matches. The peer may not have reached its exec of the test
    /// binary yet.
    pid: u32,
    start: u64,
    tracker: Mutex<TestTracker>,
    eof: AtomicBool,
    /// This harness's stream on the caller's sink, when one was given: where a
    /// kill the watchdog charges to this harness is reported.
    tap: Option<StreamTap>,
}

impl Harness {
    fn root(&self) -> super::evidence::Root {
        super::evidence::Root {
            pid: self.pid,
            start: Some(self.start),
        }
    }
}

fn live_harness(harness: &Harness, on_error: impl FnOnce(io::Error)) -> bool {
    match poll_exit(harness) {
        Ok(exited) => !exited,
        Err(error) => {
            on_error(error);
            let alive = Pid::new(harness.pid)
                .and_then(|pid| ProcStat::read(pid).ok())
                // A present generation may still have running threads.
                .is_some_and(|stat| stat.start().get() == harness.start);
            if !alive {
                release_pidfd(harness);
            }
            alive
        }
    }
}

fn release_pidfd(harness: &Harness) {
    harness
        .pidfd
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
}

/// EOF alone is not a process boundary. Conversely, a descendant can
/// keep stdout open long after the pidfd has served its purpose.
fn poll_exit(harness: &Harness) -> io::Result<bool> {
    let mut slot = harness
        .pidfd
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(fd) = slot.as_ref() else {
        return Ok(true);
    };
    if !pidfd_exited(fd)? {
        return Ok(false);
    }
    slot.take();
    Ok(true)
}

/// The argv marker cargo's runner invocation carries.
pub(crate) const RUNNER_ARG: &str = "__brokkr_harness_shim";

/// The handshake's role byte: a test harness cargo launched as its runner, or
/// the rustdoc entry point.
const ROLE_HARNESS: u8 = b'H';
const ROLE_RUSTDOC: u8 = b'D';

brokkr_policy::declare! {
    pub(crate) HARNESS_SHIM_POLICIES in "src/test_runner/harness_shim.rs" {
        /// How long the listener waits for a connected shim's handshake. The shim
        /// writes it before it reads anything, so a peer that sends nothing is not one.
        const HELLO_TIMEOUT: Seconds = 5;
        "Harness shim hello deadline";
        /// Keep a slow handshake from serializing other connections without letting
        /// the number of admission threads grow with the number of connections.
        const MAX_ADMISSIONS: Count(usize) = 8;
        "Harness shim pending admissions cap";
        /// The longest parent chain a nesting proof walks before giving up.
        const MAX_ANCESTRY: Count(usize) = 64;
        "Harness shim ancestry traversal cap";
        const ADMISSION_POLL: Milliseconds = 10;
        "Harness shim admission poll";
        const SHIM_SETTLE_BUDGET: Milliseconds = 250;
        "Harness shim settle budget";
        const SHIM_SETTLE_POLL: Milliseconds = 5;
        "Harness shim settle poll";
        const HELLO_PATH_BYTES: Bytes(u32) = 64 * 1024;
        "Harness shim handshake path cap";
    }
}

/// The name the rustdoc entry point is linked under; `argv[0]` selects it.
pub(crate) const RUSTDOC_LINK: &str = "rustdoc-shim";
const SOCKET_NAME: &str = "socket";

/// This process's executable as cargo should exec it: `/proc/<pid>/exe`, not
/// `current_exe()`. Cargo splits a string-form runner on whitespace, and
/// `current_exe()` reads `<path> (deleted)` once the binary is replaced under a
/// running brokkr (a `brokkr install` from another session) - whitespace, and
/// a path that no longer exists. The magic link has neither problem: it never
/// contains whitespace and still execs the replaced inode. Children share
/// brokkr's PID namespace, so the pid resolves for them too.
pub(crate) fn own_exe() -> PathBuf {
    PathBuf::from(format!("/proc/{}/exe", std::process::id()))
}

/// Whether `name` is a session directory [`Session::new`] makes under
/// `~/.brokkr/harness`, `PID-NANOS-N`. Only `check` and `test` make one, both
/// under the brokkr lock, and `Drop` removes it; one a killed brokkr left is
/// removed by store maintenance (`crate::maintenance`).
pub(crate) fn is_session_dir_name(name: &str) -> bool {
    name.split_once('-').is_some_and(|(pid, rest)| {
        !pid.is_empty()
            && pid.bytes().all(|b| b.is_ascii_digit())
            && crate::maintenance::is_number_pair(rest)
    })
}

pub(crate) fn scan_leftovers(scan: &mut Scan<'_>, dir: &Location) {
    scan.matching(dir, Candidate::Leftover, |name, kind| {
        kind.is_dir() && is_session_dir_name(name)
    });
}

fn runner_procfs(local: bool) -> Result<(), &'static str> {
    local
        .then_some(())
        .ok_or("cannot verify that /proc uses local PIDs for the cargo runner")
}

/// Check the prerequisites for using numeric procfs paths.
pub(crate) fn unavailable_on_host() -> Option<&'static str> {
    if let Err(reason) = runner_procfs(crate::process::procfs_is_own_namespace()) {
        return Some(reason);
    }
    if fs::metadata("/proc/self/exe").is_err() {
        return Some("/proc/self/exe is unreadable, so cargo cannot exec brokkr as the runner");
    }
    let Err(error) = pidfd::open_own(std::process::id()) else {
        return None;
    };
    // A sandbox can return ENOSYS for particular pidfd_open arguments.
    // Resource failures and filtered or unknown results say nothing about
    // whether a cargo child can be opened later. Admission reports its errno.
    (error.raw_os_error() == Some(libc::ENOSYS)
        && fs::read_to_string("/proc/self/status").is_ok_and(|status| {
            status.lines().any(|line| {
                line.strip_prefix("Seccomp:")
                    .is_some_and(|mode| mode.trim() == "0")
            })
        }))
    .then_some("the kernel does not implement pidfd_open for harness liveness")
}

/// Whether `pid` runs the same executable inode as this process. Compared by
/// device and inode rather than by link text, which reads `<path> (deleted)`
/// once the binary is replaced and so says nothing reliable about identity.
fn same_exe(pid: u32) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let peer = fs::metadata(format!("/proc/{pid}/exe"))?;
    let own = fs::metadata("/proc/self/exe")?;
    Ok(peer.dev() == own.dev() && peer.ino() == own.ino())
}

/// `size_of::<RawFd>()` in the `u32` the `CMSG_*` macros take. Four bytes on
/// every target; the cast cannot truncate.
#[allow(clippy::cast_possible_truncation)]
const FD_SIZE: u32 = std::mem::size_of::<RawFd>() as u32;

/// `size_of::<ucred>()` as the `socklen_t` `getsockopt` takes; twelve bytes.
#[allow(clippy::cast_possible_truncation)]
const UCRED_SIZE: libc::socklen_t = std::mem::size_of::<libc::ucred>() as libc::socklen_t;

/// The one-byte verdict the listener sends: a pipe rides along with ACCEPT.
/// PASSTHROUGH sanctions running unisolated (the doctest runtool, anything
/// nested); REFUSE tells the shim to exit - a strict session's refusal, or
/// either session's answer once it is closing or stopped.
const ACCEPT: u8 = 1;
const PASSTHROUGH: u8 = 0;
const REFUSE: u8 = 2;
/// A derived doctest carrier's rustdoc for a library whose manifest sets
/// `doctest = false`: exit successfully without running it.
const DECLINE: u8 = 3;

/// State shared by the session owner, acceptor, watchdog, and drains.
struct SessionState {
    cargo_pid: AtomicU32,
    /// The root cargo's start time, read while brokkr holds its unreaped
    /// child; 0 when unread. A gated or strict session sanctions a non-direct
    /// peer only when its ancestry reaches this generation.
    cargo_start: AtomicU64,
    admissions: Mutex<Admissions>,
    /// (pid, starttime) of every accepted peer: once per process identity,
    /// never refusing a recycled pid.
    seen: Mutex<HashSet<ProcIdentity>>,
    accepting: Arc<AtomicBool>,
    drain_cancel: AtomicBool,
    activity: Arc<Mutex<Activity>>,
    watchdog_done: Doorbell,
    drains_done: Doorbell,
    stdout: Arc<Mutex<Vec<u8>>>,
    sink: Option<ObservationSink>,
    context: RunContext,
    /// `Some` on a strict session: the harness executables (and content) this
    /// run may attribute, and whether a rustdoc may connect. Anything else,
    /// and any cargo child that fails the handshake, is refused.
    strict: Option<StrictPlan>,
    /// Set when the caller holds the run's own build to a plan: direct cargo
    /// children wait for the comparison before they are answered. A strict
    /// session admits only on [`GateState::Clean`]; a permissive one admits
    /// whatever the verdict, having only waited so no test can touch the
    /// compared files before they are hashed.
    gate: Option<Arc<BuildGate>>,
}

#[derive(Default)]
struct Admissions {
    peers: Vec<Peer>,
    totals: HarnessTotals,
    incomplete: Option<String>,
}

#[derive(Default)]
struct HarnessTotals {
    completed: Vec<(String, Duration)>,
    in_flight: Vec<String>,
}

impl HarnessTotals {
    fn include(&mut self, tracker: &mut TestTracker) {
        self.completed.append(&mut tracker.completed);
        self.in_flight.extend(tracker.current.keys().cloned());
    }
}

/// Kept until the process has exited, its drain has finished and no latched
/// verdict still waits for the watchdog.
struct Peer {
    harness: Arc<Harness>,
    drain: Option<Drain<io::Result<()>>>,
}

impl Admissions {
    fn take_drains(&mut self) -> Vec<Drain<io::Result<()>>> {
        self.peers
            .iter_mut()
            .filter_map(|p| p.drain.take())
            .collect()
    }

    fn collect_finished(&mut self) -> Vec<Drain<io::Result<()>>> {
        let mut drains = Vec::new();
        self.peers.retain_mut(|peer| {
            let h = &peer.harness;
            // Cargo can run many short peers between watchdog polls.
            // Leave poll errors to the watchdog's identity fallback.
            let admitted = h.admitted.load(Ordering::Acquire);
            if admitted && !matches!(poll_exit(h), Ok(true)) {
                return true;
            }
            // Folding a peer into the totals drops its tracker, so the drain
            // reads the last records first: one can still latch an overrun.
            // The watchdog retires a peer whose pipe is held.
            if !peer.drain.as_ref().is_some_and(|d| d.thread.is_finished()) {
                return true;
            }
            let Ok(mut tracker) = h.tracker.try_lock() else {
                return true;
            };
            if admitted {
                tracker.retire();
                // Even a finished drain can owe the watchdog a verdict.
                if tracker.expired.is_some() {
                    return true;
                }
            }
            self.totals.include(&mut tracker);
            drains.extend(peer.drain.take());
            false
        });
        drains
    }
}

fn collect_finished(state: &SessionState, console: &ConsoleSession) {
    let Ok(mut admissions) = state.admissions.lock() else {
        return;
    };
    let drains = admissions.collect_finished();
    drop(admissions);
    for drain in drains {
        let (label, end) = drain.finish(console);
        if let Ok(mut admissions) = state.admissions.lock() {
            record_capture(console, &label, end, &mut admissions.incomplete);
        }
    }
}

fn record_capture(
    console: &ConsoleSession,
    label: &str,
    end: super::procgroup::DrainEnd<io::Result<()>>,
    incomplete: &mut Option<String>,
) {
    use super::procgroup::DrainEnd;
    match end {
        DrainEnd::Finished(Ok(())) => {}
        DrainEnd::Finished(Err(error)) => {
            console.detail(&format!("{label} read failed: {error}"));
        }
        DrainEnd::Panicked | DrainEnd::Unsettled => {
            incomplete.get_or_insert_with(|| format!("{label} capture did not finish"));
        }
    }
}

fn accept_connections(console: &ConsoleSession, listener: UnixListener, state: &Arc<SessionState>) {
    // Workers are joined even if the acceptor itself unwinds.
    thread::scope(|scope| accept_scoped(console, listener, state, scope));
}

fn accept_scoped<'scope>(
    console: &'scope ConsoleSession,
    listener: UnixListener,
    state: &Arc<SessionState>,
    scope: &'scope thread::Scope<'scope, '_>,
) {
    let mut workers = Vec::<thread::ScopedJoinHandle<'scope, ()>>::new();
    let failure = loop {
        if !state.accepting.load(Ordering::Acquire) {
            break None;
        }
        while let Some(index) = workers
            .iter()
            .position(thread::ScopedJoinHandle::is_finished)
        {
            join_admission(console, state, workers.swap_remove(index));
        }
        // Joining belongs to the acceptor so it cannot delay a deadline
        // verdict. Finish joins the acceptor before taking remaining drains.
        collect_finished(state, console);
        if workers.len() == MAX_ADMISSIONS {
            thread::sleep(ADMISSION_POLL);
            continue;
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ADMISSION_POLL);
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => break Some(("accept", e)),
        };
        let deadline = Instant::now() + HELLO_TIMEOUT;
        let worker_state = Arc::clone(state);
        match thread::Builder::new().spawn_scoped(scope, move || {
            if let Err(rejection) = accept_before(&stream, &worker_state, deadline) {
                answer(console, &stream, &rejection, &worker_state);
            }
        }) {
            Ok(worker) => workers.push(worker),
            Err(e) => break Some(("start admission worker", e)),
        }
    };
    // The acceptor has the only listener. Closing it wakes queued peers and
    // stops further connects, including when accept itself fails.
    drop(listener);
    if let Some((operation, error)) = failure {
        acceptor_failed(
            console,
            state,
            format!("harness listener could not {operation}: {error}"),
        );
    }
    for worker in workers {
        join_admission(console, state, worker);
    }
}

fn join_admission(
    console: &ConsoleSession,
    state: &SessionState,
    worker: thread::ScopedJoinHandle<'_, ()>,
) {
    if worker.join().is_err() {
        acceptor_failed(console, state, "harness admission worker panicked".into());
    }
}

fn acceptor_failed(console: &ConsoleSession, state: &SessionState, detail: String) {
    console.detail(&detail);
    if state.strict.is_some()
        && let Some(sink) = &state.sink
    {
        StreamTap::new(sink, StreamSource::Process).emit(ObsEvent::AttributionRefused {
            refusal: AttributionRefusal::SessionIo { detail },
        });
    }
}

pub(super) struct Session {
    console: ConsoleSession,
    paths: SessionPaths,
    listener: Cell<Option<UnixListener>>,
    acceptor: Cell<Option<thread::JoinHandle<()>>>,
    state: Arc<SessionState>,
}

impl Session {
    pub(super) fn new(
        console: &ConsoleSession,
        stdout: Arc<Mutex<Vec<u8>>>,
        sink: Option<ObservationSink>,
        strict: Option<StrictPlan>,
        gate: Option<Arc<BuildGate>>,
        context: RunContext,
        activity: Arc<Mutex<Activity>>,
    ) -> Result<Self, DevError> {
        let base = crate::user_dirs::harness_dir().ok_or_else(|| {
            DevError::Config("$HOME is not set or is empty; no place for the harness socket".into())
        })?;
        Self::new_in(
            console, &base, stdout, sink, strict, gate, context, activity,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_in(
        console: &ConsoleSession,
        base: &Path,
        stdout: Arc<Mutex<Vec<u8>>>,
        sink: Option<ObservationSink>,
        strict: Option<StrictPlan>,
        gate: Option<Arc<BuildGate>>,
        context: RunContext,
        activity: Arc<Mutex<Activity>>,
    ) -> Result<Self, DevError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::path::absolute(base)?;
        fs::create_dir_all(&base)?;
        // Keep this name recognizable by scan_leftovers, even if the process
        // dies between mkdir and binding the socket.
        let dir = base.join(format!(
            "{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let (paths, listener) = bind_session(&dir)?;
        Ok(Self {
            console: console.clone(),
            paths,
            listener: Cell::new(Some(listener)),
            acceptor: Cell::new(None),
            state: Arc::new(SessionState {
                cargo_pid: AtomicU32::new(0),
                cargo_start: AtomicU64::new(0),
                admissions: Mutex::new(Admissions::default()),
                seen: Mutex::new(HashSet::new()),
                accepting: Arc::new(AtomicBool::new(true)),
                drain_cancel: AtomicBool::new(false),
                activity,
                watchdog_done: Doorbell::default(),
                drains_done: Doorbell::default(),
                stdout,
                sink,
                context,
                strict,
                gate,
            }),
        })
    }

    pub(super) fn socket(&self) -> String {
        self.paths.socket.clone()
    }
    pub(super) fn rustdoc(&self) -> String {
        self.paths.rustdoc.clone()
    }
    pub(super) fn set_cargo_pid(&self, pid: u32) {
        // The caller holds cargo unreaped, so this pid still names it.
        let start = Pid::new(pid)
            .and_then(|pid| ProcStat::read(pid).ok())
            .map_or(0, |stat| stat.start().get());
        self.state.cargo_start.store(start, Ordering::Release);
        self.state.cargo_pid.store(pid, Ordering::Release);
    }

    /// Close admission and settle the registered drains. An admission worker
    /// blocked in evidence I/O cannot make the runner wait indefinitely.
    pub(super) fn finish(&self, console: &ConsoleSession) -> Result<(), DevError> {
        if !self.state.accepting.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        self.stop_watchdog();
        let result = self.finish_drains(console);
        self.state.drains_done.ring_at(Instant::now());
        result
    }

    fn finish_drains(&self, console: &ConsoleSession) -> Result<(), DevError> {
        let mut incomplete = None;
        let mut detached_acceptor = false;
        if let Some(acceptor) = self.acceptor.take() {
            pipe_capture::settle(
                HELLO_TIMEOUT,
                || acceptor.is_finished(),
                || self.cancel_drains(),
            );
            if !acceptor.is_finished() {
                detached_acceptor = true;
                incomplete = Some("harness listener did not stop".to_owned());
            } else if acceptor.join().is_err() {
                incomplete = Some("harness listener thread panicked".to_owned());
            }
        }
        let drains = {
            let mut admissions = if detached_acceptor {
                match self.state.admissions.try_lock() {
                    Ok(admissions) => admissions,
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        return Err(DevError::Build(
                            "harness listener did not release the drains".into(),
                        ));
                    }
                }
            } else {
                self.state
                    .admissions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            };
            incomplete = incomplete.or_else(|| admissions.incomplete.take());
            admissions.take_drains()
        };
        for (label, end) in super::procgroup::join_drains(console, drains, &self.state.drain_cancel)
        {
            record_capture(console, &label, end, &mut incomplete);
        }
        incomplete.map_or(Ok(()), |message| Err(DevError::Build(message)))
    }

    pub(super) fn cancel_drains(&self) {
        self.state.drain_cancel.store(true, Ordering::Release);
    }

    pub(super) fn stop_watchdog(&self) {
        self.state.watchdog_done.finish(&self.state.activity);
    }

    pub(super) fn settle(&self) {
        let until = Instant::now() + SHIM_SETTLE_BUDGET;
        while Instant::now() < until {
            if self.state.admissions.try_lock().is_ok_and(|all| {
                all.peers
                    .iter()
                    .all(|p| p.harness.eof.load(Ordering::Acquire))
            }) {
                break;
            }
            thread::sleep(SHIM_SETTLE_POLL);
        }
    }

    pub(super) fn run_acceptor(&self, console: &ConsoleSession) -> Result<(), DevError> {
        let listener = self
            .listener
            .take()
            .ok_or_else(|| io::Error::other("the harness acceptor already owns the listener"))?;
        let state = Arc::clone(&self.state);
        let console = console.clone();
        let acceptor = crate::process::worker::start("harness accept", move || {
            accept_connections(&console, listener, &state);
        })?;
        self.acceptor.set(Some(acceptor));
        Ok(())
    }

    pub(super) fn totals(&self) -> (Vec<(String, Duration)>, Vec<String>) {
        let Ok(mut admissions) = self.state.admissions.lock() else {
            return (Vec::new(), Vec::new());
        };
        let mut totals = std::mem::take(&mut admissions.totals);
        for peer in &admissions.peers {
            if let Ok(mut tracker) = peer.harness.tracker.lock() {
                totals.include(&mut tracker);
            }
        }
        totals.in_flight.sort();
        (totals.completed, totals.in_flight)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(super) fn watchdog(
        &self,
        console: &ConsoleSession,
        state_root: PathBuf,
        leader: Arc<super::LeaderHandle>,
        cargo_tracker: Arc<Mutex<TestTracker>>,
        hung: Arc<Mutex<Option<HungTest>>>,
        ceilings: &Ceilings,
        started: Instant,
        primary: Option<StreamTap>,
    ) -> io::Result<thread::JoinHandle<()>> {
        let state = Arc::clone(&self.state);
        let ceilings = ceilings.clone();
        let timeout = ceilings.per_test;
        super::evidence::ensure_dispatcher();
        let console = console.clone();
        crate::process::worker::start("watchdog", move || {
            let mut presampler = super::evidence::Presampler::default();
            let mut reported_pidfd_failure = false;
            loop {
                let sample = Instant::now();
                let exit = state.watchdog_done.exit();
                // Snapshot completion before reading peers so the final pass
                // sees every verdict published during drain settlement.
                let finished = state.drains_done.exit().is_some();
                let now = exit.unwrap_or(sample);
                let mut wait = WATCHDOG_POLL;
                // The real nearest deadline, apart from the poll-capped sleep:
                // what the baseline is timed against.
                let mut nearest: Option<Duration> = None;
                let mut readings = Vec::new();
                let mut taps = Vec::new();
                let mut live = 0usize;
                let harnesses = state
                    .admissions
                    .lock()
                    .map(|admissions| {
                        admissions
                            .peers
                            .iter()
                            .map(|p| Arc::clone(&p.harness))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                for h in &harnesses {
                    if !h.admitted.load(Ordering::Acquire) {
                        continue;
                    }
                    let alive = live_harness(h, |error| {
                        if !reported_pidfd_failure {
                            console.detail(&format!(
                                "could not poll harness PID {} ({error}), checking its /proc identity",
                                h.pid,
                            ));
                            reported_pidfd_failure = true;
                        }
                    });
                    if let Ok(mut t) = h.tracker.lock() {
                        // The acceptor can observe exit after our poll.
                        if !alive || t.retired_at.is_some() {
                            t.retire();
                            if t.expired.is_none() {
                                continue;
                            }
                        } else {
                            live += 1;
                            t.observed_live(now);
                        }
                        if let Some(d) = t.next_deadline(timeout) {
                            wait = wait.min(d);
                            nearest = Some(nearest.map_or(d, |n| n.min(d)));
                        }
                        readings
                            .push(super::DeadlineReading::at(&t, timeout, now).of(Some(h.root())));
                        taps.push(h.tap.clone());
                    }
                }
                // The shared stream covers unisolated passthroughs. Its idle
                // reading cannot own the gap between successive harnesses.
                if let Ok(t) = cargo_tracker.lock()
                    && t.executing
                {
                    if let Some(d) = t.next_deadline(timeout) {
                        wait = wait.min(d);
                        nearest = Some(nearest.map_or(d, |n| n.min(d)));
                    }
                    // Cargo's shared stream maps to no one verified process.
                    readings.push(super::DeadlineReading::at(&t, timeout, now));
                    taps.push(primary.clone());
                }
                let idle = state.activity.lock().ok().and_then(|clock| clock.idle(now));
                let elapsed = now.saturating_duration_since(started);
                if let Some(verdict) = ceilings.verdict(&readings, idle, elapsed) {
                    let verdict_at = Instant::now();
                    let charged = verdict
                        .charged
                        .and_then(|index| taps.get(index))
                        .and_then(Option::as_ref)
                        .or(primary.as_ref());
                    let candidates = super::candidates(&verdict, &readings);
                    super::enforce_deadline(
                        &console,
                        verdict,
                        super::Enforcement {
                            verdict_at,
                            exited: state.watchdog_done.exit().is_some(),
                            state_root: &state_root,
                            leader: &leader,
                            kind: super::Leader::Cargo,
                            candidates,
                            live_harnesses: Some(live),
                            presampler,
                            hung: &hung,
                            tap: charged,
                        },
                    );
                    return;
                }
                if finished {
                    return;
                }
                if exit.is_some() {
                    state.drains_done.sleep(WATCHDOG_POLL);
                    continue;
                }
                if let Some(wall) = ceilings.wall {
                    let left = wall.saturating_sub(started.elapsed());
                    wait = wait.min(left);
                    nearest = Some(nearest.map_or(left, |n| n.min(left)));
                }
                if let Some(idle) = idle {
                    let left = super::IDLE_TIMEOUT.saturating_sub(idle);
                    wait = wait.min(left);
                    nearest = Some(nearest.map_or(left, |n| n.min(left)));
                }
                // No tracker or harness lock is held here.
                presampler.tick(leader.dir(), nearest);
                state.watchdog_done.sleep(wait);
            }
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let console = &self.console;
        if let Err(error) = self.finish(console) {
            console.detail(&error.to_string());
        }
    }
}

#[derive(Debug)]
struct SessionDirectory(PathBuf);

impl Drop for SessionDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

#[derive(Debug)]
struct SessionPaths {
    socket: String,
    rustdoc: String,
    _dir: SessionDirectory,
    _anchor: Option<fs::File>,
}

fn bind_session(dir: &Path) -> io::Result<(SessionPaths, UnixListener)> {
    // Also guard direct session construction outside lane selection.
    runner_procfs(crate::process::procfs_is_own_namespace()).map_err(io::Error::other)?;
    let direct_socket = dir.join(SOCKET_NAME);
    let use_direct =
        direct_socket.to_str().is_some() && SocketAddr::from_pathname(&direct_socket).is_ok();
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    let owned = SessionDirectory(dir.to_path_buf());
    let anchor = if use_direct {
        None
    } else {
        Some(
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(dir)?,
        )
    };
    // Both /proc/PID/fd and /proc/PID/exe use the procfs read-credentials
    // check. Keep the directory descriptor open for the whole session. Cargo
    // and existing shim clients still get ordinary absolute filesystem paths,
    // while maintenance only has the one lock-owned directory to recover.
    let endpoint = anchor.as_ref().map_or_else(
        || dir.to_path_buf(),
        |fd| {
            PathBuf::from(format!(
                "/proc/{}/fd/{}",
                std::process::id(),
                fd.as_raw_fd()
            ))
        },
    );
    let endpoint = endpoint
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "shim endpoint is not UTF-8"))?;
    let socket = format!("{endpoint}/{SOCKET_NAME}");
    let rustdoc = format!("{endpoint}/{RUSTDOC_LINK}");
    symlink(own_exe(), &rustdoc)?;
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    Ok((
        SessionPaths {
            socket,
            rustdoc,
            _dir: owned,
            _anchor: anchor,
        },
        listener,
    ))
}

/// Why a connection does not get a pipe.
enum Refusal {
    /// Not cargo's direct child: the doctest runtool under rustdoc, or a nested
    /// run. Expected, and silent - and sanctioned to run unisolated even on a
    /// strict session, since its output is captured by its own parent.
    NotCargoChild,
    HandshakeIo(io::Error),
    AuthenticationIo(io::Error),
    SessionIo(io::Error),
    UnplannedExecutable {
        executable: String,
    },
    RebuiltExecutable {
        executable: String,
    },
    /// A strict session's build did not verify against the plan.
    UnverifiedBuild {
        detail: String,
    },
    RustdocWithoutCarrier,
    UnidentifiedRustdoc {
        package_dir: String,
    },
    UnknownRole {
        role: u8,
    },
    ExecutableHashFailed {
        executable: String,
        detail: String,
    },
    RunnerMismatch,
    RunnerExitedDuringHandshake,
    DuplicateConnection,
    SessionClosing,
    StatePoisoned(&'static str),
}

impl Refusal {
    fn observation(&self) -> Option<AttributionRefusal> {
        match self {
            Self::NotCargoChild => None,
            Self::HandshakeIo(error) => Some(AttributionRefusal::HandshakeIo {
                detail: error.to_string(),
            }),
            Self::AuthenticationIo(error) => Some(AttributionRefusal::AuthenticationIo {
                detail: error.to_string(),
            }),
            Self::SessionIo(error) => Some(AttributionRefusal::SessionIo {
                detail: error.to_string(),
            }),
            Self::UnplannedExecutable { executable } => {
                Some(AttributionRefusal::UnplannedExecutable {
                    executable: executable.clone(),
                })
            }
            Self::RebuiltExecutable { executable } => Some(AttributionRefusal::RebuiltExecutable {
                executable: executable.clone(),
            }),
            Self::UnverifiedBuild { detail } => Some(AttributionRefusal::UnverifiedBuild {
                detail: detail.clone(),
            }),
            Self::RustdocWithoutCarrier => Some(AttributionRefusal::RustdocWithoutCarrier),
            Self::UnidentifiedRustdoc { package_dir } => {
                Some(AttributionRefusal::UnidentifiedRustdoc {
                    package_dir: package_dir.clone(),
                })
            }
            Self::UnknownRole { role } => Some(AttributionRefusal::UnknownRole { role: *role }),
            Self::ExecutableHashFailed { executable, detail } => {
                Some(AttributionRefusal::ExecutableHashFailed {
                    executable: executable.clone(),
                    detail: detail.clone(),
                })
            }
            Self::RunnerMismatch => Some(AttributionRefusal::RunnerMismatch),
            Self::RunnerExitedDuringHandshake => {
                Some(AttributionRefusal::RunnerExitedDuringHandshake)
            }
            Self::DuplicateConnection => Some(AttributionRefusal::DuplicateConnection),
            Self::SessionClosing => Some(AttributionRefusal::SessionClosing),
            Self::StatePoisoned(name) => Some(AttributionRefusal::StatePoisoned {
                name: (*name).into(),
            }),
        }
    }

    fn detail(&self) -> String {
        self.observation()
            .map_or_else(String::new, |refusal| refusal.detail())
    }
}

/// Answer a connection that gets no pipe. A permissive session lets it run on
/// the shared stream, as it always has; a strict one refuses it (the shim then
/// exits) and records why, because a harness that cannot be attributed cannot
/// be accounted for. A closing or stopped session refuses in either mode.
///
/// A gated permissive session sends nothing to the shared stream ahead of its
/// gate: an established direct child waits the gate out first, and a peer of
/// unknown ancestry is refused, since it may be a direct child the gate holds.
fn answer(console: &ConsoleSession, stream: &UnixStream, rejection: &Rejection, s: &SessionState) {
    refuse_as(console, stream, &rejection.refusal, rejection.direct, s);
}

/// [`refuse_as`] for a peer established as cargo's direct child.
#[cfg(test)]
fn refuse(console: &ConsoleSession, stream: &UnixStream, refusal: &Refusal, s: &SessionState) {
    refuse_as(console, stream, refusal, true, s);
}

fn refuse_as(
    console: &ConsoleSession,
    stream: &UnixStream,
    refusal: &Refusal,
    direct: bool,
    s: &SessionState,
) {
    let mut refusal = refusal;
    let closing = Refusal::SessionClosing;
    if matches!(refusal, Refusal::NotCargoChild) {
        // Proven nested (or an ungated session): no gate wait, but nothing
        // affirmative once the session closes or a weighty session stops.
        if admits_nothing(s) {
            refusal = &closing;
        }
    } else if s.strict.is_none() && s.gate.is_some() && !matches!(refusal, Refusal::SessionClosing)
    {
        if direct {
            if await_verified_build(s).is_err() || admits_nothing(s) {
                refusal = &closing;
            }
        } else {
            if let Err(e) = send_verdict(stream, REFUSE, None) {
                console.detail(&format!("could not send harness refusal: {e}"));
            }
            s.context.warn(&format!(
                "a test harness of unknown ancestry was refused on a gated session: {}",
                refusal.detail()
            ));
            record_refusal(s, refusal);
            return;
        }
    }
    if matches!(refusal, Refusal::SessionClosing) {
        // A closing session or a stop refuses in either mode: a permissive
        // shim runs its program on a dropped connection or a PASSTHROUGH, and
        // a stop can land while another connection's build-gate expiry hook
        // is still recording the supersession that must precede any run.
        send_verdict(stream, REFUSE, None).ok();
        if !s.accepting.load(Ordering::Acquire) {
            // The lane has already entered teardown: no diagnostic or journal
            // write for a cancelled admission.
            return;
        }
        record_refusal(s, refusal);
        return;
    }
    if matches!(refusal, Refusal::NotCargoChild) {
        send_verdict(stream, PASSTHROUGH, None).ok();
        return;
    }
    if s.strict.is_some() {
        if let Err(e) = send_verdict(stream, REFUSE, None) {
            console.detail(&format!("could not send harness refusal: {e}"));
        }
    } else {
        let detail = refusal.detail();
        match send_verdict(stream, PASSTHROUGH, None) {
            Ok(()) => s.context.warn(&format!(
                "a test harness could not be isolated and runs on the shared stream: {detail}"
            )),
            Err(e) => s.context.warn(&format!(
                "a test harness could not be isolated ({detail}) or sent a shared-stream verdict ({e})"
            )),
        }
    }
    record_refusal(s, refusal);
}

fn record_refusal(s: &SessionState, refusal: &Refusal) {
    if let Some(sink) = s.sink.as_ref()
        && let Some(refusal) = refusal.observation()
    {
        StreamTap::new(sink, StreamSource::Process).emit(ObsEvent::AttributionRefused { refusal });
    }
}

/// Wait for one project filesystem lookup without making teardown wait for
/// its syscall. The reader owns its inputs, the cancellation flag and the
/// reply sender. The joined admission worker keeps the socket and accounting.
fn read_admission_path<T: Send + 'static>(
    s: &SessionState,
    read: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> Result<T, Refusal> {
    if !s.accepting.load(Ordering::Acquire) {
        return Err(Refusal::SessionClosing);
    }
    let accepting = Arc::clone(&s.accepting);
    let (send, recv) = mpsc::sync_channel(1);
    // Each admission worker waits for at most one reader. It drops the
    // receiver only when the session closes, so it cannot start a replacement.
    let _reader = thread::Builder::new()
        .spawn(move || {
            if accepting.load(Ordering::Acquire) {
                send.send(read(&accepting)).ok();
            }
        })
        .map_err(Refusal::SessionIo)?;
    loop {
        let reply = recv.recv_timeout(WATCHDOG_POLL);
        if !s.accepting.load(Ordering::Acquire) {
            return Err(Refusal::SessionClosing);
        }
        match reply {
            Ok(value) => return Ok(value),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Refusal::SessionIo(io::Error::other(
                    "harness admission filesystem worker stopped without a result",
                )));
            }
        }
    }
}

/// A derived carrier admits rustdoc per library, by the package directory the
/// handshake names: `Some(package)` when that library's manifest opts out of
/// doctests and it is to be declined, `None` to run it. A directory the table
/// does not hold - or none at all - is refused: only a positively identified
/// library may be either run or declined. Sessions without a table (every
/// other lane) admit any rustdoc the carrier flag allows.
fn rustdoc_declined(s: &SessionState, package_dir: &OsStr) -> Result<Option<String>, Refusal> {
    let Some(table) = s
        .strict
        .as_ref()
        .and_then(|plan| plan.rustdoc_admission.as_ref())
    else {
        return Ok(None);
    };
    let library = if package_dir.is_empty() {
        None
    } else {
        let path = PathBuf::from(package_dir);
        let canonical = read_admission_path(s, move |_| super::canonical_package_dir(&path))?;
        table.get(&canonical)
    };
    match library {
        None => Err(Refusal::UnidentifiedRustdoc {
            package_dir: package_dir
                .to_str()
                .map_or_else(|| format!("{package_dir:?}"), str::to_owned),
        }),
        Some(lib) if !lib.doctested => Ok(Some(lib.package.clone())),
        Some(_) => Ok(None),
    }
}

/// Wait for the session's build verdict, when the caller holds the build to a
/// plan. A strict session admits only a clean build; a permissive one admits
/// whatever the verdict - the caller records what it means for the lane's
/// inventory - having waited only so nothing runs before the compared files
/// were hashed. A closing session or a stop ends the wait as a refusal.
fn await_verified_build(s: &SessionState) -> Result<(), Refusal> {
    let Some(gate) = &s.gate else {
        return Ok(());
    };
    let closed = || !s.accepting.load(Ordering::Acquire) || s.context.stop.is_requested();
    // The gate publishes an expiry only after its hook recorded the
    // supersession, so every connection may wait on it directly. The closed
    // check after the wait catches a stop that arrived while it ran.
    let verdict = gate.wait(GATE_PENDING_BOUND, closed);
    if closed() {
        return Err(Refusal::SessionClosing);
    }
    match verdict {
        None => Err(Refusal::SessionClosing),
        Some(GateState::Clean) => Ok(()),
        Some(state) if s.strict.is_some() => Err(Refusal::UnverifiedBuild {
            detail: state.describe(),
        }),
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
fn accept_one(stream: &UnixStream, s: &Arc<SessionState>) -> Result<(), Refusal> {
    accept_before(stream, s, Instant::now() + HELLO_TIMEOUT).map_err(|r| r.refusal)
}

/// A refusal and whether the peer had been established as the root cargo's
/// direct child when it arose. On a gated session only an established direct
/// child may wait out the gate and then fall back to the shared stream; a
/// peer of unknown ancestry could be a direct child that the gate must hold.
struct Rejection {
    refusal: Refusal,
    direct: bool,
}

impl From<Refusal> for Rejection {
    fn from(refusal: Refusal) -> Self {
        Self {
            refusal,
            direct: true,
        }
    }
}

impl Rejection {
    fn unestablished(refusal: Refusal) -> Self {
        Self {
            refusal,
            direct: false,
        }
    }
}

/// Whether `peer`, which is not the root cargo's child, provably descends from
/// the root cargo generation through at least one other process. A parent
/// mismatch alone proves nothing: Linux reparents a dying cargo's children
/// before cargo reads as a zombie, so an orphaned direct shim can look like a
/// nested one. Any unreadable link, a parent younger than its child (a reused
/// pid) or a chain that ends elsewhere is no proof.
fn nested_under_cargo(s: &SessionState, peer: &ProcStat) -> bool {
    let (Some(root), start) = (
        Pid::new(s.cargo_pid.load(Ordering::Acquire)),
        s.cargo_start.load(Ordering::Acquire),
    ) else {
        return false;
    };
    if start == 0 {
        return false;
    }
    let mut child_start = peer.start().get();
    let mut parent = peer.parent();
    for _ in 0..MAX_ANCESTRY {
        let Some(pid) = parent else {
            return false;
        };
        let Ok(stat) = ProcStat::read(pid) else {
            return false;
        };
        if stat.start().get() > child_start {
            return false;
        }
        if pid == root {
            return stat.start().get() == start && !matches!(stat.state(), 'Z' | 'X');
        }
        child_start = stat.start().get();
        parent = stat.parent();
    }
    false
}

/// Whether the session answers nothing affirmative now: it is closing, or a
/// stop arrived on a session (strict or gated) whose verdicts carry weight.
fn admits_nothing(s: &SessionState) -> bool {
    !s.accepting.load(Ordering::Acquire)
        || ((s.strict.is_some() || s.gate.is_some()) && s.context.stop.is_requested())
}

fn accept_before(
    stream: &UnixStream,
    s: &Arc<SessionState>,
    deadline: Instant,
) -> Result<(), Rejection> {
    // SO_PEERCRED supplies the kernel's PID at connect time. Check the direct
    // cargo parent before trusting a hello or touching the build gate.
    let pid =
        peer_pid(stream).map_err(|e| Rejection::unestablished(Refusal::AuthenticationIo(e)))?;
    let stat =
        ProcStat::read(pid).map_err(|e| Rejection::unestablished(Refusal::AuthenticationIo(e)))?;
    let root = Pid::new(s.cargo_pid.load(Ordering::Acquire));
    if root.is_none() || stat.parent() != root {
        // Nested shims write their hello first, including existing clients.
        // Drain it so closing the stream cannot discard their passthrough.
        recv_hello(stream, deadline).ok();
        // A gated or strict session sanctions a non-direct peer only on
        // proof of nesting, without waiting on the gate or counting as the
        // arrival that ends the build stream: a nested cargo under a build
        // script must not hold up the build it is part of.
        let weighty = s.strict.is_some() || s.gate.is_some();
        if weighty && !nested_under_cargo(s, &stat) {
            return Err(Rejection::unestablished(Refusal::AuthenticationIo(
                io::Error::other(
                    "a peer that is not cargo's direct child could not be traced to the \
                     session's cargo through its ancestry",
                ),
            )));
        }
        return Err(Rejection::unestablished(Refusal::NotCargoChild));
    }
    Ok(admit_direct(stream, s, deadline, pid, &stat, root)?)
}

/// Admit a peer established as the root cargo's direct child.
fn admit_direct(
    stream: &UnixStream,
    s: &Arc<SessionState>,
    deadline: Instant,
    pid: Pid,
    stat: &ProcStat,
    root: Option<Pid>,
) -> Result<(), Refusal> {
    let identity = stat.identity();
    let verified = authenticate_runner(pid, identity);
    let hello = recv_hello(stream, deadline).map_err(Refusal::HandshakeIo);
    let pidfd = verified?;
    let (role, named) = hello?;
    // An authenticated runner or doctest rustdoc proves cargo's build is
    // over, which is what lets the stdout drain end the build stream.
    if let Some(gate) = &s.gate
        && matches!(role, ROLE_HARNESS | ROLE_RUSTDOC)
    {
        gate.arrive();
    }
    // The hello deadline bounds transport. The lane watchdog stays active
    // throughout the build gate wait and the project filesystem reads.
    await_verified_build(s)?;
    // The library a derived carrier's rustdoc is for, when its manifest opts
    // out of doctests: decided here, acted on once the peer is authenticated.
    let (source, declined) = match role {
        ROLE_HARNESS => {
            // Cargo's artifact stream and the accounting plan identify
            // executable paths as UTF-8 strings. Lossy conversion could
            // assign a harness to a different planned unit. Keep the
            // permissive shared-stream fallback until those paths can be
            // represented without loss from planning through accounting.
            let executable = named.into_string().map_err(|path| {
                Refusal::HandshakeIo(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("harness executable path is not UTF-8: {path:?}"),
                ))
            })?;
            if let Some(plan) = &s.strict {
                let Some(planned) = plan.known.get(&executable) else {
                    return Err(Refusal::UnplannedExecutable { executable });
                };
                // The last check before this harness runs: the file cargo is
                // about to exec is the one the plan enumerated, byte for
                // byte. A path match alone admits whatever a later build
                // wrote there.
                let path = PathBuf::from(executable.as_str());
                let hash = read_admission_path(s, move |accepting| {
                    FileHash::read(&path, || !accepting.load(Ordering::Acquire))
                })?;
                match hash.record(HashSite::Handshake) {
                    Ok(now) if &now == planned => {}
                    Ok(_) => {
                        return Err(Refusal::RebuiltExecutable { executable });
                    }
                    Err(e) => {
                        return Err(Refusal::ExecutableHashFailed {
                            executable,
                            detail: e.to_string(),
                        });
                    }
                }
            }
            (StreamSource::Harness { executable }, None)
        }
        ROLE_RUSTDOC => {
            if s.strict.as_ref().is_some_and(|plan| !plan.rustdoc) {
                return Err(Refusal::RustdocWithoutCarrier);
            }
            (StreamSource::Rustdoc, rustdoc_declined(s, &named)?)
        }
        role => return Err(Refusal::UnknownRole { role }),
    };
    let current = ProcStat::read(pid).map_err(Refusal::AuthenticationIo)?;
    if current.identity() != identity || current.parent() != root {
        return Err(Refusal::RunnerExitedDuringHandshake);
    }
    let fresh = s
        .seen
        .lock()
        .map_err(|_| Refusal::StatePoisoned("peer identity"))?
        .insert(identity);
    if !fresh {
        return Err(Refusal::DuplicateConnection);
    }
    // A strict or gated session admits nothing once a stop is requested, even
    // after a settled gate: the run is ending and nothing may run past it.
    if admits_nothing(s) {
        return Err(Refusal::SessionClosing);
    }
    // A strict decline waives execution, so only an acknowledged journal
    // append may let rustdoc exit successfully.
    if let Some(package) = declined {
        if !s.sink.as_ref().is_some_and(|sink| {
            StreamTap::new(sink, StreamSource::Rustdoc)
                .emit_acknowledged(ObsEvent::DoctestDeclined { package })
        }) {
            return Err(Refusal::SessionIo(io::Error::other(
                "could not append the rustdoc decline to the accounting journal",
            )));
        }
        return send_verdict(stream, DECLINE, None).map_err(Refusal::SessionIo);
    }
    hand_off_pipe(stream, s, source, pidfd, identity)
}

fn authenticate_runner(pid: Pid, identity: ProcIdentity) -> Result<OwnedFd, Refusal> {
    if !same_exe(pid.get()).map_err(Refusal::AuthenticationIo)? {
        return Err(Refusal::RunnerMismatch);
    }
    let verified = VerifiedProcess::open(identity, None).map_err(|refusal| match refusal {
        PidfdRefusal::OpenFailed(errno) => {
            let error = io::Error::from_raw_os_error(errno);
            Refusal::AuthenticationIo(io::Error::new(
                error.kind(),
                format!("pidfd_open for runner PID {} failed: {error}", pid.get()),
            ))
        }
        PidfdRefusal::Unverified => Refusal::AuthenticationIo(io::Error::other(
            "could not verify runner identity immediately before pidfd_open",
        )),
        PidfdRefusal::IdentityChanged => Refusal::RunnerExitedDuringHandshake,
    })?;
    Ok(verified.into_pidfd())
}

fn hand_off_pipe(
    stream: &UnixStream,
    s: &Arc<SessionState>,
    source: StreamSource,
    pidfd: OwnedFd,
    identity: ProcIdentity,
) -> Result<(), Refusal> {
    let (reader, writer) = pipe().map_err(Refusal::SessionIo)?;
    let label = format!("{} stdout", source.describe());
    let harness = Arc::new(Harness {
        pidfd: Mutex::new(Some(pidfd)),
        admitted: AtomicBool::new(false),
        pid: identity.pid().get(),
        start: identity.start().get(),
        tracker: Mutex::new(TestTracker::tracking(Arc::clone(&s.activity))),
        eof: AtomicBool::new(false),
        tap: s.sink.as_ref().map(|sink| StreamTap::new(sink, source)),
    });
    let (ready, delivered) = mpsc::sync_channel::<()>(1);
    let state = Arc::clone(s);
    let draining = Arc::clone(&harness);
    {
        // Register the drain before any peer can receive a pipe. Finish
        // takes this same list, even if delivery is still in progress.
        let mut admissions = s
            .admissions
            .lock()
            .map_err(|_| Refusal::StatePoisoned("admissions"))?;
        if !s.accepting.load(Ordering::Acquire) {
            return Err(Refusal::SessionClosing);
        }
        let handle = thread::Builder::new()
            .spawn(move || {
                if delivered.recv().is_ok() {
                    drain_harness(
                        reader,
                        &state,
                        &draining.tracker,
                        &draining.eof,
                        draining.tap.clone(),
                    )
                } else {
                    draining.eof.store(true, Ordering::Release);
                    Ok(())
                }
            })
            .map_err(Refusal::SessionIo)?;
        admissions.peers.push(Peer {
            harness: Arc::clone(&harness),
            drain: Some(Drain {
                label,
                thread: handle,
            }),
        });
    }
    if admits_nothing(s) {
        return Err(Refusal::SessionClosing);
    }
    send_verdict(stream, ACCEPT, Some(writer.as_raw_fd())).map_err(Refusal::SessionIo)?;
    drop(writer);
    harness.admitted.store(true, Ordering::Release);
    ready.send(()).ok();
    Ok(())
}

/// Drain one harness's pipe through its own reconstructor, and hand the
/// rendered text to the shared stdout buffer as ONE block when the stream ends.
///
/// One block, not line by line: harnesses run one after another, but a
/// lagging drain's tail could otherwise land after the next harness's
/// `running N tests`, and the parser resets its section state there - the
/// shape that used to drop failures from the roster.
fn drain_harness(
    reader: OwnedFd,
    state: &SessionState,
    tracker: &Mutex<TestTracker>,
    eof: &AtomicBool,
    tap: Option<StreamTap>,
) -> io::Result<()> {
    let mut reader = fs::File::from(reader);
    let mut recon = JsonReconstructor::new(tap);
    let mut pending = Vec::new();
    let mut block: Vec<String> = Vec::new();
    let mut bytes = [0_u8; 4096];
    let end = loop {
        match pipe_capture::read(&mut reader, &mut bytes, &state.drain_cancel) {
            Ok(PipeRead::Data(n)) => {
                for &byte in &bytes[..n] {
                    if byte == b'\n' {
                        block.extend(render_line(&mut pending, &mut recon, tracker));
                    } else {
                        pending.push(byte);
                    }
                }
            }
            Ok(PipeRead::Eof) => break Ok(StreamEnd::Eof),
            Err(error) => break Err(error),
            // Drain cancellation while the pipe is still open: something left
            // behind holds it, and whatever it has not written yet is lost.
            Ok(PipeRead::Stopped) => break Ok(StreamEnd::Cancelled),
        }
    };
    if !pending.is_empty() {
        block.extend(recon.unframed(&pending));
    }
    // Display only: the closure is synthesized text, so it goes to the
    // rendered block and never to the sink - the reconstructor reports only
    // records it parsed, and this one is detached from the tap.
    let tap = recon.tap.take();
    block.extend(close_unfinished_suite(&mut recon, tracker));
    if let Ok(mut buf) = state.stdout.lock() {
        for line in block {
            buf.extend_from_slice(line.as_bytes());
            buf.push(b'\n');
        }
    }
    if let Some(tap) = &tap {
        tap.emit(ObsEvent::StreamEnded {
            end: end.as_ref().copied().unwrap_or(StreamEnd::ReadError),
        });
    }
    eof.store(true, Ordering::Release);
    end.map(|_| ())
}

fn render_line(
    pending: &mut Vec<u8>,
    recon: &mut JsonReconstructor,
    tracker: &Mutex<TestTracker>,
) -> Vec<String> {
    if pending.last() == Some(&b'\r') {
        pending.pop();
    }
    let rendered = recon.observe(&*pending, tracker);
    pending.clear();
    rendered
}

/// Close a suite this stream opened and never summarised: its harness died
/// mid-suite, and nothing more can arrive on the stream.
///
/// Without it the block ends with an open suite, the failures the harness DID
/// report before dying are never rendered (the reconstructor holds them for a
/// summary), and the whole run's completeness count goes inconsistent. The
/// closure renders those real failures and a FAILED summary. It deliberately
/// does not file the in-flight test as a failure: that name comes from the
/// harness's own output, so it is printed as a suspect line and nothing more.
/// Its passed count is zero - the dead suite's passes never reached a summary -
/// which only matters on a run that is red anyway.
fn close_unfinished_suite(
    recon: &mut JsonReconstructor,
    tracker: &Mutex<TestTracker>,
) -> Vec<String> {
    if !recon.suite_open() {
        return Vec::new();
    }
    let Ok(t) = tracker.lock() else {
        return Vec::new();
    };
    let mut suspects: Vec<String> = t.current.keys().cloned().collect();
    drop(t);
    suspects.sort();
    let mut out = Vec::new();
    if !suspects.is_empty() {
        out.push(format!(
            "brokkr: this test harness ended with its suite still open; suspects from unfinished tests: {}",
            suspects.join(", ")
        ));
    }
    let summary = super::libtest_json::SuiteSummary::aborted(recon.failures.len() as u64);
    out.extend(recon.render_suite_summary(&summary));
    out
}

fn peer_pid(stream: &UnixStream) -> io::Result<Pid> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = UCRED_SIZE;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if cred.uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runner uid differs",
        ));
    }
    u32::try_from(cred.pid)
        .ok()
        .and_then(Pid::new)
        .ok_or_else(|| io::Error::other("invalid peer pid"))
}

#[cfg(test)]
fn proc_parent(pid: u32) -> io::Result<u32> {
    let pid = Pid::new(pid).ok_or_else(|| io::Error::other("invalid pid"))?;
    ProcStat::read(pid)?
        .parent()
        .map(Pid::get)
        .ok_or_else(|| io::Error::other("missing parent pid"))
}

/// An unverified pidfd for a process the caller itself owns: its own child,
/// not yet reaped, so the pid cannot have been recycled.
#[cfg(test)]
pub(super) fn open_pidfd(pid: u32) -> io::Result<OwnedFd> {
    pidfd::open_own(pid)
}

fn pidfd_exited(fd: &OwnedFd) -> io::Result<bool> {
    loop {
        match pidfd::wait(fd, Duration::ZERO) {
            PidfdWait::Exited => return Ok(true),
            PidfdWait::TimedOut => return Ok(false),
            PidfdWait::Failed(error) => return Err(error),
            PidfdWait::Interrupted => {}
        }
    }
}

/// Wait up to `wait` for the process behind `fd` to exit; true once it has.
/// A pidfd turns readable at exit, so the waiter wakes then, not a poll later.
#[cfg(test)]
pub(super) fn pidfd_wait(fd: &OwnedFd, wait: Duration) -> bool {
    matches!(pidfd::wait(fd, wait), PidfdWait::Exited)
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((unsafe { OwnedFd::from_raw_fd(fds[0]) }, unsafe {
        OwnedFd::from_raw_fd(fds[1])
    }))
}

/// Send the one-byte verdict, with `fd` attached as `SCM_RIGHTS` when given.
fn send_verdict(stream: &UnixStream, verdict: u8, fd: Option<RawFd>) -> io::Result<()> {
    let mut byte = [verdict];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // cmsghdr needs native alignment; a byte array would make CMSG_DATA UB.
    let mut control = [0_usize; 8];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    unsafe {
        if let Some(fd) = fd {
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(FD_SIZE) as usize;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::other("no fd control space"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(FD_SIZE) as usize;
            std::ptr::write(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd);
        }
        loop {
            match libc::sendmsg(
                stream.as_raw_fd(),
                &msg,
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            ) {
                1 => return Ok(()),
                0 => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }
}

/// The shim's handshake: its role, then the executable it is about to run
/// or the package directory for rustdoc, as length-prefixed raw bytes.
fn send_hello(stream: &UnixStream, role: u8, executable: &[u8]) -> io::Result<()> {
    let len = u32::try_from(executable.len())
        .map_err(|_| io::Error::other("executable path too long"))?;
    let mut message = Vec::with_capacity(5 + executable.len());
    message.push(role);
    message.extend_from_slice(&len.to_le_bytes());
    message.extend_from_slice(executable);
    (&*stream).write_all(&message)
}

/// Read a shim's handshake, bounded in time and size: a peer that sends
/// nothing, or a length no path has, is not a shim.
fn recv_hello(stream: &UnixStream, deadline: Instant) -> io::Result<(u8, OsString)> {
    let mut head = [0_u8; 5];
    read_exact_before(stream, &mut head, deadline)?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);
    if len > HELLO_PATH_BYTES {
        return Err(io::Error::other(format!(
            "handshake claims a {len}-byte path"
        )));
    }
    let mut path = vec![0_u8; len as usize];
    read_exact_before(stream, &mut path, deadline)?;
    Ok((head[0], OsString::from_vec(path)))
}

fn read_exact_before(
    stream: &UnixStream,
    mut bytes: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    let mut stream = stream;
    while !bytes.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "harness hello timed out",
            ));
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(bytes) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// What a shim learned from the session it connected to.
enum Verdict {
    Accept(OwnedFd),
    Passthrough,
    Refuse,
    /// A derived doctest carrier declined this library: exit 0, run nothing.
    Decline,
}

/// Receive the verdict: the pipe to put on fd 1, leave to run unisolated, or a
/// refusal.
fn recv_verdict(stream: &UnixStream) -> io::Result<Verdict> {
    let mut byte = [0_u8];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut control = [0_usize; 8];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    // Limit the buffer to one descriptor without alignment padding. Linux
    // closes any excess descriptors and reports MSG_CTRUNC.
    let fd_message_len = unsafe { libc::CMSG_LEN(FD_SIZE) as usize };
    loop {
        // An interrupted receive is not a missing verdict: retry it, so a
        // signal cannot turn a live session's answer into a fallback exec.
        msg.msg_controllen = fd_message_len;
        msg.msg_flags = 0;
        match unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, 0) } {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "missing shim verdict",
                ));
            }
            1 => break,
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    // Take ownership before validating the status so a rejected reply also
    // closes any fd the kernel installed.
    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    let fd = if !cmsg.is_null()
        && unsafe {
            (*cmsg).cmsg_level == libc::SOL_SOCKET
                && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                && (*cmsg).cmsg_len == fd_message_len
        } {
        Some(unsafe { OwnedFd::from_raw_fd(std::ptr::read(libc::CMSG_DATA(cmsg).cast::<RawFd>())) })
    } else {
        None
    };
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated shim verdict control data",
        ));
    }
    match (byte[0], fd) {
        (ACCEPT, Some(fd)) => Ok(Verdict::Accept(fd)),
        (PASSTHROUGH, None) => Ok(Verdict::Passthrough),
        (REFUSE, None) => Ok(Verdict::Refuse),
        (DECLINE, None) => Ok(Verdict::Decline),
        (ACCEPT, None) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing stdout fd",
        )),
        (PASSTHROUGH | REFUSE | DECLINE, Some(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected stdout fd on shim verdict",
        )),
        (status, _) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown shim verdict byte {status}"),
        )),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ShimInvocation<'a> {
    Harness(&'a [OsString]),
    Rustdoc(&'a [OsString]),
}

/// Run the private invocation selected at startup. A successful exec
/// replaces the shim. Otherwise return its decline or failure status.
#[allow(clippy::print_stderr)] // Subprocess protocol error; the parent owns operator rendering.
pub(crate) fn run_invocation(invocation: ShimInvocation<'_>) -> i32 {
    let end = match invocation {
        ShimInvocation::Harness(args) => run_shim(ROLE_HARNESS, args, true),
        ShimInvocation::Rustdoc(args) => {
            let mut command = vec!["rustdoc".into()];
            command.extend_from_slice(args);
            // Version probes need their original stdout and never connect.
            run_shim(ROLE_RUSTDOC, &command, rustdoc_runs_doctests(args))
        }
    };
    match end {
        ShimEnd::Declined => 0,
        ShimEnd::Failed(error) => {
            eprintln!("brokkr harness shim: {error}");
            1
        }
    }
}

/// Whether a rustdoc argv runs doctests: `--test`, given directly or inside an
/// `@path` argument file (cargo moves a long rustdoc command line into one).
/// An argument file that cannot be read counts as running them: the
/// handshake then decides, so an unreadable file can never slip a doctest run
/// past a strict session. The file is read by name and unbounded on purpose:
/// rustdoc reads the same path next, so a FIFO or huge file would hold it up
/// just the same, and the shim adds no hazard of its own.
fn rustdoc_runs_doctests(args: &[OsString]) -> bool {
    args.iter().any(|arg| {
        let bytes = arg.as_bytes();
        if bytes == b"--test" {
            return true;
        }
        let Some(path) = bytes.strip_prefix(b"@") else {
            return false;
        };
        fs::read(OsStr::from_bytes(path)).map_or(true, |content| {
            content.split(|b| *b == b'\n').any(|line| line == b"--test")
        })
    })
}

/// How a shim that did not exec ends.
enum ShimEnd {
    /// The session declined this rustdoc: exit successfully.
    Declined,
    Failed(io::Error),
}

/// Obtain this harness's pipe if the run offers one, then exec the program.
///
/// On an ungated permissive session every way isolation can fail short of a
/// pipe - no socket in the environment, a socket nobody answers, a passthrough
/// verdict - execs the program unisolated on the stdout it already has. That
/// is the doctest runtool (rustdoc captures its output) and any nested cargo.
/// On a strict session, and on a gated one (whose build is still being
/// compared when a lost verdict would let the program run), only a
/// passthrough verdict may do that; any failure to get a verdict, and a
/// refusal, end the shim here instead, without the exec. A listener that died
/// mid-run, an admission worker that panicked or an interrupted receive would
/// otherwise run a harness ahead of the gate.
fn run_shim(role: u8, args: &[OsString], handshake: bool) -> ShimEnd {
    let Some((program, rest)) = args.split_first() else {
        return ShimEnd::Failed(io::Error::other("missing harness program"));
    };
    let environment = crate::startup::environment();
    let value = |key: &str| environment.get(OsStr::new(key));
    let strict = value(HARNESS_STRICT_ENV).is_some();
    let gated = value(HARNESS_GATED_ENV).is_some();
    // A harness names the executable cargo asked it to run; a rustdoc names
    // the package directory cargo runs it for (cargo's own environment for
    // the doctest invocation), which a derived carrier admits it by.
    let named = if role == ROLE_RUSTDOC {
        value("CARGO_MANIFEST_DIR").map_or(OsStr::new(""), OsString::as_os_str)
    } else {
        program.as_os_str()
    };
    let verdict = if handshake {
        value(HARNESS_SOCKET_ENV)
            .ok_or_else(|| io::Error::other("no harness session in the environment"))
            .and_then(UnixStream::connect)
            .and_then(|stream| {
                send_hello(&stream, role, named.as_bytes())?;
                recv_verdict(&stream)
            })
    } else {
        Ok(Verdict::Passthrough)
    };
    match verdict {
        Ok(Verdict::Accept(pipe)) => {
            // SAFETY: both fds are valid; dup2 onto fd 1 is the documented use.
            if unsafe { libc::dup2(pipe.as_raw_fd(), libc::STDOUT_FILENO) } < 0 {
                return ShimEnd::Failed(io::Error::last_os_error());
            }
        }
        Ok(Verdict::Passthrough) => {}
        Ok(Verdict::Decline) => return ShimEnd::Declined,
        Ok(Verdict::Refuse) => {
            return ShimEnd::Failed(io::Error::other(format!(
                "the harness session refused to run {}: it cannot be attributed to a planned \
                 test binary or library, or the session is closing",
                crate::output::path(Path::new(program))
            )));
        }
        Err(e) if strict || gated => {
            let session = if strict { "strict" } else { "gated" };
            return ShimEnd::Failed(io::Error::other(format!(
                "no verdict from the {session} harness session ({e}); not running {} unisolated",
                crate::output::path(Path::new(program))
            )));
        }
        Err(_) => {}
    }
    let mut cmd = Command::new(program);
    cmd.args(rest).env_clear().envs(environment);
    // What steers cargo and rustdoc at this run's shim goes no further than
    // the program cargo meant to run: a test that runs cargo or rustdoc gets
    // the toolchain's own.
    for name in HARNESS_EXEC_UNSET {
        cmd.env_remove(name);
    }
    for (key, value) in environment {
        let is_runner = key
            .to_str()
            .is_some_and(|k| k.starts_with(RUNNER_ENV_PREFIX) && k.ends_with(RUNNER_ENV_SUFFIX));
        if is_runner && value.to_string_lossy().contains(RUNNER_ARG) {
            cmd.env_remove(key);
        }
    }
    ShimEnd::Failed(cmd.exec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_runner::TEST_TIMEOUT;

    #[test]
    fn shim_preserves_presence_based_strictness_and_scrubs_its_exec() {
        use brokkr_child_env::{MARKER_FIFO_ENV, RUSTDOC_ENV};

        const FIXTURE: &str = "BROKKR_HARNESS_SHIM_EXEC_TEST_CHILD";
        if std::env::var_os(FIXTURE).is_some() {
            let end = run_shim(ROLE_HARNESS, &["/usr/bin/env".into()], true);
            let session = if std::env::var_os(HARNESS_STRICT_ENV).is_some() {
                "strict"
            } else {
                "gated"
            };
            assert!(matches!(end, ShimEnd::Failed(error)
                if error.to_string().contains(&format!("no verdict from the {session} harness session"))));
            return;
        }

        let executable = std::env::current_exe().expect("test executable");
        let shim_runner = crate::rustflags::runner_env_var("shim-fixture");
        let plain_runner = crate::rustflags::runner_env_var("plain-fixture");
        let cases = [
            (None, None),
            (Some(""), None),
            (Some("0"), None),
            (Some("1"), None),
            (None, Some("")),
            (None, Some("1")),
        ];
        for (strict, gated) in cases {
            let execs = strict.is_none() && gated.is_none();
            let mut cmd = Command::new(&executable);
            cmd.args([
                "--exact",
                "test_runner::harness_shim::tests::shim_preserves_presence_based_strictness_and_scrubs_its_exec",
            ])
            .env_clear()
            .env(FIXTURE, "1")
            .env(HARNESS_SOCKET_ENV, "")
            .env(RUSTDOC_ENV, "/custom-rustdoc")
            .env(&shim_runner, format!("prefix{RUNNER_ARG}suffix"))
            .env(&plain_runner, "other-runner")
            .env(MARKER_FIFO_ENV, "/fifo");
            if let Some(value) = strict {
                cmd.env(HARNESS_STRICT_ENV, value);
            }
            if let Some(value) = gated {
                cmd.env(HARNESS_GATED_ENV, value);
            }
            let output = cmd.output().expect("run shim fixture");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{strict:?} {gated:?}: {stdout}");
            assert_eq!(stdout.contains("/fifo"), execs, "{stdout}");
            assert_eq!(stdout.contains("other-runner"), execs, "{stdout}");
            for key in [
                HARNESS_SOCKET_ENV,
                HARNESS_STRICT_ENV,
                HARNESS_GATED_ENV,
                RUSTDOC_ENV,
                &shim_runner,
            ] {
                assert!(!stdout.contains(&format!("{key}=")), "{stdout}");
            }
        }
    }

    #[test]
    fn a_session_collision_leaves_the_existing_directory_alone() {
        let dir = crate::test_scratch::SCRATCH.dir("harness_shim", "session_collision");
        let owned = dir.join(RUSTDOC_LINK);
        fs::write(&owned, b"existing file").expect("write existing entry");
        let err = bind_session(&dir).expect_err("cannot adopt existing directory");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(owned).expect("read existing entry"),
            b"existing file"
        );
        assert!(!dir.join(SOCKET_NAME).exists());
    }

    #[test]
    fn a_session_with_a_long_path_uses_a_short_socket_name() {
        let root = crate::test_scratch::SCRATCH.dir("harness_shim", "session_bind_failure");
        let dir = root.join("s".repeat(108));
        let (paths, listener) = bind_session(&dir).expect("bind through the procfs alias");
        assert!(UnixStream::connect(&paths.socket).is_ok());
        assert!(dir.join(SOCKET_NAME).exists());
        drop(listener);
        drop(paths);
        assert!(!dir.exists());
    }

    #[test]
    fn shim_worker_starts_are_fallible() {
        use crate::process::worker::REFUSE_AFTER;
        let console = &crate::output::ConsoleSession::new();
        let context = RunContext::new(super::super::StopSignal::new(|| false), |_| {});
        let root = crate::test_scratch::SCRATCH.dir("harness_shim", "worker_failure");
        let session = Session::new_in(
            console,
            &root,
            Arc::new(Mutex::new(Vec::new())),
            None,
            None,
            None,
            context,
            Activity::shared(Instant::now(), TEST_TIMEOUT),
        )
        .expect("session");
        REFUSE_AFTER.set(Some(0));
        assert!(session.run_acceptor(console).is_err());
        let mut child = std::process::Command::new("true").spawn().expect("child");
        let leader = Arc::new(super::super::LeaderHandle::new(&child));
        REFUSE_AFTER.set(Some(0));
        let monitor = session.watchdog(
            console,
            root,
            Arc::clone(&leader),
            Arc::new(Mutex::new(TestTracker::default())),
            Arc::new(Mutex::new(None)),
            &Ceilings::shared_harness(),
            Instant::now(),
            None,
        );
        while leader.try_reap(&mut child).expect("poll child").is_none() {
            leader.wait_exit(console, Duration::from_millis(10));
        }
        assert!(monitor.is_err());
    }

    #[test]
    fn session_has_distinct_socket_and_rustdoc_entrypoint() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let context = RunContext::new(super::super::StopSignal::new(|| false), |_| {});
        let root = crate::test_scratch::SCRATCH.dir("harness_shim", "session_paths");
        let first = Session::new_in(
            console,
            &root,
            Arc::clone(&stdout),
            None,
            None,
            None,
            context.clone(),
            Activity::shared(Instant::now(), TEST_TIMEOUT),
        )
        .expect("first session");
        let second = Session::new_in(
            console,
            &root,
            stdout,
            None,
            None,
            None,
            context,
            Activity::shared(Instant::now(), TEST_TIMEOUT),
        )
        .expect("second session");
        assert_ne!(first.socket(), second.socket());
        assert_eq!(
            fs::read_link(first.rustdoc()).expect("rustdoc symlink"),
            own_exe()
        );
        assert!(!own_exe().to_string_lossy().contains(char::is_whitespace));
        assert!(same_exe(std::process::id()).expect("own exe readable"));
    }

    #[test]
    fn fd_handoff_preserves_pipe_eof() {
        let (a, b) = UnixStream::pair().expect("socket pair");
        let (reader, writer) = pipe().expect("pipe");
        let mut reader = fs::File::from(reader);
        send_verdict(&a, ACCEPT, Some(writer.as_raw_fd())).expect("send fd");
        let Verdict::Accept(pipe) = recv_verdict(&b).expect("recv") else {
            panic!("an accept carries a pipe");
        };
        let mut received = fs::File::from(pipe);
        drop(writer);
        received.write_all(b"ok").expect("write");
        drop(received);
        let mut out = Vec::new();
        reader.read_to_end(&mut out).expect("read");
        assert_eq!(out, b"ok");
    }

    /// A refused peer is told to run unisolated, not left to fail: the doctest
    /// runtool under rustdoc is refused by design, and a hard failure there
    /// failed every doctest.
    #[test]
    fn a_passthrough_verdict_carries_no_pipe() {
        let (a, b) = UnixStream::pair().expect("socket pair");
        send_verdict(&a, PASSTHROUGH, None).expect("send");
        assert!(matches!(
            recv_verdict(&b).expect("recv"),
            Verdict::Passthrough
        ));
        send_verdict(&a, REFUSE, None).expect("send");
        assert!(matches!(recv_verdict(&b).expect("recv"), Verdict::Refuse));
    }

    /// The handshake carries the executable cargo asked the runner to run,
    /// which is the only place cargo states which test binary a harness is.
    #[test]
    fn the_handshake_round_trips_role_and_executable() {
        let (a, b) = UnixStream::pair().expect("socket pair");
        send_hello(&a, ROLE_HARNESS, b"/t/debug/deps/suite-abc").expect("send");
        let (role, path) = recv_hello(&b, Instant::now() + HELLO_TIMEOUT).expect("recv");
        assert_eq!(role, ROLE_HARNESS);
        assert_eq!(path.as_os_str(), OsStr::new("/t/debug/deps/suite-abc"));
    }

    /// A session state whose "cargo" is this test process's parent,
    /// so a socket pair inside this process authenticates as cargo's child
    /// running this very binary - the shape a real runner presents.
    fn strict_state(
        known: &[(&str, &str)],
        rustdoc: bool,
        sink: Option<ObservationSink>,
    ) -> Arc<SessionState> {
        let parent = proc_parent(std::process::id()).expect("own parent");
        Arc::new(SessionState {
            cargo_pid: AtomicU32::new(parent),
            cargo_start: AtomicU64::new(
                Pid::new(parent)
                    .and_then(|pid| ProcStat::read(pid).ok())
                    .map_or(0, |stat| stat.start().get()),
            ),
            admissions: Mutex::new(Admissions::default()),
            seen: Mutex::new(HashSet::new()),
            accepting: Arc::new(AtomicBool::new(true)),
            drain_cancel: AtomicBool::new(false),
            activity: Activity::shared(Instant::now(), TEST_TIMEOUT),
            watchdog_done: Doorbell::default(),
            drains_done: Doorbell::default(),
            stdout: Arc::new(Mutex::new(Vec::new())),
            sink,
            context: RunContext::new(super::super::StopSignal::new(|| false), |_| {}),
            strict: Some(StrictPlan {
                known: known
                    .iter()
                    .map(|(p, h)| ((*p).to_owned(), (*h).to_owned()))
                    .collect(),
                rustdoc,
                rustdoc_admission: None,
            }),
            gate: None,
        })
    }

    fn collecting_sink() -> (ObservationSink, Arc<Mutex<Vec<super::super::Observation>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_t = Arc::clone(&seen);
        let sink: ObservationSink = Arc::new(move |o| {
            seen_t.lock().expect("sink").push(o);
            true
        });
        (sink, seen)
    }

    /// A planned "harness" on disk: its path and the hash the plan holds.
    fn planned_file(name: &str, body: &[u8]) -> (String, String) {
        let dir = crate::test_scratch::SCRATCH.dir("harness_shim", name);
        let path = dir.join("harness");
        fs::write(&path, body).expect("write harness");
        let hash = hash_file(&path).expect("hash");
        (path.to_string_lossy().into_owned(), hash)
    }

    /// A strict carrier session holding a derived carrier's admission table:
    /// `lib` doctested, `cli` opted out, both real directories.
    fn admission_state(
        name: &str,
        sink: ObservationSink,
    ) -> (Arc<SessionState>, std::path::PathBuf) {
        let root = crate::test_scratch::SCRATCH.dir("harness_shim", name);
        for pkg in ["lib", "cli"] {
            fs::create_dir_all(root.join(pkg)).expect("package dir");
        }
        let table = [("lib", true), ("cli", false)]
            .into_iter()
            .map(|(pkg, doctested)| {
                (
                    super::super::canonical_package_dir(&root.join(pkg)),
                    super::super::LibraryDoctest {
                        package: pkg.to_owned(),
                        doctested,
                    },
                )
            })
            .collect();
        let mut state = Arc::into_inner(strict_state(&[], true, Some(sink))).expect("sole owner");
        state.strict.as_mut().expect("strict").rustdoc_admission = Some(table);
        (Arc::new(state), root)
    }

    /// A derived carrier admits rustdoc per library, after authentication:
    /// an opted-out library is declined - recorded, then told to exit 0 - a
    /// doctested one gets its pipe, and a directory the table does not hold
    /// (or none) is refused, never run and never declined.
    #[test]
    fn a_derived_carrier_admits_rustdoc_per_library() {
        let console = &crate::output::ConsoleSession::new();
        let (sink, observed) = collecting_sink();
        let (state, root) = admission_state("admission-decline", sink);
        let (parent, shim) = UnixStream::pair().expect("socket pair");
        send_hello(&shim, ROLE_RUSTDOC, root.join("cli").as_os_str().as_bytes()).expect("send");
        assert!(accept_one(&parent, &state).is_ok());
        assert!(matches!(
            recv_verdict(&shim).expect("verdict"),
            Verdict::Decline
        ));
        let events: Vec<ObsEvent> = observed
            .lock()
            .expect("sink")
            .iter()
            .map(|o| o.event.clone())
            .collect();
        assert_eq!(
            events,
            vec![ObsEvent::DoctestDeclined {
                package: "cli".into()
            }]
        );
        release(console, &state);

        let (sink, observed) = collecting_sink();
        let (state, root) = admission_state("admission-run", sink);
        let (parent, shim) = UnixStream::pair().expect("socket pair");
        send_hello(&shim, ROLE_RUSTDOC, root.join("lib").as_os_str().as_bytes()).expect("send");
        assert!(accept_one(&parent, &state).is_ok());
        assert!(matches!(
            recv_verdict(&shim).expect("verdict"),
            Verdict::Accept(_)
        ));
        assert!(observed.lock().expect("sink").is_empty());
        release(console, &state);

        for (case, named) in [
            ("admission-unknown", "elsewhere"),
            ("admission-unnamed", ""),
        ] {
            let (sink, _) = collecting_sink();
            let (state, root) = admission_state(case, sink);
            let dir = if named.is_empty() {
                Vec::new()
            } else {
                root.join(named).as_os_str().as_bytes().to_vec()
            };
            let (parent, shim) = UnixStream::pair().expect("socket pair");
            send_hello(&shim, ROLE_RUSTDOC, &dir).expect("send");
            assert!(
                matches!(
                    accept_one(&parent, &state),
                    Err(Refusal::UnidentifiedRustdoc { .. })
                ),
                "{case}"
            );
            release(console, &state);
        }
    }

    /// Cargo can move a long rustdoc command line into an `@argfile`; the
    /// doctest flag inside one still makes the invocation hand-shake, and an
    /// unreadable one is treated as a doctest run rather than waved through.
    #[test]
    fn a_rustdoc_argfile_is_read_for_the_doctest_flag() {
        let dir = crate::test_scratch::SCRATCH.dir("harness_shim", "argfile");
        let with = dir.join("with");
        let without = dir.join("without");
        fs::write(&with, "--crate-name\nlib\n--test\nsrc/lib.rs\n").expect("write");
        fs::write(&without, "--crate-name\nlib\nsrc/lib.rs\n").expect("write");
        let arg = |p: &Path| std::ffi::OsString::from(format!("@{}", p.display()));
        assert!(rustdoc_runs_doctests(&["--test".into()]));
        assert!(rustdoc_runs_doctests(&[arg(&with)]));
        assert!(!rustdoc_runs_doctests(&[arg(&without)]));
        assert!(rustdoc_runs_doctests(&[arg(&dir.join("missing"))]));
        assert!(!rustdoc_runs_doctests(&["--version".into()]));
    }

    fn release(console: &crate::output::ConsoleSession, state: &SessionState) {
        state.accepting.store(false, Ordering::Release);
        let drains = state.admissions.lock().expect("admissions").take_drains();
        super::super::procgroup::join_drains(console, drains, &state.drain_cancel);
    }

    /// Under a strict session a cargo child that fails the handshake is an
    /// attribution error, recorded in the parent, and it is refused rather
    /// than left to run on the shared stream.
    #[test]
    fn a_failed_handshake_on_a_strict_session_is_refused_and_recorded() {
        let console = &crate::output::ConsoleSession::new();
        let (sink, observed) = collecting_sink();
        let state = strict_state(&[("/planned", "0")], false, Some(sink));
        // A peer that says nothing it should: an unknown role byte.
        let (parent, shim) = UnixStream::pair().expect("socket pair");
        send_hello(&shim, b'?', b"/planned").expect("send");
        let Err(refusal) = accept_one(&parent, &state) else {
            panic!("a bad handshake is refused");
        };
        assert!(matches!(&refusal, Refusal::UnknownRole { role: b'?' }));
        refuse(console, &parent, &refusal, &state);
        assert!(matches!(
            recv_verdict(&shim).expect("verdict"),
            Verdict::Refuse
        ));
        let events = observed.lock().expect("observed");
        assert!(
            events
                .iter()
                .any(|o| matches!(o.event, ObsEvent::AttributionRefused { .. })),
            "the refusal is recorded as an attribution error"
        );
    }

    #[test]
    fn a_missing_handshake_is_a_typed_io_refusal() {
        let console = &crate::output::ConsoleSession::new();
        let (sink, observed) = collecting_sink();
        let state = strict_state(&[], false, Some(sink));
        let (peer, shim) = UnixStream::pair().expect("socket pair");
        drop(shim);
        let Err(refusal) = accept_one(&peer, &state) else {
            panic!("a missing handshake is refused");
        };
        assert!(matches!(&refusal, Refusal::HandshakeIo(_)));
        refuse(console, &peer, &refusal, &state);
        assert!(
            observed
                .lock()
                .expect("observed")
                .iter()
                .any(|observation| {
                    matches!(observation.event, ObsEvent::AttributionRefused { .. })
                })
        );
    }

    /// A strict session's harness must resolve to a planned executable: an
    /// unknown one is refused, a planned one gets its pipe.
    #[test]
    fn a_strict_session_admits_only_planned_executables() {
        let console = &crate::output::ConsoleSession::new();
        let (path, hash) = planned_file("admits_planned", b"harness");
        let (sink, observed) = collecting_sink();
        let state = strict_state(&[(path.as_str(), hash.as_str())], false, Some(sink));
        let (parent, shim) = UnixStream::pair().expect("socket pair");
        send_hello(&shim, ROLE_HARNESS, b"/elsewhere").expect("send");
        let Err(refusal) = accept_one(&parent, &state) else {
            panic!("an unplanned executable is refused");
        };
        assert!(matches!(&refusal, Refusal::UnplannedExecutable { .. }));
        refuse(console, &parent, &refusal, &state);
        assert!(matches!(
            recv_verdict(&shim).expect("verdict"),
            Verdict::Refuse
        ));
        assert!(observed.lock().expect("observed").iter().any(|o| matches!(
            &o.event,
            ObsEvent::AttributionRefused {
                refusal: AttributionRefusal::UnplannedExecutable { executable },
            } if executable == "/elsewhere"
        )));

        let (parent, shim) = UnixStream::pair().expect("socket pair");
        send_hello(&shim, ROLE_HARNESS, path.as_bytes()).expect("send");
        assert!(
            accept_one(&parent, &state).is_ok(),
            "a planned harness is accepted"
        );
        assert!(matches!(
            recv_verdict(&shim).expect("verdict"),
            Verdict::Accept(_)
        ));
        release(console, &state);
    }

    /// The planned path is not enough: a harness whose file was rebuilt
    /// since the plan - same path, other content, the cross-shape in-place
    /// rebuild - is refused at its handshake, the last moment before it runs.
    #[test]
    fn a_strict_session_refuses_a_planned_path_with_other_content() {
        let console = &crate::output::ConsoleSession::new();
        let (path, hash) = planned_file("rebuilt_in_place", b"the planned build");
        fs::write(&path, b"another shape's build").expect("rebuild");
        let (sink, observed) = collecting_sink();
        let state = strict_state(&[(path.as_str(), hash.as_str())], false, Some(sink));
        let (parent, shim) = UnixStream::pair().expect("socket pair");
        send_hello(&shim, ROLE_HARNESS, path.as_bytes()).expect("send");
        let Err(refusal) = accept_one(&parent, &state) else {
            panic!("a rebuilt harness is refused");
        };
        assert!(matches!(&refusal, Refusal::RebuiltExecutable { .. }));
        refuse(console, &parent, &refusal, &state);
        assert!(matches!(
            recv_verdict(&shim).expect("verdict"),
            Verdict::Refuse
        ));
        assert!(observed.lock().expect("observed").iter().any(|o| matches!(
            &o.event,
            ObsEvent::AttributionRefused {
                refusal: AttributionRefusal::RebuiltExecutable { .. },
            }
        )));
    }

    /// A session holding the run's build to a plan answers nothing before the
    /// comparison is settled. A strict one admits only a clean build; a
    /// permissive one admits whatever the verdict, since the caller records
    /// what a drift means for the lane's inventory.
    #[test]
    fn a_gated_permissive_session_sends_nothing_to_the_shared_stream_ahead_of_its_gate() {
        let console = &crate::output::ConsoleSession::new();
        let permissive_gated = |gate: &Arc<BuildGate>| {
            let mut state = Arc::into_inner(strict_state(&[], false, None)).expect("sole owner");
            state.strict = None;
            state.gate = Some(Arc::clone(gate));
            Arc::new(state)
        };
        let failure = || Refusal::AuthenticationIo(io::Error::other("pidfd_open failed"));

        // A peer of unknown ancestry is refused outright, gate or no verdict.
        let gate = Arc::new(BuildGate::default());
        let state = permissive_gated(&gate);
        let (parent, shim) = UnixStream::pair().expect("socket pair");
        refuse_as(console, &parent, &failure(), false, &state);
        assert!(matches!(
            recv_verdict(&shim).expect("verdict"),
            Verdict::Refuse
        ));

        // An established direct child waits the gate out, then falls back.
        let state = permissive_gated(&gate);
        gate.receive();
        let (parent, shim) = UnixStream::pair().expect("socket pair");
        let answering = {
            let state = Arc::clone(&state);
            let console = console.clone();
            thread::spawn(move || refuse_as(&console, &parent, &failure(), true, &state))
        };
        thread::sleep(Duration::from_millis(50));
        shim.set_nonblocking(true).expect("nonblocking");
        let early = recv_verdict(&shim).err().map(|e| e.kind());
        assert_eq!(
            early,
            Some(io::ErrorKind::WouldBlock),
            "no verdict ahead of the gate"
        );
        shim.set_nonblocking(false).expect("blocking");
        gate.settle(GateState::Drift(vec!["x was rebuilt".into()]));
        answering.join().expect("answering");
        assert!(matches!(
            recv_verdict(&shim).expect("verdict"),
            Verdict::Passthrough
        ));

        // A closing session refuses it, and a nested peer, in teardown.
        state.accepting.store(false, Ordering::Release);
        for refusal in [failure(), Refusal::NotCargoChild] {
            let (parent, shim) = UnixStream::pair().expect("socket pair");
            refuse_as(console, &parent, &refusal, true, &state);
            assert!(matches!(
                recv_verdict(&shim).expect("verdict"),
                Verdict::Refuse
            ));
        }
    }

    /// Nesting is proven only through the root cargo generation, never by a
    /// parent mismatch alone.
    #[test]
    fn a_non_direct_peer_is_nested_only_through_the_root_cargo() {
        let state = strict_state(&[], false, None);
        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn a grandchild of the fake cargo");
        let stat = Pid::new(child.id())
            .and_then(|pid| ProcStat::read(pid).ok())
            .expect("child stat");
        assert!(nested_under_cargo(&state, &stat));
        state.cargo_start.fetch_add(1, Ordering::AcqRel);
        assert!(
            !nested_under_cargo(&state, &stat),
            "another cargo generation"
        );
        state.cargo_start.store(0, Ordering::Release);
        assert!(!nested_under_cargo(&state, &stat), "an unread generation");
        child.kill().ok();
        child.wait().ok();
    }

    #[test]
    fn a_gated_session_answers_only_once_the_build_is_settled() {
        let console = &crate::output::ConsoleSession::new();
        let (path, hash) = planned_file("gated", b"harness");
        for (strict, verdict, admitted) in [
            (true, GateState::Clean, true),
            (true, GateState::Drift(vec!["x was rebuilt".into()]), false),
            (true, GateState::BuildFailed, false),
            (false, GateState::Drift(vec!["x was rebuilt".into()]), true),
        ] {
            let (sink, observed) = collecting_sink();
            let mut state = Arc::into_inner(strict_state(
                &[(path.as_str(), hash.as_str())],
                false,
                Some(sink),
            ))
            .expect("sole owner");
            if !strict {
                state.strict = None;
            }
            let gate = Arc::new(BuildGate::default());
            state.gate = Some(Arc::clone(&gate));
            let state = Arc::new(state);
            let settler = {
                let gate = Arc::clone(&gate);
                let verdict = verdict.clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(30));
                    gate.receive();
                    gate.settle(verdict);
                })
            };
            let (parent, shim) = UnixStream::pair().expect("socket pair");
            send_hello(&shim, ROLE_HARNESS, path.as_bytes()).expect("send");
            let answer = accept_one(&parent, &state);
            settler.join().expect("settler");
            if admitted {
                assert!(answer.is_ok(), "strict={strict} {verdict:?}");
                assert!(matches!(
                    recv_verdict(&shim).expect("verdict"),
                    Verdict::Accept(_)
                ));
                release(console, &state);
            } else {
                let Err(refusal) = answer else {
                    panic!("strict={strict} {verdict:?} is refused");
                };
                assert!(matches!(&refusal, Refusal::UnverifiedBuild { .. }));
                refuse(console, &parent, &refusal, &state);
                assert!(matches!(
                    recv_verdict(&shim).expect("verdict"),
                    Verdict::Refuse
                ));
                assert!(observed.lock().expect("observed").iter().any(|o| matches!(
                    &o.event,
                    ObsEvent::AttributionRefused {
                        refusal: AttributionRefusal::UnverifiedBuild { .. }
                    }
                )));
            }
        }
    }

    /// A closing session refuses in either mode, accepting or in teardown: a
    /// permissive shim would run its program on a dropped connection or a
    /// shared-stream verdict, possibly before the build gate's expiry record.
    #[test]
    fn a_closing_session_refuses_in_either_mode() {
        let console = &crate::output::ConsoleSession::new();
        for (strict, accepting) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut state = Arc::into_inner(strict_state(&[], false, None)).expect("sole owner");
            if !strict {
                state.strict = None;
            }
            state.accepting.store(accepting, Ordering::Release);
            let (parent, shim) = UnixStream::pair().expect("socket pair");
            refuse(console, &parent, &Refusal::SessionClosing, &state);
            assert!(
                matches!(recv_verdict(&shim).expect("verdict"), Verdict::Refuse),
                "strict={strict} accepting={accepting}"
            );
        }
    }

    /// A rustdoc stream is admitted only on a run the plan holds a doctest
    /// carrier for; elsewhere it is refused and recorded, never attributed.
    #[test]
    fn a_strict_session_admits_rustdoc_only_on_a_planned_carrier() {
        let console = &crate::output::ConsoleSession::new();
        for carrier in [false, true] {
            let (sink, observed) = collecting_sink();
            let state = strict_state(&[], carrier, Some(sink));
            let (parent, shim) = UnixStream::pair().expect("socket pair");
            send_hello(&shim, ROLE_RUSTDOC, b"rustdoc").expect("send");
            let accepted = accept_one(&parent, &state);
            if carrier {
                assert!(
                    accepted.is_ok(),
                    "the planned carrier's rustdoc is accepted"
                );
                assert!(matches!(
                    recv_verdict(&shim).expect("verdict"),
                    Verdict::Accept(_)
                ));
                release(console, &state);
            } else {
                let Err(refusal) = accepted else {
                    panic!("a rustdoc with no planned carrier is refused");
                };
                assert!(matches!(&refusal, Refusal::RustdocWithoutCarrier));
                refuse(console, &parent, &refusal, &state);
                assert!(matches!(
                    recv_verdict(&shim).expect("verdict"),
                    Verdict::Refuse
                ));
                assert!(observed.lock().expect("observed").iter().any(|o| matches!(
                    &o.event,
                    ObsEvent::AttributionRefused {
                        refusal: AttributionRefusal::RustdocWithoutCarrier,
                    }
                )));
            }
        }
    }

    #[test]
    fn a_verdict_requires_a_known_status_and_the_expected_descriptor() {
        for (status, with_fd, message) in [
            (b'?', true, "unknown shim verdict byte"),
            (b'?', false, "unknown shim verdict byte"),
            (ACCEPT, false, "missing stdout fd"),
            (PASSTHROUGH, true, "unexpected stdout fd"),
            (REFUSE, true, "unexpected stdout fd"),
            (DECLINE, true, "unexpected stdout fd"),
        ] {
            let (parent, shim) = UnixStream::pair().expect("socket pair");
            send_verdict(&parent, status, with_fd.then(|| parent.as_raw_fd())).expect("send");
            let error = recv_verdict(&shim).err().expect("invalid verdict");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn a_closed_verdict_socket_reports_eof() {
        let (parent, shim) = UnixStream::pair().expect("socket pair");
        drop(parent);
        let error = recv_verdict(&shim).err().expect("missing verdict");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// A harness that dies mid-suite has its real failures rendered and its
    /// suite closed. Its in-flight tests appear only as suspects.
    #[test]
    fn a_dead_suite_is_closed_with_its_real_failures_and_sorted_suspects() {
        let tracker = Mutex::new(TestTracker::default());
        let mut recon = JsonReconstructor::default();
        for ev in [
            r#"{"type":"suite","event":"started","test_count":3}"#,
            r#"{"type":"test","event":"started","name":"a::fails"}"#,
            r#"{"type":"test","name":"a::fails","event":"failed","stdout":"boom\n"}"#,
            r#"{"type":"test","event":"started","name":"z::unfinished"}"#,
            r#"{"type":"test","event":"started","name":"a::unfinished"}"#,
        ] {
            recon.observe(ev, &tracker);
        }
        let closing = close_unfinished_suite(&mut recon, &tracker);
        let text = closing.join("\n");
        assert!(
            text.contains("suspects from unfinished tests: a::unfinished, z::unfinished"),
            "{text}"
        );
        assert!(
            text.contains("    a::fails"),
            "the real failure is on the roster: {text}"
        );
        assert!(
            !text.contains("    a::unfinished") && !text.contains("    z::unfinished"),
            "the suspects are not on the roster: {text}"
        );
        assert!(
            closing
                .last()
                .is_some_and(|l| l.starts_with("test result: FAILED.")),
            "{text}"
        );

        // A suite that summarised is left alone.
        let closed = Mutex::new(TestTracker::default());
        let mut recon = JsonReconstructor::default();
        recon.observe(
            r#"{"type":"suite","event":"started","test_count":0}"#,
            &closed,
        );
        recon.observe(
            r#"{"type":"suite","event":"ok","passed":0,"failed":0,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.0}"#,
            &closed,
        );
        assert!(close_unfinished_suite(&mut recon, &closed).is_empty());
    }

    #[test]
    fn readable_self_exe_does_not_prove_numeric_runner_paths() {
        assert!(fs::metadata("/proc/self/exe").is_ok());
        let local = crate::process::nspid_is_own("NSpid:\t9001\t2\n", 2);
        assert!(runner_procfs(local).is_err());
    }

    #[test]
    fn closing_stdout_does_not_retire_a_live_harness() {
        let mut healthy = TestTracker::default();
        healthy.observe_suite_start();
        healthy.observe_start("healthy".into());
        let healthy = Harness {
            pidfd: Mutex::new(Some(open_pidfd(std::process::id()).expect("pidfd"))),
            admitted: AtomicBool::new(true),
            pid: std::process::id(),
            start: 0,
            tracker: Mutex::new(healthy),
            eof: AtomicBool::new(false),
            tap: None,
        };
        assert!(live_harness(&healthy, |_| {}));
        healthy.eof.store(true, Ordering::Release);
        assert!(
            live_harness(&healthy, |_| {}),
            "closing stdout cannot retire a live test"
        );
        assert!(
            healthy
                .tracker
                .lock()
                .expect("tracker")
                .timed_out(TEST_TIMEOUT)
                .is_none()
        );
    }

    #[test]
    fn sequential_peers_outnumber_the_descriptor_limit() {
        const CHILD: &str = "BROKKR_TEST_SERIAL_PIDFDS";
        if std::env::var_os(CHILD).is_none() {
            // Lower the limit only in a fresh copy of this one test.
            let status = Command::new("sh")
                .args(["-c", r#"ulimit -n 48 && exec "$@""#, "sh"])
                .arg(std::env::current_exe().expect("test binary"))
                .arg("sequential_peers_outnumber_the_descriptor_limit")
                .env(CHILD, "1")
                .status()
                .expect("limited test process");
            assert!(status.success());
            return;
        }

        let console = &ConsoleSession::new();
        let state = strict_state(&[], false, None);
        for n in 0..96 {
            let mut child = Command::new("true").spawn().expect("peer");
            let fd = open_pidfd(child.id()).expect("peer pidfd");
            let pid = Pid::new(child.id()).expect("pid");
            let identity = ProcStat::read(pid).expect("peer stat").identity();
            child.wait().expect("exit");
            let (parent, shim) = UnixStream::pair().expect("socket pair");
            assert!(hand_off_pipe(&parent, &state, StreamSource::Rustdoc, fd, identity).is_ok());
            let Verdict::Accept(writer) = recv_verdict(&shim).expect("verdict") else {
                panic!("peer refused");
            };
            drop(writer);
            let deadline = Instant::now() + HELLO_TIMEOUT;
            let h = loop {
                let admissions = state.admissions.lock().expect("admissions");
                let peer = &admissions.peers[0];
                if peer.drain.as_ref().is_some_and(|d| d.thread.is_finished()) {
                    break Arc::clone(&peer.harness);
                }
                drop(admissions);
                assert!(Instant::now() < deadline, "drain did not finish");
                thread::yield_now();
            };
            {
                let mut tracker = h.tracker.lock().expect("tracker");
                tracker.observe_start(format!("case-{n}"));
                tracker.observe_result(&format!("case-{n}"), true);
                tracker.observe_start("unfinished".into());
            }
            if n == 0 {
                // A finished drain may still carry a latched verdict.
                h.tracker.lock().expect("tracker").expired =
                    Some(super::super::deadline::Expiry::NoCompletion {
                        elapsed: TEST_TIMEOUT,
                    });
                collect_finished(&state, console);
                assert!(h.pidfd.lock().expect("pidfd").is_none());
                assert_eq!(state.admissions.lock().expect("admissions").peers.len(), 1);
                h.tracker.lock().expect("tracker").expired = None;
            }
            collect_finished(&state, console);
            let admissions = state.admissions.lock().expect("admissions");
            assert!(admissions.peers.is_empty());
            assert_eq!(admissions.totals.completed.len(), n + 1);
            assert_eq!(admissions.totals.in_flight.len(), n + 1);
        }
    }

    #[test]
    fn exited_harness_is_retired_even_if_stdout_is_held_open() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("child");
        let pidfd = open_pidfd(child.id()).expect("pidfd");
        child.wait().expect("reap child");
        let mut tracker = TestTracker::default();
        tracker.observe_suite_start();
        tracker.observe_start("crashed".into());
        tracker.last_progress = Instant::now() - TEST_TIMEOUT;
        let harness = Harness {
            pidfd: Mutex::new(Some(pidfd)),
            admitted: AtomicBool::new(true),
            pid: 0,
            start: 0,
            tracker: Mutex::new(tracker),
            eof: AtomicBool::new(false),
            tap: None,
        };
        assert!(!live_harness(&harness, |_| {}));
        assert!(harness.pidfd.lock().expect("pidfd").is_none());
        assert!(!harness.eof.load(Ordering::Acquire));
    }
}
