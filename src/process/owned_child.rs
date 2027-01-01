//! The one owner of a spawned child, under both supervisors: the shared one
//! in `output::child` and the test runner's.
//!
//! [`OwnedChild`] holds the `Child` and is its only reaper. It observes the
//! exit, takes the status, recovers from a failed wait and bounds the wait
//! after a kill. [`ChildHandle`] is what other threads and the shutdown
//! handler may do to the same child: signal it. Every signal and the clock of
//! the first kill go through it. When to stop a child, how long to let it
//! wind down and what its ending means stay with each supervisor.
//!
//! These facts are kept apart, since each can hold without the others:
//!
//! - The process has exited. The first observation fixes both clocks.
//! - Its status can be taken. A tracer can hold it back after the exit.
//! - Its status was taken. From then on its number may name another process,
//!   so no numeric signal is sent. The leader's pidfd still names its group
//!   (`PIDFD_SIGNAL_PROCESS_GROUP`, Linux 6.9).

use std::io;
use std::os::fd::OwnedFd;
use std::process::{Child, ChildStderr, ChildStdout, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::boot_clock::RunEnd;
use crate::error::WaitFailure;
use crate::output::ConsoleSession;
use crate::shutdown::ChildIsolation;

use super::child_wait::{self, REAP_GRACE, REAP_POLL};
use super::pidfd::{self, GroupDelivery, PidfdWait, ProcessGroup};

/// How one signal attempt ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SignalOutcome {
    /// The kernel accepted the signal.
    Sent,
    /// The target no longer exists.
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

    fn of(result: io::Result<bool>) -> Self {
        match result {
            Ok(true) => Self::Sent,
            Ok(false) => Self::Gone,
            Err(e) => Self::Failed(e.to_string()),
        }
    }

    fn warn_failure(&self, console: &ConsoleSession, target: &str, pid: u32, signal: libc::c_int) {
        if let Self::Failed(error) = self {
            console.warn(&format!(
                "could not send signal {signal} to {target} {pid}: {error}"
            ));
        }
    }
}

/// When the child was first sent SIGKILL, on the monotonic clock. A signal
/// handler can publish it, so it is one atomic word and not an `Instant`.
struct FirstKill(AtomicU64);

impl FirstKill {
    const NONE: u64 = u64::MAX;
    /// A kill whose time could not be read. It counts as long past, so it
    /// never earns the reap a fresh allowance.
    const UNTIMED: u64 = 0;

    const fn new() -> Self {
        Self(AtomicU64::new(Self::NONE))
    }

    /// Async-signal-safe. The earliest time wins, whatever order concurrent
    /// senders publish in.
    fn publish(&self, at: Option<u64>) {
        self.0
            .fetch_min(at.unwrap_or(Self::UNTIMED), Ordering::SeqCst);
    }

    /// What is left of the reap allowance, `None` before any kill.
    fn allowance(&self, now: Option<u64>) -> Option<Duration> {
        match (self.0.load(Ordering::SeqCst), now) {
            (Self::NONE, _) => None,
            (Self::UNTIMED, _) | (_, None) => Some(Duration::ZERO),
            (at, Some(now)) => {
                Some(REAP_GRACE.saturating_sub(Duration::from_nanos(now.saturating_sub(at))))
            }
        }
    }
}

/// `CLOCK_MONOTONIC` in nanoseconds. Async-signal-safe.
pub(crate) fn monotonic_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) } != 0 {
        return None;
    }
    let secs = u64::try_from(ts.tv_sec).ok()?;
    let nanos = u64::try_from(ts.tv_nsec).ok()?;
    Some(secs.saturating_mul(1_000_000_000).saturating_add(nanos))
}

/// The gate on a signal handler's numeric sends. A handler must never wait
/// for the thread it interrupted, so the waiter closes admission and drains
/// earlier sends before releasing the number. If it then finds the leader
/// unreaped, it owes any send refused meanwhile. Once the leader is reaped a
/// refused send stays unsent: the number may name another group, as it would
/// for a signal arriving after the reap.
#[derive(Default)]
struct NumericGate {
    closed: AtomicBool,
    missed: AtomicBool,
    readers: AtomicUsize,
}

impl NumericGate {
    fn deliver(&self, send: impl FnOnce()) {
        self.readers.fetch_add(1, Ordering::SeqCst);
        if self.closed.load(Ordering::SeqCst) {
            self.missed.store(true, Ordering::SeqCst);
        } else {
            send();
        }
        self.readers.fetch_sub(1, Ordering::SeqCst);
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.drain();
    }

