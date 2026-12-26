//! Cooperative shutdown - `brokkr kill` asks brokkr to wrap up a running
//! bench cleanly rather than letting the user SIGKILL it and leave scratch
//! data behind.
//!
//! The protocol:
//!
//! 1. `brokkr kill` reads the lockfile and, when the holder is in its scope
//!    (`crate::lock_cmd::KillScope`), asks it to stop over its
//!    control socket (`crate::lock_service`): the holder commits a sticky stop
//!    ([`commit_stop`]) and sends itself `SIGTERM`. Only when the socket does
//!    not answer, and the holder's identity verifies from the caller's own
//!    namespaces, does `kill` send that `SIGTERM` itself. The direct path
//!    holds the acquisition's termination permit through the pidfd send.
//! 2. A [`SigtermGuard`] is installed for the lifetime of each tracked-child
//!    window - a sidecar run, a passthrough child, an orchestrator's whole
//!    run, and the whole of `brokkr check` / `brokkr test` / `brokkr clippy`.
//!    Its handler kills registered test groups, records a scoped request,
//!    and nothing else - it must be async-signal-safe. Guards nest: only the
//!    outermost installs and restores the dispositions, so an inner guard can
//!    neither clear a pending request nor uncover the outer window. A
//!    *second* signal while a request is already pending takes the default
//!    action (after killing registered groups), so a wait that never polls
//!    the flag cannot swallow Ctrl-C for good. Outside any guard, `SIGTERM`
//!    falls through to the default terminate action; the one thing that
//!    would leave behind is a test runner's detached process group, and while
//!    one is live a [`GroupReaper`] handler SIGKILLs it and re-raises, so
//!    brokkr still dies by the signal.
//! 3. The sidecar loop polls [`should_unwind`] on every sample tick
//!    (alongside `try_wait` and the stop marker check). When set, it
//!    `SIGKILL`s the child and breaks out of the loop with
//!    `stopped_by_signal = true`.
//! 4. The script-bench runner propagates that up as
//!    [`crate::error::DevError::Interrupted`], keeping the partial sidecar
//!    data, discards the interrupted attempt's own scratch output as it
//!    unwinds, still under the command's hold, and `main` exits 130.
//!
//! Stop requests close the launch gate, shared with every forked child.
//! `crate::process::spawn` checks it before the fork and just before exec.
//!
//! `brokkr kill --hard` holds the acquisition's termination permit. It
//! SIGSTOPs the holder, SIGKILLs the recorded children and identity-checked
//! descendants ([`signal_descendants`]), then SIGKILLs the holder. Scratch remains
//! in whatever state the tool left it (follow up with `brokkr clean`).
//! Against a brokkr SIGKILLed by
//! anything else (the OOM killer) there are two backstops: a test runner's
//! direct child carries a parent-death signal ([`die_with_parent`]), and
//! everything below it carries the run's token and is reaped at the next
//! fresh hold (`crate::test_orphans`).

use crate::output::ConsoleSession;
use std::collections::HashSet;
use std::io;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::process::pidfd::{self, GroupDelivery, ProcessGroup};

/// The shutdown protocol's complete state. The guard-scoped request is reset
/// when the outermost guard leaves; a committed stop survives that transition.
#[repr(u8)]
#[derive(Clone, Copy)]
enum ShutdownState {
    Running = 0,
    Guarded = 1,
    Requested = 2,
    RequestPending = 3,
    Committed = 4,
    CommittedGuarded = 5,
    CommittedRequested = 6,
    CommittedRequestPending = 7,
}

impl ShutdownState {
    fn decode(word: u64) -> Self {
        match word & !COMMAND_ADMITTED & STATE_MASK {
            1 => Self::Guarded,
            2 => Self::Requested,
            3 => Self::RequestPending,
            4 => Self::Committed,
            5 => Self::CommittedGuarded,
            6 => Self::CommittedRequested,
            7 => Self::CommittedRequestPending,
            _ => Self::Running,
        }
    }

    fn has_request(self) -> bool {
        matches!(
            self,
            Self::Requested
                | Self::RequestPending
                | Self::CommittedRequested
                | Self::CommittedRequestPending
        )
    }

    fn admits_launch(self) -> bool {
        matches!(self, Self::Running | Self::Guarded)
    }

    fn committed(self) -> bool {
        (self as u8) >= Self::Committed as u8
    }

    fn should_unwind(self) -> bool {
        !self.admits_launch()
    }

    fn enter_guard(self) -> Self {
        match self {
            Self::Committed | Self::CommittedRequestPending => Self::CommittedGuarded,
            Self::CommittedGuarded | Self::CommittedRequested => Self::CommittedGuarded,
            _ => Self::Guarded,
        }
    }

    fn leave_guard(self) -> Self {
        match self {
            Self::Guarded | Self::Requested => Self::Running,
            Self::CommittedGuarded | Self::CommittedRequested => Self::Committed,
            Self::Running | Self::RequestPending => self,
            Self::Committed | Self::CommittedRequestPending => self,
        }
    }

    fn request(self) -> Self {
        match self {
            Self::Running | Self::RequestPending => Self::RequestPending,
            Self::Guarded | Self::Requested => Self::Requested,
            Self::Committed | Self::CommittedRequestPending => Self::CommittedRequestPending,
            Self::CommittedGuarded | Self::CommittedRequested => Self::CommittedRequested,
        }
    }

    fn commit(self) -> Self {
        match self {
            Self::Running => Self::Committed,
            Self::Guarded => Self::CommittedGuarded,
            Self::Requested => Self::CommittedRequested,
            Self::RequestPending => Self::CommittedRequestPending,
            _ => self,
        }
    }
}

// The low bits encode the stop state and the high bits identify the launch
// generation. A scoped stop advances the generation so a launch it refused
// stays refused even after the guard clears the request.
// The lock command commits admission in the same CAS domain as SIGHUP.
const COMMAND_ADMITTED: u64 = 8;
const STATE_MASK: u64 = 0xf;
const NEXT_GENERATION: u64 = STATE_MASK + 1;
const USE_SHARED: u64 = u64::MAX;

struct ShutdownCell {
    local: AtomicU64,
    shared: AtomicPtr<AtomicU64>,
    mapping: Mutex<()>,
}

static STATE: ShutdownCell = ShutdownCell::new();

impl ShutdownCell {
    const fn new() -> Self {
        Self {
            local: AtomicU64::new(ShutdownState::Running as u64),
            shared: AtomicPtr::new(std::ptr::null_mut()),
            mapping: Mutex::new(()),
        }
    }

