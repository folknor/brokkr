//! The supervised group leader: the one handle every group signal and every
//! reap of a test run's leader goes through.
//!
//! A numeric `kill(-pgid)` sent after the runner reaped the leader can land on
//! an unrelated group that reused the number. `pidfd_send_signal` with
//! `PIDFD_SIGNAL_PROCESS_GROUP` (Linux 6.9) signals the group of the pid object
//! the fd was opened on, so reaping cannot redirect it, and it needs no
//! userspace lock. On an older kernel the fallback is a numeric send under a
//! lifecycle mutex that every reap also takes: a numeric signal is sent only
//! while the leader is unreaped, and is skipped after.

use crate::output::ConsoleSession;

use std::io;
use std::os::fd::OwnedFd;
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::WaitFailure;
use crate::process::child_wait;

use crate::process::pidfd::{self, GroupDelivery, PidfdWait, ProcessGroup};

use super::evidence::{ProcDir, Root};

/// Supervised group leaders this process has spawned and not yet reaped. A
/// proxy for how many test groups brokkr had running: it counts an exited
/// leader still awaiting its reap, and misses a group whose members outlive
/// the leader's reap.
static UNREAPED_LEADERS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn unreaped_leaders() -> usize {
    UNREAPED_LEADERS.load(Ordering::Relaxed)
}

/// How one group signal attempt ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SignalOutcome {
    /// The kernel accepted the signal for the group.
    Sent,
    /// The group no longer exists.
    Gone,
    /// Nothing was sent, because the leader was gone: the numeric fallback
    /// found it reaped, or the watchdog reached its verdict after the waiter
    /// had seen the exit.
    SkippedReaped,
    Failed(String),
}

impl SignalOutcome {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Sent => "sent".into(),
            Self::Gone => "the group was already gone".into(),
            Self::SkippedReaped => {
                "not sent: the leader had already exited, which leaves no safe target".into()
            }
            Self::Failed(e) => format!("failed: {e}"),
        }
    }
}

pub(crate) struct LeaderHandle {
    pgid: u32,
    /// The leader's `/proc` directory, opened at spawn while it is an
    /// unreaped child: the root every evidence walk reads through, so a
    /// reused pid is never read as the leader. Opening it takes no lock of
    /// the target's. `None` when the open failed.
    dir: Option<Arc<ProcDir>>,
    pidfd: Option<Arc<OwnedFd>>,
    /// A failed poll disables exit waits through the pidfd. Group signalling
    /// can still use it.
    poll_failed: AtomicBool,
    kill_at: Mutex<Option<Instant>>,
    /// Whether the leader has been reaped. Taken by the numeric signal path and
    /// by every reap; never by the group-pidfd path.
    reaped: Mutex<bool>,
    numeric: Arc<crate::shutdown::NumericDelivery>,
}

impl LeaderHandle {
    /// Take ownership of a freshly spawned, unreaped group leader. The pidfd
    /// is opened here, before any reap, so it names this process.
    #[cfg(test)]
    pub(crate) fn new(child: &Child) -> Self {
        let pgid = child.id();
        Self::with_pidfd(
            pgid,
            pidfd::open_own(pgid).ok().map(Arc::new),
            Arc::default(),
        )
    }

    pub(super) fn register(
        console: &ConsoleSession,
        child: &Child,
    ) -> (Self, crate::shutdown::GroupReaper) {
        let pgid = child.id();
        let pidfd = pidfd::open_own(pgid).ok().map(Arc::new);
        let reaper =
            crate::shutdown::GroupReaper::register(console, pgid, pidfd.as_ref().map(Arc::clone));
        let leader = Self::with_pidfd(pgid, pidfd, reaper.numeric());
        (leader, reaper)
    }

    fn with_pidfd(
        pgid: u32,
        pidfd: Option<Arc<OwnedFd>>,
        numeric: Arc<crate::shutdown::NumericDelivery>,
    ) -> Self {
        UNREAPED_LEADERS.fetch_add(1, Ordering::Relaxed);
        Self {
            pgid,
            dir: ProcDir::open_local(pgid, crate::process::procfs_is_own_namespace()).map(Arc::new),
            pidfd,
            poll_failed: AtomicBool::new(false),
            kill_at: Mutex::new(None),
            numeric,
            reaped: Mutex::new(false),
        }
    }

    pub(crate) fn dir(&self) -> Option<&Arc<ProcDir>> {
        self.dir.as_ref()
    }

    /// The leader as a report candidate. No start time: its rows come
    /// through [`Self::dir`], so they are this process's by construction.
    pub(crate) fn root(&self) -> Root {
        Root {
            pid: self.pgid,
            start: None,
        }
    }

    pub(crate) fn pgid(&self) -> u32 {
        self.pgid
    }

    /// Record the first kill attempt, whether or not delivery succeeds. The
    /// thread owning Child uses that instant even when the watchdog sent it.
    pub(super) fn kill(&self, console: &ConsoleSession) -> SignalOutcome {
        self.kill_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(Instant::now);
        let group = self.signal_group(libc::SIGKILL);
        if matches!(group, SignalOutcome::Failed(_) | SignalOutcome::Gone) {
            let reaped = self
                .reaped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*reaped {
                let result = crate::process::signal_pid(self.pgid, libc::SIGKILL);
                drop(reaped);
                child_wait::report_signal(console, "PID", self.pgid, libc::SIGKILL, result);
            }
        }
        if let SignalOutcome::Failed(error) = &group {
            console.warn(&format!(
                "could not send SIGKILL to test process group {}: {error}",
                self.pgid
            ));
        }
        group
    }