    /// Restore delivery, answering whether a handler was refused since the
    /// close. The caller must then send, while the number is still pinned.
    #[must_use]
    fn reopen(&self) -> bool {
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

/// Why a group could not be reached through its leader's pidfd.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unreached {
    NoPidfd,
    /// The kernel, or a syscall filter, has no group signal by pidfd.
    Unsupported,
    Refused(libc::c_int),
}

impl std::fmt::Display for Unreached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPidfd => f.write_str("this host gave no pidfd for its leader"),
            Self::Unsupported => f.write_str("this kernel cannot signal a group by pidfd"),
            Self::Refused(errno) => io::Error::from_raw_os_error(*errno).fmt(f),
        }
    }
}

/// Both SIGKILLs of one attempt.
struct KillReport {
    group: Option<SignalOutcome>,
    leader: SignalOutcome,
}

/// A spawned child as anything but its reaper may use it. The shutdown
/// registration shares it, so there is one account of what may be signalled.
pub(crate) struct ChildHandle {
    pid: u32,
    /// The group this child leads. `None` for a child in brokkr's own group,
    /// which must never get a group signal.
    group: Option<ProcessGroup>,
    /// Opened before any reap, so it names this process.
    pidfd: Option<OwnedFd>,
    /// Whether the status was taken. Every reap and every numeric signal
    /// outside the handler holds it.
    reaped: Mutex<bool>,
    numeric: NumericGate,
    first_kill: FirstKill,
}

impl ChildHandle {
    /// The caller holds `pid` unreaped, so the pidfd opens on that process.
    fn open(console: &ConsoleSession, pid: u32, label: &str, leads_group: bool) -> Self {
        #[cfg(test)]
        let opened = if fault::NO_PIDFD.get() {
            Err(io::Error::from_raw_os_error(libc::ENOSYS))
        } else {
            pidfd::open_own(pid)
        };
        #[cfg(not(test))]
        let opened = pidfd::open_own(pid);
        let pidfd = opened
            .inspect_err(|error| {
                console.detail(&format!(
                    "could not open a pidfd for {label} (PID {pid}): {error}"
                ));
            })
            .ok();
        Self::with_pidfd(pid, leads_group, pidfd)
    }

    fn with_pidfd(pid: u32, leads_group: bool, pidfd: Option<OwnedFd>) -> Self {
        Self {
            pid,
            group: leads_group.then(|| ProcessGroup::new(pid)).flatten(),
            pidfd,
            reaped: Mutex::new(false),
            numeric: NumericGate::default(),
            first_kill: FirstKill::new(),
        }
    }

    /// The handle of a group leader whose `Child` the test keeps.
    #[cfg(test)]
    pub(crate) fn of_group(pid: u32) -> Self {
        Self::with_pidfd(pid, true, pidfd::open_own(pid).ok())
    }

