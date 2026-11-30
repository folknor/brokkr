//! The global brokkr lock: state and API, flock acquisition, same-process
//! re-entry and release.
//!
//! The fresh-hold order is in `hold_protocol`, the waiter queue in `queue`,
//! lock-file I/O in `record`, and holder uptime and hints in `presentation`.
//! The control socket, `service.rs` here, is mounted as `crate::lock_service`.
//! The holder report is built from
//! `observe`, `activity`, `collector`, `cgroup` and `report`. The wire
//! literals, probe and record format shared with the standalone rustc guard
//! are the crate-root `lock_*.rs` files included below.
//!
//! Under `cfg(test)` the lock and the compile lease live under one scratch
//! home per test process ([`lock_home`]), so no test takes, reads or drains
//! the real ones.

use crate::output::ConsoleSession;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::error::{DevError, LockError};
use crate::process::{HostScope, Pid, ProcIdentity, StartTicks};

pub(crate) mod activity;
pub(crate) mod cgroup;
pub(crate) mod collector;
mod hold_protocol;
pub(crate) use hold_protocol::HOLD_PROTOCOL_POLICIES;
pub(crate) mod observe;
pub(super) mod presentation;
pub(crate) mod queue;
mod record;
pub(crate) use record::RECORD_POLICIES;
pub(crate) mod report;
use self::hold_protocol::{HOST_EFFECTS, HOST_EFFECTS_WITHOUT_TREE, acquire_at};
#[cfg(test)]
use self::hold_protocol::{HoldEffects, INERT, LOCK_POLL, wait_for_flock};
pub use self::presentation::{same_agent_hint, verified_uptime_for};
pub use self::record::LockInfo;
use self::record::{invalidate_metadata, publish, read_lock_contents};

mod lock_record {
    include!("../lock_record.rs");
    // The full codec, kept out of `lock_record.rs` because the standalone
    // guard includes that file and only ever reads `auth`.
    include!("../lock_record_codec.rs");
}

mod lock_probe {
    include!("../lock_probe.rs");
    // The minting side and the holder-only identities, kept out of
    // `lock_probe.rs` because the standalone guard includes that file and
    // only ever parses and hashes - it would carry them as dead code.
    include!("../lock_tokens.rs");
}

pub(crate) use hold_protocol::shell_quote;
pub(crate) use lock_probe::protocol::{GUARD_HANDSHAKE_PREFIX, GUARD_INFO_ARG, GUARD_PROTOCOL};
pub(crate) use lock_probe::{AcqId, AuthHash, Nonce, RunToken};
pub(crate) use lock_record::{Record as LockRecord, escape_value, unescape_value};

/// Mutable lock-file state - maintained while brokkr holds the lock so
/// `brokkr lock` (from another invocation) can see the current child PIDs.
struct LockState {
    /// Whether the holder found a `brokkr.toml`; `project` is its key when it
    /// did and empty when not.
    configured: bool,
    project: String,
    command: String,
    /// Full brokkr invocation minus `argv[0]` (e.g. `add-locations-to-ways
    /// --dataset europe --bench 3`). Captured at acquire time.
    args: String,
    project_root: String,
    /// Typed process identity and the host/namespace scope in which it was
    /// captured. Missing values serialize as empty protocol fields and fail
    /// closed when a reader tries to verify them.
    process_identity: Option<ProcIdentity>,
    scope: Option<HostScope>,
    /// This acquisition's public id, naming its control socket
    /// (`crate::lock_service`). `None` for a hold that runs no service (tests).
    acq_id: Option<AcqId>,
    /// `CODEX_THREAD_ID` from the holder's environment, when set. Advisory
    /// attribution for the same-thread hint.
    codex_thread: String,
    /// Hash of this acquisition's capability nonce (`crate::hold`). `None`
    /// during the drain and throughout an inert test hold. Empty `auth` makes
    /// the drain safe: a guard that reads it refuses, so no
    /// long-running compile can be admitted into a window brokkr has not
    /// finished clearing. It is the anti-starvation property, obtained from the
    /// publication order rather than from a separate flag that a crashed writer
    /// could leave behind.
    auth: Option<AuthHash>,
    /// True while this hold is waiting for earlier compilation leases to drain.
    /// Published in the control-service snapshot so `brokkr lock` can distinguish
    /// acquisition from work.
    draining: bool,
    /// Workload children in registration order. Each registration owns its
    /// slot, even when one thread starts multiple children. A missing start
    /// token fails verification closed.
    children: Vec<Arc<TrackedProcess>>,
    /// The nested-guard fixture publishes progress through the legacy field.
    progress: Option<(u32, u32)>,
}

/// A tracked process slot keeps a usable PID for diagnostics and an optional
/// typed generation token for signalling. Missing start ticks are `None`,
/// never an empty string that each caller must remember to reject.
#[derive(Debug)]
struct TrackedProcess {
    pid: Pid,
    start: Option<StartTicks>,
}

impl TrackedProcess {
    fn capture(pid: u32) -> Option<Self> {
        let pid = Pid::new(pid)?;
        // A child PID is local to the caller. An ancestor's procfs can use
        // that number for a different process, so leave its start unknown.
        let start = if crate::process::procfs_is_own_namespace() {
            crate::process::ProcStat::read(pid)
                .ok()
                .map(|stat| stat.start())
        } else {
            None
        };
        Some(Self { pid, start })
    }

    /// Whether the recorded generation is provably gone (`process::generation`).
    /// Only positive evidence prunes a slot: an unreadable start token, a
    /// procfs entry hidden from us, or a zombie leader (whose other threads
    /// may still run) all keep it, so a live target is never dropped from
    /// what `brokkr kill --hard` sees.
    fn gone(&self) -> bool {
        self.start.is_some_and(|start| {
            crate::process::generation(crate::process::ProcIdentity::new(self.pid, start))
                == crate::process::Generation::Gone
        })
    }

    fn wire(&self) -> (u32, String) {
        (
            self.pid.get(),
            self.start
                .map(|start| start.get().to_string())
                .unwrap_or_default(),
        )
    }
}

/// The flock-owning core shared by every [`LockGuard`] handed out for one
/// hold. Exactly one exists per held lock file; nested [`acquire`] calls in
/// the same process get another `Arc` to it (see [`acquire`] for why), so
/// the flock is released only when the *last* guard drops.
struct LockInner {
    console: ConsoleSession,
    fd: OwnedFd,
    /// The lock file this flock is on. Re-entry matches on it, so a test
    /// lock on a scratch path can never alias the real global lock.
    path: PathBuf,
    state: Mutex<LockState>,
    /// Tree edits a fresh hold's acquisition activated (a disabled toolchain
    /// pin, a filtered cargo config), `None` when acquisition carried no
    /// tree: dispatch and `with_worktree` edit through
    /// [`LockGuard::edit_tree`] instead. Undone on drop *before* the flock is
    /// released, so they are in force for exactly the locked window. See
    /// [`crate::tree_policy`].
    tree: Option<crate::tree_policy::HeldTree>,
    /// The compilation capability belongs to this hold. Nested guards share
    /// the `LockInner`, and dropping the last guard drops this nonce with it.
    capability: Option<crate::hold::Capability>,
    /// This acquisition's control socket. Dropped first on release, while the
    /// flock is still held: a stop that has not committed by then is refused.
    service: Option<crate::lock_service::Service>,
    /// What the hold says about its work (`observe`), shared with the
    /// service; `None` for a hold that runs no service (tests).
    observed: Option<Arc<observe::Observed>>,
    /// The per-acquisition accounting cgroup, where delegation allows one.
    /// Restored on release, before the flock goes.
    cgroup: Option<cgroup::HoldCgroup>,
}

