//! The global brokkr lock: state and API, flock acquisition, same-process
//! re-entry and release.
//!
//! The fresh-hold order is in `hold_protocol`, the waiter queue in `queue`,
//! lock-file I/O in `record`, the lock descriptor in `flock`, the event
//! journal in `journal` and its follower in `live`, and holder uptime and hints in `presentation`.
//! The control socket, `service.rs` here, is mounted as `crate::lock_service`.
//! The holder report is built from
//! `observe`, `activity`, `collector`, `cgroup` and `report`. The record
//! codec is `schema`. The wire literals, tokens, probe and layout shared with
//! the standalone rustc guard are the `brokkr_lock` crate.
//!
//! Under `cfg(test)` the lock and the compile lease live under one scratch
//! home per test process ([`lock_home`]), so no test takes, reads or drains
//! the real ones.

use crate::output::ConsoleSession;
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::error::{DevError, LockError};
use crate::process::Pid;
use brokkr_lock::{AcqId, AuthHash, LockLayout, PrivateDir};

pub(crate) mod activity;
pub(crate) mod cgroup;
pub(crate) mod collector;
mod flock;
mod hold_protocol;
pub(crate) use hold_protocol::HOLD_PROTOCOL_POLICIES;
mod journal;
#[cfg(test)]
pub(crate) const STREAM_VERSION: u32 = journal::STREAM_VERSION;
pub(crate) use journal::EVENT_JOURNAL_POLICIES;
pub(crate) mod live;
pub(crate) mod observe;
pub(super) mod presentation;
pub(crate) mod queue;
mod record;
#[cfg(test)]
pub(crate) const HOLDER_FILES: [&str; 2] = [record::HOLDER_SUFFIX, record::SNAPSHOT_SUFFIX];
pub(crate) use record::RECORD_POLICIES;
pub(crate) mod report;
use self::hold_protocol::{HOST_EFFECTS, HOST_EFFECTS_WITHOUT_TREE, acquire_at};
#[cfg(test)]
use self::hold_protocol::{HoldEffects, INERT, LOCK_POLL, wait_for_flock};
pub(crate) mod schema;
pub(crate) mod share;
pub use self::presentation::{same_agent_hint, verified_uptime_for};
use self::record::{RecordPaths, RecordWriter};
pub use self::schema::Record as LockInfo;
use self::schema::{Identity, RecordedProcess};

pub(crate) use hold_protocol::shell_quote;
pub(crate) use schema::{escape_value, unescape_value};

/// The current acquisition state, copied for publication outside its mutex.
#[derive(Clone)]
struct LockState {
    identity: Arc<Identity>,
    /// This acquisition's public ID, naming its control socket.
    acq_id: AcqId,
    /// When the flock was won, in Unix milliseconds.
    acquired_ms: Option<i64>,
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
    children: Vec<Arc<RecordedProcess>>,
    /// The nested-guard fixture publishes progress through the legacy field.
    progress: Option<(u32, u32)>,
}

impl LockState {
    fn record(&self) -> LockInfo {
        LockInfo {
            identity: self.identity.as_ref().clone(),
            acq_id: Some(self.acq_id.clone()),
            acquired_ms: self.acquired_ms,
            auth: self.auth.clone(),
            draining: self.draining,
            children: self.children.iter().map(|child| **child).collect(),
            mocks: Vec::new(),
            progress: self.progress,
        }
    }
}

impl RecordedProcess {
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
        self.identity().is_some_and(|identity| {
            crate::process::generation(identity) == crate::process::Generation::Gone
        })
    }
}

/// The flock-owning core shared by every [`LockGuard`] handed out for one
/// hold. Exactly one exists per held lock file; nested [`acquire`] calls in
/// the same process get another `Arc` to it (see [`acquire`] for why), so
/// the flock is released only when the *last* guard drops.
struct LockInner {
    console: ConsoleSession,
    // Make the records inactive before closing the global flock.
    records: Mutex<RecordWriter>,
    flock: flock::GlobalFlock,
    service: Option<crate::lock_service::Service>,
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