    /// A handle that names a group by number alone.
    #[cfg(test)]
    pub(crate) fn numbered(pid: u32) -> Self {
        Self::with_pidfd(pid, true, None)
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn leads_group(&self) -> bool {
        self.group.is_some()
    }

    fn lifecycle(&self) -> MutexGuard<'_, bool> {
        self.reaped.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Signal the child's group, or the child alone when it leads none.
    pub(crate) fn signal(&self, signal: libc::c_int) -> SignalOutcome {
        let Some(group) = self.group else {
            return self.signal_leader(signal);
        };
        self.note_kill(signal);
        if let Ok(sent) = self.group_by_pidfd(signal) {
            return SignalOutcome::of(Ok(sent));
        }
        let reaped = self.lifecycle();
        if *reaped {
            return SignalOutcome::SkippedReaped;
        }
        Self::group_by_number(group, signal, &reaped)
    }

    /// Signal the child itself, even when it leads a group.
    pub(crate) fn signal_leader(&self, signal: libc::c_int) -> SignalOutcome {
        self.note_kill(signal);
        let reaped = self.lifecycle();
        if *reaped {
            return SignalOutcome::SkippedReaped;
        }
        SignalOutcome::of(super::signal_pid(self.pid, signal))
    }

    /// [`Self::signal`], or [`Self::signal_leader`], warning when the kernel
    /// refused it.
    pub(crate) fn send(&self, console: &ConsoleSession, signal: libc::c_int, leader_only: bool) {
        let (sent, target) = if leader_only || self.group.is_none() {
            (self.signal_leader(signal), "PID")
        } else {
            (self.signal(signal), "process group")
        };
        sent.warn_failure(console, target, self.pid, signal);
    }

    /// SIGKILL the child and any group it leads, and say how the group's
    /// signal went (the child's own, when it leads none).
    pub(crate) fn kill(&self, console: &ConsoleSession) -> SignalOutcome {
        let report = self.kill_now();
        self.report_kill(console, &report);
        report.group.unwrap_or(report.leader)
    }

    /// Every SIGKILL starts the reap allowance, unless an earlier one did.
    fn note_kill(&self, signal: libc::c_int) {
        if signal == libc::SIGKILL {
            self.first_kill.publish(monotonic_ns());
        }
    }

    /// The leader gets its own signal too, in case it left the group or the
    /// group could not be reached.
    fn kill_now(&self) -> KillReport {
        KillReport {
            group: self.group.is_some().then(|| self.signal(libc::SIGKILL)),
            leader: self.signal_leader(libc::SIGKILL),
        }
    }

    fn report_kill(&self, console: &ConsoleSession, report: &KillReport) {
        if let Some(group) = &report.group {
            group.warn_failure(console, "process group", self.pid, libc::SIGKILL);
        }
        report
            .leader
            .warn_failure(console, "PID", self.pid, libc::SIGKILL);
    }

    /// SIGKILL the group from the shutdown handler: no lock, no allocation.
    pub(crate) fn kill_in_handler(&self) {
        let Some(group) = self.group else {
            return;
        };
        self.note_kill(libc::SIGKILL);
        if self.group_by_pidfd(libc::SIGKILL).is_err() {
            self.numeric.deliver(|| group.kill_numeric_in_handler());
        }
    }

    /// SIGKILL what is left of a group whose leader was already reaped. Its
    /// number can name another group by now, so only the pidfd reaches it.
    /// When the kill can't be confirmed, say so and leave the child's own
    /// ending alone: a signal refused before the reap warns and changes
    /// nothing either, and on a host that filters these syscalls no command
    /// could pass.
    fn kill_orphans(&self, console: &ConsoleSession) {
        if self.group.is_none() {
            return;
        }
        self.note_kill(libc::SIGKILL);
        // Sent, or nothing was left to receive it: dealt with either way.
        if let Err(why) = self.group_by_pidfd(libc::SIGKILL) {
            console.warn(&format!(
                "process group {} may have left processes running, brokkr could not kill it: \
                 {why}",
                self.pid
            ));
        }
    }

    /// Whether the group was there to receive the signal, or why the pidfd
    /// can't tell. Async-signal-safe.
    fn group_by_pidfd(&self, signal: libc::c_int) -> Result<bool, Unreached> {
        #[cfg(test)]
        if fault::NO_GROUP_PIDFD.get() {
            return Err(Unreached::Unsupported);
        }
        let fd = self.pidfd.as_ref().ok_or(Unreached::NoPidfd)?;
        match pidfd::signal_group(fd, signal) {
            Ok(GroupDelivery::Sent) => Ok(true),
            Ok(GroupDelivery::Gone) => Ok(false),
            Ok(GroupDelivery::Unavailable) => Err(Unreached::Unsupported),
            Err(errno) => Err(Unreached::Refused(errno)),
        }
    }

    /// The number names this group only while the leader is unreaped, which
    /// the held guard keeps true for the call.
    fn group_by_number(
        group: ProcessGroup,
        signal: libc::c_int,
        _unreaped: &MutexGuard<'_, bool>,
    ) -> SignalOutcome {
        SignalOutcome::of(group.signal_numeric(signal))
    }

    /// Run one nonblocking wait with the handler's numeric sends held off.
    /// A status or `ECHILD` ends ownership of the number for good, published
    /// before the lock is released. An empty wait gives the handler its sends
    /// back and makes good one that was refused meanwhile.
    fn wait_with(
        &self,
        wait: impl FnOnce() -> io::Result<Option<ExitStatus>>,
    ) -> io::Result<Option<ExitStatus>> {
        let mut reaped = self.lifecycle();
        if *reaped {
            return Err(io::Error::other("child already reaped"));
        }
        self.numeric.close();
        let waited = wait();
        let released = match &waited {
            Ok(status) => status.is_some(),
            Err(error) => error.raw_os_error() == Some(libc::ECHILD),
        };
        if released {
            *reaped = true;
        } else if self.numeric.reopen()
            && let Some(group) = self.group
        {
            // The handler has no way to report a failed send either.
            Self::group_by_number(group, libc::SIGKILL, &reaped);
        }
        waited
    }

    /// The number is no longer ours, whatever the later waits say.
    fn release(&self) {
        let mut reaped = self.lifecycle();
        self.numeric.close();
        *reaped = true;
    }

    fn reap_allowance(&self) -> Option<Duration> {
        self.first_kill.allowance(monotonic_ns())
    }
}

/// Where a child is, as its owner last saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Running,
    /// It has exited and its status is not known to be available: a tracer
    /// can hold it back, and a host that refuses `WNOWAIT` can't say.
    Exited,
    /// Its status can be taken, or was.
    Ended,
}

/// Why a status could not be taken.
enum Untaken {
    /// The reap allowance ran out.
    Late,
    Failed(io::Error),
}