impl LockInner {
    fn state(&self) -> MutexGuard<'_, LockState> {
        // Updates leave a valid state even if publication panics. The next
        // update can rewrite the whole record and socket snapshot from it.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Rewrite the lock file and the service's status snapshot from `state`.
    fn publish(&self, console: &ConsoleSession, state: &LockState) {
        publish(console, self.fd.as_raw_fd(), state);
        if let Some(service) = &self.service {
            service.update(snapshot_of(state));
        }
    }
}

fn snapshot_of(state: &LockState) -> crate::lock_service::Snapshot {
    crate::lock_service::Snapshot {
        draining: state.draining,
        progress: state.progress,
        has_child: !state.children.is_empty(),
        mocks: 0,
    }
}

impl Drop for LockInner {
    fn drop(&mut self) {
        let console = &self.console;
        // End the control service first: after this no stop can commit
        // against this acquisition, and the socket path is gone.
        drop(self.service.take());
        // Invalidate the metadata while we still hold the flock. A reader
        // during the release/re-acquire handoff then sees an empty file and
        // fails closed, instead of a complete, still-verifiable record of a
        // holder that no longer holds anything - which `kill` could
        // otherwise legitimately verify and signal. This covers normal
        // release; abnormal termination (SIGKILL) leaves metadata behind,
        // but the kernel has released the flock so `status()`'s probe
        // reports no holder and the next acquirer rewrites it.
        invalidate_metadata(console, self.fd.as_raw_fd());
        // Move the holder back out of its accounting cgroup while the flock
        // is still held, so the next acquisition's sweep never races it.
        drop(self.cgroup.take());
        // Undo the tree edits (if any) while we still hold the flock, then
        // release. Doing it before the close keeps the edited window inside the
        // locked window, so a concurrent brokkr can never observe it.
        drop(self.tree.take());
        // Released by closing the descriptor (the `OwnedFd` field), never by
        // an explicit `LOCK_UN`: the flock belongs to the open file
        // description, so a privileged trim that inherited a duplicate of it
        // (`crate::fstrim`) keeps the lock held until it exits, whatever path
        // ends this process. An unlock here would release it under the trim.
    }
}

/// RAII lock guard. The underlying flock is released when the last guard for
/// this hold drops ([`LockInner`]'s drop); in the common non-nested case that
/// is simply this guard's drop, as before.
pub struct LockGuard {
    inner: Arc<LockInner>,
    /// Only the fresh dispatch guard can authorize store maintenance.
    maintenance_pending: bool,
}

/// The locks this process currently holds, weakly. This registry is
/// intentionally process-wide: any thread can re-enter a process-owned flock.
/// A thread-local index could miss the existing hold and self-deadlock. (The
/// watchdog finds tree edits in the tree policy's own table, not here: a hold
/// is registered only once its edits are in place, and its entry stops
/// upgrading as soon as its teardown starts.)
/// [`acquire`] consults this to re-enter an existing hold instead of opening
/// a second fd on the same file. `flock(2)` treats each fd as an independent
/// contender even within one process, so that second fd would block forever
/// on a lock the process itself holds (the self-deadlock trap that makes naive
/// "hoist an acquire around a loop of acquiring callees" fatal).
///
/// `Weak` so the registry never extends a hold: release is driven purely by
/// guard drops. Dead entries are swept opportunistically on each access.
static HELD: Mutex<Vec<Weak<LockInner>>> = Mutex::new(Vec::new());

/// Lock the registry, treating poison as recoverable. The critical sections
/// are tiny and allocation-only; if one somehow panicked, falling back to the
/// inner value is strictly safer than skipping the re-entry check (which
/// would send a nested acquire into the flock self-deadlock).
fn held_registry() -> std::sync::MutexGuard<'static, Vec<Weak<LockInner>>> {
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The one window in which store maintenance may remove what earlier, dead
/// brokkr commands left: after a fresh exclusive acquisition, before the
/// acquiring command does any work. It borrows the guard and is neither
/// `Clone` nor `Copy`; `crate::maintenance::run` consumes it, so no later
/// code holds the authority and nothing the command itself creates can be
/// swept.
pub(crate) struct MaintenancePhase<'g> {
    _guard: std::marker::PhantomData<&'g LockGuard>,
}

impl LockGuard {
    /// Check for a committed stop before starting more work under this hold.
    pub(crate) fn admit_new_work(&self, console: &ConsoleSession) -> Result<(), DevError> {
        if crate::shutdown::admits_new_work() {
            Ok(())
        } else {
            announce_stopped(console);
            Err(DevError::Interrupted)
        }
    }

    /// A close-on-exec duplicate of the descriptor holding the flock, numbered
    /// 10 or above so a spawn's own descriptors never collide with it. It
    /// shares the open file description, so whoever keeps it open keeps the
    /// lock held: only `crate::fstrim` hands one to a child, which it reaps
    /// before the hold can drop.
    pub(crate) fn duplicate_flock(&self) -> std::io::Result<OwnedFd> {
        crate::process::exec_fd::duplicate_for_child(std::os::fd::AsFd::as_fd(&self.inner.fd))
    }

    /// Take the phase from the fresh [`acquire_for_command`] guard once.
    /// Re-entered guards have no phase.
    pub(crate) fn take_maintenance(&mut self) -> Option<MaintenancePhase<'_>> {
        std::mem::take(&mut self.maintenance_pending).then_some(MaintenancePhase {
            _guard: std::marker::PhantomData,
        })
    }

    /// Apply `policy` to `dir` under this hold. The edit borrows the guard,
    /// so it is undone before this guard (and so the flock) can go; the tree
    /// policy's reservation makes it visible to the watchdog before the first
    /// mutation.
    pub(crate) fn edit_tree(
        &self,
        console: &ConsoleSession,
        dir: &Path,
        policy: &crate::tree_policy::TreePolicy,
    ) -> Result<TreeEdit<'_>, DevError> {
        Ok(TreeEdit {
            _held: crate::tree_policy::HeldTree::activate(
                console,
                HoldAuthority::new(),
                dir,
                policy,
            )?,
            _hold: std::marker::PhantomData,
        })
    }

    /// Recover interrupted Cargo config edits in a checkout about to be
    /// reused, refused when this process is editing the same directory.
    pub(crate) fn recover_tree(&self, dir: &Path) -> Result<(), DevError> {
        crate::tree_policy::recover_checkout(HoldAuthority::new(), dir)
    }

    /// Publish a successfully spawned child under this hold. Keep the
    /// registration until supervision ends. A stop committed since the spawn
    /// still needs the child to be visible to `brokkr kill --hard`.
    pub(crate) fn register_child(
        &self,
        console: &ConsoleSession,
        pid: u32,
    ) -> Option<ChildRegistration<'_>> {
        let registration = ChildRegistration {
            inner: &self.inner,
            child: Arc::new(TrackedProcess::capture(pid)?),
        };
        let mut state = self.inner.state();
        state.children.retain(|tracked| !tracked.gone());
        state.children.push(Arc::clone(&registration.child));
        self.inner.publish(console, &state);
        Some(registration)
    }

    /// Publish legacy progress to verify that a nested guard updates the
    /// shared lock record. Live progress uses `lockfile::activity`.
    #[cfg(test)]
    pub fn set_progress(&self, console: &ConsoleSession, run: u32, total: u32) {
        if total <= 1 {
            return;
        }
        let mut state = self.inner.state();
        state.progress = Some((run, total));
        self.inner.publish(console, &state);
    }
}