    /// Load the published mapping after observing `USE_SHARED`.
    fn mapped(&self) -> &'static AtomicU64 {
        // SAFETY: `map_shared` publishes this pointer before storing the
        // sentinel. The mapping is never unmapped or replaced.
        unsafe { &*self.shared.load(Ordering::SeqCst) }
    }

    fn load(&self) -> u64 {
        let word = self.local.load(Ordering::SeqCst);
        if word == USE_SHARED {
            self.mapped().load(Ordering::SeqCst)
        } else {
            word
        }
    }

    /// Update the stop state without taking a lock, including in the handler.
    fn transition(&self, update: fn(ShutdownState) -> ShutdownState) -> ShutdownState {
        self.transition_signal(update, false)
            .unwrap_or(ShutdownState::Running)
    }

    fn transition_signal(
        &self,
        update: fn(ShutdownState) -> ShutdownState,
        hangup: bool,
    ) -> Option<ShutdownState> {
        let mut cell = &self.local;
        let mut word = cell.load(Ordering::SeqCst);
        loop {
            if word == USE_SHARED {
                cell = self.mapped();
                word = cell.load(Ordering::SeqCst);
            }
            if hangup && word & COMMAND_ADMITTED != 0 {
                return None;
            }
            let old = ShutdownState::decode(word);
            let next = update(old);
            let mut generation = word & (!STATE_MASK | COMMAND_ADMITTED);
            if old.admits_launch() && !next.admits_launch() {
                generation = generation.wrapping_add(NEXT_GENERATION);
            }
            match cell.compare_exchange(
                word,
                generation | next as u64,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(old),
                Err(actual) => word = actual,
            }
        }
    }

    fn map_shared(
        &self,
        map: impl FnOnce() -> io::Result<&'static AtomicU64>,
    ) -> io::Result<&'static AtomicU64> {
        if self.local.load(Ordering::SeqCst) == USE_SHARED {
            return Ok(self.mapped());
        }
        let _mapping = self
            .mapping
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut word = self.local.load(Ordering::SeqCst);
        if word == USE_SHARED {
            return Ok(self.mapped());
        }
        let shared = map()?;
        self.shared
            .store(std::ptr::from_ref(shared).cast_mut(), Ordering::SeqCst);
        // Transfer the latest state. A concurrent transition either wins
        // this CAS and gets copied on retry, or sees the sentinel and updates
        // the mapping directly. A failed mmap leaves the local state usable.
        loop {
            shared.store(word, Ordering::SeqCst);
            match self
                .local
                .compare_exchange(word, USE_SHARED, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Ok(shared),
                Err(actual) => word = actual,
            }
        }
    }
}

fn current_state() -> ShutdownState {
    ShutdownState::decode(STATE.load())
}

/// Both CLI and detached serve enter here before starting workers. Linux
/// preserves explicit SIG_IGN across exec, which would release child PIDs
/// before the supervisor can wait. Clear SA_NOCLDWAIT as well.
pub(crate) fn require_waitable_children() {
    // SAFETY: zero initializes the action with no flags or restorer.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = libc::SIG_DFL;
    if let Err(error) = signal_action(libc::SIGCHLD, Some(&action)) {
        ConsoleSession::new()
            .error_now(&format!("cannot restore SIGCHLD for child waits: {error}"));
        std::process::exit(1);
    }
}

/// Set once by a process whose every wait polls the flag, so a repeated
/// signal can never mean "nothing is listening" (see [`never_escalate`]).
static NEVER_ESCALATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Make a repeated SIGTERM or SIGINT stay a request instead of taking the
/// default action. For the `brokkr serve` supervisor (`crate::serve`), which
/// polls the flag on every tick: two stoppers that each send one SIGTERM must
/// not turn the server's graceful drain into the supervisor's death.
pub fn never_escalate() {
    NEVER_ESCALATE.store(true, Ordering::SeqCst);
}

/// Put brokkr in its own process group at startup when it is safe to do so,
/// so brokkr's internal `kill(-pgid, ...)` sweeps can never escape *upward*
/// into the process group of whatever launched it.
///
/// brokkr is full of group-kills: the deadline / cooperative-SIGTERM paths in
/// `output.rs`, the test-runner watchdog, the shared process-group helper, and
/// the `--hard` branch in `main_parts/commands.rs`. Every one assumes "my process
/// group holds only me and my descendants". An interactive shell guarantees
/// that (each job gets its own group); so does a launcher that calls `setsid`
/// (Claude Code runs each command in a fresh session). But a launcher that
/// does *neither* (e.g. a `subprocess.run(...)` without `start_new_session`)
/// leaves brokkr sharing the launcher's group, so one `kill(-pgid)` takes the
/// launcher and its siblings down too. We refuse to depend on the launcher
/// being polite and establish the invariant ourselves.
///
/// Two cases where we must NOT move, both detected before acting:
///   * Already our own group leader (`getpgrp() == getpid()`) - the normal
///     interactive-foreground job. `kill(-pgid)` already only reaches our
///     subtree, and `setpgid(0, 0)` would be a no-op regardless.
///   * Our group is the controlling terminal's foreground group (the
///     `cmd | brokkr ...` pipeline case). Detaching would cut us off from
///     terminal-delivered SIGINT - the exact mechanism [`SigtermGuard`]
///     relies on to forward Ctrl-C to tracked children - and risk SIGTTOU
///     on output.
///
/// Everything else - notably the supervised/captured case where stdio is
/// pipes and no terminal has us in the foreground - is where detaching both
/// helps and is safe. Best-effort: any failure leaves us exactly where we
/// were, no worse than before this call existed.
pub fn isolate_process_group() {
    // SAFETY: getpid/getpgrp/setpgid take no pointers and cannot corrupt
    // memory; we only read their integer results.
    let pid = unsafe { libc::getpid() };
    let pgrp = unsafe { libc::getpgrp() };
    if pgrp == pid {
        return; // already a group leader
    }
    if terminal_foreground_pgrp() == Some(pgrp) {
        return; // moving would break terminal Ctrl-C delivery
    }
    // Become a new group leader (PGID == PID). EPERM/ESRCH just mean we stay
    // put, which is the pre-existing behaviour.
    unsafe {
        libc::setpgid(0, 0);
    }
}

/// The foreground process group of brokkr's controlling terminal, or `None`
/// when there is no controlling terminal (the supervised / fully-redirected
/// case). Queries `/dev/tty` - the controlling terminal regardless of where
/// stdio points - opened `O_NOCTTY` so the probe never *acquires* one.
fn terminal_foreground_pgrp() -> Option<libc::pid_t> {
    let path = b"/dev/tty\0";
    // SAFETY: `path` is a NUL-terminated literal; open/tcgetpgrp/close take
    // no caller-owned pointers beyond it and we check every return value.
    let fd = unsafe {
        libc::open(
            path.as_ptr().cast::<libc::c_char>(),
            libc::O_RDONLY | libc::O_NOCTTY,
        )
    };
    if fd < 0 {
        return None; // no controlling terminal
    }
    let fg = unsafe { libc::tcgetpgrp(fd) };
    unsafe {
        libc::close(fd);
    }
    if fg < 0 { None } else { Some(fg) }
}

/// Commit this process to stopping. Unlike a guard-scoped signal request, a
/// committed stop survives guard transitions because the requester was told
/// the command is stopping.
pub fn commit_stop() {
    STATE.transition(ShutdownState::commit);
}

/// Prepare the shared state before the lock service publishes its socket.
/// If mapping fails, the service can still commit a stop and launches can
/// retry the mapping.
pub(crate) fn launch_gate() {
    drop(STATE.map_shared(map_shutdown_state));
}

fn map_shutdown_state() -> io::Result<&'static AtomicU64> {
    let size = std::mem::size_of::<AtomicU64>();
    // SAFETY: the kernel rounds the requested size up to a page. There is
    // no file or fixed address, and we check for MAP_FAILED.
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if page == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    if page.is_null() {
        // SAFETY: mmap succeeded for exactly this address and length. A
        // mapping at address zero cannot be used to construct a reference.
        unsafe {
            libc::munmap(page, size);
        }
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    }
    // SAFETY: a page-aligned, zeroed mapping, valid for the process's life
    // and accessed only atomically.
    Ok(unsafe { &*page.cast::<AtomicU64>() })
}