pub(crate) struct OwnedChild {
    console: ConsoleSession,
    label: String,
    child: Child,
    handle: Arc<ChildHandle>,
    start: Instant,
    /// The first observation of the exit, never moved by a later one.
    exit: Option<RunEnd>,
    /// A poll that can't probe has answered `Exited` once.
    exit_reported: bool,
    status: Option<ExitStatus>,
    /// A wait since the pidfd was opened showed this child as ours, so the
    /// pidfd can't name a process that recycled the number.
    proven: bool,
    /// `WNOWAIT` doesn't work here: only a real wait can find the status.
    probe_refused: bool,
    /// A failed poll ends exit waits through the pidfd. Signals still use it.
    poll_failed: bool,
    /// Nothing is left to do for this child: its supervisor took the status,
    /// or an attempt to clean up after it has run its course. A status that
    /// only a poll took leaves the group's cleanup owed.
    settled: bool,
}

impl OwnedChild {
    /// Take ownership of a freshly spawned, unreaped child. `start` is what
    /// its elapsed time counts from.
    pub(crate) fn adopt(
        console: &ConsoleSession,
        child: Child,
        label: &str,
        isolation: ChildIsolation<'_>,
        start: Instant,
    ) -> Self {
        let handle = ChildHandle::open(console, child.id(), label, isolation.is_process_group());
        Self {
            console: console.clone(),
            label: label.to_owned(),
            child,
            handle: Arc::new(handle),
            start,
            exit: None,
            exit_reported: false,
            status: None,
            proven: false,
            probe_refused: false,
            poll_failed: false,
            settled: false,
        }
    }

    pub(crate) fn id(&self) -> u32 {
        self.handle.pid
    }

    pub(crate) fn handle(&self) -> &Arc<ChildHandle> {
        &self.handle
    }

    pub(crate) fn take_pipes(&mut self) -> (Option<ChildStdout>, Option<ChildStderr>) {
        (self.child.stdout.take(), self.child.stderr.take())
    }

