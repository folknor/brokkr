//! The order of a fresh hold, enforced by state types that each consume
//! their predecessor:
//!
//! 1. The flock wait. A blocking acquirer joins the lock queue first and
//!    tries the flock only on its turn; a non-blocking try that would pass a
//!    live waiter refuses with `QueueBusy`.
//! 2. The control service starts.
//! 3. The drain: a draining record is published, the queue place is
//!    claimed, the invocation's run log opens, then earlier compile leases
//!    are waited out.
//! 4. The context's tree policy, when it carries one, is activated, and the
//!    capability hash, when enabled, is published. Activation comes before
//!    the hold is registered, so a re-entering acquisition never finds a
//!    half-edited hold; the tree policy's reservation is what lets the
//!    watchdog see the edits from their first mutation. Dispatch and
//!    `with_worktree` acquire without a tree and edit through
//!    `LockGuard::edit_tree` once the hold is live.
//! 5. The hold goes live: it enters the accounting cgroup before anything is
//!    spawned, then runs the post-hold reaps and warnings.
//!
//! Write admission belongs to the operation that knows its destinations.
//! Until the live owner takes the descriptor, the pre-live owner invalidates
//! any record it published.

use crate::output::ConsoleSession;
use std::collections::BTreeMap;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::TryLockError;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::record::{read_lock_contents, rewrite_from_state};
use super::{
    AcqId, AuthHash, LockContext, LockGuard, LockInfo, LockInner, LockState, Nonce,
    compile_lock_path, held_at, held_registry, open_lock_file_raw, path_to_cstring,
    same_agent_hint, snapshot_of,
};
use crate::error::{AcquireRefusal, DevError, EntropyPurpose, LockError, MetadataStage};
use crate::process::ProcNamespaces;

