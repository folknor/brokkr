//! The order of a fresh hold, enforced by state types that each consume
//! their predecessor:
//!
//! 1. The flock wait. A blocking acquirer joins the lock queue first and
//!    tries the flock only on its turn; a non-blocking try that would pass a
//!    live waiter refuses with `QueueBusy`. A waiter moving to an updated
//!    installation releases here and starts again at step 1.
//! 2. Publish empty compile authorization, start the service and publish
//!    the draining owner. Until publication, the waiter remains cancellable.
//! 3. Claim the queue place and open the invocation's run log. Earlier
//!    compile leases drain against one deadline.
//! 4. Activate any supplied tree policy, then publish live authorization.
//!    Dispatch and `with_worktree` can also edit through a live guard.
//! 5. Enter the accounting cgroup, register the live hold and run the fresh
//!    hold hooks. A waiter announces acquisition after those steps.
//!
//! Write admission belongs to the operation that knows its destinations.
//! Cargo and staging paths have their own disk gates after holder publication.

use crate::output::ConsoleSession;
use std::collections::BTreeMap;
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::TryLockError;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use super::flock::GlobalFlock;
use super::journal::{Journal, now_ms};
use super::queue::WaiterRecord;
use super::record::{RecordPaths, RecordWriter};
use super::schema::{Identity, Scope};
use super::{
    Acquired, LockContext, LockGuard, LockInfo, LockInner, LockState, held_at, held_registry,
    same_agent_hint,
};
use crate::error::{AcquireRefusal, DevError, EntropyPurpose, LockError, MetadataStage};
use brokkr_lock::{AcqId, AuthHash, LockLayout, Nonce, PrivateDir};

/// The control socket a fresh hold starts.
type ServiceStart = fn(
    &ConsoleSession,
    &AcqId,
    &Identity,
    &Arc<RecordPaths>,
) -> Result<Option<crate::lock_service::Service>, DevError>;

type Drain = fn(&ConsoleSession, &LockLayout, &PrivateDir) -> Result<Option<OwnedFd>, DevError>;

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
    pub(super) drain: Drain,
    /// Activate the context's tree policy, when one is carried.
    pub(super) tree: fn(
        &ConsoleSession,
        &LockContext<'_>,
    ) -> Result<Option<crate::tree_policy::HeldTree>, DevError>,
    /// Mint and publish a compilation capability for the live hold.
    pub(super) mint_capability: bool,
    /// Runs once the fresh hold is registered: host maintenance and,
    /// when placement is known, the directory reap.
    pub(super) after_fresh_hold:
        fn(&ConsoleSession, &crate::project::BuildRoot, &LockGuard) -> Result<(), DevError>,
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
    after_fresh_hold: |console, root, _| {
        host_maintenance(console, root);
        Ok(())
    },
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
    service: |_, _, _, _| Ok(None),
    drain: |_, _, _| Ok(None),
    tree: no_tree,
    mint_capability: false,
    after_fresh_hold: |_, _, _| Ok(()),
    cgroup: |_, _| None,
    maintenance: false,
};

