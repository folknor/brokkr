//! Linux pidfd syscalls, exit waits and process-group signalling.
//!
//! A pidfd turns readable when its process exits, so a waiter wakes at the
//! exit rather than at the next poll. The child supervisor uses it between
//! ticks so a measured wall is taken at the exit, not on the tick grid; the
//! test runner uses it to stop billing a dead harness.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

/// Open a pidfd for a process the caller owns, such as itself or an unreaped
/// child. Ownership keeps the PID from being recycled during the open.
pub(crate) fn open_own(pid: u32) -> io::Result<OwnedFd> {
    open(pid).map_err(io::Error::from_raw_os_error)
}

/// Open without checking identity. Callers targeting an observed process
/// must check its generation on both sides of this syscall.
pub(super) fn open(pid: u32) -> Result<OwnedFd, libc::c_int> {
    let pid = libc::pid_t::try_from(pid).map_err(|_| libc::EINVAL)?;
    if pid <= 0 {
        return Err(libc::EINVAL);
    }
    // SAFETY: a plain syscall with no pointer arguments.
    let ret = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0_u32) };
    if ret < 0 {
        return Err(errno());
    }
    let fd = RawFd::try_from(ret).map_err(|_| libc::EOVERFLOW)?;
    // SAFETY: a successful pidfd_open returns a fresh fd we uniquely own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A group number that can be negated without using kill(2)'s special targets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessGroup(libc::pid_t);

impl ProcessGroup {
    pub(crate) fn new(pgid: u32) -> Option<Self> {
        let pgid = libc::pid_t::try_from(pgid).ok()?;
        (pgid > 1).then_some(Self(pgid))
    }

    pub(crate) fn is_leader(&self) -> bool {
        // SAFETY: the validated number is a positive pid_t.
        (unsafe { libc::getpgid(self.0) }) == self.0
    }

    /// The caller must establish that this number still names its group.
    pub(crate) fn signal_numeric(self, signal: libc::c_int) -> io::Result<bool> {
        super::signal_process_group(self.0.cast_unsigned(), signal)
    }

    /// Send the shutdown handler's legacy numeric fallback without allocation.
    pub(crate) fn kill_numeric_in_handler(self) {
        let _ = super::signal_process_group_raw(self.0, libc::SIGKILL);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum GroupDelivery {
    Sent,
    Gone,
    Unavailable,
}

/// Signal the group identified by the pid object behind the fd, even when the
/// leader has exited. The fd must name a leader visible to the caller and
/// the caller must supply a valid signal number.
/// Keep this allocation-free for the shutdown signal handler.
pub(crate) fn signal_group(
    fd: &OwnedFd,
    signal: libc::c_int,
) -> Result<GroupDelivery, libc::c_int> {
    const PIDFD_SIGNAL_PROCESS_GROUP: libc::c_uint = 1 << 2;
    match send(fd, signal, PIDFD_SIGNAL_PROCESS_GROUP) {
        Ok(true) => Ok(GroupDelivery::Sent),
        Ok(false) => Ok(GroupDelivery::Gone),
        // With a valid signal and a visible leader, EINVAL rejects the flag.
        // Check each call because a syscall filter can differ across threads.
        Err(libc::EINVAL | libc::ENOSYS) => Ok(GroupDelivery::Unavailable),
        Err(error) => Err(error),
    }
}

/// Signal a group whose leader the caller still holds unreaped. Preserve the
/// numeric send if the pidfd path is missing or the sandbox rejects it.
pub(crate) fn signal_owned_group(
    pgid: u32,
    fd: Option<&OwnedFd>,
    signal: libc::c_int,
) -> io::Result<bool> {
    let group =
        ProcessGroup::new(pgid).ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    match fd.map(|fd| signal_group(fd, signal)) {
        Some(Ok(GroupDelivery::Sent)) => Ok(true),
        Some(Ok(GroupDelivery::Gone)) => Ok(false),
        _ => group.signal_numeric(signal),
    }
}

pub(super) fn signal_process(fd: &OwnedFd, signal: libc::c_int) -> io::Result<bool> {
    send(fd, signal, 0).map_err(io::Error::from_raw_os_error)
}

fn send(fd: &OwnedFd, signal: libc::c_int, flags: libc::c_uint) -> Result<bool, libc::c_int> {
    // SAFETY: a live fd, a null siginfo (the kernel supplies it) and scalars.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            flags,
        )
    };
    if ret == 0 {
        return Ok(true);
    }
    match errno() {
        libc::ESRCH => Ok(false),
        error => Err(error),
    }
}

fn errno() -> libc::c_int {
    // SAFETY: libc supplies this thread's readable errno slot.
    unsafe { *libc::__errno_location() }
}

/// How one bounded wait on a pidfd ended.
#[derive(Debug)]
pub(crate) enum PidfdWait {
    /// The pidfd is readable: the process has exited.
    Exited,
    /// The whole wait passed with the process still running.
    TimedOut,
    /// A signal cut the wait short; the caller re-waits what remains.
    Interrupted,
    /// The pidfd cannot be waited on; the caller stops using it.
    Failed(io::Error),
}

/// Wait up to `wait` for the process behind `fd` to exit. The timeout is
/// passed at full precision, not truncated to milliseconds, so a wait bounded
/// by a tick ends at the tick. Only `POLLIN` counts as an exit; any other
/// event set is a failure, so a broken fd cannot spin its caller.
pub(crate) fn wait(fd: &OwnedFd, wait: Duration) -> PidfdWait {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = libc::timespec {
        tv_sec: libc::time_t::try_from(wait.as_secs()).unwrap_or(libc::time_t::MAX),
        tv_nsec: libc::c_long::from(wait.subsec_nanos().cast_signed()),
    };
    // SAFETY: one valid pollfd and a valid timespec; no signal mask change.
    let ret = unsafe { libc::ppoll(&mut pfd, 1, &timeout, std::ptr::null()) };
    if ret < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            PidfdWait::Interrupted
        } else {
            PidfdWait::Failed(error)
        };
    }
    if ret == 0 {
        return PidfdWait::TimedOut;
    }
    if pfd.revents & libc::POLLIN != 0 {
        PidfdWait::Exited
    } else {
        PidfdWait::Failed(io::Error::other(format!(
            "pidfd poll returned events {:#x} without POLLIN",
            pfd.revents
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_wakes_at_the_exit_and_times_out_while_running() {
        let console = &crate::output::ConsoleSession::new();
        let mut command = crate::process::spawn::ChildPolicy::plain_command("/bin/sleep");
        command.arg("0.2");
        let mut child = crate::process::spawn::spawn(console, command, None).expect("spawn sleep");
        let fd = open_own(child.id()).expect("pidfd");
        assert!(matches!(
            wait(&fd, Duration::from_millis(1)),
            PidfdWait::TimedOut
        ));
        let started = std::time::Instant::now();
        assert!(matches!(
            wait(&fd, Duration::from_secs(30)),
            PidfdWait::Exited
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
        child.wait().expect("reap");
    }
}