/// The holder record entry owned by one supervised child.
#[must_use = "the child is unpublished when its registration drops"]
pub(crate) struct ChildRegistration<'a> {
    inner: &'a LockInner,
    child: Arc<TrackedProcess>,
}

impl Drop for ChildRegistration<'_> {
    fn drop(&mut self) {
        let mut state = self.inner.state();
        state
            .children
            .retain(|tracked| !Arc::ptr_eq(tracked, &self.child) && !tracked.gone());
        self.inner.publish(&self.inner.console, &state);
    }
}

/// Context written to the lock file so `brokkr lock` can explain who holds it.
pub struct LockContext<'a> {
    /// The `brokkr.toml` project key, `None` without a `brokkr.toml`. The
    /// lock record keeps the two apart (`configured`), since `brokkr kill`
    /// scopes a configured hold by its key and an unconfigured one by its
    /// state root, and any string, the empty one included, is a valid key.
    pub project: Option<&'a str>,
    /// The parsed command whose name the lock file records.
    pub command: crate::cli::CommandId,
    /// The config/state root, recorded as the holder's display identity.
    pub project_root: &'a crate::project::ProjectRoot,
    /// The code tree for this hold's effects.
    pub build_root: &'a crate::project::BuildRoot,
    /// The build root and policy a fresh hold applies ([`crate::tree_policy`]),
    /// from the detected project config. `None` keeps acquisition independent
    /// of any process-global setting.
    pub tree: Option<crate::tree_policy::TreeTarget<'a>>,
    /// The dispatch reservation to open when this acquisition reaches drain.
    pub(crate) run_log: Option<&'a crate::run_log::RunLog<'a>>,
}

/// Proof that the caller holds the global lock, required for tree edits and
/// run-log activation.
/// Only this module mints one: inside a fresh hold's acquisition and in
/// [`LockGuard::edit_tree`] and [`LockGuard::recover_tree`].
pub(crate) struct HoldAuthority {
    _private: (),
}

impl HoldAuthority {
    fn new() -> Self {
        Self { _private: () }
    }
}

/// Tree edits in force under a borrowed guard; dropping it undoes them.
#[must_use = "the edits are undone when this drops"]
pub(crate) struct TreeEdit<'g> {
    _held: crate::tree_policy::HeldTree,
    _hold: std::marker::PhantomData<&'g LockGuard>,
}

/// Resolve the global lock file path: always `$HOME/.brokkr/brokkr.lock`.
///
/// One path, no alternatives. The lock is brokkr's *global* mutual exclusion -
/// two invocations that resolve different paths are not excluding each other,
/// they are two unsynchronised builds sharing one target dir. That is exactly
/// what the previous `$XDG_RUNTIME_DIR`-first rule allowed: the variable is set
/// per *session* by logind and is freely repointed by sandboxes, containers and
/// `systemd-run`, so a brokkr under one and a brokkr in a login shell held two
/// different files and both believed they had the lock.
///
/// Not `~/.cache/brokkr/`: a cache directory is by specification disposable, and
/// unlinking the lock file while a hold is live breaks the mutex outright - the
/// holder keeps its flock on a now-nameless inode while the next invocation
/// creates a fresh file and locks that instead. `~/.brokkr/` is not swept.
///
/// An absolute `$HOME` gives the holder and its compilers the same lock from
/// any working directory. An unset, empty or relative `$HOME` is an error.
fn lock_path() -> Result<PathBuf, DevError> {
    crate::user_dirs::lock_file_at(lock_home()?.as_deref()).ok_or_else(|| {
        DevError::Lock(LockError::from(
            "$HOME is not set or is empty - cannot locate the brokkr lock",
        ))
    })
}

/// Directory creation belongs to acquisition, including compile leases.
fn prepare_lock_path() -> Result<PathBuf, DevError> {
    let path = lock_path()?;
    let dir = path.parent().ok_or_else(|| {
        DevError::Lock(LockError::from("cannot resolve the brokkr lock directory"))
    })?;
    std::fs::create_dir_all(dir)?;
    Ok(path)
}

/// The lock queue's directory ([`queue`]), under the same home as the lock,
/// so unit tests stay on their scratch queue.
pub(crate) fn queue_dir() -> Option<PathBuf> {
    crate::user_dirs::queue_dir_at(lock_home().ok().flatten().as_deref())
}

/// The queue that orders acquisitions of the lock file `lock`: the `queue`
/// directory beside it. For the global lock this is [`queue_dir`], since both
/// live in the state directory. The queue is per directory, so this assumes
/// one lock file per directory: two in one would share an order and forfeit
/// each other's places on unrelated flocks. Scratch locks in tests each get a
/// directory of their own for that reason.
pub(super) fn queue_dir_for(lock: &Path) -> Option<PathBuf> {
    lock.parent().map(|dir| dir.join("queue"))
}

/// The bench cell cursor (`crate::bench::host_trace`), in the lock's
/// namespace: only a holder of this lock writes it.
pub(crate) fn cell_cursor_path() -> Option<PathBuf> {
    crate::user_dirs::cell_cursor_at(lock_home().ok().flatten().as_deref())
}

/// The home both lock files live under: `$HOME`. Under `cfg(test)` it is one
/// scratch directory per test process instead, so no test takes, reads or
/// drains the real lock or compile lease through this module, as
/// `reservations::store` keeps tests off the real leases. A test that needs
/// `build::cargo_build` holds that scratch lock through `test_hold`.
fn lock_home() -> Result<Option<PathBuf>, DevError> {
    #[cfg(test)]
    {
        static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        Ok(Some(
            HOME.get_or_init(|| crate::test_scratch::scratch("lockfile", "process-home"))
                .clone(),
        ))
    }
    #[cfg(not(test))]
    {
        crate::user_dirs::checked_home()
    }
}