fn host_service(
    console: &ConsoleSession,
    id: &AcqId,
    identity: &Identity,
    records: &Arc<RecordPaths>,
) -> Result<Option<crate::lock_service::Service>, DevError> {
    let my_records = Arc::clone(records);
    let my_id = id.clone();
    let service = crate::lock_service::Service::start(
        console,
        id,
        identity.clone(),
        records.directory(),
        move || {
            let record = my_records.read()?;
            if record.acq_id.as_ref() != Some(&my_id) {
                return None;
            }
            Some(crate::lock_service::Snapshot {
                draining: record.draining,
                progress: record.progress,
                has_child: !record.children.is_empty(),
                mocks: 0,
            })
        },
    )?;
    Ok(Some(service))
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

fn host_drain(
    console: &ConsoleSession,
    layout: &LockLayout,
    directory: &PrivateDir,
) -> Result<Option<OwnedFd>, DevError> {
    drain_compile_leases(console, layout, directory).map(Some)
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
fn host_after_fresh_hold(
    console: &ConsoleSession,
    build_root: &crate::project::BuildRoot,
    guard: &LockGuard,
) -> Result<(), DevError> {
    host_maintenance(console, build_root);
    crate::stray::reap_after_lock(console, build_root.as_path(), guard)
}

fn host_maintenance(console: &ConsoleSession, build_root: &crate::project::BuildRoot) {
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

/// [`acquire_or_share`] for a caller that shares no run.
pub(super) fn acquire_at_with(
    console: &ConsoleSession,
    path: &Path,
    ctx: &LockContext<'_>,
    effects: &HoldEffects,
    wait: FlockWait,
) -> Result<LockGuard, DevError> {
    match acquire_or_share(console, path, ctx, effects, wait)? {
        Acquired::Held(guard) => Ok(guard),
        Acquired::Delivered(_) => Err(DevError::Internal(
            "an acquisition that shares no run was given a result".into(),
        )),
    }
}

/// [`acquire_at`] with the flock wait chosen by the caller. A non-blocking
/// attempt runs the same successful-hold protocol; only a busy flock differs,
/// returning the typed busy refusal instead of waiting. An in-flight
/// same-process acquisition is also busy until it registers its hold.
///
/// With `ctx.share` the wait can also end with the result of an identical
/// command's run (`super::share`), and then nothing was acquired.
pub(super) fn acquire_or_share(
    console: &ConsoleSession,
    path: &Path,
    ctx: &LockContext<'_>,
    effects: &HoldEffects,
    wait: FlockWait,
) -> Result<Acquired, DevError> {
    refuse_if_stopping(console)?;
    if let Some(guard) = held_at(path) {
        return Ok(Acquired::Held(guard));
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
                return held_at(path).map(Acquired::Held).ok_or_else(|| {
                    DevError::Lock(LockError::acquisition(AcquireRefusal::Busy {
                        holder: None,
                    }))
                });
            }
        },
    };
    refuse_if_stopping(console)?;
    if let Some(guard) = held_at(path) {
        return Ok(Acquired::Held(guard));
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
    //
    // A script check is refused here too, before the lock file is opened: one
    // that may not write can't open it, and the I/O error would not say why.
    refuse_marked_descendant()?;

    // Never restart on a later acquisition from inside a command.
    static ADMITTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let initial = !ADMITTED.swap(true, std::sync::atomic::Ordering::Relaxed);
    let layout = LockLayout::at(path);
    let (mut flocked, directory) = Flocked::open(console, &layout)?;
    let queue = directory.fd_path().join(layout.queue_name());
    let records = &flocked.records.paths;
    let identity = identity_of(ctx);
    let waited = match wait {
        FlockWait::Block => {
            let inherited = crate::hold::inherited_capability_hash();
            let waited = wait_for_flock(
                console,
                &mut flocked.flock,
                inherited.as_ref(),
                &queue,
                records,
                &waiter_record(ctx, &identity),
                super::queue_first(ctx.command),
            )?;
            match waited {
                Waited::Admitted(ticket, did_wait) => {
                    flocked.ticket = Some(ticket);
                    did_wait
                }
                Waited::Delivered(verdict) => return Ok(Acquired::Delivered(verdict)),
            }
        }
        #[cfg(test)]
        FlockWait::NonBlocking => {
            try_flock(flocked.flock.file().as_raw_fd(), &queue, records)?;
            false
        }
    };
    // A stop accepted while this thread waited on the flock.
    refuse_if_stopping(console)?;
    if initial
        && waited
        && let Some(exe) = crate::restart::candidate()
        && flocked
            .ticket
            .as_ref()
            .is_some_and(|ticket| ticket.retire_for_restart().is_ok())
        && let Some(ticket) = flocked.ticket.take()
    {
        // Admission has already retired the place. Release the flock and
        // journal it before exec. No service, log, enlistment or tree yet.
        drop(flocked);
        drop(pending);
        crate::shutdown::check_stop()?;
        crate::restart::attempt(&exe, ticket, ctx.command == crate::cli::CommandId::Lock);
        crate::shutdown::check_stop()?;
        return acquire_or_share(console, path, ctx, effects, wait);
    }
    // Each transition consumes its predecessor. Their order therefore stays
    // visible here and cannot be rearranged without changing the types.
    let draining = flocked.publish_draining(console, identity, effects.service)?;
    let drained = draining.drain(console, ctx, &layout, &directory, effects.drain)?;
    let authorized = drained.authorize(console, effects.tree, effects.mint_capability, ctx)?;
    let guard = authorized.into_live(console, effects.cgroup, effects.maintenance);
    // Hooks can consult or re-enter the now-registered hold.
    drop(pending);
    if let Some(service) = &guard.inner.service {
        service.sweep_leftovers();
    }
    (effects.after_fresh_hold)(console, ctx.build_root, &guard)?;
    refuse_if_stopping(console)?;
    if waited {
        // Keep the fixed wording that confirms exclusion for the command.
        console.own_lock_msg(
            "acquired - you now hold the global brokkr lock for the duration of this command",
        );
    }
    Ok(Acquired::Held(guard))
}

fn waiter_record(ctx: &LockContext<'_>, identity: &Identity) -> WaiterRecord {
    WaiterRecord {
        identity: identity.clone(),
        joined_ms: now_ms(),
        share: ctx.share.map(|run| run.share().clone()),
    }
}

/// Refuse a fresh hold to a process an ancestor marked as one that must not
/// take it.
fn refuse_marked_descendant() -> Result<(), DevError> {
    if crate::process::early::active() {
        return Err(crate::process::early::refuse("taking the lock"));
    }
    let refusal = if crate::hold::inside_admitted_compilation() {
        AcquireRefusal::InsideCompilation {
            marker: brokkr_child_env::LEASE_MARKER_ENV,
        }
    } else if crate::hold::inside_script_check() {
        AcquireRefusal::InsideScriptCheck
    } else if crate::hold::inside_lock_run() {
        AcquireRefusal::InsideLockRun
    } else {
        return Ok(());
    };
    Err(DevError::Lock(LockError::acquisition(refusal)))
}

/// A fresh exclusive flock before the draining record is published.
struct Flocked {
    // Retire the service, then invalidate the records and close the flock.
    service: Option<crate::lock_service::Service>,
    records: RecordWriter,
    flock: GlobalFlock,
    path: PathBuf,
    ticket: Option<super::queue::Ticket>,
}

impl Flocked {
    fn open(
        console: &ConsoleSession,
        layout: &LockLayout,
    ) -> Result<(Self, Arc<PrivateDir>), DevError> {
        let path = layout.lock_path();
        let open_error = |source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::LockFileOpen {
                path: path.to_owned(),
                source,
            }))
        };
        let directory = Arc::new(layout.directory(true).map_err(open_error)?);
        let fd = layout.lock(&directory, true).map_err(open_error)?;
        let records = Arc::new(RecordPaths::new(layout, Arc::clone(&directory)));
        let acq_id = crate::lock_service::mint_id().ok_or_else(|| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::Entropy {
                purpose: EntropyPurpose::AcquisitionId,
            }))
        })?;
        Ok((
            Self {
                records: RecordWriter::new(records),
                flock: GlobalFlock::new(
                    console,
                    fd,
                    acq_id,
                    Journal::new(layout, Arc::clone(&directory)),
                ),
                service: None,
                path: path.to_owned(),
                ticket: None,
            },
            directory,
        ))
    }

    fn publish_draining(
        mut self,
        console: &ConsoleSession,
        identity: Identity,
        start: ServiceStart,
    ) -> Result<Draining, DevError> {
        let metadata_error = |source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::MetadataPublish {
                stage: MetadataStage::Draining,
                source,
            }))
        };
        // The empty line stops new foreign compiles while the compile lease
        // drains; the guard reads it under its shared lease.
        brokkr_lock::auth::write(self.flock.file(), None).map_err(metadata_error)?;
        let acq_id = self.flock.id().clone();
        self.service = start(console, &acq_id, &identity, &self.records.paths)?;
        let state = LockState {
            identity: Arc::new(identity),
            acq_id,
            acquired_ms: self.flock.acquired_ms(),
            auth: None,
            draining: true,
            children: Vec::new(),
            progress: None,
        };
        self.records.publish_owner(&state).map_err(metadata_error)?;
        Ok(Draining {
            flocked: self,
            state,
        })
    }
}