/// Admission for one fork and exec. A request after admission invalidates
/// this permit even if a later guard transition reopens admission.
pub(crate) struct LaunchPermit {
    state: &'static AtomicU64,
    generation: u64,
    /// Issued inside a [`CleanupScope`]: a stop never invalidates it.
    cleanup: bool,
}

impl LaunchPermit {
    pub(crate) fn allowed(&self) -> bool {
        if self.cleanup {
            return true;
        }
        self.valid(self.state.load(Ordering::SeqCst))
    }

    /// Last pre-exec check. A competing hangup either closes the gate
    /// first or sees the admission bit even while the parent is in spawn.
    pub(crate) fn admit_command(&self) -> bool {
        self.state
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |word| {
                self.valid(word).then_some(word | COMMAND_ADMITTED)
            })
            .is_ok()
    }

    fn valid(&self, word: u64) -> bool {
        word & !STATE_MASK == self.generation && ShutdownState::decode(word).admits_launch()
    }
}

thread_local! {
    static CLEANUP_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn in_cleanup() -> bool {
    CLEANUP_DEPTH.with(|depth| depth.get() > 0)
}

/// Marks this thread's work as cleanup or restore after a stop: removing what
/// a stopped command left, undoing its changes. Inside the scope the launch
/// gate admits spawns and `should_unwind` answers false, so such work still
/// runs while a stop is pending (a git `worktree remove` during unwind after
/// Ctrl-C). It covers only the thread that entered it, and a second signal
/// still takes the default action. Never use it for work a stop should cancel.
pub(crate) struct CleanupScope {
    _private: (),
}

impl CleanupScope {
    pub(crate) fn enter() -> Self {
        CLEANUP_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self { _private: () }
    }
}

impl Drop for CleanupScope {
    fn drop(&mut self) {
        CLEANUP_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

pub(crate) fn launch_permit() -> io::Result<Option<LaunchPermit>> {
    let cleanup = in_cleanup();
    if !cleanup && !current_state().admits_launch() {
        return Ok(None);
    }
    let state = STATE.map_shared(map_shutdown_state)?;
    let word = state.load(Ordering::SeqCst);
    if cleanup {
        return Ok(Some(LaunchPermit {
            state,
            generation: word & !STATE_MASK,
            cleanup,
        }));
    }
    Ok(ShutdownState::decode(word)
        .admits_launch()
        .then_some(LaunchPermit {
            state,
            generation: word & !STATE_MASK,
            cleanup,
        }))
}

/// Whether a lock acquisition or build admission can proceed. This check
/// is for the sticky socket stop, so the lock can attribute the refusal to
/// `brokkr kill`. The launch permit also checks guard-scoped requests.
pub fn admits_new_work() -> bool {
    !current_state().committed()
}

/// Whether the active operation should unwind for a signal request or a
/// committed stop. A signal request remains guard-scoped; a committed stop
/// remains effective until the process exits.
pub fn should_unwind() -> bool {
    !in_cleanup() && current_state().should_unwind()
}

/// [`should_unwind`] as an error to propagate: the poll between two steps
/// of work that a stop must not wait for.
pub(crate) fn check_stop() -> Result<(), crate::error::DevError> {
    if should_unwind() {
        return Err(crate::error::DevError::Interrupted);
    }
    Ok(())
}

/// Request shutdown without delivering a signal. The `check` watchdog uses
/// it before killing the run's processes, so every polling runner returns
/// `Interrupted`, no new test group is spawned, and the command unwinds
/// through its normal exit
/// path (history, toolchain restore, lock release) instead of `exit`ing past
/// them.
pub fn request_shutdown() {
    STATE.transition(ShutdownState::request);
}

extern "C" fn shutdown_handler(sig: libc::c_int) {
    if !is_signal_owner() {
        return;
    }
    let Some(previous) = STATE.transition_signal(ShutdownState::request, sig == libc::SIGHUP)
    else {
        return;
    };
    // Registered test process groups go down at once, not on the next poll:
    // a runner blocked in `wait()` never polls, and a test process has no
    // cooperative-shutdown contract to honour. See [`GroupReaper`].
    kill_registered_groups();
    if previous.has_request() && !NEVER_ESCALATE.load(Ordering::SeqCst) {
        // A second signal is a forced exit, as the CLI documents, and that
        // is a settled policy, not a gap. This state cannot tell a stalled
        // wait from cleanup in progress, so the alternatives both lose:
        // cooperative repeats leave a wait that doesn't poll with no escape
        // short of `brokkr kill --hard`, and a grace period would need a
        // process-wide notion of "cleaning up" and still escalate when it
        // ran out. Cutting cleanup short leaves only state that later runs
        // and `brokkr clean` already reclaim.
        // SAFETY: signal(2) and raise(3) are async-signal-safe.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
}

/// RAII guard that installs SIGTERM + SIGINT handlers for the duration
/// of a tracked-child window and restores the preceding policy on drop.
///
/// SIGTERM covers `brokkr kill`. SIGINT covers terminal Ctrl-C: now that
/// captured children spawn with `process_group(0)`, the terminal sends
/// SIGINT only to brokkr's foreground PG (which excludes the child), so
/// without this handler ctrl-C would orphan the child. The handler records a
/// guard-scoped request; the captured runner's poll loop sees it
/// and forwards SIGTERM to the child PG before returning `Interrupted`.
///
/// Scoped to windows whose waits poll the flag, so `brokkr kill` / ctrl-C
/// during untracked work (a cargo build outside an orchestrator, ...)
/// terminates brokkr immediately instead of being silently swallowed into a
/// flag nobody polls. Where a guarded window does block somewhere that does
/// not poll, the second signal escalates to the default action (see
/// [`shutdown_handler`]).
///
/// **Re-entrant.** Guards nest the way the global lock does: the outermost
/// install clears any stale request and installs the handlers, inner installs
/// only count, and only the outermost drop clears the flag and switches
/// directly to the reaper or the saved dispositions. An inner guard leaves
/// the outer window and its pending requests in place.
pub struct SigtermGuard {
    console: ConsoleSession,
    armed: bool,
}

impl SigtermGuard {
    pub fn install(console: &ConsoleSession) -> Self {
        let mut signals = signal_controller();
        signals.guards += 1;
        if signals.guards == 1 {
            STATE.transition(ShutdownState::enter_guard);
            signals.apply(console);
        }
        Self {
            console: console.clone(),
            armed: true,
        }
    }
}

impl SigtermGuard {
    /// Drop the guard, answering whether a stop was pending as its window
    /// closed: read in the same transition that leaves the window, so a
    /// request that landed inside it is never lost to the drop clearing it.
    /// A later signal follows the reaper or saved disposition. An inner
    /// guard leaves the window to the outer one and answers what
    /// `should_unwind` does. Cleanup scopes suppress the unwind result.
    pub fn leave(mut self) -> bool {
        self.armed = false;
        Self::release(&self.console)
    }

    fn release(console: &ConsoleSession) -> bool {
        let mut signals = signal_controller();
        signals.guards -= 1;
        if signals.guards > 0 {
            // An outer guard still owns the window, and any pending request
            // is still its to act on.
            return should_unwind();
        }
        // A registered group stays covered throughout the handoff. Switch
        // the handlers before clearing the scoped request: a handler that
        // has already started can still be counted as part of this window.
        signals.apply(console);
        let before = STATE.transition(ShutdownState::leave_guard);
        // `leave_guard` cleared a scoped request so a captured subprocess
        // invoked after this window does not spuriously receive SIGTERM.
        !in_cleanup() && before.should_unwind()
    }
}

impl Drop for SigtermGuard {
    fn drop(&mut self) {
        if self.armed {
            Self::release(&self.console);
        }
    }
}

/// The signals `brokkr lock run` handles beyond [`SigtermGuard`]'s pair: a
/// terminal hangup and Ctrl-\, which would otherwise kill brokkr, and release
/// the lock, under a command that never saw the signal.
const COMMAND_SIGNALS: [libc::c_int; 2] = [libc::SIGHUP, libc::SIGQUIT];

/// The signal window of `brokkr lock run` (`crate::lock_run`), from before it
/// queues until its command has ended. Every covered signal is a stop request
/// until the command runs. A handler rather than `SIG_IGN` absorbs the hangup,
/// since an exec resets a handler and passes an ignore on to the command. A
/// signal ignored at startup (`nohup`) stays ignored.
pub(crate) struct CommandSignals {
    console: ConsoleSession,
    saved: [Option<libc::sigaction>; COMMAND_SIGNALS.len()],
    guard: SigtermGuard,
}

impl CommandSignals {
    pub(crate) fn install(console: &ConsoleSession) -> Self {
        // The guard publishes the signal owner the handler checks.
        let guard = SigtermGuard::install(console);
        let saved = COMMAND_SIGNALS.map(|signum| {
            let installed = signal_action(signum, None).and_then(|original| {
                if original.sa_sigaction == libc::SIG_IGN {
                    return Ok(None);
                }
                signal_action(signum, Some(&handler_action(shutdown_handler)))?;
                Ok(Some(original))
            });
            installed.unwrap_or_else(|error| {
                warn_signal_action(console, signum, &error);
                None
            })
        });
        Self {
            console: console.clone(),
            saved,
            guard,
        }
    }

    pub(crate) fn guard(&self) -> &SigtermGuard {
        &self.guard
    }

    /// Before the spawn: a repeated signal no longer kills brokkr, since the
    /// command can already run while the spawn call has yet to return.
    pub(crate) fn before_launch(&self) {
        never_escalate();
    }
}

impl Drop for CommandSignals {
    fn drop(&mut self) {
        for (signum, saved) in COMMAND_SIGNALS.into_iter().zip(&self.saved) {
            if let Some(action) = saved
                && let Err(error) = signal_action(signum, Some(action))
            {
                warn_signal_action(&self.console, signum, &error);
            }
        }
    }
}

/// Process-group isolation that can only be selected while a shutdown guard is
/// in scope. A grouped child leaves the parent's terminal process group, so
/// the guard is the proof that brokkr will bridge terminal and `brokkr kill`
/// signals to it.
#[derive(Clone, Copy)]
pub enum ChildIsolation<'guard> {
    /// Keep the child in brokkr's process group.
    Inherit,
    /// Put the child in its own process group while this guard remains alive.
    // The reference is a lifetime proof and is never read.
    #[allow(
        dead_code,
        reason = "held only to tie the child to a live shutdown guard"
    )]
    ProcessGroup(&'guard SigtermGuard),
}

impl ChildIsolation<'_> {
    pub(crate) const fn is_process_group(self) -> bool {
        matches!(self, Self::ProcessGroup(_))
    }
}

// ---------------------------------------------------------------------------
// Test process groups die with brokkr.
//
// The test runners spawn their children with `process_group(0)` so the
// watchdog can kill a whole test tree with one `kill(-pgid)`. The price is that
// terminal Ctrl-C (delivered to brokkr's foreground group only) and `brokkr
// kill` (SIGTERM to brokkr's pid only) never reach those groups. Brokkr dying
// on the default action left the cargo and test processes running,
// unreapable by the stray reaper, which selects only Cargo-family executables
// and so never matches a directly executed test binary.
//
// So the runners REGISTER each test group, and the registration is what makes
// an interrupt reach it whatever else is going on. Under a `SigtermGuard` -
// which `check`, `brokkr test` and `brokkr clippy` now hold for their whole
// run, so a graceful `brokkr kill` ends them as `Interrupted` / exit 130 - the
// guard's handler kills the registered groups before setting its flag, so a
// runner blocked in `wait()` is released at once rather than on its next poll.
// Outside a guard, while any group is registered, SIGINT/SIGTERM run a handler
// that SIGKILLs every registered group and then re-raises the signal under the
// default action - brokkr dies exactly as it would have, taking its test groups
// with it. Both handlers use atomics and async-signal-safe syscall paths.
//
// What this cannot cover is brokkr being SIGKILLed: no handler runs.
// `brokkr kill --hard` walks brokkr's process tree itself
// ([`signal_descendants`]) before killing brokkr, which reaches a test binary
// under cargo. For anything else (the OOM killer) [`die_with_parent`] takes
// the direct child down at once, and what sits below it - the test binary
// under cargo - is reaped by the next fresh hold through the token every
// test process carries (`crate::test_orphans`).
// ---------------------------------------------------------------------------

/// Writers hold the signal controller mutex. Handlers read the links without
/// that mutex, so an unlinked node remains alive until active readers leave.
static REAP_GROUPS: AtomicPtr<RegisteredGroup> = AtomicPtr::new(std::ptr::null_mut());
static REAP_READERS: AtomicUsize = AtomicUsize::new(0);

/// A handler must never wait for the thread it interrupted. The waiter
/// closes admission and drains earlier sends before releasing the number.
/// If it then finds the leader unreaped, it owes any send refused meanwhile.
/// Once the leader is reaped a refused send stays unsent: the number may
/// name another group, as it would for a signal arriving after the reap.
#[derive(Default)]
pub(crate) struct NumericDelivery {
    closed: std::sync::atomic::AtomicBool,
    missed: std::sync::atomic::AtomicBool,
    readers: AtomicUsize,
}

impl NumericDelivery {
    fn deliver(&self, send: impl FnOnce()) {
        self.readers.fetch_add(1, Ordering::SeqCst);
        if self.closed.load(Ordering::SeqCst) {
            self.missed.store(true, Ordering::SeqCst);
        } else {
            send();
        }
        self.readers.fetch_sub(1, Ordering::SeqCst);
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.drain();
    }

    /// Restore delivery, answering whether a handler was refused since the
    /// close. The caller must then send, while the number is still pinned.
    #[must_use]
    pub(crate) fn reopen(&self) -> bool {
        self.closed.store(false, Ordering::SeqCst);
        // A handler that read the closed gate may not have recorded it yet.
        self.drain();
        self.missed.swap(false, Ordering::SeqCst)
    }

    fn drain(&self) {
        while self.readers.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
    }
}

struct RegisteredGroup {
    numeric: Arc<NumericDelivery>,
    group: ProcessGroup,
    pidfd: Option<Arc<OwnedFd>>,
    next: AtomicPtr<Self>,
}

/// The signals the reaper handles: the same pair [`SigtermGuard`] covers.
const REAPED_SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];