/// The control socket a fresh hold starts: its acquisition id and the service.
type ServiceStart =
    fn(&LockContext<'_>) -> Result<Option<(AcqId, crate::lock_service::Service)>, DevError>;

/// What a fresh hold does beyond taking the flock: the host-wide effects.
///
/// Each effect is passed to the transition that owns it. The state types below
/// define the protocol order; this value only supplies host behavior at those
/// boundaries. Tests can replace one transition's effect while retaining the
/// others.
///
/// Clocks and sleeps, UID and cwd resolution, argv, environment, procfs and
/// kernel entropy still come from the running process. Scratch lock paths,
/// replaceable effects and short drain budgets let tests exercise the
/// transitions with the real flock and without host-wide side effects.
pub(super) struct HoldEffects {
    /// Start the control socket while the acquisition is draining.
    pub(super) service: ServiceStart,
    /// Wait out earlier compilation leases; the returned descriptor is the
    /// exclusive lease held while the capability is published.
    pub(super) drain: fn(&ConsoleSession) -> Result<Option<OwnedFd>, DevError>,
    /// Activate the context's tree policy, when one is carried.
    pub(super) tree: fn(
        &ConsoleSession,
        &LockContext<'_>,
    ) -> Result<Option<crate::tree_policy::HeldTree>, DevError>,
    /// Mint and publish a compilation capability for the live hold.
    pub(super) mint_capability: bool,
    /// Runs once the fresh hold is registered: the stray reap and the stale
    /// guard warning.
    pub(super) after_fresh_hold: fn(&ConsoleSession, &crate::project::BuildRoot),
    /// Enter the per-acquisition accounting cgroup where delegation allows
    /// (`super::cgroup`), before the hold goes live and spawns anything.
    pub(super) cgroup: CgroupEntry,
    /// Give the fresh guard a maintenance phase to consume before dispatch
    /// runs the command.
    pub(super) maintenance: bool,
}

/// The accounting-cgroup effect: the hold's ownership and a read-only view.
pub(super) type CgroupEntry =
    fn(&ConsoleSession, &AcqId) -> Option<(super::cgroup::HoldCgroup, super::cgroup::CgroupView)>;

/// The effects a real acquisition has.
pub(super) const HOST_EFFECTS: HoldEffects = HoldEffects {
    service: host_service,
    drain: host_drain,
    tree: activate_tree,
    mint_capability: true,
    after_fresh_hold: host_after_fresh_hold,
    cgroup: super::cgroup::enter,
    maintenance: false,
};

fn activate_tree(
    console: &ConsoleSession,
    ctx: &LockContext<'_>,
) -> Result<Option<crate::tree_policy::HeldTree>, DevError> {
    crate::tree_policy::activate_for_lock(console, super::HoldAuthority::new(), ctx.tree)
}

fn no_tree(
    _: &ConsoleSession,
    _: &LockContext<'_>,
) -> Result<Option<crate::tree_policy::HeldTree>, DevError> {
    Ok(None)
}

pub(super) const HOST_EFFECTS_WITHOUT_TREE: HoldEffects = HoldEffects {
    service: host_service,
    drain: host_drain,
    tree: no_tree,
    mint_capability: true,
    after_fresh_hold: host_after_fresh_hold,
    cgroup: super::cgroup::enter,
    maintenance: false,
};

/// Dispatch's acquisition for a locked command: [`HOST_EFFECTS_WITHOUT_TREE`]
/// with the maintenance phase dispatch takes before the command runs.
pub(super) const HOST_EFFECTS_FOR_COMMAND: HoldEffects = HoldEffects {
    maintenance: true,
    ..HOST_EFFECTS_WITHOUT_TREE
};

/// The effects every test hold uses: no drain of the real compile lease
/// (and so no stray reap, which SIGKILLs host processes), no tree
/// activation, no capability mint or publication, and no post-hold reap.
/// What remains is the flock, re-entry, and the lock-file metadata.
#[cfg(test)]
pub(super) const INERT: HoldEffects = HoldEffects {
    service: |_| Ok(None),
    drain: |_| Ok(None),
    tree: no_tree,
    mint_capability: false,
    after_fresh_hold: |_, _| {},
    cgroup: |_, _| None,
    maintenance: false,
};

fn host_service(
    ctx: &LockContext<'_>,
) -> Result<Option<(AcqId, crate::lock_service::Service)>, DevError> {
    crate::lock_service::sweep_leftovers();
    let id = crate::lock_service::mint_id().ok_or_else(|| {
        DevError::Lock(LockError::acquisition(AcquireRefusal::Entropy {
            purpose: EntropyPurpose::AcquisitionId,
        }))
    })?;
    let identity = identity_of(ctx, ProcNamespaces::current());
    let service = crate::lock_service::Service::start(&id, identity)?;
    Ok(Some((id, service)))
}

/// Refuse to start or continue an acquisition once this process has committed
/// to stopping. Checked before re-entry, after the flock wait, after the queue
/// claim, before the drain (which polls it too) and after it, so no path into
/// a hold can bypass an accepted `brokkr kill`. The refusal stays
/// [`DevError::Interrupted`], exit 130, as the stop's own unwind does; the
/// stop line says it was a kill, not a Ctrl-C.
fn refuse_if_stopping(console: &ConsoleSession) -> Result<(), DevError> {
    if !crate::shutdown::admits_new_work() {
        super::announce_stopped(console);
        return Err(DevError::Interrupted);
    }
    Ok(())
}

fn host_drain(console: &ConsoleSession) -> Result<Option<OwnedFd>, DevError> {
    drain_compile_leases(console).map(Some)
}

/// Under the lock, clear strays tied to this command's build directories.
/// A stale enrolled guard fails in shapes that read
/// as anything but staleness (a refused probe even poisons cargo's rustc-info
/// cache), so say it plainly, once, while a build may be about to run.
///
/// The orphan reap is the stray reap's complement for what Cargo-family
/// selection cannot match: test processes left behind by a brokkr that died by SIGKILL
/// (`crate::test_orphans`). Its liveness proof is a per-process flock, not
/// this hold, so it is only placed here, not dependent on it.
///
/// A `brokkr serve` generation does not hold the lock, so the hold proceeds
/// beside one; the warning says so once, and a measurement refuses at its own
/// start (`crate::serve::refuse_measurement`).
fn host_after_fresh_hold(console: &ConsoleSession, build_root: &crate::project::BuildRoot) {
    crate::stray::reap_after_lock(console, build_root);
    crate::test_orphans::reap_after_lock(console);
    crate::guard::warn_if_guard_stale(console, build_root.as_path());
    crate::serve::warn_if_live(console);
}

/// Path-explicit body of [`super::acquire`], parameterised by its [`HoldEffects`] -
/// the unit-test seam: tests pass inert effects and a scratch path, so they
/// exercise the flock, re-entry and metadata without draining, reaping, or
/// touching process-global state.
pub(super) fn acquire_at(
    console: &ConsoleSession,
    path: &Path,
    ctx: &LockContext<'_>,
    effects: &HoldEffects,
) -> Result<LockGuard, DevError> {
    acquire_at_with(console, path, ctx, effects, FlockWait::Block)
}

/// Whether a fresh acquisition waits for a foreign holder or refuses at once.
/// No command refuses at once; the nonblocking path stays under test so the
/// busy refusal and queue admission keep their coverage.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FlockWait {
    Block,
    #[cfg(test)]
    NonBlocking,
}

/// Serialize the lookup and fresh protocol for each path. The live registry
/// stays available to the watchdog and child policy during acquisition.
static ACQUIRING: Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>> = Mutex::new(BTreeMap::new());

pub(super) fn acquisition_gate(path: &Path) -> Arc<Mutex<()>> {
    let mut gates = ACQUIRING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(path).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(Mutex::new(()));
    gates.insert(path.to_owned(), Arc::downgrade(&gate));
    gate
}