    /// Look at the child without waiting. The status is left to be taken,
    /// except on a host with neither `WNOWAIT` nor a pidfd, where a real wait
    /// is the only way to see the exit. Where only `WNOWAIT` is refused, the
    /// first poll to find the exit takes nothing, so the group can still be
    /// signalled by number, and the next one takes the status.
    ///
    /// An error means the child was already cleaned up as far as possible: a
    /// failed wait, or a kill whose reap allowance ran out.
    pub(crate) fn poll(&mut self) -> Result<Phase, WaitFailure> {
        if self.status.is_some() {
            return Ok(Phase::Ended);
        }
        if !self.probe_refused {
            match self.probe() {
                Ok(true) => {
                    self.proven = true;
                    self.observe_exit();
                    return Ok(Phase::Ended);
                }
                Ok(false) => self.proven = true,
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                    return Err(self.recover("waitid", error));
                }
                Err(error) => {
                    // Some syscall filters allow a normal wait but reject
                    // WNOWAIT.
                    self.console.detail(&format!(
                        "waitid failed for {} (PID {}): {error}",
                        self.label,
                        self.id()
                    ));
                    self.probe_refused = true;
                }
            }
        }
        // No status, but the process can still have exited.
        let watched = self.exit.is_none().then(|| self.poll_pidfd(Duration::ZERO));
        if let Some(Some(PidfdWait::Exited)) = watched {
            self.observe_exit();
        }
        if !self.probe_refused {
            return self.unfinished();
        }
        match (self.exit.is_some(), watched) {
            // The caller hears of the exit before the status is taken,
            // whether this poll or an earlier wait saw it.
            (true, _) if !self.exit_reported => {
                self.exit_reported = true;
                return Ok(Phase::Exited);
            }
            // A working pidfd that reports no exit is answer enough.
            (false, Some(Some(_))) => return self.unfinished(),
            _ => {}
        }
        match self.consume() {
            Ok(Some(_)) => Ok(Phase::Ended),
            Ok(None) => self.unfinished(),
            Err(error) => Err(self.recover("try_wait", error)),
        }
    }

    /// [`Self::poll`] for an owner with nothing to do between the exit and
    /// the status.
    pub(crate) fn ended(&mut self) -> Result<bool, WaitFailure> {
        let mut phase = self.poll()?;
        if phase == Phase::Exited {
            phase = self.poll()?;
        }
        Ok(phase == Phase::Ended)
    }

    fn unfinished(&mut self) -> Result<Phase, WaitFailure> {
        if self.handle.reap_allowance() == Some(Duration::ZERO) {
            return Err(self.incomplete_reap());
        }
        Ok(if self.exit.is_some() {
            Phase::Exited
        } else {
            Phase::Running
        })
    }

    /// Wait up to `wait` for the exit, taking nothing. `false` when a signal
    /// cut the wait short. After an exit whose status is held back, and
    /// without a usable pidfd, this is a plain sleep. After a kill it never
    /// outlasts the reap allowance. A kill another thread sends during the
    /// wait is only noticed at its end, so a caller whose child can be killed
    /// from elsewhere waits in short slices.
    pub(crate) fn wait(&mut self, wait: Duration) -> bool {
        let wait = self
            .handle
            .reap_allowance()
            .map_or(wait, |left| wait.min(left).min(REAP_POLL));
        if self.exit.is_none() {
            match self.poll_pidfd(wait) {
                Some(PidfdWait::Exited) => {
                    self.observe_exit();
                    return true;
                }
                Some(PidfdWait::Interrupted) => return false,
                Some(_) => return true,
                None => {}
            }
        }
        std::thread::sleep(wait);
        true
    }

    /// `None` when this child has no pidfd that can be polled.
    fn poll_pidfd(&mut self, wait: Duration) -> Option<PidfdWait> {
        let fd = self.handle.pidfd.as_ref().filter(|_| !self.poll_failed)?;
        match pidfd::wait(fd, wait) {
            PidfdWait::Failed(error) => {
                self.console.detail(&format!(
                    "cannot poll the pidfd of {} (PID {}): {error}. Using timed waits.",
                    self.label,
                    self.id()
                ));
                self.poll_failed = true;
                None
            }
            waited => Some(waited),
        }
    }

    fn probe(&self) -> io::Result<bool> {
        #[cfg(test)]
        {
            if fault::NO_PROBE.get() {
                return Err(io::Error::from_raw_os_error(libc::ENOSYS));
            }
            if fault::WITHHOLD.get() {
                return Ok(false);
            }
        }
        child_wait::leader_exited(self.id())
    }

    fn observe_exit(&mut self) {
        if self.exit.is_none() {
            self.exit = Some(RunEnd::now(self.start));
        }
    }

    /// The only place that takes the status.
    fn consume(&mut self) -> io::Result<Option<ExitStatus>> {
        let child = &mut self.child;
        let waited = self.handle.wait_with(|| {
            #[cfg(test)]
            if fault::WITHHOLD.get() {
                return Ok(None);
            }
            child.try_wait()
        });
        match &waited {
            Ok(Some(status)) => {
                self.status = Some(*status);
                self.observe_exit();
            }
            Ok(None) => self.proven = true,
            Err(_) => {}
        }
        waited
    }

    /// Take the status of a child that ended, and leave whatever else is in
    /// its group alone.
    pub(crate) fn reap(&mut self) -> Result<ExitStatus, WaitFailure> {
        match self.take_status() {
            Ok(status) => Ok(status),
            Err(Untaken::Late) => Err(self.incomplete_reap()),
            Err(Untaken::Failed(error)) => Err(self.recover("try_wait", error)),
        }
    }

    /// SIGKILL what is left of the child and its group, then take the status.
    /// Once the status is taken only the pidfd can still reach the group, and
    /// a kill that can't be confirmed warns.
    pub(crate) fn kill_and_reap(&mut self) -> Result<ExitStatus, WaitFailure> {
        if let Some(status) = self.status {
            self.handle.kill_orphans(&self.console);
            self.settled = true;
            return Ok(status);
        }
        let report = self.handle.kill_now();
        let taken = self.take_status();
        self.handle.report_kill(&self.console, &report);
        taken.map_err(|untaken| match untaken {
            Untaken::Late => self.incomplete_reap(),
            Untaken::Failed(error) => {
                self.settled = true;
                child_wait::wait_error("try_wait", self.id(), error)
            }
        })
    }

    /// Bounded even if the kernel accepted SIGKILL while the child is stuck
    /// in uninterruptible sleep, from the first kill whoever sent it.
    fn take_status(&mut self) -> Result<ExitStatus, Untaken> {
        let began = Instant::now();
        loop {
            let status = match self.status {
                Some(status) => Some(status),
                None => self.consume().map_err(Untaken::Failed)?,
            };
            if let Some(status) = status {
                self.settled = true;
                return Ok(status);
            }
            let left = self
                .handle
                .reap_allowance()
                .unwrap_or_else(|| REAP_GRACE.saturating_sub(began.elapsed()));
            if left.is_zero() {
                return Err(Untaken::Late);
            }
            self.wait(left.min(REAP_POLL));
        }
    }

    fn incomplete_reap(&mut self) -> WaitFailure {
        self.settled = true;
        WaitFailure::IncompleteReap {
            pid: self.id(),
            grace: REAP_GRACE,
        }
    }

    /// Clean up after a failed wait. Its error is the one reported, even if
    /// cleanup then takes the status. Only a killed child that could not be
    /// reaped outranks it. `ECHILD` ends ownership of the number. For other
    /// faults a fresh wait decides: an empty one proves the child is still
    /// ours to kill.
    fn recover(&mut self, operation: &'static str, error: io::Error) -> WaitFailure {
        let pid = self.id();
        let lost = error.raw_os_error() == Some(libc::ECHILD);
        let original = child_wait::wait_error(operation, pid, error);
        if lost {
            self.handle.release();
        }
        let retried = (!lost).then(|| self.consume());
        let failure = if matches!(retried, Some(Ok(None))) {
            match self.kill_and_reap() {
                Ok(_) => original,
                Err(failure) => {
                    self.console.detail(&format!(
                        "previous wait for {} failed: {original}",
                        self.label
                    ));
                    failure
                }
            }
        } else {
            // With no wait to prove that the pidfd names our child, leave
            // survivors to the orphan sweep and its run token.
            if self.proven || matches!(retried, Some(Ok(_))) {
                self.handle.kill_orphans(&self.console);
            }
            original
        };
        self.settled = true;
        failure
    }

    /// The first observation of the exit on both clocks, or now for a child
    /// that was never seen to exit. For the end of supervision: it is given
    /// out once.
    pub(crate) fn take_end(&mut self) -> RunEnd {
        self.exit.take().unwrap_or_else(|| RunEnd::now(self.start))
    }
}