/// The guard and group registrations share one disposition owner. Its mutex
/// serializes installs, direct handoffs and restores. Handlers never take it.
struct SignalController {
    guards: usize,
    groups: usize,
    saved: [Option<libc::sigaction>; REAPED_SIGNALS.len()],
}

static SIGNALS: Mutex<SignalController> = Mutex::new(SignalController {
    guards: 0,
    groups: 0,
    saved: [None; REAPED_SIGNALS.len()],
});

static SIGNAL_OWNER: AtomicI32 = AtomicI32::new(0);

fn is_signal_owner() -> bool {
    // SAFETY: getpid takes no pointers and is async-signal-safe. A forked
    // child can inherit a handler until exec, but must never update the
    // parent's shared stop state or act on the parent's group table.
    unsafe { libc::getpid() == SIGNAL_OWNER.load(Ordering::SeqCst) }
}

fn signal_controller() -> std::sync::MutexGuard<'static, SignalController> {
    SIGNALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SignalController {
    fn apply(&mut self, console: &ConsoleSession) {
        // SAFETY: getpid takes no pointers. Publish the owner before
        // installing a handler the next fork will inherit.
        SIGNAL_OWNER.store(unsafe { libc::getpid() }, Ordering::SeqCst);
        for (signum, saved) in REAPED_SIGNALS.into_iter().zip(&mut self.saved) {
            let result = if self.guards > 0 || self.groups > 0 {
                // Capture the entire disposition, including mask and flags.
                // Read it before selecting a handler so a reaper-only
                // window preserves an inherited SIG_IGN throughout.
                let original = match *saved {
                    Some(action) => action,
                    None => match signal_action(signum, None) {
                        Ok(action) => {
                            *saved = Some(action);
                            action
                        }
                        Err(error) => {
                            warn_signal_action(console, signum, &error);
                            continue;
                        }
                    },
                };
                let action = if self.guards > 0 {
                    handler_action(shutdown_handler)
                } else if original.sa_sigaction == libc::SIG_IGN {
                    original
                } else {
                    handler_action(reap_and_die)
                };
                signal_action(signum, Some(&action))
            } else if let Some(action) = saved.as_ref() {
                let result = signal_action(signum, Some(action));
                if result.is_ok() {
                    *saved = None;
                }
                result
            } else {
                continue;
            };
            if let Err(error) = result {
                warn_signal_action(console, signum, &error);
            }
        }
    }
}