/// [`acquire_at`] with the flock wait chosen by the caller. A non-blocking
/// attempt runs the same successful-hold protocol; only a busy flock differs,
/// returning the typed busy refusal instead of waiting. An in-flight
/// same-process acquisition is also busy until it registers its hold.
pub(super) fn acquire_at_with(
    console: &ConsoleSession,
    path: &Path,
    ctx: &LockContext<'_>,
    effects: &HoldEffects,
    wait: FlockWait,
) -> Result<LockGuard, DevError> {
    refuse_if_stopping(console)?;
    if let Some(guard) = held_at(path) {
        return Ok(guard);
    }
    let gate = acquisition_gate(path);
    let pending = match wait {
        FlockWait::Block => gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        #[cfg(test)]
        FlockWait::NonBlocking => match gate.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                refuse_if_stopping(console)?;
                return held_at(path).ok_or_else(|| {
                    DevError::Lock(LockError::acquisition(AcquireRefusal::Busy {
                        holder: None,
                    }))
                });
            }
        },
    };
    refuse_if_stopping(console)?;
    if let Some(guard) = held_at(path) {
        return Ok(guard);
    }

    // Refuse a *fresh* hold from inside an admitted compilation. Placed after
    // the re-entry check above, which is the legitimate nested case, and before
    // any flock, which is the deadlock: an admitted rustc holds a share of the
    // compile lease, and a brokkr started from inside it - a proc macro that
    // shells out to cargo - would take `brokkr.lock` and then wait forever for
    // an exclusive compile lease that its own waiting parent is holding a share
    // of. Refusing loses that build; blocking loses the machine.
    //
    // The marker is a convention, not a kernel fact. Dropping the marker can
    // let a fresh acquisition wait until the compile drain times out. Keeping
    // the marker can cause a conservative refusal after the last lease
    // descriptor closes. Closing this process's descriptor alone cannot
    // establish that a waiting ancestor released its copy.
    if crate::hold::inside_admitted_compilation() {
        return Err(DevError::Lock(LockError::acquisition(
            AcquireRefusal::InsideCompilation {
                marker: crate::child_env::LEASE_MARKER_ENV,
            },
        )));
    }

    let c_path = path_to_cstring(path)?;
    let fd = open_lock_file_raw(&c_path).map_err(|source| {
        DevError::Lock(LockError::acquisition(AcquireRefusal::LockFileOpen {
            path: path.to_owned(),
            source,
        }))
    })?;
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut flocked = Flocked {
        service: None,
        unpublish: Unpublish {
            console: console.clone(),
            fd: owned.as_raw_fd(),
            armed: false,
        },
        fd: owned,
        path: path.to_owned(),
        ticket: None,
        waited: false,
    };
    match wait {
        FlockWait::Block => {
            let inherited = crate::hold::inherited_capability_hash();
            let queue = super::queue_dir_for(path).ok_or_else(|| {
                DevError::Lock(LockError::acquisition(AcquireRefusal::QueueJoin {
                    source: std::io::Error::other("the lock file has no parent directory"),
                }))
            })?;
            let (ticket, waited) = wait_for_flock(
                console,
                flocked.fd.as_raw_fd(),
                path,
                inherited.as_ref(),
                &queue,
                &|| waiter_record(ctx),
            )?;
            flocked.ticket = Some(ticket);
            flocked.waited = waited;
        }
        #[cfg(test)]
        FlockWait::NonBlocking => try_flock(console, flocked.fd.as_raw_fd(), path)?,
    }
    // A stop accepted while this thread waited on the flock.
    refuse_if_stopping(console)?;
    // Each transition consumes its predecessor. Their order therefore stays
    // visible here and cannot be rearranged without changing the types.
    let flocked = flocked.start_service(ctx, effects.service)?;
    let drained = flocked.drain(console, ctx, effects.drain)?;
    let authorized = drained.authorize(console, effects.tree, effects.mint_capability, ctx)?;
    let guard = authorized.into_live(console, effects.cgroup, effects.maintenance);
    // Hooks can consult or re-enter the now-registered hold.
    drop(pending);
    (effects.after_fresh_hold)(console, ctx.build_root);
    Ok(guard)
}

/// A fresh exclusive flock before the draining record is published.
struct Flocked {
    // Fields are dropped in declaration order. The service must stop first,
    // while the exclusive flock still prevents another acquisition from
    // replacing it; then whatever this acquisition published is invalidated,
    // still under the flock; then the flock goes.
    service: Option<(AcqId, crate::lock_service::Service)>,
    unpublish: Unpublish,
    fd: OwnedFd,
    path: PathBuf,
    /// This acquisition's place in the lock queue, when it waited: kept past
    /// the flock until the holder record is published, then claimed
    /// ([`Self::drain`]).
    ticket: Option<super::queue::Ticket>,
    /// Whether the acquisition waited, so it printed the wait line and owes
    /// the acquired one.
    waited: bool,
}