/// A hold on this test process's scratch lock ([`lock_home`]) with no host
/// effects: no control service, no drain, no capability of its own, no reap,
/// and no tree policy. It is what [`hold_for_new_work`] finds, so code
/// under test may build; a cargo it starts keeps the capability the test
/// process inherited, which is what admits its compilers.
#[cfg(test)]
pub(crate) fn test_hold(
    console: &ConsoleSession,
    project_root: &crate::project::ProjectRoot,
    build_root: &crate::project::BuildRoot,
) -> LockGuard {
    let path = prepare_lock_path().unwrap_or_else(|e| panic!("the test lock path: {e}"));
    acquire_at(
        console,
        &path,
        &LockContext {
            project: Some("test"),
            command: crate::cli::CommandId::Bench,
            project_root,
            build_root,
            tree: None,
            run_log: None,
        },
        &hold_protocol::INERT,
    )
    .unwrap_or_else(|e| panic!("the test hold: {e}"))
}

/// Acquire an exclusive lock on the global lock file, blocking until free.
///
/// If the lock is held by *another process*, prints a waiting message
/// describing the holder and blocks until it is released. On success, writes
/// PID + identity tokens + context to the lock file.
///
/// **Re-entrant within the process.** If this process already holds the lock,
/// the call returns immediately with another guard on the same hold, and the
/// flock is released only when the last guard drops. This exists for the
/// gate cohort (`sync --gate all`): it acquires once around the whole sweep
/// so measurement stays serialized end-to-end, while each swept member
/// (its measurement session) still contains its own acquire for the
/// single-invocation path. Without re-entrancy the inner acquire would open
/// a second fd on the same file and `flock(2)` would block it on the lock
/// this very process holds - a self-deadlock. (`sync --all` also holds the
/// lock sweep-wide, but no longer nests: its per-script runs share the
/// sweep's prebuilt harness and its single acquire.)
///
/// The trade-off, deliberately accepted: two *threads* of one process
/// first-acquiring concurrently serialize registration for the same path
/// and share the hold once it is registered. Brokkr's command
/// flow is sequential - every acquire on one thread is part of the same
/// logical work unit - so sharing is the correct semantics here. Cross-process
/// serialization (the property benchmarks depend on) is untouched.
///
/// A nested acquire keeps the outer hold's lock-file contents (project /
/// command / args): the outer command is the honest holder for `brokkr lock`
/// to report, and its `ctx` was captured from the same argv anyway.
///
/// **Every fresh hold reaps strays and checks the enrolled guard.** Both run
/// here, in the fresh-hold path, rather than in any one caller: they used to
/// live in `context::acquire_cmd_lock_opt`, and a dozen commands that called
/// this function directly (bench contexts, the verify harness, piners,
/// ratatoskr) silently skipped both. A nested acquire runs neither - the
/// outer hold already did.
///
/// A typed acquisition refusal lets callers distinguish a nested-holder
/// refusal, a drain timeout and lock infrastructure failures without parsing
/// the message.
pub fn acquire(console: &ConsoleSession, ctx: &LockContext<'_>) -> Result<LockGuard, DevError> {
    let path = prepare_lock_path()?;
    acquire_at(console, &path, ctx, &HOST_EFFECTS)
}

/// Time this process spent queued for the global lock, summed over every
/// acquisition that had to wait. Measured from joining the queue to winning
/// the flock; an acquisition admitted on its first try adds nothing. History
/// records it beside the command's total so a listing can tell the command's
/// own time from the queue's.
static LOCK_WAIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn total_lock_wait() -> std::time::Duration {
    std::time::Duration::from_millis(LOCK_WAIT_MS.load(std::sync::atomic::Ordering::Relaxed))
}

fn add_lock_wait(waited: std::time::Duration) {
    let ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
    LOCK_WAIT_MS.fetch_add(ms, std::sync::atomic::Ordering::Relaxed);
}

/// Acquire the global lock without applying the configured build-root tree
/// policy. Worktree execution uses this because its own tree is activated
/// explicitly after the checkout exists.
pub(crate) fn acquire_without_tree(
    console: &ConsoleSession,
    ctx: &LockContext<'_>,
) -> Result<LockGuard, DevError> {
    let path = prepare_lock_path()?;
    acquire_at(console, &path, ctx, &HOST_EFFECTS_WITHOUT_TREE)
}

/// Dispatch's acquisition for a locked command, without the tree policy: a
/// fresh hold carries the maintenance phase
/// ([`LockGuard::take_maintenance`]) dispatch consumes before the command
/// runs. It waits for a foreign holder; re-entry into this process's own live
/// hold succeeds at once. Only the guard that acquired a fresh hold receives
/// the phase.
pub(crate) fn acquire_for_command(
    console: &ConsoleSession,
    ctx: &LockContext<'_>,
) -> Result<LockGuard, DevError> {
    let path = prepare_lock_path()?;
    hold_protocol::acquire_at(
        console,
        &path,
        ctx,
        &hold_protocol::HOST_EFFECTS_FOR_COMMAND,
    )
}

/// This process's live hold, as one more guard on it, whatever the stop
/// state: for what records a stopping command rather than starting work for
/// it (its run log). Work asks [`hold_for_new_work`].
pub(crate) fn live_hold() -> Option<LockGuard> {
    held_at(&lock_path().ok()?)
}

fn held_at(path: &Path) -> Option<LockGuard> {
    let mut held = held_registry();
    held.retain(|w| w.strong_count() > 0);
    held.iter()
        .filter_map(Weak::upgrade)
        .find(|inner| inner.path.as_path() == path)
        .map(|inner| LockGuard {
            inner,
            maintenance_pending: false,
        })
}

/// Why [`hold_for_new_work`] offers no hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoHold {
    /// A `brokkr kill` committed this process to stopping. The hold may still
    /// be live, but it admits no further work. A caller that needed the hold
    /// calls [`announce_stopped`] and returns [`DevError::Interrupted`], as
    /// the acquisition's own refusal does.
    Stopped,
    /// The process holds no global lock.
    Absent,
}

/// This process's live hold on the global lock, as one more guard on it, for
/// new work: refused when the process holds nothing or a committed stop
/// admits no new work under it, with the reason, so a caller can tell a
/// stopped command from a missing lock.
///
/// Used by entry points whose callers have yet to pass their guard down.
/// The returned guard shares the hold like a nested [`acquire`].
pub fn hold_for_new_work() -> Result<LockGuard, NoHold> {
    // A committed stop admits no further work under the hold it stopped.
    if !crate::shutdown::admits_new_work() {
        return Err(NoHold::Stopped);
    }
    live_hold().ok_or(NoHold::Absent)
}

/// [`hold_for_new_work`] for a caller that refuses without it: a committed
/// stop announces itself and is [`DevError::Interrupted`], a missing hold is
/// `absent`'s error.
pub fn require_hold(
    console: &ConsoleSession,
    absent: impl FnOnce() -> DevError,
) -> Result<LockGuard, DevError> {
    match hold_for_new_work() {
        Ok(hold) => Ok(hold),
        Err(NoHold::Stopped) => {
            announce_stopped(console);
            Err(DevError::Interrupted)
        }
        Err(NoHold::Absent) => Err(absent()),
    }
}