fn handler_action(handler: extern "C" fn(libc::c_int)) -> libc::sigaction {
    // SAFETY: the zeroed struct is initialized below with a handler and an
    // empty mask. SA_RESTART preserves the previous libc::signal behavior.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&raw mut action.sa_mask);
        action.sa_sigaction = handler as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        action
    }
}

fn signal_action(
    signum: libc::c_int,
    action: Option<&libc::sigaction>,
) -> io::Result<libc::sigaction> {
    // SAFETY: the zeroed struct is a valid empty action. The optional input
    // is valid for the call and sigaction fills the output on success.
    let mut previous = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::sigaction(
            signum,
            action.map_or(std::ptr::null(), std::ptr::from_ref),
            &raw mut previous,
        )
    } == 0
    {
        Ok(previous)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn warn_signal_action(console: &ConsoleSession, signum: libc::c_int, error: &io::Error) {
    console.warn(&format!("cannot manage signal {signum}: {error}"));
}

/// SIGKILL every registered group. Async-signal-safe.
fn kill_registered_groups() {
    // SAFETY: this pointer addresses the interrupted thread's errno. Keep
    // errors from kill(2) from replacing the interrupted call's error.
    let errno = unsafe { libc::__errno_location() };
    let saved = unsafe { *errno };
    REAP_READERS.fetch_add(1, Ordering::SeqCst);
    let mut current = REAP_GROUPS.load(Ordering::SeqCst);
    while !current.is_null() {
        // SAFETY: the reader count keeps this node and its fd alive. The
        // SeqCst announcement precedes any read of a link to this node.
        let entry = unsafe { &*current };
        let delivery = entry
            .pidfd
            .as_deref()
            .map(|fd| pidfd::signal_group(fd, libc::SIGKILL));
        if !matches!(
            delivery,
            Some(Ok(GroupDelivery::Sent | GroupDelivery::Gone))
        ) {
            entry
                .numeric
                .deliver(|| entry.group.kill_numeric_in_handler());
        }
        current = entry.next.load(Ordering::SeqCst);
    }
    REAP_READERS.fetch_sub(1, Ordering::SeqCst);
    unsafe {
        *errno = saved;
    }
}

extern "C" fn reap_and_die(sig: libc::c_int) {
    if !is_signal_owner() {
        return;
    }
    kill_registered_groups();
    // Back to the default action and re-deliver: brokkr terminates by the
    // signal it was sent, exactly as it did before the reaper existed. The
    // signal is blocked while this handler runs, so it lands on return.
    // SAFETY: signal(2) and raise(3) are async-signal-safe.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// A registered test process group, killed if brokkr is interrupted while it
/// lives. The waiter withdraws numeric delivery before consuming exit status.
pub struct GroupReaper {
    console: ConsoleSession,
    entry: *mut RegisteredGroup,
    numeric: Arc<NumericDelivery>,
}

impl GroupReaper {
    pub(crate) fn numeric(&self) -> Arc<NumericDelivery> {
        Arc::clone(&self.numeric)
    }

    /// Register a child spawned with `process_group(0)` while it is unreaped.
    /// Pass the supervisor's pidfd when it already opened one.
    ///
    /// Command::spawn supplies neither PID nor pidfd before exec, so the
    /// caller must guard the fork and check for a pending stop on handoff.
    /// Parent-death signalling and the orphan token cover parent loss before
    /// handoff. Publishing a guessed or unverified group could kill unrelated
    /// processes.
    pub(crate) fn register(
        console: &ConsoleSession,
        pgid: u32,
        pidfd: Option<Arc<OwnedFd>>,
    ) -> Self {
        let numeric = Arc::default();
        let Some(group) = ProcessGroup::new(pgid) else {
            return Self {
                console: console.clone(),
                entry: std::ptr::null_mut(),
                numeric,
            };
        };
        let mut signals = signal_controller();
        signals.groups += 1;
        if signals.groups == 1 && signals.guards == 0 {
            signals.apply(console);
        }
        let entry = Box::into_raw(Box::new(RegisteredGroup {
            group,
            numeric: Arc::clone(&numeric),
            pidfd,
            next: AtomicPtr::new(REAP_GROUPS.load(Ordering::SeqCst)),
        }));
        REAP_GROUPS.store(entry, Ordering::SeqCst);
        Self {
            console: console.clone(),
            entry,
            numeric,
        }
    }
}

impl Drop for GroupReaper {
    fn drop(&mut self) {
        if self.entry.is_null() {
            return;
        }
        let mut signals = signal_controller();
        let mut link = &REAP_GROUPS;
        loop {
            let current = link.load(Ordering::SeqCst);
            if current.is_null() {
                // Registration always links its node. Still release the
                // count and the allocation if it is somehow unreachable.
                break;
            }
            // SAFETY: the controller mutex prevents another writer from
            // removing a node reachable from the head.
            let entry = unsafe { &*current };
            if current == self.entry {
                link.store(entry.next.load(Ordering::SeqCst), Ordering::SeqCst);
                break;
            }
            link = &entry.next;
        }
        signals.groups -= 1;
        if signals.groups == 0 && signals.guards == 0 {
            signals.apply(&self.console);
        }
        drop(signals);
        // Any handler that could still have reached the removed node entered
        // before the unlink. Handlers entering after this zero cannot see it.
        while REAP_READERS.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
        // SAFETY: this guard owns the allocation, its link is gone and no
        // reader can still reference the node or reuse the fd after close.
        drop(unsafe { Box::from_raw(self.entry) });
    }
}

/// Have the kernel SIGKILL the child if the thread that spawned it dies -
/// the backstop for a brokkr that is itself SIGKILLed, where no signal handler
/// runs. It covers the direct child only (the test binary on the parallel
/// lane, cargo on the others); grandchildren are the [`GroupReaper`]'s job
/// while brokkr lives, and `crate::test_orphans`' once it has died unannounced.
///
/// The kernel tracks the spawning thread, which must live as long as the
/// child does. The getppid check can detect a lost process, while only the
/// kernel tracks loss of the spawning thread after the signal is armed.
/// The ordinary launch refuses if it cannot arm this protection.
/// A separate process-lifetime monitor would need its own launch and reap
/// protocol. The run token is the backstop for descendants that outlive it.
pub fn die_with_parent(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: getpid takes no pointers.
    let parent = unsafe { libc::getpid() };
    let sig = libc::c_ulong::from(libc::SIGKILL.unsigned_abs());
    let zero: libc::c_ulong = 0;
    // SAFETY: between fork and exec only async-signal-safe calls are allowed;
    // prctl and getppid are both raw syscalls.
    unsafe {
        cmd.pre_exec(move || {
            check_parent_death(
                parent,
                || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, sig, zero, zero, zero) != 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                },
                || libc::getppid(),
            )
        });
    }
}