    /// Serialize publishers, taking the latest state after obtaining the
    /// publication mutex. Procfs checks, filesystem writes and warnings can
    /// all stall without holding the state mutex.
    fn publish(&self, console: &ConsoleSession) {
        let result = {
            let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
            let state = self.state().clone();
            records.publish_snapshot(&state)
        };
        if let Err(error) = result {
            console.warn_forced(&format!("lock: failed to write lock metadata: {error}"));
        }
    }

    fn prune_gone_children(&self) {
        let observed = self.state().children.clone();
        let gone: std::collections::HashSet<_> = observed
            .iter()
            .filter(|child| child.gone())
            .map(Arc::as_ptr)
            .collect();
        if !gone.is_empty() {
            self.state()
                .children
                .retain(|child| !gone.contains(&Arc::as_ptr(child)));
        }
    }
}

impl Drop for LockInner {
    fn drop(&mut self) {
        if let Err(error) = brokkr_lock::auth::write(self.flock.file(), None) {
            self.console.warn_forced(&format!(
                "lock: failed to withdraw compile authorization: {error}"
            ));
        }
        // Move the holder back out of its accounting cgroup while the flock
        // is still held, so the next acquisition's sweep never races it.
        drop(self.cgroup.take());
        // Undo the tree edits (if any) while we still hold the flock, then
        // release. Doing it before the close keeps the edited window inside the
        // locked window, so a concurrent brokkr can never observe it.
        drop(self.tree.take());
        // Retire direct-stop authority under the flock, after cleanup.
        drop(self.service.take());
        // Released by closing the descriptor, never by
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
    /// Identity of the actual flock, even when HOME has several spellings.
    pub(crate) fn lock_metadata(&self) -> std::io::Result<std::fs::Metadata> {
        self.inner.flock.file().metadata()
    }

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
        brokkr_exec_fd::duplicate_for_child(std::os::fd::AsFd::as_fd(self.inner.flock.file()))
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
            held: crate::tree_policy::HeldTree::activate(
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
            child: Arc::new(RecordedProcess::capture(pid)?),
        };
        self.inner.prune_gone_children();
        self.inner
            .state()
            .children
            .push(Arc::clone(&registration.child));
        self.inner.publish(console);
        Some(registration)
    }

    /// Publish legacy progress to verify that a nested guard updates the
    /// shared lock record. Live progress uses `lockfile::activity`.
    #[cfg(test)]
    pub fn set_progress(&self, console: &ConsoleSession, run: u32, total: u32) {
        if total <= 1 {
            return;
        }
        self.inner.state().progress = Some((run, total));
        self.inner.publish(console);
    }
}

/// The holder record entry owned by one supervised child.
#[must_use = "the child is unpublished when its registration drops"]
pub(crate) struct ChildRegistration<'a> {
    inner: &'a LockInner,
    child: Arc<RecordedProcess>,
}

impl Drop for ChildRegistration<'_> {
    fn drop(&mut self) {
        self.inner
            .state()
            .children
            .retain(|tracked| !Arc::ptr_eq(tracked, &self.child));
        self.inner.prune_gone_children();
        self.inner.publish(&self.inner.console);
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
    /// Set where this command may run for, or take the result of, an
    /// identical one it waits with. Only [`acquire_for_command`] takes it.
    pub(crate) share: Option<&'a share::SharedRun>,
}

/// How a dispatched command's wait for the lock ended.
pub(crate) enum Acquired {
    Held(LockGuard),
    /// An identical command ran for this one, which never had the lock.
    Delivered(share::Verdict),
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
    held: crate::tree_policy::HeldTree,
    _hold: std::marker::PhantomData<&'g LockGuard>,
}