/// The pre-live owner's duty to invalidate the lock record it wrote: armed
/// before the first rewrite (a failed rewrite can still have written part of
/// a record), disarmed when [`LockInner`] takes the descriptor and the duty
/// with it. Without it a refused or cancelled acquisition left a complete
/// draining record naming itself, which a reader could take for the next
/// acquirer's before that one rewrote it.
struct Unpublish {
    console: ConsoleSession,
    fd: RawFd,
    armed: bool,
}

impl Drop for Unpublish {
    fn drop(&mut self) {
        let console = &self.console;
        if self.armed {
            super::record::invalidate_metadata(console, self.fd);
        }
    }
}

impl Flocked {
    /// The service is brought up while the acquisition is in progress so
    /// another brokkr can stop a hold that is waiting for compilers to drain.
    fn start_service(
        mut self,
        ctx: &LockContext<'_>,
        start: ServiceStart,
    ) -> Result<Self, DevError> {
        self.service = start(ctx)?;
        Ok(self)
    }

    /// Publish a draining record, claim the queue place, then obtain the
    /// exclusive compile lease.
    ///
    /// The claim comes after the publish so a `brokkr kill` that loses the
    /// cancel race to it (`super::queue`) finds a holder record and a live
    /// control socket to stop instead of a holder it cannot address. A cancel
    /// that won makes the claim fail: the acquisition ends as interrupted
    /// before any work, and the drop invalidates the record and releases the
    /// flock.
    fn drain(
        mut self,
        console: &ConsoleSession,
        ctx: &LockContext<'_>,
        drain: fn(&ConsoleSession) -> Result<Option<OwnedFd>, DevError>,
    ) -> Result<Drained, DevError> {
        let acq_id = self.service.as_ref().map(|(id, _)| id);
        let state = build_state(ctx, acq_id);
        self.unpublish.armed = true;
        rewrite_from_state(self.fd.as_raw_fd(), &state).map_err(|source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::MetadataPublish {
                stage: MetadataStage::Draining,
                source,
            }))
        })?;
        if let Some(ticket) = self.ticket.take() {
            match ticket.claim() {
                Ok(true) => {}
                Ok(false) => {
                    announce_cancelled(console);
                    return Err(DevError::Interrupted);
                }
                Err(source) => {
                    return Err(DevError::Lock(LockError::acquisition(
                        AcquireRefusal::QueueClaim { source },
                    )));
                }
            }
            // A stop accepted over the socket since the publish.
            refuse_if_stopping(console)?;
        }
        if self.waited {
            // Wording fixed on purpose - do not shorten or "improve" it.
            // These two lines have been revised many times, and every terser
            // version was misread by agents: without "you now hold the global
            // brokkr lock for the duration of this command", an agent
            // concludes its runs are contested and that other projects'
            // brokkr commands are loading the machine during its benchmarks.
            // They are not - the lock excludes them.
            console.lock_msg(
                "acquired - you now hold the global brokkr lock for the duration of this command",
            );
        }
        refuse_if_stopping(console)?;
        if let Some(log) = ctx.run_log {
            log.activate(super::HoldAuthority::new());
        }
        let compile_lease = drain(console)?;
        Ok(Drained {
            compile_lease,
            // `compile_lease` is declared first so an acquisition refused
            // during authorization releases it before its flocked state.
            flocked: self,
            state,
        })
    }
}

/// A hold whose earlier compilation leases have all drained.
struct Drained {
    /// Held until the new capability is published under the exclusive lease.
    compile_lease: Option<OwnedFd>,
    flocked: Flocked,
    state: LockState,
}

impl Drained {
    /// Run fallible tree activation before publishing the live record. A
    /// host hold publishes the hash of the nonce its live owner will carry.
    /// An inert test hold publishes the same lifecycle fields with empty auth.
    fn authorize(
        mut self,
        console: &ConsoleSession,
        tree_effect: fn(
            &ConsoleSession,
            &LockContext<'_>,
        ) -> Result<Option<crate::tree_policy::HeldTree>, DevError>,
        mint_capability: bool,
        ctx: &LockContext<'_>,
    ) -> Result<Authorized, DevError> {
        refuse_if_stopping(console)?;
        let tree = tree_effect(console, ctx)?;
        refuse_if_stopping(console)?;

        let nonce = if mint_capability {
            Some(Nonce::mint().ok_or_else(|| {
                DevError::Lock(LockError::acquisition(AcquireRefusal::Entropy {
                    purpose: EntropyPurpose::Capability,
                }))
            })?)
        } else {
            None
        };
        self.state.auth = nonce.as_ref().map(Nonce::auth_hash);
        self.state.draining = false;
        rewrite_from_state(self.flocked.fd.as_raw_fd(), &self.state).map_err(|source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::MetadataPublish {
                stage: MetadataStage::Capability,
                source,
            }))
        })?;

        drop(self.compile_lease.take());
        Ok(Authorized {
            tree,
            flocked: self.flocked,
            state: self.state,
            nonce,
        })
    }
}