fn check_parent_death(
    parent: libc::pid_t,
    arm: impl FnOnce() -> io::Result<()>,
    parent_pid: impl FnOnce() -> libc::pid_t,
) -> io::Result<()> {
    arm()?;
    if parent_pid() != parent {
        // The parent died before the signal was armed. Use a raw errno so
        // the forked child needs no allocation.
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Killing a process tree.
//
// Two callers need "everything this brokkr started, wherever it sits": the
// `check` watchdog (for its own tree) and `brokkr kill --hard` (for the lock
// holder's). Neither a group signal nor the lockfile's child slot reaches it
// all - test runners put their children in their own groups, and a test
// binary under cargo is recorded nowhere - so both walk `/proc`.
// ---------------------------------------------------------------------------

/// One descendant observed in the shutdown census.
pub(crate) struct Descendant {
    pub(crate) identity: crate::process::ProcIdentity,
    pub(crate) leads_group: bool,
}

/// What one walk of the tree found, and what it could not see. Each reason is
/// the first of its kind.
#[derive(Default)]
pub(crate) struct Census {
    pub(crate) targets: Vec<Descendant>,
    /// Why a process beneath the root can be missing from `targets`.
    pub(crate) incomplete: Option<String>,
    /// A row that could not be read and belongs to another user. `hidepid`
    /// refuses all of those for good, so counting them against the tree would
    /// fail every hard kill on such a host. One that is beneath the root, a
    /// setuid child, is past brokkr's reach whether it is seen or not.
    pub(crate) foreign: Option<String>,
}

/// The processes beneath `root`. `known` holds the ones an earlier census
/// already placed there: they stay in the tree though a parent killed since
/// then no longer confirms the link.
pub(crate) fn descendants(
    root: crate::process::ProcIdentity,
    known: &HashSet<crate::process::ProcIdentity>,
) -> io::Result<Census> {
    let snapshot = crate::process::ProcTable::snapshot()?;
    Ok(census(
        root,
        &snapshot,
        |pid| {
            use std::os::unix::fs::MetadataExt as _;
            // SAFETY: geteuid has no preconditions.
            let own = unsafe { libc::geteuid() };
            std::fs::metadata(format!("/proc/{}", pid.get())).is_ok_and(|meta| meta.uid() != own)
        },
        |parent, child| {
            if known.contains(&child) {
                return Ok(true);
            }
            crate::process::is_child_of(parent, child)
        },
    ))
}

/// Preorder lets a rejected edge exclude its entire branch, while every
/// independent branch still gets a turn. `foreign` answers only for a row it
/// can prove is another user's: a process that vanished since the snapshot
/// may have connected a branch.
fn census(
    root: crate::process::ProcIdentity,
    snapshot: &crate::process::ProcTable,
    foreign: impl Fn(crate::process::Pid) -> bool,
    mut verify: impl FnMut(
        crate::process::ProcIdentity,
        crate::process::ProcIdentity,
    ) -> io::Result<bool>,
) -> Census {
    let mut result = Census::default();
    for gap in snapshot.gaps() {
        let reason = if gap.pid.is_some_and(&foreign) {
            &mut result.foreign
        } else {
            &mut result.incomplete
        };
        reason.get_or_insert_with(|| gap.reason.clone());
    }
    if snapshot
        .get(root.pid())
        .map(crate::process::ProcStat::identity)
        != Some(root)
    {
        result
            .incomplete
            .get_or_insert_with(|| format!("missing or changed root PID {}", root.pid().get()));
        return result;
    }
    let (rows, truncated) = snapshot.descendants(root.pid());
    if truncated {
        result
            .incomplete
            .get_or_insert_with(|| "descendant limit reached".to_owned());
    }
    let mut path = vec![root];
    for (depth, stat) in rows {
        path.truncate(depth + 1);
        let Some(&parent) = path.get(depth) else {
            continue;
        };
        let identity = stat.identity();
        if !parent.could_have_forked(identity) {
            continue;
        }
        match verify(parent, identity) {
            Ok(true) => {
                path.push(identity);
                result.targets.push(Descendant {
                    identity,
                    leads_group: stat.group() == Some(identity.pid()),
                });
            }
            Ok(false) => {}
            Err(error) => {
                result.incomplete.get_or_insert_with(|| {
                    format!("verify parent of PID {}: {error}", identity.pid().get())
                });
            }
        }
    }
    result.targets.reverse();
    result
}

/// SIGKILL a retained census in descendant-before-parent order. Each signal
/// verifies the process generation again, so reparenting by itself neither
/// loses a target nor makes a recycled PID eligible. Report actual delivery
/// errors separately from the count of successful signals.
pub(crate) fn signal_descendants(
    targets: impl IntoIterator<Item = crate::process::ProcIdentity>,
    mut report_failure: impl FnMut(crate::process::ProcIdentity, io::Error),
) -> usize {
    use crate::process::Delivery;

    let mut killed = 0usize;
    for identity in targets {
        match crate::process::kill_verified(identity, libc::SIGKILL) {
            Ok(Delivery::Signalled) => killed += 1,
            Ok(Delivery::Exited) => {}
            Ok(Delivery::Unverified) => {
                report_failure(
                    identity,
                    io::Error::other("could not verify process identity"),
                );
            }
            Err(error) => report_failure(identity, error),
        }
    }
    killed
}

/// The watchdog's best-effort self sweep. Its backstop owns exit and its
/// timeout diagnostics report the count, even when procfs is incomplete.
/// Keep diagnostic writes off this repeat loop so they cannot get between
/// attempts to stop descendants during the unwind window.
pub(crate) fn kill_descendants(root: u32) -> usize {
    if !crate::process::procfs_is_own_namespace() {
        return 0;
    }
    let Ok(row) = crate::process::ProcStat::read_self() else {
        return 0;
    };
    if row.identity().pid().get() != root {
        return 0;
    }
    descendants(row.identity(), &HashSet::new()).map_or(0, |census| {
        signal_descendants(
            census.targets.into_iter().map(|row| row.identity),
            |_, _| {},
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn tree(rows: &[(u32, u32, u64)]) -> crate::process::ProcTable {
        let entries = rows
            .iter()
            .map(|(pid, _, _)| Ok(std::ffi::OsString::from(pid.to_string())));
        crate::process::ProcTable::from_entries(entries, |pid| {
            let &(number, parent, start) = rows.iter().find(|row| row.0 == pid.get()).unwrap();
            if start == 0 {
                return Err(io::Error::other("injected stat error"));
            }
            Ok(crate::process::ProcStat::parse(&format!(
                "{number} (worker) S {parent} 1 1 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 {start} 0 0"
            ))
            .unwrap())
        })
    }

    #[test]
    fn later_reparenting_cannot_repair_a_lost_first_scan() {
        let later = tree(&[(1, 0, 10), (3, 0, 20)]);
        let root = later
            .get(crate::process::Pid::new(1).unwrap())
            .unwrap()
            .identity();
        let first = tree(&[(1, 0, 0), (2, 1, 15), (3, 2, 20)]);
        let scans =
            [&first, &later, &later].map(|table| census(root, table, |_| false, |_, _| Ok(true)));
        assert!(scans.iter().all(|scan| scan.targets.is_empty()));
        assert!(
            scans[0]
                .incomplete
                .as_deref()
                .unwrap()
                .contains("/proc/1/stat")
        );
        assert!(scans[1].incomplete.is_none());

        let partial = tree(&[(1, 0, 10), (2, 1, 0), (3, 2, 20), (4, 1, 25)]);
        let scan = census(root, &partial, |_| false, |_, _| Ok(true));
        assert!(scan.incomplete.is_some());
        assert_eq!(scan.targets.len(), 1);
        assert_eq!(scan.targets[0].identity.pid().get(), 4);
    }

    /// Another user's unreadable row is reported without costing the census
    /// its completeness, and does not hide one that does.
    #[test]
    fn only_a_gap_that_could_reach_the_tree_makes_a_census_incomplete() {
        let elsewhere = tree(&[(1, 0, 10), (2, 1, 15), (7, 0, 0)]);
        let root = elsewhere
            .get(crate::process::Pid::new(1).unwrap())
            .unwrap()
            .identity();
        let foreign = |pid: crate::process::Pid| pid.get() == 7;
        let scan = census(root, &elsewhere, foreign, |_, _| Ok(true));
        assert!(scan.incomplete.is_none());
        assert!(scan.foreign.as_deref().unwrap().contains("/proc/7/stat"));
        assert_eq!(scan.targets.len(), 1);

        let both = tree(&[(1, 0, 10), (7, 0, 0), (8, 0, 0)]);
        let scan = census(root, &both, foreign, |_, _| Ok(true));
        assert!(scan.incomplete.as_deref().unwrap().contains("/proc/8/stat"));

        let entries = [Err(io::Error::other("listing failed")), Ok("1".into())];
        let unlisted = crate::process::ProcTable::from_entries(entries, |_| {
            Ok(elsewhere.get(root.pid()).unwrap().clone())
        });
        let scan = census(root, &unlisted, |_| true, |_, _| Ok(true));
        assert!(
            scan.incomplete
                .as_deref()
                .unwrap()
                .contains("listing failed")
        );
    }

    #[test]
    fn ancestry_requires_a_current_link_even_for_equal_ticks() {
        for (start, linked, expected) in [(30, true, 1), (20, false, 1), (20, true, 3)] {
            let table = tree(&[(1, 0, 10), (2, 1, start), (3, 2, 20), (4, 3, 40)]);
            let root = table
                .get(crate::process::Pid::new(1).unwrap())
                .unwrap()
                .identity();
            let scan = census(
                root,
                &table,
                |_| false,
                |parent, _| {
                    if parent.pid().get() == 2 {
                        assert_eq!(start, 20);
                        return Ok(linked);
                    }
                    Ok(true)
                },
            );
            assert_eq!(scan.targets.len(), expected);
            assert_eq!(scan.targets.last().unwrap().identity.pid().get(), 2);
        }
    }

    #[test]
    fn failed_mapping_retains_errno_and_can_be_retried_after_a_stop() {
        static SHARED: AtomicU64 = AtomicU64::new(0);
        let state = ShutdownCell::new();
        let error = state
            .map_shared(|| Err(io::Error::from_raw_os_error(libc::ENOMEM)))
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOMEM));

        state.transition(ShutdownState::enter_guard);
        let shared = state
            .map_shared(|| {
                // Model a request during mmap, before the state is published.
                state.transition(ShutdownState::request);
                Ok(&SHARED)
            })
            .unwrap();
        let word = shared.load(Ordering::SeqCst);
        assert!(ShutdownState::decode(word).should_unwind());
        assert_eq!(word & !STATE_MASK, NEXT_GENERATION);
        state.transition(ShutdownState::leave_guard);
        assert!(ShutdownState::decode(state.load()).admits_launch());
        assert_eq!(state.load() & !STATE_MASK, NEXT_GENERATION);
    }

    #[test]
    fn parent_death_setup_preserves_prctl_failure_and_checks_the_parent() {
        let denied = check_parent_death(
            42,
            || Err(io::Error::from_raw_os_error(libc::EPERM)),
            || panic!("parent probe after failed prctl"),
        );
        assert_eq!(denied.unwrap_err().raw_os_error(), Some(libc::EPERM));
        let reparented = check_parent_death(42, || Ok(()), || 1);
        assert_eq!(reparented.unwrap_err().raw_os_error(), Some(libc::ESRCH));
        assert!(check_parent_death(42, || Ok(()), || 42).is_ok());
    }

    #[test]
    fn guard_and_reaper_handoff_preserves_prior_signal_actions() {
        let console = &crate::output::ConsoleSession::new();
        const CHILD: &str = "BROKKR_TEST_SIGNAL_HANDOFF_CHILD";
        if std::env::var_os(CHILD).is_some() {
            extern "C" fn previous(_sig: libc::c_int) {}

            let mut interrupt = handler_action(previous);
            interrupt.sa_sigaction = libc::SIG_IGN;
            signal_action(libc::SIGINT, Some(&interrupt)).unwrap();

            let mut terminate = handler_action(previous);
            terminate.sa_flags = 0;
            // SAFETY: this is the initialized mask of our local action.
            let added = unsafe { libc::sigaddset(&raw mut terminate.sa_mask, libc::SIGUSR1) };
            assert_eq!(added, 0);
            signal_action(libc::SIGTERM, Some(&terminate)).unwrap();

            let disposition = |sig| signal_action(sig, None).unwrap().sa_sigaction;
            let coop = shutdown_handler as *const () as usize;
            let reap = reap_and_die as *const () as usize;
            // Use an out-of-kernel-range PGID so this test owns no real group.
            let guard = SigtermGuard::install(console);
            let group = GroupReaper::register(console, 0x3fff_fff1, None);
            let inner = SigtermGuard::install(console);
            assert_eq!(disposition(libc::SIGINT), coop);
            assert_eq!(disposition(libc::SIGTERM), coop);
            drop(inner);
            assert_eq!(disposition(libc::SIGTERM), coop);
            drop(guard);
            assert_eq!(disposition(libc::SIGINT), libc::SIG_IGN);
            assert_eq!(disposition(libc::SIGTERM), reap);
            let guard = SigtermGuard::install(console);
            assert_eq!(disposition(libc::SIGINT), coop);
            drop(group);
            assert_eq!(disposition(libc::SIGTERM), coop);
            drop(guard);

            assert_eq!(disposition(libc::SIGINT), libc::SIG_IGN);
            let restored = signal_action(libc::SIGTERM, None).unwrap();
            assert_eq!(restored.sa_sigaction, previous as *const () as usize);
            assert_eq!(restored.sa_flags & libc::SA_RESTART, 0);
            // SAFETY: sigaction returned the mask in the local action.
            let member = unsafe { libc::sigismember(&raw const restored.sa_mask, libc::SIGUSR1) };
            assert_eq!(member, 1);
            return;
        }
        run_signal_case(
            "shutdown::tests::guard_and_reaper_handoff_preserves_prior_signal_actions",
            CHILD,
        );
    }

    fn run_signal_case(name: &str, env: &str) {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(env, "1")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
    }

    #[test]
    fn own_process_is_a_descendant_of_its_grandparent() {
        let me = std::process::id();
        let parent_of = |pid: u32| {
            let stat = crate::process::ProcStat::read(crate::process::Pid::new(pid)?).ok()?;
            Some(stat.parent().map_or(0, crate::process::Pid::get))
        };
        let parent = parent_of(me).unwrap();
        let grandparent = parent_of(parent).unwrap();
        if grandparent == 0 {
            return; // init as parent: no grandparent to walk from
        }
        let identity_of = |pid: u32| {
            crate::process::ProcStat::read(crate::process::Pid::new(pid).unwrap())
                .unwrap()
                .identity()
        };
        let found = descendants(identity_of(grandparent), &HashSet::new()).unwrap();
        let mine = found
            .targets
            .iter()
            .find(|d| d.identity.pid().get() == me)
            .unwrap();
        assert_eq!(
            Some(mine.identity.start()),
            crate::process::proc_starttime(me),
        );
    }

    #[test]
    fn descendants_exclude_the_root() {
        let me = std::process::id();
        let root = crate::process::ProcStat::read(crate::process::Pid::new(me).unwrap())
            .unwrap()
            .identity();
        assert!(
            !descendants(root, &HashSet::new())
                .unwrap()
                .targets
                .iter()
                .any(|d| d.identity.pid().get() == me)
        );
    }

    /// `leave` answers whether a stop landed inside the window, read in the
    /// transition that closes it, which clears it for whatever runs next; an
    /// inner guard leaves the request to the outer one.
    #[test]
    fn leaving_a_guard_reports_the_stop_it_clears() {
        let console = &crate::output::ConsoleSession::new();
        const CHILD: &str = "BROKKR_TEST_SIGNAL_LEAVE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            run_signal_case(
                "shutdown::tests::leaving_a_guard_reports_the_stop_it_clears",
                CHILD,
            );
            return;
        }
        let guard = SigtermGuard::install(console);
        assert!(!guard.leave(), "no stop, none reported");

        let guard = SigtermGuard::install(console);
        request_shutdown();
        assert!(guard.leave(), "the stop inside the window is reported");
        assert!(!should_unwind(), "and cleared as the window closes");

        let outer = SigtermGuard::install(console);
        let inner = SigtermGuard::install(console);
        request_shutdown();
        assert!(inner.leave(), "an inner guard answers what is pending");
        assert!(should_unwind(), "and leaves it to the outer window");
        assert!(outer.leave());
        assert!(!should_unwind());
    }

    /// Cleanup after a stop still launches: the scope admits spawns and keeps
    /// the supervisor from unwinding, and ends with the scope.
    #[test]
    fn a_cleanup_scope_admits_launches_while_a_stop_is_pending() {
        let console = &crate::output::ConsoleSession::new();
        const CHILD: &str = "BROKKR_TEST_CLEANUP_SCOPE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            run_signal_case(
                "shutdown::tests::a_cleanup_scope_admits_launches_while_a_stop_is_pending",
                CHILD,
            );
            return;
        }
        let guard = SigtermGuard::install(console);
        request_shutdown();
        assert!(launch_permit().unwrap().is_none());
        assert!(should_unwind());
        {
            let _cleanup = CleanupScope::enter();
            let permit = launch_permit().unwrap().expect("cleanup is admitted");
            assert!(permit.allowed());
            assert!(!should_unwind());
        }
        assert!(launch_permit().unwrap().is_none());
        assert!(should_unwind());
        drop(guard);
    }

    #[test]
    fn withdrawal_waits_for_a_suspended_numeric_sender() {
        let delivery = super::NumericDelivery::default();
        let pause = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                delivery.deliver(|| {
                    pause.wait();
                    pause.wait();
                });
            });
            pause.wait();
            let closer = scope.spawn(|| delivery.close());
            while !delivery.closed.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let waiting = !closer.is_finished();
            pause.wait();
            assert!(waiting);
        });
        delivery.deliver(|| panic!("number released"));
        // The empty wait hands that refused send to the owner, once.
        assert!(delivery.reopen());
        let mut sent = false;
        delivery.deliver(|| sent = true);
        assert!(sent);
        delivery.close();
        assert!(!delivery.reopen());
    }

    /// A registration stays linked for exactly its guard's lifetime, and
    /// ids that would turn the handler's `kill(-pgid)` into a broadcast are
    /// refused outright.
    #[test]
    fn a_registration_lives_exactly_as_long_as_its_guard() {
        let console = &crate::output::ConsoleSession::new();
        // Use a group number outside the kernel PID range so other tests'
        // live children cannot match it.
        let pgid = 0x3fff_fff0;
        let target = ProcessGroup::new(pgid).unwrap();
        let contains = || {
            let _signals = signal_controller();
            let mut current = REAP_GROUPS.load(Ordering::SeqCst);
            while !current.is_null() {
                // SAFETY: the controller mutex pins the nodes in the list.
                let entry = unsafe { &*current };
                if entry.group == target {
                    return true;
                }
                current = entry.next.load(Ordering::SeqCst);
            }
            false
        };
        {
            let _registration = GroupReaper::register(console, pgid, None);
            assert!(contains());
        }
        assert!(!contains());
        assert!(GroupReaper::register(console, 0, None).entry.is_null());
        assert!(GroupReaper::register(console, 1, None).entry.is_null());
        assert!(
            GroupReaper::register(console, u32::MAX, None)
                .entry
                .is_null()
        );
    }
}