/// The line a command prints when a committed stop refuses it new work.
/// Quoted in the refusal table of `docs/commands/check.hygiene.md`.
pub(crate) const STOPPED_MESSAGE: &str =
    "stopped by `brokkr kill`; this command starts no new work";

static STOP_ANNOUNCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Say once why a stopped command refuses work: the exit status alone (130)
/// reads as an ordinary Ctrl-C, and every later refusal in the same unwind
/// would otherwise repeat it.
pub(crate) fn announce_stopped(console: &ConsoleSession) {
    if !STOP_ANNOUNCED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        console.lock_msg(STOPPED_MESSAGE);
    }
}

/// The capability for the live global hold, without the admission check used
/// by `hold_for_new_work`. A committed stop forbids new work, but retaining the
/// capability until the hold drops preserves the child-stamping contract for
/// any spawn already in progress.
pub(crate) fn current_capability() -> Option<crate::hold::Capability> {
    let mut held = held_registry();
    held.retain(|w| w.strong_count() > 0);
    held.iter()
        .filter_map(Weak::upgrade)
        .find_map(|inner| inner.capability.clone())
}

/// The live hold's observation table, without the admission check: an
/// activity or a narration during shutdown still describes the hold.
pub(crate) fn current_observed() -> Option<Arc<observe::Observed>> {
    current_observed_and_capability().map(|(observed, _)| observed)
}

/// The live hold's observation table and capability, from the same
/// `LockInner`, so a child stamped with both names one acquisition.
pub(crate) fn current_observed_and_capability()
-> Option<(Arc<observe::Observed>, Option<crate::hold::Capability>)> {
    let mut held = held_registry();
    held.retain(|w| w.strong_count() > 0);
    held.iter().filter_map(Weak::upgrade).find_map(|inner| {
        inner
            .observed
            .clone()
            .map(|observed| (observed, inner.capability.clone()))
    })
}

/// What a process spawned to outlive the live global hold needs from it: a
/// duplicate of the descriptor of the holder's original cgroup directory when
/// the hold runs inside its own accounting group (`cgroup`), so the spawn can
/// move the child back out before it execs. `Ok(None)` when no hold or no
/// group exists; an error when the group exists but its parent cannot be
/// duplicated, since the child would then stay inside the hold's group.
pub(crate) fn current_hold_cgroup_parent() -> std::io::Result<Option<OwnedFd>> {
    let path = match lock_path() {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };
    let mut held = held_registry();
    held.retain(|w| w.strong_count() > 0);
    let Some(inner) = held
        .iter()
        .filter_map(Weak::upgrade)
        .find(|inner| inner.path == path)
    else {
        return Ok(None);
    };
    let Some(cgroup) = inner.cgroup.as_ref() else {
        return Ok(None);
    };
    // SAFETY: a valid descriptor this hold owns for its whole life.
    let fd = unsafe { libc::fcntl(cgroup.parent_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fcntl just returned this descriptor, owned by nobody else.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Check the global lock status. Returns `None` if no lock is held.
///
/// A record with PID zero has no readable holder identity. Its empty
/// acquisition id is not evidence that a previous hold ended.
///
/// The flock is the sole authority on held/not-held: the non-blocking shared
/// probe succeeds unless a live exclusive brokkr hold conflicts with it. Other
/// observers can share the probe, and a dead process cannot retain a flock, so
/// a leftover file without an exclusive holder is simply not held. There is
/// deliberately no PID-liveness fallback and no stale-file deletion: the
/// recorded PID is namespace-local, so "that PID
/// looks dead from here" can only mean the PID is untrustworthy from this
/// namespace, never that the lock is stale - and deleting the path while the
/// old inode is flocked would let the next acquirer lock a *fresh* inode,
/// silently splitting the serialization the lock exists to provide.
pub fn status() -> Result<Option<LockInfo>, DevError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let path = lock_path()?;
    // Opening directly makes disappearance equivalent to an absent lock.
    // Linux flock permits a shared probe on a read-only file description.
    // Nonblocking open keeps an unexpected FIFO from stalling the probe.
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(DevError::Lock(LockError::from(format!(
                "failed to open lock file: {e}"
            ))));
        }
    };
    let fd = file.as_raw_fd();

    // Shared probes conflict only with a real exclusive holder, so a status
    // query cannot briefly become the exclusive holder and make the rustc
    // guard refuse an otherwise idle compile.
    match lock_probe::try_shared(fd) {
        Ok(true) => return Ok(None),
        Ok(false) => {}
        Err(err) => {
            return Err(DevError::Lock(LockError::from(format!(
                "could not probe the lock: {err}"
            ))));
        }
    }

    // Someone holds it. Read the contents.
    let info = read_lock_contents(fd);

    let Some(info) = info else {
        // Could not parse - report as unknown holder.
        return Ok(Some(LockInfo {
            pid: 0,
            starttime: String::new(),
            boot_id: String::new(),
            acq_id: String::new(),
            pid_ns: String::new(),
            time_ns: String::new(),
            codex_thread: String::new(),
            auth: None,
            configured: false,
            project: "unknown".into(),
            command: "unknown".into(),
            args: String::new(),
            project_root: "unknown".into(),
            children: Vec::new(),
            mocks: Vec::new(),
            progress: None,
        }));
    };

    Ok(Some(info))
}

/// Confirm release by an idle flock or a different, valid acquisition id.
/// A held lock with incomplete metadata cannot confirm either outcome.
pub(crate) fn confirms_release(info: Option<&LockInfo>, previous: Option<&AcqId>) -> bool {
    match info {
        None => true,
        Some(info) if info.pid != 0 => AcqId::parse(&info.acq_id)
            .zip(previous)
            .is_some_and(|(current, previous)| &current != previous),
        Some(_) => false,
    }
}

/// Open (or create) the lock file, returning the raw fd.
#[cfg(test)]
fn open_lock_file(c_path: &std::ffi::CString) -> Result<RawFd, DevError> {
    open_lock_file_raw(c_path).map_err(|source| {
        DevError::Lock(LockError::from(format!(
            "failed to open lock file: {source}"
        )))
    })
}

fn open_lock_file_raw(c_path: &std::ffi::CString) -> std::io::Result<RawFd> {
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC,
            0o644,
        )
    };

    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(fd)
}

/// The reader/writer lock that admitted compilation holds a share of.
///
/// A second file, distinct from `brokkr.lock`, because the two locks answer
/// different questions and a process needs one while another holds the other.
/// **Never unlinked and never replaced**: the proof that a drain succeeded is
/// that an exclusive flock was obtained on *this inode*, so a fresh inode at
/// the same path would silently split the exclusion in two.
pub fn compile_lock_path() -> Result<PathBuf, DevError> {
    // Acquisition creates the shared directory before opening the lease.
    prepare_lock_path()?;
    crate::user_dirs::compile_lock_at(lock_home()?.as_deref()).ok_or_else(|| {
        DevError::Lock(LockError::from(
            "$HOME is not set or is empty - cannot locate the compile lock",
        ))
    })
}