/// The only state allowed to publish the capability to child processes.
struct Authorized {
    // Declared first, so a drop of this state undoes the edits before the
    // flocked state closes the descriptor.
    tree: Option<crate::tree_policy::HeldTree>,
    flocked: Flocked,
    state: LockState,
    nonce: Option<Nonce>,
}

impl Authorized {
    /// Move into the live RAII owner. This transition is intentionally
    /// infallible: any published capability immediately becomes owned by the
    /// `LockInner` that controls its lifetime.
    fn into_live(
        self,
        console: &ConsoleSession,
        enter_cgroup: CgroupEntry,
        maintenance: bool,
    ) -> LockGuard {
        let Flocked {
            service,
            mut unpublish,
            fd,
            path,
            ticket: _,
            waited: _,
        } = self.flocked;
        // Moved out right after the descriptor, so an unwind from here on
        // drops the edits (a later local) before the descriptor.
        let tree = self.tree;
        // The live owner invalidates on release from here on.
        unpublish.armed = false;
        let acq = service.as_ref().map(|(id, _)| id.clone());
        let service = service.map(|(_, service)| service);
        if let Some(service) = &service {
            service.update(snapshot_of(&self.state));
        }
        let observed = service.as_ref().map(crate::lock_service::Service::observed);
        // Before anything is spawned under the hold, so every child is born
        // inside the group. Optional: `None` wherever delegation is absent.
        let cgroup = acq
            .as_ref()
            .and_then(|id| enter_cgroup(console, id))
            .map(|(hold, view)| {
                if let Some(observed) = &observed {
                    observed.set_cgroup(view);
                }
                hold
            });
        drop(unpublish);
        let capability = self.nonce.map(crate::hold::Capability::new);
        let inner = Arc::new(LockInner {
            console: console.clone(),
            fd,
            path,
            state: Mutex::new(self.state),
            tree,
            capability,
            service,
            observed,
            cgroup,
        });
        held_registry().push(Arc::downgrade(&inner));
        LockGuard {
            inner,
            maintenance_pending: maintenance,
        }
    }
}

crate::policy::declare! {
    HOLD_PROTOCOL_POLICIES in "src/lock/hold_protocol.rs" {
        /// How often a waiting acquisition retries the flock and re-reads the holder.
        pub(super) const LOCK_POLL: Milliseconds = 100;
        "Lock acquisition poll";
        /// How long a fresh acquisition will wait for earlier compilation leases to
        /// drain before giving up. Split into two windows: after the first, the stray
        /// reaper runs once (a foreign compiler holding a lease is exactly what it
        /// exists to kill), then the wait resumes.
        ///
        /// The first window is short on purpose. Compilers admitted while no hold
        /// existed (rust-analyzer's checks, a hand-typed `cargo build`) carry their
        /// lease through exec too (`src/bin/rustc_guard.rs`, `Decision::Idle`), so any
        /// IDE build in flight when a hold starts can block this drain. The reap
        /// looks for Cargo-family processes carrying those leases. The few seconds
        /// let a nearly-finished check end on its own before the reap runs.
        const DRAIN_BUDGET: Seconds = 120;
        "Compile lease drain budget";
        const DRAIN_REAP_AFTER: Seconds = 3;
        "Compile lease drain reap delay";
        const DRAIN_POLL: Milliseconds = 100;
        "Compile lease drain poll";
    }
}