/// The holder can answer a stop. Before claiming its queue place, kill
/// can still win the cancel race by renaming the waiter's record.
struct Draining {
    flocked: Flocked,
    state: LockState,
}

impl Draining {
    fn drain(
        mut self,
        console: &ConsoleSession,
        ctx: &LockContext<'_>,
        layout: &LockLayout,
        directory: &PrivateDir,
        drain: Drain,
    ) -> Result<Drained, DevError> {
        if let Some(ticket) = self.flocked.ticket.take() {
            match ticket.claim() {
                // Before anything of the tree is read, so whoever is
                // enlisted here queued before this run saw the tree.
                Ok(true) => {
                    if let Some(run) = ctx.share {
                        run.enlist(console, ticket.dir());
                    }
                }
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
        }
        refuse_if_stopping(console)?;
        if let Some(log) = ctx.run_log {
            log.activate(super::HoldAuthority::new());
        }
        let compile_lease = drain(console, layout, directory)?;
        Ok(Drained {
            compile_lease,
            flocked: self.flocked,
            state: self.state,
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
        let metadata_error = |source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::MetadataPublish {
                stage: MetadataStage::Capability,
                source,
            }))
        };
        self.flocked
            .records
            .publish_owner(&self.state)
            .map_err(metadata_error)?;
        // Publishing the live hash requires the exclusive compile lease.
        brokkr_lock::auth::write(self.flocked.flock.file(), self.state.auth.as_ref())
            .map_err(metadata_error)?;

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
            records,
            flock,
            service,
            path,
            ticket: _,
        } = self.flocked;
        let tree = self.tree;
        let observed = service.as_ref().map(crate::lock_service::Service::observed);
        // Enter before anything spawns, so every child starts in the group.
        let cgroup = service
            .as_ref()
            .and_then(|_| enter_cgroup(console, &self.state.acq_id))
            .map(|(hold, view)| {
                if let Some(observed) = &observed {
                    observed.set_cgroup(view);
                }
                hold
            });
        let capability = self.nonce.map(crate::hold::Capability::new);
        let inner = Arc::new(LockInner {
            console: console.clone(),
            records: Mutex::new(records),
            flock,
            service,
            path,
            state: Mutex::new(self.state),
            tree,
            capability,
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

brokkr_policy::declare! {
    pub(crate) HOLD_PROTOCOL_POLICIES in "src/lock/hold_protocol.rs" {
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
        /// lease through exec too (`src/bin/rustc_guard/main.rs`, `Decision::Idle`), so any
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

/// Take the exclusive flock, waiting for the current holder if there is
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
/// A holder may still be publishing its address on the first attempt.
/// Polling gives a descendant another chance to recognize its ancestor. Each round retries the
/// flock, then re-reads the holder; acquisition wins over whatever stale record
/// is on disk (a dead ancestor's flock is gone with it - the descriptor is
/// close-on-exec). A shutdown requested while waiting ends the wait.
///
/// # The queue
///
/// The acquirer joins the lock queue in `queue` with `waiter` before its
/// first attempt, so every waiter is one `brokkr kill` can
/// see and cancel, and admission follows the queue's order
/// (`super::queue`, Admission order): the exclusive try runs only on this
/// waiter's turn. A join that fails refuses: no waiter waits unrecorded. Each
/// round checks for a cancel, a stop and a holder that is this process's
/// ancestor, independent of whose turn it is, then refreshes the heartbeat.
/// On winning the flock the ticket is returned, unclaimed, for the caller to
/// claim once its holder record is published, with whether this acquisition
/// had to wait: the wait line and the fixed acquired line are printed only
/// for one that did.
///
/// # Shared runs
///
/// A waiter that can share looks each round for the result of an identical
/// command that ran for it, and takes it by claiming its record. Should it win
/// the flock with a result still unread, it gives the flock back and reads it
/// in the next round.
pub(super) fn wait_for_flock(
    console: &ConsoleSession,
    flock: &mut GlobalFlock,
    inherited: Option<&AuthHash>,
    queue: &Path,
    records: &RecordPaths,
    waiter: &WaiterRecord,
    first: bool,
) -> Result<Waited, DevError> {
    // Before the join: an identical command can run for this one as soon as its
    // place is published. A first-try win still counts as no wait.
    let joined = std::time::Instant::now();
    let retired = crate::restart::joining();
    let continuing = retired.is_some();
    let mut ticket =
        super::queue::Ticket::join(console, queue, flock.id(), waiter, first || continuing)
            .map_err(|source| {
                if crate::shutdown::should_unwind() {
                    DevError::Interrupted
                } else {
                    DevError::Lock(LockError::acquisition(AcquireRefusal::QueueJoin { source }))
                }
            })?;
    flock.queued(waiter);
    if let Some(old) = retired {
        if !old.claim().map_err(|source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::QueueClaim {
                source,
            }))
        })? {
            announce_cancelled(console);
            return Err(DevError::Interrupted);
        }
        crate::shutdown::check_stop()?;
    }
    let mut inbox = waiter.share.clone().map(|share| ticket.inbox(share));
    // History counts queue contention through admission or cancellation.
    let mut wait_clock = WaitClock {
        joined,
        waited: continuing,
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
        if let Some(verdict) = inbox.as_mut().and_then(|inbox| inbox.verdict(console)) {
            let claimed = ticket.claim().map_err(|source| {
                DevError::Lock(LockError::acquisition(AcquireRefusal::QueueClaim {
                    source,
                }))
            })?;
            if claimed {
                // Another command's run is a wait, however late it was noticed.
                *waited = true;
                return Ok(Waited::Delivered(verdict));
            }
            announce_cancelled(console);
            return Err(DevError::Interrupted);
        }
        if let Some(mine) = inherited
            && let Some(info) = ancestor_holder(flock.file().as_raw_fd(), records, mine)
        {
            return Err(DevError::Lock(LockError::acquisition(nested_refusal(
                &info,
            ))));
        }
        ticket.heartbeat().map_err(|source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::QueueAdmit {
                source,
            }))
        })?;
        // This is acquisition, not observation: it must establish exclusive
        // ownership. The shared probe used by status and the rustc guard would
        // allow two brokkr commands to proceed together.
        let admitted = ticket.admit(&mut || {
            flock.try_take(|| inbox.as_ref().is_some_and(super::share::Inbox::has_news))
        });
        // Also when the admission failed after the try won.
        flock.record_win(waiter);
        let admitted = admitted.map_err(|source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::QueueAdmit {
                source,
            }))
        })?;
        if admitted {
            return Ok(Waited::Admitted(ticket, *waited));
        }
        if !*waited {
            *waited = true;
            // Keep the fixed wording. `brokkr lock` samples the holder and
            // shows how busy it is.
            console.lock_msg("waiting for the brokkr lock ...");
            if let Some(hint) = records.read().as_ref().and_then(same_agent_hint) {
                console.lock_msg(&hint);
            }
        }
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// How [`wait_for_flock`] ended.
pub(super) enum Waited {
    /// The flock is won: the unclaimed ticket, and whether it had to wait.
    Admitted(super::queue::Ticket, bool),
    /// The record is claimed and the flock is not held.
    Delivered(super::share::Verdict),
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
pub(super) fn exclusive_try(fd: RawFd) -> std::io::Result<bool> {
    // SAFETY: the acquisition owns fd. An interrupt is a missed poll.
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EWOULDBLOCK | libc::EINTR) => Ok(false),
        _ => Err(error),
    }
}