impl TreeEdit<'_> {
    /// Whether this edit hides a toolchain pin.
    pub(crate) fn moved_a_pin(&self) -> bool {
        self.held.moved_a_pin()
    }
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
pub(crate) fn layout() -> Result<LockLayout, DevError> {
    lock_home()?
        .as_deref()
        .map(LockLayout::home)
        .ok_or_else(|| {
            DevError::Lock(LockError::from(
                "$HOME is not set or is empty - cannot locate the brokkr lock",
            ))
        })
}

fn lock_path() -> Result<PathBuf, DevError> {
    Ok(layout()?.lock_path().to_owned())
}

/// The queue an observer uses, pinned for both listing and cancellation.
pub(crate) fn queue_dir() -> Result<Option<PrivateDir>, DevError> {
    let layout = layout()?;
    let queue = layout
        .directory(false)
        .and_then(|state| PrivateDir::open(&state.fd_path().join(layout.queue_name())));
    match queue {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DevError::Lock(LockError::from(format!(
            "cannot open the lock queue: {error}"
        )))),
    }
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
            HOME.get_or_init(|| crate::test_scratch::SCRATCH.dir("lockfile", "process-home"))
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
    let path = lock_path().unwrap_or_else(|e| panic!("the test lock path: {e}"));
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
            share: None,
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
/// A fresh hold checks the guard and reaps orphans. This entry point
/// also knows its build root. Dispatch and worktree setup defer the Cargo
/// directory reap until they select the checkout.
///
/// A typed acquisition refusal lets callers distinguish a nested-holder
/// refusal, a drain timeout and lock infrastructure failures without parsing
/// the message.
pub fn acquire(console: &ConsoleSession, ctx: &LockContext<'_>) -> Result<LockGuard, DevError> {
    let path = lock_path()?;
    acquire_at(console, &path, ctx, &HOST_EFFECTS)
}

/// Whether startup found `QUEUE_FIRST_ENV` set. Every acquisition this process
/// queues for then waits ahead of the ordinary waiters, whatever the command.
static QUEUE_FIRST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub(crate) fn set_queue_first(first: bool) {
    QUEUE_FIRST.set(first).ok();
}

/// Whether `command` waits ahead of the ordinary waiters: the environment asks
/// for it, or the command catalogue gives the command that place.
fn queue_first(command: crate::cli::CommandId) -> bool {
    use crate::cli::{LockPolicy, QueuePlace};

    QUEUE_FIRST.get().copied().unwrap_or(false)
        || command.spec().lock == LockPolicy::Blocking(QueuePlace::First)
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
    let path = lock_path()?;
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
) -> Result<Acquired, DevError> {
    let path = lock_path()?;
    hold_protocol::acquire_or_share(
        console,
        &path,
        ctx,
        &hold_protocol::HOST_EFFECTS_FOR_COMMAND,
        hold_protocol::FlockWait::Block,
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
    let layout = layout()?;
    // Linux flock permits the shared probe on a read-only descriptor.
    let (directory, file) = match layout.directory(false).and_then(|dir| {
        let file = layout.lock(&dir, false)?;
        Ok((dir, file))
    }) {
        Ok(open) => open,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(DevError::Lock(LockError::from(format!(
                "failed to open lock file: {e}"
            ))));
        }
    };
    // Shared probes conflict only with a real exclusive holder, so a status
    // query cannot briefly become the exclusive holder and make the rustc
    // guard refuse an otherwise idle compile.
    match brokkr_lock::probe::try_shared(std::os::fd::AsFd::as_fd(&file)) {
        Ok(true) => return Ok(None),
        Ok(false) => {}
        Err(err) => {
            return Err(DevError::Lock(LockError::from(format!(
                "could not probe the lock: {err}"
            ))));
        }
    }

    // Someone holds it. A missing or inactive record means the holder
    // has yet to publish its address, or has already withdrawn it.
    let records = RecordPaths::new(&layout, Arc::new(directory));
    Ok(Some(records.read().unwrap_or_default()))
}