/// An owner that unwinds before the child was reaped leaves nothing running.
/// After a cleanup that gave up, there is no second attempt.
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !self.settled
            && let Err(failure) = self.kill_and_reap()
        {
            self.console.warn(&format!("{}: {failure}", self.label));
        }
    }
}

/// Hosts and schedules a test can't arrange for real, for owners on its own
/// thread.
#[cfg(test)]
pub(crate) mod fault {
    use std::cell::Cell;

    std::thread_local! {
        /// `pidfd_open` is missing.
        pub(crate) static NO_PIDFD: Cell<bool> = const { Cell::new(false) };
        /// `waitid` rejects `WNOWAIT`.
        pub(crate) static NO_PROBE: Cell<bool> = const { Cell::new(false) };
        /// `pidfd_send_signal` has no group flag.
        pub(crate) static NO_GROUP_PIDFD: Cell<bool> = const { Cell::new(false) };
        /// The kernel holds the status back, as for a traced child.
        pub(crate) static WITHHOLD: Cell<bool> = const { Cell::new(false) };
    }

    /// Clears every fault, also when the test fails.
    pub(crate) struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            NO_PIDFD.set(false);
            NO_PROBE.set(false);
            NO_GROUP_PIDFD.set(false);
            WITHHOLD.set(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shutdown::SigtermGuard;

    const SECOND: u64 = 1_000_000_000;

    fn spawn(isolation: ChildIsolation<'_>, script: &str) -> Child {
        let console = &ConsoleSession::new();
        let command = crate::process::spawn::ChildPolicy::plain()
            .command(console, "/bin/sh", &["-c", script], None, &[], isolation)
            .expect("command");
        crate::process::spawn::spawn(console, command, None).expect("spawn sh")
    }

    fn adopt(isolation: ChildIsolation<'_>, script: &str) -> OwnedChild {
        OwnedChild::adopt(
            &ConsoleSession::new(),
            spawn(isolation, script),
            "sh",
            isolation,
            Instant::now(),
        )
    }

    /// Wait for the exit on the child's own process, past any injected fault.
    fn await_zombie(pid: u32) {
        let started = Instant::now();
        while !child_wait::leader_exited(pid).expect("probe") {
            assert!(started.elapsed() < Duration::from_secs(10), "never exited");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn is_gone(pid: u32) -> bool {
        child_wait::leader_exited(pid)
            .is_err_and(|error| error.raw_os_error() == Some(libc::ECHILD))
    }

    #[test]
    fn the_earliest_kill_starts_the_allowance() {
        let kill = FirstKill::new();
        assert_eq!(kill.allowance(Some(9 * SECOND)), None);
        // A sender that read the clock first can publish second.
        kill.publish(Some(5 * SECOND));
        kill.publish(Some(4 * SECOND));
        kill.publish(Some(6 * SECOND));
        assert_eq!(
            kill.allowance(Some(5 * SECOND)),
            Some(REAP_GRACE - Duration::from_secs(1))
        );
        assert_eq!(kill.allowance(Some(60 * SECOND)), Some(Duration::ZERO));
        assert_eq!(kill.allowance(None), Some(Duration::ZERO));

        // Untimed is expired even on a host that booted a moment ago.
        let untimed = FirstKill::new();
        untimed.publish(None);
        assert_eq!(untimed.allowance(Some(1)), Some(Duration::ZERO));
    }

    /// A handler that killed the group starts the waiter's allowance.
    #[test]
    fn a_handler_kill_leaves_the_waiter_no_fresh_allowance() {
        let console = &ConsoleSession::new();
        let guard = SigtermGuard::install(console);
        let mut child = adopt(ChildIsolation::ProcessGroup(&guard), "exec sleep 30");
        assert_eq!(child.handle.reap_allowance(), None);
        child.handle.kill_in_handler();
        assert!(child.handle.reap_allowance().is_some());
        child
            .handle
            .first_kill
            .publish(Some(FirstKill::UNTIMED + 1));

        fault::WITHHOLD.set(true);
        let _reset = fault::Reset;
        let started = Instant::now();
        assert!(matches!(
            child.poll(),
            Err(WaitFailure::IncompleteReap { .. })
        ));
        // Neither a later kill nor the owner's drop starts another one.
        assert!(matches!(
            child.kill_and_reap(),
            Err(WaitFailure::IncompleteReap { .. })
        ));
        let pid = child.id();
        drop(child);
        assert!(started.elapsed() < REAP_GRACE);
        assert!(!is_gone(pid), "the abandoned child was not reaped twice");
        fault::WITHHOLD.set(false);
        await_zombie(pid);
        // SAFETY: the child is this process's own, exited and unreaped.
        let reaped = unsafe {
            libc::waitpid(
                libc::pid_t::try_from(pid).expect("pid"),
                std::ptr::null_mut(),
                0,
            )
        };
        assert!(reaped > 0);
    }

    #[test]
    fn dropping_the_owner_reaps_the_child_and_its_group() {
        let console = &ConsoleSession::new();
        let guard = SigtermGuard::install(console);
        let ready = crate::test_scratch::SCRATCH
            .dir("owned_child", "drop")
            .join("ready");
        let script = format!("sleep 30 & : > '{}'; wait", ready.display());
        let child = adopt(ChildIsolation::ProcessGroup(&guard), &script);
        let pid = child.id();
        let started = Instant::now();
        while !ready.exists() {
            assert!(started.elapsed() < Duration::from_secs(10), "never ready");
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(child);
        assert!(is_gone(pid));
        let started = Instant::now();
        while crate::process::signal_process_group(pid, 0).unwrap_or(false) {
            assert!(started.elapsed() < Duration::from_secs(5), "group survived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Without `WNOWAIT` the pidfd still reports the exit before the status
    /// is taken, so the group can be reached by number in between.
    #[test]
    fn a_refused_probe_reports_the_exit_before_taking_the_status() {
        fault::NO_PROBE.set(true);
        let _reset = fault::Reset;
        let mut child = adopt(ChildIsolation::Inherit, "exit 3");
        let pid = child.id();
        await_zombie(pid);
        // A wait that sees the exit first must not skip the report.
        assert!(child.wait(Duration::from_secs(10)));
        assert_eq!(child.poll().expect("first poll"), Phase::Exited);
        assert!(!is_gone(pid), "nothing was taken");
        assert_eq!(child.handle.signal_leader(0), SignalOutcome::Sent);
        assert_eq!(child.poll().expect("second poll"), Phase::Ended);
        assert!(is_gone(pid));
        assert_eq!(child.reap().expect("status").code(), Some(3));
        for signal in [libc::SIGTERM, libc::SIGCONT, libc::SIGSTOP, libc::SIGKILL] {
            assert_eq!(
                child.handle.signal_leader(signal),
                SignalOutcome::SkippedReaped
            );
        }
    }

    /// With neither, only a real wait can see the exit, and the number is
    /// never used after it.
    #[test]
    fn a_bare_host_sends_no_number_after_the_wait() {
        fault::NO_PROBE.set(true);
        fault::NO_PIDFD.set(true);
        let _reset = fault::Reset;
        let console = &ConsoleSession::new();
        let guard = SigtermGuard::install(console);
        let mut child = adopt(ChildIsolation::ProcessGroup(&guard), "exit 3");
        await_zombie(child.id());
        assert_eq!(child.poll().expect("poll"), Phase::Ended);
        assert_eq!(
            child.handle.signal(libc::SIGKILL),
            SignalOutcome::SkippedReaped
        );
        child.handle.numeric.deliver(|| panic!("number released"));
        assert_eq!(child.kill_and_reap().expect("status").code(), Some(3));
    }

    /// A status only a poll took leaves the group's cleanup owed, so an
    /// unwind still kills what the leader left behind.
    #[test]
    fn a_status_taken_by_a_poll_leaves_the_group_to_clean_up() {
        let console = &ConsoleSession::new();
        let guard = SigtermGuard::install(console);
        let mut child = adopt(
            ChildIsolation::ProcessGroup(&guard),
            "sleep 10 >/dev/null 2>&1 & exit 0",
        );
        let pid = child.id();
        await_zombie(pid);
        child.probe_refused = true;
        child.poll_failed = true;
        assert_eq!(child.poll().expect("poll"), Phase::Ended);
        assert!(is_gone(pid) && !child.settled);
        let by_pidfd = child.handle.group_by_pidfd(0).is_ok();
        assert!(crate::process::signal_process_group(pid, 0).unwrap_or(false));
        drop(child);
        if !by_pidfd {
            // Such a kernel leaves brokkr a warning and no safe way to reach
            // the group. The descendant ends by itself.
            return;
        }
        let started = Instant::now();
        while crate::process::signal_process_group(pid, 0).unwrap_or(false) {
            assert!(started.elapsed() < Duration::from_secs(5), "group survived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_unconfirmed_group_kill_is_reported() {
        let console = &ConsoleSession::new();
        let log = crate::test_scratch::SCRATCH
            .dir("owned_child", "unconfirmed_group")
            .join("run.log");
        console.open_run_log(std::fs::File::create(&log).expect("run log"));
        ChildHandle::numbered(42).kill_orphans(console);
        console.close_run_log();
        let text = std::fs::read_to_string(log).expect("run log text");
        assert!(
            text.contains("process group 42 may have left processes"),
            "{text}"
        );
    }

    /// The pidfd is asked whenever the wait finds no status, so an exit whose
    /// status is held back is known without a wait having seen it.
    #[test]
    fn a_withheld_exit_is_found_by_the_look_itself() {
        let mut child = adopt(ChildIsolation::Inherit, "exit 0");
        fault::WITHHOLD.set(true);
        let _reset = fault::Reset;
        await_zombie(child.id());
        assert_eq!(child.poll().expect("poll"), Phase::Exited);
    }

    /// A status held back leaves the exit observed: its time stands, and the
    /// readable pidfd does not turn the wait into a spin.
    #[test]
    fn a_withheld_status_keeps_the_first_exit_time() {
        let mut child = adopt(ChildIsolation::Inherit, "exit 0");
        fault::WITHHOLD.set(true);
        let _reset = fault::Reset;
        await_zombie(child.id());
        assert!(child.wait(Duration::from_secs(10)));
        assert_eq!(child.poll().expect("poll"), Phase::Exited);
        let waited = Instant::now();
        child.wait(Duration::from_millis(30));
        assert!(waited.elapsed() >= Duration::from_millis(30), "no spin");
        assert!(!child.ended().expect("still withheld"));
        let seen = child.exit.as_ref().expect("exit").elapsed;
        fault::WITHHOLD.set(false);
        assert!(child.ended().expect("released"));
        child.reap().expect("status");
        assert_eq!(child.take_end().elapsed, seen);
    }

    #[test]
    fn a_failed_poll_switches_to_timed_waits() -> io::Result<()> {
        let mut child = adopt(ChildIsolation::Inherit, "exec sleep 30");
        let (reader, writer) = io::pipe()?;
        drop(reader);
        // Linux reports POLLERR on the writer once all readers are closed.
        child.handle = Arc::new(ChildHandle::with_pidfd(
            child.id(),
            false,
            Some(writer.into()),
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !child.poll_failed {
            // A concurrent fork can briefly inherit the reader before exec.
            assert!(Instant::now() < deadline, "pipe never reported POLLERR");
            child.wait(Duration::from_millis(1));
        }
        let started = Instant::now();
        let interval = Duration::from_millis(5);
        child.wait(interval);
        assert!(started.elapsed() >= interval);
        Ok(())
    }

    #[test]
    fn withdrawal_waits_for_a_suspended_numeric_sender() {
        let gate = NumericGate::default();
        let pause = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                gate.deliver(|| {
                    pause.wait();
                    pause.wait();
                });
            });
            pause.wait();
            let closer = scope.spawn(|| gate.close());
            while !gate.closed.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let waiting = !closer.is_finished();
            pause.wait();
            assert!(waiting);
        });
        gate.deliver(|| panic!("number released"));
        // The empty wait hands that refused send to the owner, once.
        assert!(gate.reopen());
        let mut sent = false;
        gate.deliver(|| sent = true);
        assert!(sent);
        gate.close();
        assert!(!gate.reopen());
    }

    /// A handler refused during an empty wait is made good by the waiter
    /// while it still holds the lifecycle lock. After a status it never is.
    #[test]
    fn a_send_refused_during_an_empty_wait_is_repaid() {
        use std::os::unix::process::ExitStatusExt as _;

        let console = &ConsoleSession::new();
        let guard = SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        fault::NO_PIDFD.set(true);
        let _reset = fault::Reset;
        let mut child = adopt(isolation, "exec sleep 30");
        let handle = Arc::clone(&child.handle);
        let empty = handle.wait_with(|| {
            handle.kill_in_handler();
            Ok(None)
        });
        assert!(matches!(empty, Ok(None)));
        await_zombie(child.id());
        let status = child.reap().expect("status");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
}