/// Take the exclusive flock on `fd`, waiting for the current holder if there is
/// one - unless that holder is this process's own ancestor.
///
/// # Why a waiting descendant refuses
///
/// A brokkr started by a command that holds the lock - `brokkr run brokkr --
/// test NAME`, a script check or a test that shells out to brokkr - would block
/// on the flock while its ancestor waits for it to exit: neither moves, and the
/// machine-wide lock stays held until someone kills them (it sat 22 minutes
/// once). The ancestor is recognisable without any process ancestry, which a
/// PID namespace hides: the shared child policy carries the hold's nonce, and
/// the lock record publishes its hash (`crate::hold`). `inherited` is this
/// process's inherited hash; a holder publishing the same one is the hold this
/// process descends from.
///
/// That match proves authorization, not deadlock: an ancestor could release
/// and only then wait. Refusing that case loses an execution that would have
/// worked; waiting in the common case loses the machine. The refusal says what
/// it knows and no more.
///
/// # Why poll rather than block
///
/// The record can be unreadable for a moment while the holder rewrites it
/// (child pid, progress), and a single look before a blocking `flock` would
/// then commit to the very wait this exists to prevent. Each round retries the
/// flock, then re-reads the holder; acquisition wins over whatever stale record
/// is on disk (a dead ancestor's flock is gone with it - the descriptor is
/// close-on-exec). A shutdown requested while waiting ends the wait.
///
/// # The queue
///
/// The acquirer joins the lock queue in `queue` with the record `record`
/// builds before its first attempt, so every waiter is one `brokkr kill` can
/// see and cancel, and admission follows the queue's order
/// (`super::queue`, Admission order): the exclusive try runs only on this
/// waiter's turn. A join that fails refuses: no waiter waits unrecorded. Each
/// round checks for a cancel, a stop and a holder that is this process's
/// ancestor, independent of whose turn it is, then refreshes the heartbeat.
/// On winning the flock the ticket is returned, unclaimed, for the caller to
/// claim once its holder record is published, with whether this acquisition
/// had to wait: the wait line and the fixed acquired line are printed only
/// for one that did.
pub(super) fn wait_for_flock(
    console: &ConsoleSession,
    fd: RawFd,
    path: &Path,
    inherited: Option<&AuthHash>,
    queue: &Path,
    record: &dyn Fn() -> super::queue::WaiterRecord,
) -> Result<(super::queue::Ticket, bool), DevError> {
    let ticket = super::queue::Ticket::join(queue, &record()).map_err(|source| {
        DevError::Lock(LockError::acquisition(AcquireRefusal::QueueJoin { source }))
    })?;
    // Counted however the wait ends - admitted, cancelled or interrupted - so
    // a command killed in the queue still reports the time it spent there.
    let mut wait_clock = WaitClock {
        joined: std::time::Instant::now(),
        waited: false,
    };
    let waited = &mut wait_clock.waited;
    loop {
        match ticket.cancelled() {
            Ok(false) => {}
            Ok(true) => {
                announce_cancelled(console);
                return Err(DevError::Interrupted);
            }
            Err(source) => {
                return Err(DevError::Lock(LockError::acquisition(
                    AcquireRefusal::QueueClaim { source },
                )));
            }
        }
        if let Some(mine) = inherited
            && let Some(info) = ancestor_holder(fd, path, mine)
        {
            return Err(DevError::Lock(LockError::acquisition(nested_refusal(
                &info,
            ))));
        }
        // Best effort: a heartbeat that cannot be written risks only this
        // waiter's place, never another's.
        drop(ticket.heartbeat());
        // This is acquisition, not observation: it must establish exclusive
        // ownership. The shared probe used by status and the rustc guard would
        // allow two brokkr commands to proceed together.
        let admitted = ticket
            .admit(console, &mut || exclusive_try(fd))
            .map_err(|source| {
                DevError::Lock(LockError::acquisition(AcquireRefusal::QueueAdmit {
                    source,
                }))
            })?;
        if admitted {
            return Ok((ticket, *waited));
        }
        if !*waited {
            *waited = true;
            // Deliberately terse, and fixed wording (see the acquired line
            // in `Flocked::drain`): who holds the lock and how busy it is
            // lives in `brokkr lock`, which re-samples on every invocation.
            console.lock_msg("waiting for the brokkr lock ...");
            if let Some(hint) = read_lock_contents(fd).as_ref().and_then(same_agent_hint) {
                console.lock_msg(&hint);
            }
        }
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// The span of one queued acquisition, added to the process's lock-wait
/// total when it ends if the acquisition had to wait.
struct WaitClock {
    joined: std::time::Instant,
    waited: bool,
}

impl Drop for WaitClock {
    fn drop(&mut self) {
        if self.waited {
            super::add_lock_wait(self.joined.elapsed());
        }
    }
}

/// One non-blocking exclusive try on `fd`: `Ok(true)` taken, `Ok(false)` held.
fn exclusive_try(fd: RawFd) -> std::io::Result<bool> {
    loop {
        // SAFETY: an fd the acquisition owns for the duration of the call.
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EWOULDBLOCK) => return Ok(false),
            _ => return Err(err),
        }
    }
}

/// The live holder's record when it publishes `mine`, the hash this process
/// inherited: a holder this process descends from. Liveness is a shared
/// probe through a descriptor of its own, since a record alone can be a dead
/// holder's residue; any failure to establish it is "no", and the next round
/// looks again.
fn ancestor_holder(fd: RawFd, path: &Path, mine: &AuthHash) -> Option<LockInfo> {
    let probe = std::fs::File::open(path).ok()?;
    if super::lock_probe::try_shared(probe.as_raw_fd()).ok()? {
        return None;
    }
    read_lock_contents(fd).filter(|info| info.auth.as_ref() == Some(mine))
}

/// Say why a waiter is giving up: the exit status alone (130) does not tell an
/// agent that never read the wait line that a kill cancelled it.
fn announce_cancelled(console: &ConsoleSession) {
    console.lock_msg(
        "cancelled by `brokkr kill` while waiting for the brokkr lock; this command did not run",
    );
}