/// Whether an acquisition `command` made now would have to wait: the lock is
/// held, or a live waiter is ahead. An observation to save work by, never a
/// permission. Anything that cannot be read answers no, and the acquisition
/// decides.
pub(crate) fn contended(command: crate::cli::CommandId) -> bool {
    if matches!(status(), Ok(Some(_))) {
        return true;
    }
    matches!(
        queue_dir(),
        Ok(Some(dir))
            if queue::would_follow(&dir.fd_path(), queue_first(command)).unwrap_or(false)
    )
}

/// Confirm release by an idle flock or a different, valid acquisition id.
/// A held lock with incomplete metadata cannot confirm either outcome.
pub(crate) fn confirms_release(info: Option<&LockInfo>, previous: Option<&AcqId>) -> bool {
    match info {
        None => true,
        Some(info) => info
            .acq_id
            .as_ref()
            .zip(previous)
            .is_some_and(|(current, previous)| current != previous),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::record::parse_lock_contents;
    use super::*;
    use std::os::fd::{AsRawFd as _, IntoRawFd as _, RawFd};

    fn open_lock_file(path: &Path) -> RawFd {
        let layout = LockLayout::at(path);
        let dir = layout.directory(true).unwrap();
        layout.lock(&dir, true).unwrap().into_raw_fd()
    }
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Per-test scratch lock file. Each test gets its own directory, so
    /// parallel test threads never contend (or falsely nest) with each other,
    /// nor wait in one admission order through the queue beside the lock
    /// and none of them ever touch the real global lock.
    fn tmp_lock(name: &str) -> PathBuf {
        crate::test_scratch::SCRATCH
            .dir("lockfile", &format!("{name}.d"))
            .join("lock")
    }

    /// A holder on `path` publishing `auth`, as a second descriptor of this
    /// process stands in for another process: flock locks are per open file
    /// description, so the two contend exactly as two processes would.
    fn record_paths(path: &Path) -> Arc<RecordPaths> {
        let layout = LockLayout::at(path);
        Arc::new(RecordPaths::new(
            &layout,
            Arc::new(layout.directory(true).unwrap()),
        ))
    }

    fn foreign_holder(path: &Path, auth: Option<&AuthHash>) -> (RecordWriter, OwnedFd) {
        let fd = open_lock_file(path);
        assert_eq!(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let mut writer = RecordWriter::new(record_paths(path));
        writer
            .publish_owner(&LockState {
                identity: Arc::new(Identity::capture(
                    schema::Scope::new(Some("outer"), path),
                    "run".into(),
                    String::new(),
                )),
                acq_id: AcqId::mint().unwrap(),
                acquired_ms: None,
                auth: auth.cloned(),
                draining: false,
                children: Vec::new(),
                progress: None,
            })
            .unwrap();
        (writer, unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn waiter(path: &Path) -> OwnedFd {
        let fd = open_lock_file(path);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Any other command added here can starve the ordinary waiters.
    #[test]
    fn only_clean_goes_first_without_being_asked_to() {
        let first: Vec<&str> = crate::cli::COMMANDS
            .iter()
            .filter(|id| queue_first(**id))
            .map(|id| id.spec().name)
            .collect();
        assert_eq!(first, ["clean"]);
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
            let info = parse_lock_contents(&format!("pid={pid}\nproject=test\nacq={acq}\n"))
                .unwrap_or_default();
            assert_eq!(confirms_release(Some(&info), Some(&previous)), released);
        }
    }

    fn waiter_record() -> queue::WaiterRecord {
        queue::WaiterRecord {
            identity: Identity::capture(
                schema::Scope::new(Some("test"), Path::new("/test")),
                "check".into(),
                "check".into(),
            ),
            joined_ms: 0,
            share: None,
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
        let path = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        let layout = LockLayout::at(&path);
        let directory = Arc::new(layout.directory(true)?);
        let mut flock = flock::GlobalFlock::new(
            console,
            fd.try_clone()?.into(),
            AcqId::mint().unwrap(),
            journal::Journal::new(&layout, directory),
        );
        wait_for_flock(
            console,
            &mut flock,
            inherited,
            queue,
            &record_paths(&path),
            &waiter_record(),
            false,
        )
        .map(|waited| match waited {
            hold_protocol::Waited::Admitted(ticket, waited) => (ticket, waited),
            hold_protocol::Waited::Delivered(_) => panic!("nothing was shared"),
        })
    }

    #[test]
    fn lock_layout_pins_its_directory_and_rejects_redirected_files() -> std::io::Result<()> {
        use std::os::unix::fs::{MetadataExt as _, symlink};

        let root = crate::test_scratch::SCRATCH.dir("lockfile", "pinned-layout");
        let layout = LockLayout::at(&root.join("state").join("hold"));
        let directory = layout.directory(true)?;
        let lease = layout.compile(&directory)?;
        std::fs::rename(root.join("state"), root.join("original"))?;
        symlink(root.join("original"), root.join("state"))?;
        assert!(layout.directory(true).is_err());
        assert_eq!(
            layout.compile(&directory)?.metadata()?.ino(),
            lease.metadata()?.ino()
        );

        let target = root.join("target");
        std::fs::write(&target, "unchanged")?;
        symlink(&target, root.join("original").join("hold"))?;
        assert!(layout.lock(&directory, true).is_err());
        std::fs::remove_file(root.join("original").join("hold"))?;
        std::fs::hard_link(&target, root.join("original").join("hold"))?;
        assert!(layout.lock(&directory, true).is_err());
        assert_eq!(std::fs::read_to_string(target)?, "unchanged");
        Ok(())
    }

    // A waiter joins the queue before it announces itself, and a cancel
    // committed while it waits ends the wait as interrupted, without the lock.
    #[test]
    fn a_waiter_is_queued_and_a_cancel_ends_its_wait() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("cancelled_wait");
        let dir = crate::test_scratch::SCRATCH.dir("lockfile", "cancelled-wait-queue");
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
        assert_eq!(
            entry.record.unwrap().identity.scope.project.as_deref(),
            Some("test")
        );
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

    /// The whole wait: an identical command's verdict ends it without the
    /// lock, and a run that gave none leaves the waiter to take the lock.
    #[test]
    fn a_waiter_takes_an_identical_commands_verdict_or_the_lock() {
        for verdict in [true, false] {
            let console = crate::output::ConsoleSession::new();
            let path = tmp_lock(&format!("shared_wait_{verdict}"));
            let dir = crate::test_scratch::SCRATCH
                .dir("lockfile", &format!("shared-wait-queue-{verdict}"));
            let holder = foreign_holder(&path, None);
            let share = share::Share::for_tests("key", "a");
            let layout = LockLayout::at(&path);
            let mut flock = flock::GlobalFlock::new(
                &console,
                waiter(&path).into(),
                AcqId::mint().unwrap(),
                journal::Journal::new(&layout, Arc::new(layout.directory(true).unwrap())),
            );
            let record = queue::WaiterRecord {
                share: Some(share.clone()),
                ..waiter_record()
            };
            let (queue_dir, records) = (dir.clone(), record_paths(&path));
            let waiting = std::thread::spawn(move || {
                let ended = wait_for_flock(
                    &console, &mut flock, None, &queue_dir, &records, &record, false,
                );
                (ended, flock)
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while queue::list(&dir).unwrap().is_empty() {
                assert!(std::time::Instant::now() < deadline, "it never queued");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let run = share::enlist_for_tests(&dir, &share);
            if verdict {
                run.finish(5);
            } else {
                drop(run);
            }
            drop(holder);
            let (ended, flock) = waiting.join().unwrap();
            match ended.unwrap() {
                hold_protocol::Waited::Delivered(_) => assert!(verdict),
                hold_protocol::Waited::Admitted(..) => assert!(!verdict),
            }
            assert_eq!(flock_is_held(&path), !verdict);
            drop(flock);
        }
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
        let dir = crate::test_scratch::SCRATCH.dir("lockfile", "nested-queue");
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
        let dir = crate::test_scratch::SCRATCH.dir("lockfile", "unrelated-queue");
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
        let dir = crate::test_scratch::SCRATCH.dir("lockfile", "empty-auth-queue");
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
        fn count(
            _: &crate::output::ConsoleSession,
            _: &crate::project::BuildRoot,
            _: &LockGuard,
        ) -> Result<(), DevError> {
            RUNS.fetch_add(1, Ordering::SeqCst);
            Ok(())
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
            share: None,
        }
    }

    /// Probe whether the flock on `path` is held, from a *fresh fd* - which
    /// is exactly the position a second brokkr process (or the naive hoisted
    /// acquire) would be in, since flock treats each fd independently even
    /// within one process.
    fn flock_is_held(path: &Path) -> bool {
        let fd = open_lock_file(path);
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

        let records = record_paths(&path);
        let stored = records.read().unwrap();
        assert_eq!(stored.children[0].pid.get(), 4242);
        assert_eq!(stored.progress, Some((2, 5)));
        drop(child);
        assert!(records.read().unwrap().children.is_empty());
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
        let info = record_paths(&path).read().unwrap();
        let pids: Vec<u32> = info.children.iter().map(|child| child.pid.get()).collect();
        assert_eq!(pids, vec![me, parent]);
        std::thread::scope(|scope| {
            scope.spawn(move || drop(first)).join().unwrap();
        });
        let info = record_paths(&path).read().unwrap();
        let pids: Vec<u32> = info.children.iter().map(|child| child.pid.get()).collect();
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

    #[test]
    fn opening_an_old_record_during_the_next_bootstrap_cannot_name_the_old_holder() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("release-record.lock");
        let records = record_paths(&path);
        let guard = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        assert!(records.read().is_some());
        drop(guard);
        // A successor has taken the permanent flock and has yet to publish.
        let fd = waiter(&path);
        assert_eq!(
            unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(records.read().is_none());
    }

    #[test]
    fn a_failed_snapshot_update_withdraws_the_previous_children() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("failed-snapshot.lock");
        let records = record_paths(&path);
        let guard = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        let child = guard.register_child(console, std::process::id()).unwrap();
        guard.set_progress(console, 1, 2);
        let before = records.read().unwrap();
        assert_eq!(before.children.len(), 1);
        // Block the staging write while leaving the old snapshot at its name.
        std::fs::create_dir(path.with_extension("snapshot.pending")).unwrap();
        drop(child);
        let after = records.read().unwrap();
        assert_eq!(before.acq_id, after.acq_id);
        assert!(after.children.is_empty());
        assert!(after.progress.is_none());
        assert!(!after.draining);
    }

    /// The holder's own identity tokens verify against its live /proc entry.
    #[test]
    fn own_identity_verifies() {
        let console = &crate::output::ConsoleSession::new();
        let path = tmp_lock("identity.lock");
        let _guard = acquire_at(console, &path, &ctx(), &INERT).unwrap();
        let info = record_paths(&path).read().unwrap();
        assert_eq!(info.pid(), std::process::id());
        let identity = info.process_identity().expect("recorded identity decodes");
        let boot = info.identity.host.boot.expect("recorded boot id");
        assert!(
            crate::process::verify_identity(identity, &boot),
            "self-identity must verify: starttime={} boot_id={}",
            identity.start().get(),
            boot.as_str()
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

    /// Retain first-occurrence decoding for input with repeated fields.
    #[test]
    fn first_occurrence_parsing_ignores_stale_tail() {
        let text = "pid=100\nstarttime=5\nboot_id=b\nchild_pid=\nchild_starttime=\nmock_pids=\nprogress=\nproject=fresh\ncommand=run\nroot=/r\nargs=\nchild_pid=999\nproject=stale\n";
        let info = parse_lock_contents(text).unwrap();
        assert_eq!(info.pid(), 100);
        assert_eq!(info.identity.scope.project.as_deref(), Some("fresh"));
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
