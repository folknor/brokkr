//! The supervised leader of a test run's process group: what the test runner
//! adds to the shared child owner (`crate::process::owned_child`).
//!
//! [`TestLeader`] is the runner's own hold on the child, with the group's
//! shutdown registration. [`LeaderHandle`] is what the watchdog has: the
//! group's signals and the leader's pinned procfs directory.

use crate::output::ConsoleSession;

use std::ops::{Deref, DerefMut};
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::process::owned_child::{ChildHandle, OwnedChild, SignalOutcome};
use crate::shutdown::{ChildIsolation, GroupReaper, SigtermGuard};

use super::evidence::{ProcDir, Root};

/// Supervised group leaders this process has spawned and is not done with. A
/// proxy for how many test groups brokkr had running: it counts an exited
/// leader still awaiting its reap, and misses a group whose members outlive
/// the leader's reap.
static UNREAPED_LEADERS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn unreaped_leaders() -> usize {
    UNREAPED_LEADERS.load(Ordering::Relaxed)
}

/// Counts one leader for as long as its owner lives. Not tied to the handle,
/// which the watchdog can keep past the reap.
struct Counted;

impl Counted {
    fn new() -> Self {
        UNREAPED_LEADERS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        UNREAPED_LEADERS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The spawning thread's hold on a test group. Fields drop in order, so an
/// unwind kills and reaps the child while the group is still registered.
pub(super) struct TestLeader {
    child: OwnedChild,
    handle: Arc<LeaderHandle>,
    _registration: GroupReaper,
    _counted: Counted,
}

impl TestLeader {
    /// Take a freshly spawned, unreaped group leader. The group is registered
    /// before anything else is opened for it.
    pub(super) fn register(
        console: &ConsoleSession,
        child: Child,
        signals: &SigtermGuard,
        start: Instant,
    ) -> Self {
        let isolation = ChildIsolation::ProcessGroup(signals);
        let child = OwnedChild::adopt(console, child, "test leader", isolation, start);
        let registration = GroupReaper::register(console, Arc::clone(child.handle()));
        Self {
            handle: Arc::new(LeaderHandle::new(Arc::clone(child.handle()))),
            child,
            _registration: registration,
            _counted: Counted::new(),
        }
    }

    pub(super) fn handle(&self) -> &Arc<LeaderHandle> {
        &self.handle
    }
}

impl Deref for TestLeader {
    type Target = OwnedChild;

    fn deref(&self) -> &OwnedChild {
        &self.child
    }
}

impl DerefMut for TestLeader {
    fn deref_mut(&mut self) -> &mut OwnedChild {
        &mut self.child
    }
}

pub(crate) struct LeaderHandle {
    process: Arc<ChildHandle>,
    /// The leader's `/proc` directory, opened at spawn while it is an
    /// unreaped child: the root every evidence walk reads through, so a
    /// reused pid is never read as the leader. Opening it takes no lock of
    /// the target's. `None` when the open failed.
    dir: Option<Arc<ProcDir>>,
}

impl LeaderHandle {
    pub(super) fn new(process: Arc<ChildHandle>) -> Self {
        let local = crate::process::procfs_is_own_namespace();
        Self {
            dir: ProcDir::open_local(process.pid(), local).map(Arc::new),
            process,
        }
    }

    /// A watchdog's view of a group leader whose `Child` the test keeps.
    #[cfg(test)]
    pub(super) fn of(child: &Child) -> Arc<Self> {
        Arc::new(Self::new(Arc::new(ChildHandle::of_group(child.id()))))
    }

    pub(crate) fn dir(&self) -> Option<&Arc<ProcDir>> {
        self.dir.as_ref()
    }

    /// The leader as a report candidate. No start time: its rows come
    /// through [`Self::dir`], so they are this process's by construction.
    pub(crate) fn root(&self) -> Root {
        Root {
            pid: self.pgid(),
            start: None,
        }
    }

    pub(crate) fn pgid(&self) -> u32 {
        self.process.pid()
    }

    pub(super) fn kill(&self, console: &ConsoleSession) -> SignalOutcome {
        self.process.kill(console)
    }

    pub(super) fn signal_group(&self, signal: libc::c_int) -> SignalOutcome {
        self.process.signal(signal)
    }
}