/// The queue record a waiter publishes: who it is, in its own namespace, and
/// what it was asked to do.
fn waiter_record(ctx: &LockContext<'_>) -> super::queue::WaiterRecord {
    let namespaces = ProcNamespaces::current();
    let identity = identity_of(ctx, namespaces);
    let starttime = crate::process::ProcStat::read_self()
        .map(|stat| stat.identity().start().get().to_string())
        .unwrap_or_default();
    let boot_id = namespaces
        .scope()
        .map(|scope| scope.boot().as_str().to_owned())
        .unwrap_or_default();
    super::queue::WaiterRecord {
        pid: std::process::id(),
        starttime,
        boot_id,
        pid_ns: identity.pid_ns,
        time_ns: identity.time_ns,
        configured: identity.configured,
        project: identity.project,
        root: identity.root,
        command: identity.command,
        args: identity.args,
        joined: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    }
}

/// One exclusive flock attempt that does not wait, and does not pass a
/// waiter that holds a live place in the queue (`super::queue`, Admission
/// order). A held lock is the typed busy refusal, naming the holder's command
/// when its record can be read; a waiter ahead, or admission busy, is
/// [`AcquireRefusal::QueueBusy`]. Without a queue directory nobody can be
/// waiting, so the try is plain.
#[cfg(test)]
fn try_flock(console: &ConsoleSession, fd: RawFd, path: &Path) -> Result<(), DevError> {
    let mut try_lock = || exclusive_try(fd);
    let outcome = match super::queue_dir_for(path) {
        Some(queue) => super::queue::admit_nonblocking(console, &queue, &mut try_lock),
        None => try_lock().map(Some),
    };
    match outcome {
        Ok(Some(true)) => Ok(()),
        Ok(Some(false)) => {
            let holder = read_lock_contents(fd).map(|info| info.command);
            Err(DevError::Lock(LockError::acquisition(
                AcquireRefusal::Busy { holder },
            )))
        }
        Ok(None) => Err(DevError::Lock(LockError::acquisition(
            AcquireRefusal::QueueBusy,
        ))),
        Err(source) => Err(DevError::Lock(LockError::acquisition(
            AcquireRefusal::LockFlock { source },
        ))),
    }
}

/// The refusal for a descendant of the live holder.
fn nested_refusal(holder: &LockInfo) -> AcquireRefusal {
    AcquireRefusal::NestedDescendant {
        command: holder.command.clone(),
    }
}

#[derive(Clone, Copy)]
struct DrainPolicy {
    budget: Duration,
    reap_after: Duration,
    poll: Duration,
}

const DEFAULT_DRAIN_POLICY: DrainPolicy = DrainPolicy {
    budget: DRAIN_BUDGET,
    reap_after: DRAIN_REAP_AFTER,
    poll: DRAIN_POLL,
};

/// Wait for every participating compilation lease to be released, and return
/// the exclusive descriptor that proves it.
///
/// The returned fd is held only long enough to publish the new capability, then
/// dropped so this hold's own descendants can take shares of it.
///
/// # What success proves, and what it does not
///
/// Linux does not permit a shared and an exclusive flock on one file to
/// coexist, so obtaining the exclusive lock proves no independent share
/// remained at that instant. It proves this only for compilation that
/// *participates* - that took a lease and retained it through execution.
/// A compiler whose guard could not open this file at all fails open by design
/// (see `src/bin/rustc_guard.rs`) and is outside the proof.
///
/// # Why it can fail
///
/// A lease lives as long as *any* process retains the open file description,
/// which a detached helper can extend without bound while carrying a name no
/// cargo-family scan will ever match. So this cannot be written as a wait that
/// must eventually succeed: the budget expiring is a real outcome, and the
/// caller must release `brokkr.lock` and refuse to proceed rather than
/// measuring alongside a compiler it failed to clear.
fn drain_compile_leases(console: &ConsoleSession) -> Result<OwnedFd, DevError> {
    let path = compile_lock_path()?;
    drain_compile_leases_at(&path, DEFAULT_DRAIN_POLICY, || {
        crate::stray::reap_for_drain(console);
    })
}