fn path_to_cstring(path: &std::path::Path) -> Result<std::ffi::CString, DevError> {
    use std::os::unix::ffi::OsStrExt;

    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        DevError::Lock(LockError::from(format!(
            "lock path contains nul byte: {}",
            crate::output::path(path)
        )))
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::record::parse_lock_contents;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Per-test scratch lock file. Each test gets its own directory, so
    /// parallel test threads never contend (or falsely nest) with each other,
    /// nor wait in one admission order through the queue beside the lock
    /// ([`queue_dir_for`]), and none of them ever touch the real global lock.
    fn tmp_lock(name: &str) -> PathBuf {
        crate::test_scratch::scratch("lockfile", &format!("{name}.d")).join("lock")
    }

    /// A holder on `path` publishing `auth`, as a second descriptor of this
    /// process stands in for another process: flock locks are per open file
    /// description, so the two contend exactly as two processes would.
    fn foreign_holder(path: &Path, auth: Option<&AuthHash>) -> OwnedFd {
        std::fs::write(
            path,
            format!(
                "pid=1\nproject=outer\ncommand=run\nauth={}\n",
                auth.map_or("", AuthHash::as_str)
            ),
        )
        .unwrap();
        let fd = open_lock_file(&path_to_cstring(path).unwrap()).unwrap();
        assert_eq!(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) }, 0);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    fn waiter(path: &Path) -> OwnedFd {
        let fd = open_lock_file(&path_to_cstring(path).unwrap()).unwrap();
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    #[test]
    fn release_needs_an_idle_lock_or_a_valid_replacement() {
        let previous_id = "0123456789abcdef0123456789abcdef";
        let previous = AcqId::parse(previous_id).unwrap();
        assert!(confirms_release(None, Some(&previous)));

        for (pid, acq, released) in [
            (0, "", false),
            (1, "", false),
            (1, "partial", false),
            (1, previous_id, false),
            (1, "fedcba9876543210fedcba9876543210", true),
        ] {
            let info =
                parse_lock_contents(&format!("pid={pid}\nproject=test\nacq={acq}\n")).unwrap();
            assert_eq!(confirms_release(Some(&info), Some(&previous)), released);
        }
    }

    fn waiter_record() -> queue::WaiterRecord {
        queue::WaiterRecord {
            pid: std::process::id(),
            starttime: String::new(),
            boot_id: String::new(),
            pid_ns: String::new(),
            time_ns: String::new(),
            configured: true,
            project: "test".into(),
            root: "/test".into(),
            command: "check".into(),
            args: "check".into(),
            joined: 0,
        }
    }

    /// [`wait_for_flock`] on `fd` with a scratch queue of its own.
    fn wait(
        console: &crate::output::ConsoleSession,
        fd: &OwnedFd,
        inherited: Option<&AuthHash>,
        queue: &Path,
    ) -> Result<(queue::Ticket, bool), DevError> {
        // Only the descendant check reads the lock path, through a probe of
        // its own; the fd names the same file in every caller here.
        let path = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))
            .map_err(|e| DevError::Lock(LockError::from(e.to_string())))?;
        wait_for_flock(
            console,
            fd.as_raw_fd(),
            &path,
            inherited,
            queue,
            &waiter_record,
        )
    }

    /// The global lock's queue is the one beside it, so `brokkr kill` and
    /// `brokkr lock` read the queue acquisition orders by.
    #[test]
    fn the_global_locks_queue_is_the_one_beside_it() {
        assert_eq!(queue_dir_for(&lock_path().unwrap()), queue_dir());
    }

    // A waiter joins the queue before it announces itself, and a cancel
    // committed while it waits ends the wait as interrupted, without the lock.
    #[test]
    fn a_waiter_is_queued_and_a_cancel_ends_its_wait() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("cancelled_wait");
        let dir = crate::test_scratch::scratch("lockfile", "cancelled-wait-queue");
        let _holder = foreign_holder(&path, None);
        let me = waiter(&path);
        let queue_dir = dir.clone();
        let console = console.clone();
        let waiting = std::thread::spawn(move || wait(&console, &me, None, &queue_dir).map(|_| ()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let entry = loop {
            if let Some(entry) = queue::list(&dir).unwrap().into_iter().next() {
                break entry;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the waiter never queued"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!(entry.record.unwrap().project, "test");
        assert!(matches!(
            queue::cancel(&dir, &entry.token).unwrap(),
            queue::Cancel::Committed(_)
        ));
        assert!(matches!(
            waiting.join().unwrap(),
            Err(DevError::Interrupted)
        ));
        assert!(
            queue::list(&dir).unwrap().is_empty(),
            "the waiter left the queue"
        );
    }

    // The deadlock this exists for: a brokkr whose inherited nonce is the
    // live holder's would wait on its own ancestor forever. It refuses at
    // once instead, naming the holder.
    #[test]
    fn a_descendant_of_the_holder_refuses_instead_of_waiting() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("nested_refuses");
        let auth = AuthHash::parse("0123456789abcdef0123456789abcdef").unwrap();
        let _holder = foreign_holder(&path, Some(&auth));
        let me = waiter(&path);
        let started = std::time::Instant::now();
        let dir = crate::test_scratch::scratch("lockfile", "nested-queue");
        let err = wait(console, &me, Some(&auth), &dir)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("your own ancestor") && err.contains("brokkr run"),
            "{err}"
        );
        assert!(
            started.elapsed() < LOCK_POLL,
            "refused without a poll's sleep"
        );
    }

    // A different hold - an unrelated holder, or a later hold after the one
    // this process descends from was released - is waited for as before, and
    // the wait ends when it releases.
    #[test]
    fn an_unrelated_holder_is_waited_for() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("unrelated_waits");
        let their_auth = AuthHash::parse("0123456789abcdef0123456789abcdef").unwrap();
        let my_auth = AuthHash::parse("fedcba9876543210fedcba9876543210").unwrap();
        let holder = foreign_holder(&path, Some(&their_auth));
        let me = waiter(&path);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(holder);
        });
        let dir = crate::test_scratch::scratch("lockfile", "unrelated-queue");
        let (_ticket, waited) = wait(console, &me, Some(&my_auth), &dir).unwrap();
        assert!(waited, "a waiter that waited says so");
        release.join().unwrap();
    }

    // A holder still draining publishes an empty `auth`, which matches no
    // inherited nonce; and a process that inherited none never refuses.
    #[test]
    fn an_empty_or_absent_nonce_never_reads_as_nesting() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("empty_auth_waits");
        let inherited = AuthHash::parse("0123456789abcdef0123456789abcdef").unwrap();
        let holder = foreign_holder(&path, None);
        let me = waiter(&path);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(holder);
        });
        let dir = crate::test_scratch::scratch("lockfile", "empty-auth-queue");
        wait(console, &me, Some(&inherited), &dir).unwrap();
        release.join().unwrap();
        drop(me);
        let _holder = foreign_holder(&path, None);
        let me = waiter(&path);
        let path_t = path.clone();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(_holder);
            path_t
        });
        wait(console, &me, None, &dir).unwrap();
        release.join().unwrap();
    }

    /// The fresh-hold hook is where the stray reap and the guard warning live,
    /// so every `acquire` caller gets them. It must run once per *fresh* hold
    /// and never on re-entry - a nested acquire inside a cohort would
    /// otherwise reap in the middle of the sweep.
    #[test]
    fn fresh_hold_hook_runs_once_and_not_on_reentry() {
        let console = &crate::output::ConsoleSession::new();
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        fn count(_: &crate::output::ConsoleSession, _: &crate::project::BuildRoot) {
            RUNS.fetch_add(1, Ordering::SeqCst);
        }
        let counting = HoldEffects {
            after_fresh_hold: count,
            ..INERT
        };
        let path = tmp_lock("fresh-hook.lock");
        let outer = acquire_at(console, &path, &ctx(), &counting).unwrap();
        let nested = acquire_at(console, &path, &ctx(), &counting).unwrap();
        assert_eq!(
            RUNS.load(Ordering::SeqCst),
            1,
            "nested acquire must not re-run the hook"
        );
        drop(nested);
        drop(outer);
        let _again = acquire_at(console, &path, &ctx(), &counting).unwrap();
        assert_eq!(
            RUNS.load(Ordering::SeqCst),
            2,
            "a new fresh hold runs it again"
        );
    }

    #[test]
    fn nonblocking_acquire_refuses_pending_registration_and_shares_a_live_hold() {
        let console = &crate::output::ConsoleSession::new();
        use hold_protocol::{FlockWait, acquire_at_with, acquisition_gate};

        let path = tmp_lock("pending-registration.lock");
        let gate = acquisition_gate(&path);
        let pending = gate.lock().unwrap();
        let busy = std::thread::scope(|scope| {
            scope
                .spawn(|| acquire_at_with(console, &path, &ctx(), &INERT, FlockWait::NonBlocking))
                .join()
                .unwrap()
        });
        assert!(matches!(
            busy,
            Err(DevError::Lock(LockError::Acquisition(
                crate::error::AcquireRefusal::Busy { holder: None }
            )))
        ));
        assert!(!path.exists());
        drop(pending);

        let outer = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        let nested = std::thread::scope(|scope| {
            scope
                .spawn(|| acquire_at_with(console, &path, &ctx(), &INERT, FlockWait::NonBlocking))
                .join()
                .unwrap()
                .unwrap()
        });
        assert!(Arc::ptr_eq(&outer.inner, &nested.inner));
    }

    /// The maintenance phase exists only on a hold acquired with it, is taken
    /// once, and a re-entered guard never gets one; a hold acquired without
    /// it has none at all.
    #[test]
    fn the_maintenance_phase_is_taken_once_and_only_where_acquired() {
        let console = &crate::output::ConsoleSession::new();
        let with = HoldEffects {
            maintenance: true,
            ..INERT
        };
        let path = tmp_lock("maintenance.lock");
        let mut outer = acquire_at(console, &path, &ctx(), &with).unwrap();
        let mut nested = acquire_at(console, &path, &ctx(), &with).unwrap();
        assert!(nested.take_maintenance().is_none());
        assert!(outer.take_maintenance().is_some());
        assert!(outer.take_maintenance().is_none());
        drop((nested, outer));

        let mut plain = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        assert!(plain.take_maintenance().is_none());
    }

    /// An inert test hold has no capability of its own and cannot replace the
    /// capability returned by another live hold.
    #[test]
    fn inert_hold_does_not_gain_or_replace_a_capability() {
        let console = &crate::output::ConsoleSession::new();
        let _serial = crate::test_scratch::process_global_lock();
        let before = crate::hold::capability();
        let path = tmp_lock("capability.lock");
        let guard = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        assert_eq!(
            crate::hold::capability()
                .as_ref()
                .map(crate::hold::Capability::expose),
            before.as_ref().map(crate::hold::Capability::expose)
        );
        drop(guard);
        assert_eq!(
            crate::hold::capability()
                .as_ref()
                .map(crate::hold::Capability::expose),
            before.as_ref().map(crate::hold::Capability::expose),
            "a hold without a capability must not replace another hold's nonce"
        );
    }

    /// Fixture roots are minted through detection (the only constructor),
    /// once per test process, and leaked so the context can be `'static`.
    fn ctx() -> LockContext<'static> {
        static ROOTS: std::sync::OnceLock<(
            crate::project::ProjectRoot,
            crate::project::BuildRoot,
        )> = std::sync::OnceLock::new();
        let roots =
            ROOTS.get_or_init(|| crate::project::detect_roots().expect("test cwd resolves"));
        LockContext {
            project: Some("test"),
            command: crate::cli::CommandId::Lock,
            project_root: &roots.0,
            build_root: &roots.1,
            tree: None,
            run_log: None,
        }
    }

    /// Probe whether the flock on `path` is held, from a *fresh fd* - which
    /// is exactly the position a second brokkr process (or the naive hoisted
    /// acquire) would be in, since flock treats each fd independently even
    /// within one process.
    fn flock_is_held(path: &Path) -> bool {
        let c = path_to_cstring(path).unwrap();
        let fd = open_lock_file(&c).unwrap();
        let ret = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        let held = ret != 0;
        if !held {
            unsafe {
                libc::flock(fd, libc::LOCK_UN);
            }
        }
        // Close the probe fd either way.
        let _close = unsafe { OwnedFd::from_raw_fd(fd) };
        held
    }

    /// The defect scenario: a cohort acquires, then a swept member acquires
    /// again. Pre-fix this self-deadlocked; post-fix the nested call returns
    /// a second handle on the same hold.
    ///
    /// Run on a worker thread under a watchdog, because the failure mode
    /// being guarded against is a *block*, not a wrong value. Asserting it
    /// inline would mean a reintroduced deadlock hangs the whole suite -
    /// which reads as broken CI rather than as this regression. The
    /// watchdog turns it back into a named failure.
    #[test]
    fn nested_acquire_reenters_the_same_hold() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("nested.lock");
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_path = path.clone();
        let console = console.clone();
        let worker = std::thread::spawn(move || {
            let outer = acquire_at(&console, &worker_path, &ctx(), &INERT).unwrap();
            let nested = acquire_at(&console, &worker_path, &ctx(), &INERT).unwrap();
            tx.send((
                Arc::ptr_eq(&outer.inner, &nested.inner),
                Arc::strong_count(&outer.inner),
            ))
            .ok();
        });

        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok((same_hold, strong)) => {
                assert!(same_hold, "nested acquire must share the outer's hold");
                assert_eq!(strong, 2);
                worker.join().unwrap();
            }
            Err(_) => panic!(
                "nested acquire_at() blocked - lockfile re-entrancy is gone, so a \
                 cohort hoisting an acquire around acquiring callees will \
                 self-deadlock on a second flock fd"
            ),
        }
    }

    /// Dropping the inner guard must NOT release the flock - the cohort's
    /// whole point is that the lock spans the sweep, not each member. Only
    /// the last guard's drop releases.
    #[test]
    fn inner_drop_keeps_lock_until_outer_drop() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("drop-order.lock");
        let outer = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        let nested = acquire_at(console, &path, &ctx(), &INERT).unwrap();

        drop(nested);
        assert!(
            flock_is_held(&path),
            "inner drop must not release the sweep's lock"
        );

        drop(outer);
        assert!(
            !flock_is_held(&path),
            "outermost drop must release the flock"
        );
    }

    /// Guard-drop order is refcounted, not stack-ordered: releasing the
    /// *outer* handle first while the nested one lives must also keep the
    /// flock (a swept member is still running under it).
    #[test]
    fn outer_drop_before_inner_keeps_lock() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("outer-first.lock");
        let outer = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        let nested = acquire_at(console, &path, &ctx(), &INERT).unwrap();

        drop(outer);
        assert!(flock_is_held(&path));

        drop(nested);
        assert!(!flock_is_held(&path));
    }

    /// The mutating methods on a nested guard reach the one real hold: the
    /// lock file a concurrent `brokkr lock` reads reflects them.
    #[test]
    fn nested_guard_forwards_state_to_the_lock_file() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("forwarding.lock");
        let _outer = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        let nested = acquire_at(console, &path, &ctx(), &INERT).unwrap();

        let child = nested.register_child(console, 4242).unwrap();
        nested.set_progress(console, 2, 5);

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("child_pid=4242"), "got: {contents}");
        assert!(contents.contains("progress=2/5"), "got: {contents}");

        // Every key stays present (always-emit format), with an empty child
        // value once the registration ends.
        drop(child);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("child_pid=\n"), "got: {contents}");
    }

    /// One thread can publish multiple children. Dropping a registration on
    /// another thread leaves the other slot, and the first slot is readable
    /// as `child_pid` by readers that know only the single key.
    #[test]
    fn child_slots_follow_their_registrations() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("child-slots.lock");
        let guard = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        let me = std::process::id();
        let parent = crate::process::ProcStat::read_self()
            .unwrap()
            .parent()
            .unwrap()
            .get();
        let first = guard.register_child(console, me).unwrap();
        let _second = guard.register_child(console, parent).unwrap();
        let info = parse_lock_contents(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let pids: Vec<u32> = info.children.iter().map(|(pid, _)| *pid).collect();
        assert_eq!(pids, vec![me, parent]);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains(&format!("child_pid={me}\n")),
            "{contents}"
        );
        std::thread::scope(|scope| {
            scope.spawn(move || drop(first)).join().unwrap();
        });
        let info = parse_lock_contents(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let pids: Vec<u32> = info.children.iter().map(|(pid, _)| *pid).collect();
        assert_eq!(pids, vec![parent]);
    }

    /// Re-entry matches on the lock *path* - a hold on one file must not
    /// satisfy an acquire on another (the test seam depends on this, and it
    /// keeps the registry honest if a second lock file ever exists).
    #[test]
    fn different_paths_do_not_alias() {
        let console = &crate::output::ConsoleSession::new();
        let path_a = tmp_lock("distinct-a.lock");
        let path_b = tmp_lock("distinct-b.lock");
        let a = acquire_at(console, &path_a, &ctx(), &INERT).unwrap();
        let b = acquire_at(console, &path_b, &ctx(), &INERT).unwrap();
        assert!(!Arc::ptr_eq(&a.inner, &b.inner));
        assert_eq!(Arc::strong_count(&a.inner), 1);
        assert_eq!(Arc::strong_count(&b.inner), 1);
    }

    /// A fresh acquire after full release takes a fresh hold (the dead
    /// registry entry is swept, not resurrected).
    #[test]
    fn reacquire_after_release_is_a_fresh_hold() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("reacquire.lock");
        let first = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        drop(first);
        assert!(!flock_is_held(&path));

        let second = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        assert_eq!(Arc::strong_count(&second.inner), 1);
        assert!(flock_is_held(&path));
    }

    /// Release invalidates the metadata (truncate-to-zero under the flock),
    /// so a reader during the handoff fails closed instead of verifying a
    /// holder that no longer holds anything.
    #[test]
    fn release_truncates_metadata() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("release-truncate.lock");
        let guard = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().is_empty());
        drop(guard);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    /// The holder's own identity tokens verify against its live /proc entry.
    #[test]
    fn own_identity_verifies() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("identity.lock");
        let _guard = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        let info = parse_lock_contents(&contents).unwrap();
        assert_eq!(info.pid, std::process::id());
        let identity = info.process_identity().expect("recorded identity decodes");
        let boot = crate::process::BootId::new(&info.boot_id).expect("recorded boot id");
        assert!(
            crate::process::verify_identity(identity, &boot),
            "self-identity must verify: starttime={} boot_id={}",
            info.starttime,
            info.boot_id
        );
    }

    /// A wrong starttime or boot id fails verification - the fail-closed
    /// path every namespace/recycling case funnels into.
    #[test]
    fn wrong_tokens_fail_verification() {
        use crate::process::{BootId, ProcIdentity, StartTicks};
        let own = crate::process::ProcStat::read_self().unwrap().identity();
        let boot = crate::process::local_boot_id().unwrap();
        let wrong_start = ProcIdentity::new(own.pid(), StartTicks::new(1));
        assert!(!crate::process::verify_identity(wrong_start, &boot));
        let other_boot = BootId::new("00000000-0000-0000-0000-000000000000").unwrap();
        assert!(!crate::process::verify_identity(own, &other_boot));
        assert!(StartTicks::parse("").is_none());
        assert!(BootId::new("").is_none());
    }

    /// First occurrence wins: a stale tail (old longer record surviving
    /// between write and truncate) must not override the fresh prefix.
    #[test]
    fn first_occurrence_parsing_ignores_stale_tail() {
        let text = "pid=100\nstarttime=5\nboot_id=b\nchild_pid=\nchild_starttime=\nmock_pids=\nprogress=\nproject=fresh\ncommand=run\nroot=/r\nargs=\nchild_pid=999\nproject=stale\n";
        let info = parse_lock_contents(text).unwrap();
        assert_eq!(info.pid, 100);
        assert_eq!(info.project, "fresh");
        assert!(
            info.children.is_empty(),
            "stale child_pid tail must not win"
        );
    }

    /// Escaping round-trips values containing newlines and percent signs -
    /// a path or argv with a newline must not inject format lines.
    #[test]
    fn escape_roundtrip() {
        for v in ["plain", "with\nnewline", "50%\r\n done", "%0A literal"] {
            assert_eq!(unescape_value(&escape_value(v)), v);
        }
        assert!(!escape_value("a\nb").contains('\n'));
    }
}