/// The live holder's record when it publishes `mine`, the hash this process
/// inherited: a holder this process descends from. Liveness is a shared
/// probe through a descriptor of its own, since a record alone can be a dead
/// holder's residue; any failure to establish it is "no", and the next round
/// looks again.
fn ancestor_holder(fd: RawFd, records: &RecordPaths, mine: &AuthHash) -> Option<LockInfo> {
    let probe = std::fs::File::open(format!("/proc/self/fd/{fd}")).ok()?;
    if brokkr_lock::probe::try_shared(std::os::fd::AsFd::as_fd(&probe)).ok()? {
        return None;
    }
    records
        .read()
        .filter(|info| info.auth.as_ref() == Some(mine))
}

/// Say why a waiter is giving up: the exit status alone (130) does not tell an
/// agent that never read the wait line that a kill cancelled it.
fn announce_cancelled(console: &ConsoleSession) {
    console.lock_msg(
        "cancelled by `brokkr kill` while waiting for the brokkr lock; this command did not run",
    );
}

/// One exclusive flock attempt that does not wait, and does not pass a
/// waiter that holds a live place in the queue (`super::queue`, Admission
/// order). A held lock is the typed busy refusal, naming the holder's command
/// when its record can be read; a waiter ahead, or admission busy, is
/// [`AcquireRefusal::QueueBusy`]. Without a queue directory nobody can be
/// waiting, so the try is plain.
#[cfg(test)]
fn try_flock(fd: RawFd, queue: &Path, records: &RecordPaths) -> Result<(), DevError> {
    let mut try_lock = || exclusive_try(fd);
    let outcome = super::queue::admit_nonblocking(queue, &mut try_lock);
    match outcome {
        Ok(Some(true)) => Ok(()),
        Ok(Some(false)) => {
            let holder = records.read().map(|info| info.identity.command);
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
        command: holder.identity.command.clone(),
    }
}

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
/// (see `src/bin/rustc_guard/main.rs`) and is outside the proof.
///
/// # Why it can fail
///
/// A lease lives as long as *any* process retains the open file description,
/// which a detached helper can extend without bound while carrying a name no
/// cargo-family scan will ever match. So this cannot be written as a wait that
/// must eventually succeed: the budget expiring is a real outcome, and the
/// caller must release `brokkr.lock` and refuse to proceed rather than
/// measuring alongside a compiler it failed to clear.
fn drain_compile_leases(
    console: &ConsoleSession,
    layout: &LockLayout,
    directory: &PrivateDir,
) -> Result<OwnedFd, DevError> {
    let start = Instant::now();
    let deadline = start + DRAIN_BUDGET;
    let reap_at = start + DRAIN_REAP_AFTER;
    let path = layout.compile_path();
    let opened = layout.compile(directory);
    // Linux filesystem and procfs syscalls have no per-call deadline.
    // Reap under this acquisition so a worker cannot signal after handoff.
    check_drain_deadline(deadline)?;
    let owned = OwnedFd::from(opened.map_err(|source| {
        DevError::Lock(LockError::acquisition(AcquireRefusal::CompileLeaseOpen {
            path: path.clone(),
            source,
        }))
    })?);
    wait_for_compile_lease(
        &path,
        deadline,
        reap_at,
        || exclusive_try(owned.as_raw_fd()),
        || crate::stray::reap_for_drain(console, owned.as_raw_fd(), deadline),
    )?;
    Ok(owned)
}

fn check_drain_deadline(deadline: Instant) -> Result<(), DevError> {
    if crate::shutdown::should_unwind() {
        Err(DevError::Interrupted)
    } else if Instant::now() >= deadline {
        Err(DevError::Lock(LockError::acquisition(
            AcquireRefusal::DrainTimeout {
                waited: DRAIN_BUDGET,
            },
        )))
    } else {
        Ok(())
    }
}

fn wait_for_compile_lease(
    path: &Path,
    deadline: Instant,
    reap_at: Instant,
    mut probe: impl FnMut() -> std::io::Result<bool>,
    reap: impl FnOnce(),
) -> Result<(), DevError> {
    let mut reap = Some(reap);
    loop {
        check_drain_deadline(deadline)?;
        let outcome = probe();
        check_drain_deadline(deadline)?;
        if outcome.map_err(|source| {
            DevError::Lock(LockError::acquisition(AcquireRefusal::CompileLeaseFlock {
                path: path.to_owned(),
                source,
            }))
        })? {
            return Ok(());
        }
        if Instant::now() >= reap_at
            && let Some(reap) = reap.take()
        {
            reap();
            continue;
        }
        let next = if reap.is_some() {
            reap_at.min(deadline)
        } else {
            deadline
        };
        std::thread::sleep(DRAIN_POLL.min(next.saturating_duration_since(Instant::now())));
    }
}

fn identity_of(ctx: &LockContext<'_>) -> Identity {
    Identity::capture(
        Scope::new(ctx.project, ctx.project_root.as_path()),
        ctx.command.spec().name.to_owned(),
        current_invocation_args(),
    )
}

/// This invocation's arguments (argv minus `argv[0]`), shell-quoted for
/// display. Only the public CLI takes the lock, and its argv is UTF-8.
fn current_invocation_args() -> String {
    crate::startup::cli_argv()
        .unwrap_or_default()
        .iter()
        .skip(1)
        .map(|arg| shell_quote(arg.as_ref()))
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
    fn reaping_cannot_restart_the_drain_deadline() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let deadline = start + Duration::from_millis(100);
        let attempts = std::cell::Cell::new(0);
        let result = super::wait_for_compile_lease(
            std::path::Path::new("compile.lock"),
            deadline,
            start,
            || {
                attempts.set(attempts.get() + 1);
                Ok(false)
            },
            || std::thread::sleep(deadline.saturating_duration_since(Instant::now())),
        );
        assert!(matches!(
            result,
            Err(super::DevError::Lock(super::LockError::Acquisition(
                super::AcquireRefusal::DrainTimeout { .. }
            )))
        ));
        assert_eq!(attempts.get(), 1);
    }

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