    fn kill_at(&self) -> Option<Instant> {
        *self
            .kill_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn reap_wait(&self, otherwise: Duration) -> Result<Duration, WaitFailure> {
        self.kill_at()
            .map_or(Ok(otherwise), |at| child_wait::reap_wait(self.pgid, at))
    }

    pub(crate) fn signal_group(&self, signal: libc::c_int) -> SignalOutcome {
        let Some(group) = ProcessGroup::new(self.pgid) else {
            return SignalOutcome::Failed("invalid process group ID".into());
        };
        if let Some(fd) = &self.pidfd {
            match pidfd::signal_group(fd, signal) {
                Ok(GroupDelivery::Sent) => return SignalOutcome::Sent,
                Ok(GroupDelivery::Gone) => return SignalOutcome::Gone,
                Ok(GroupDelivery::Unavailable) | Err(_) => {}
            }
        }
        let reaped = self
            .reaped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return SignalOutcome::SkippedReaped;
        }
        match group.signal_numeric(signal) {
            Ok(true) => SignalOutcome::Sent,
            Ok(false) => SignalOutcome::Gone,
            Err(e) => SignalOutcome::Failed(e.to_string()),
        }
    }

    /// A wait failure leaves no safe numeric fallback. The caller must have
    /// observed this child through a successful wait since opening the fd.
    pub(super) fn signal_group_after_wait_error(&self, console: &ConsoleSession) {
        child_wait::kill_reaped_group(console, self.pgid, self.pidfd.as_deref());
    }

    /// A nonblocking reap, under the lifecycle lock so the numeric fallback
    /// never signals a reaped leader's number.
    pub(crate) fn try_reap(&self, child: &mut Child) -> io::Result<Option<ExitStatus>> {
        let mut reaped = self
            .reaped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return Err(io::Error::other("leader already reaped"));
        }
        // Keep handler coverage throughout execution. If waitid is
        // filtered, protect each try_wait directly, including empty polls.
        if matches!(child_wait::leader_exited(self.pgid), Ok(false)) {
            return Ok(None);
        }
        self.numeric.close();
        let status = child.try_wait();
        if status.as_ref().is_ok_and(Option::is_some)
            || status
                .as_ref()
                .is_err_and(|error| error.raw_os_error() == Some(libc::ECHILD))
        {
            // ECHILD also releases ownership of the numeric group. Publish
            // that before unlocking so a watchdog cannot use it as a fallback.
            *reaped = true;
            UNREAPED_LEADERS.fetch_sub(1, Ordering::Relaxed);
        } else if self.numeric.reopen()
            && let Some(group) = ProcessGroup::new(self.pgid)
        {
            // A stop arrived while delivery was closed. The leader is still
            // unreaped, so its number is ours to signal. The handler has no
            // way to report a failed send either.
            group.signal_numeric(libc::SIGKILL).ok();
        }
        status
    }

    pub(super) fn kill_and_reap(
        &self,
        console: &ConsoleSession,
        child: &mut Child,
    ) -> Result<ExitStatus, WaitFailure> {
        self.kill(console);
        child_wait::reap_after_kill(
            self.pgid,
            self.kill_at().unwrap_or_else(Instant::now),
            || self.try_reap(child),
            |wait| self.wait_exit(console, wait),
        )
    }

    /// Wait up to `wait` for the leader to exit, without reaping it.
    pub(crate) fn wait_exit(&self, console: &ConsoleSession, wait: Duration) {
        if let Some(fd) = &self.pidfd
            && !self.poll_failed.load(Ordering::Relaxed)
        {
            match pidfd::wait(fd, wait) {
                // On interruption the caller checks its stop flags and reaps again.
                PidfdWait::Exited | PidfdWait::TimedOut | PidfdWait::Interrupted => return,
                PidfdWait::Failed(error) => {
                    if !self.poll_failed.swap(true, Ordering::Relaxed) {
                        console.detail(&format!(
                            "cannot poll test leader PID {}: {error}. Using timed waits.",
                            self.pgid
                        ));
                    }
                }
            }
        }
        std::thread::sleep(wait);
    }
}

impl Drop for LeaderHandle {
    fn drop(&mut self) {
        let reaped = self
            .reaped
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*reaped {
            UNREAPED_LEADERS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn failed_pidfd_poll_switches_to_timed_waits() -> io::Result<()> {
        let console = &crate::output::ConsoleSession::new();
        let (reader, writer) = io::pipe()?;
        drop(reader);
        // Linux reports POLLERR on the writer once all readers are closed.
        let leader = LeaderHandle {
            pgid: 0,
            dir: None,
            pidfd: Some(Arc::new(writer.into())),
            poll_failed: AtomicBool::new(false),
            kill_at: Mutex::new(None),
            numeric: Arc::default(),
            reaped: Mutex::new(true), // There is no child to count or reap.
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !leader.poll_failed.load(Ordering::Relaxed) {
            // A concurrent fork can briefly inherit the reader before exec.
            assert!(Instant::now() < deadline, "pipe never reported POLLERR");
            leader.wait_exit(console, Duration::from_millis(1));
        }
        let started = Instant::now();
        let interval = Duration::from_millis(5);
        leader.wait_exit(console, interval);
        assert!(started.elapsed() >= interval);
        Ok(())
    }
}