/// Parameterized drain used by the production wrapper and any focused drain
/// checks. Callers can use a scratch lock, short deadlines and an inert reaper
/// without waiting on or signalling host compilers.
fn drain_compile_leases_at(
    path: &Path,
    policy: DrainPolicy,
    reap: impl Fn(),
) -> Result<OwnedFd, DevError> {
    let c_path = path_to_cstring(path)?;
    let fd = open_lock_file_raw(&c_path).map_err(|source| {
        DevError::Lock(LockError::acquisition(AcquireRefusal::CompileLeaseOpen {
            path: path.to_owned(),
            source,
        }))
    })?;
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    let start = Instant::now();
    let mut reaped = false;
    loop {
        let rc = unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(owned);
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EWOULDBLOCK) => {}
            Some(libc::EINTR) => continue,
            // Any other flock failure is infrastructure, not contention. The
            // holder side fails closed here on purpose: brokkr must never run
            // protected work believing it has exclusion it never obtained.
            _ => {
                return Err(DevError::Lock(LockError::acquisition(
                    AcquireRefusal::CompileLeaseFlock {
                        path: path.to_owned(),
                        source: err,
                    },
                )));
            }
        }
        // A stop accepted over the control socket while draining: the record
        // is published, so a kill can reach this hold before it does any work.
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        // Silent wait: an IDE check in flight at acquisition is the ordinary
        // case, and the reap below reports anything it kills on its own.
        let waited = start.elapsed();
        if waited >= policy.budget {
            return Err(DevError::Lock(LockError::acquisition(
                AcquireRefusal::DrainTimeout {
                    waited: policy.budget,
                },
            )));
        }
        if !reaped && waited >= policy.reap_after {
            reaped = true;
            reap();
        }
        std::thread::sleep(policy.poll);
    }
}

/// Build the initial `LockState` for a freshly-acquired lock. Captures the
/// current brokkr invocation args (argv minus `argv[0]`) for display and
/// the identity tokens readers verify before trusting the PID.
fn build_state(ctx: &LockContext<'_>, acq_id: Option<&AcqId>) -> LockState {
    let namespaces = ProcNamespaces::current();
    let identity = identity_of(ctx, namespaces);
    let scope = namespaces.scope();
    let process_identity = crate::process::ProcStat::read_self()
        .ok()
        .map(|stat| stat.identity());
    LockState {
        configured: identity.configured,
        project: identity.project,
        command: identity.command,
        args: identity.args,
        project_root: identity.root,
        process_identity,
        scope,
        acq_id: acq_id.cloned(),
        codex_thread: identity.codex_thread,
        auth: None,
        draining: true,
        children: Vec::new(),
        progress: None,
    }
}

/// What this process states about itself as a lock holder, for the lock file
/// and the control socket alike.
fn identity_of(
    ctx: &LockContext<'_>,
    namespaces: ProcNamespaces,
) -> crate::lock_service::Identity {
    let token = |ns: Option<crate::process::NsInode>| {
        ns.map(|inode| inode.get().to_string()).unwrap_or_default()
    };
    crate::lock_service::Identity {
        configured: ctx.project.is_some(),
        project: ctx.project.unwrap_or_default().to_owned(),
        command: ctx.command.spec().name.to_owned(),
        args: current_invocation_args(),
        root: ctx.project_root.as_path().display().to_string(), // display-contract: lock record scope key
        pid_ns: token(namespaces.pid),
        time_ns: token(namespaces.time),
        codex_thread: crate::startup::var("CODEX_THREAD_ID").unwrap_or_default(),
        codex_session: String::new(),
    }
}

/// This invocation's arguments (argv minus `argv[0]`), shell-quoted for display.
fn current_invocation_args() -> String {
    crate::startup::argv()
        .iter()
        .skip(1)
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn shell_quote(arg: &std::ffi::OsStr) -> String {
    use std::os::unix::ffi::OsStrExt as _;

    if let Some(word) = arg.to_str().filter(|s| !s.chars().any(char::is_control)) {
        if !word.is_empty()
            && word
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_./:,+@%".contains(&b))
        {
            return word.to_owned();
        }
        return format!("'{}'", word.replace('\'', "'\\''"));
    }

    // Bash and zsh octal escapes preserve raw bytes on a single display line.
    let mut quoted = String::from("$'");
    for chunk in arg.as_bytes().utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch.is_control() {
                for byte in ch.encode_utf8(&mut [0; 4]).bytes() {
                    quoted.push_str(&format!("\\{byte:03o}"));
                }
            } else {
                if matches!(ch, '\'' | '\\') {
                    quoted.push('\\');
                }
                quoted.push(ch);
            }
        }
        for byte in chunk.invalid() {
            quoted.push_str(&format!("\\{byte:03o}"));
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use super::shell_quote;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    #[test]
    fn invocation_arguments_are_literal_shell_words() {
        for (arg, expected) in [
            ("--release", "--release"),
            ("", "''"),
            ("a b", "'a b'"),
            ("a'b", "'a'\\''b'"),
            (
                r#"$HOME;$(echo x)|&<>`*\[]?!#~""#,
                r#"'$HOME;$(echo x)|&<>`*\[]?!#~"'"#,
            ),
            ("a\nb", "$'a\\012b'"),
            ("a\\'\x1bf", "$'a\\\\\\'\\033f'"),
        ] {
            assert_eq!(shell_quote(OsStr::new(arg)), expected);
        }
        assert_eq!(shell_quote(OsStr::from_bytes(b"a\xff")), "$'a\\377'");
    }
}
