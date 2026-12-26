//! Bounded reap after a supervisor requests termination of its own child.

use std::io;
use std::os::fd::OwnedFd;
use std::process::{Child, ExitStatus};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::error::WaitFailure;
use crate::output::ConsoleSession;

use super::pidfd::{self, GroupDelivery, PidfdWait};

brokkr_policy::declare! {
    pub(crate) CHILD_WAIT_POLICIES in "src/process/child_wait.rs" {
        const REAP_GRACE: Seconds = 2;
        "Child reap grace after SIGKILL";
        const REAP_POLL: Milliseconds = 50;
        "Child reap poll without a pidfd";
    }
}

pub(crate) fn wait_error(operation: &'static str, pid: u32, source: io::Error) -> WaitFailure {
    WaitFailure::Syscall {
        operation,
        pid,
        source: Arc::new(source),
    }
}

/// Whether the child `pid` has exited, observed with `WNOWAIT` so it stays
/// an unreaped zombie for the caller's later `wait`. `Err` means its state
/// could not be read. Both supervisors probe through here before a reap
/// releases the group number.
pub(crate) fn leader_exited(pid: u32) -> io::Result<bool> {
    let id = libc::id_t::from(pid);
    loop {
        // SAFETY: an all-zero siginfo_t is a valid value; waitid writes into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid, writable siginfo_t for the call.
        let ret = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if ret == 0 {
            // SAFETY: waitid succeeded, so si_pid is initialised (zero when
            // WNOHANG found no state change).
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn reap_wait(pid: u32, kill_at: Instant) -> Result<Duration, WaitFailure> {
    wait_remaining(pid, kill_at, REAP_GRACE)
}

fn wait_remaining(pid: u32, kill_at: Instant, grace: Duration) -> Result<Duration, WaitFailure> {
    let left = grace.saturating_sub(kill_at.elapsed());
    if left.is_zero() {
        return Err(WaitFailure::IncompleteReap { pid, grace });
    }
    Ok(left.min(REAP_POLL))
}

/// Keep the wait bounded even if the kernel accepted SIGKILL while the
/// child is stuck in uninterruptible sleep. The spawning supervisor is
/// still the sole reaper. At expiry it reports the incomplete reap.
pub(crate) fn reap_after_kill(
    pid: u32,
    kill_at: Instant,
    mut try_reap: impl FnMut() -> io::Result<Option<ExitStatus>>,
    wait_exit: impl FnMut(Duration),
) -> Result<ExitStatus, WaitFailure> {
    poll_reap(pid, kill_at, REAP_GRACE, &mut try_reap, wait_exit)
}

fn poll_reap(
    pid: u32,
    kill_at: Instant,
    grace: Duration,
    try_reap: &mut impl FnMut() -> io::Result<Option<ExitStatus>>,
    mut wait_exit: impl FnMut(Duration),
) -> Result<ExitStatus, WaitFailure> {
    loop {
        if let Some(status) = try_reap().map_err(|error| wait_error("try_wait", pid, error))? {
            return Ok(status);
        }
        wait_exit(wait_remaining(pid, kill_at, grace)?);
    }
}

pub(crate) fn reap_child(
    child: &mut Child,
    mut fd: Option<&OwnedFd>,
    kill_at: Instant,
) -> Result<ExitStatus, WaitFailure> {
    reap_after_kill(
        child.id(),
        kill_at,
        || child.try_wait(),
        |wait| {
            if let Some(pidfd) = fd {
                if !matches!(pidfd::wait(pidfd, wait), PidfdWait::Failed(_)) {
                    return;
                }
                fd = None;
            }
            std::thread::sleep(wait);
        },
    )
}

pub(crate) fn report_signal(
    console: &ConsoleSession,
    target: &str,
    pid: u32,
    signal: libc::c_int,
    result: io::Result<bool>,
) {
    if let Err(error) = result {
        console.warn(&format!(
            "could not send signal {signal} to {target} {pid}: {error}"
        ));
    }
}

/// SIGKILL what is left of a group whose leader was already reaped. Its
/// number can name another group by now, so only the leader's pidfd reaches
/// it. When the kill can't be confirmed, say so and leave the child's own
/// ending alone: a signal refused before the reap warns and changes nothing
/// either, and on a host that filters these syscalls no command could pass.
pub(crate) fn kill_reaped_group(console: &ConsoleSession, pid: u32, fd: Option<&OwnedFd>) {
    let killed = fd
        .ok_or_else(|| io::Error::other("this host gave no pidfd for its leader"))
        .and_then(|fd| confirm_kill(pidfd::signal_group(fd, libc::SIGKILL)));
    if let Err(error) = killed {
        console.warn(&format!(
            "process group {pid} may have left processes running, brokkr could not kill it: {error}"
        ));
    }
}

/// A group is dealt with when the signal was sent or nothing was left to
/// receive it. A kernel that can't address the group proves neither.
fn confirm_kill(delivery: Result<GroupDelivery, libc::c_int>) -> io::Result<()> {
    match delivery.map_err(io::Error::from_raw_os_error)? {
        GroupDelivery::Sent | GroupDelivery::Gone => Ok(()),
        GroupDelivery::Unavailable => Err(io::Error::other(
            "this kernel cannot signal a group by pidfd",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_delivery_or_an_empty_group_confirms_a_kill() {
        assert!(confirm_kill(Ok(GroupDelivery::Sent)).is_ok());
        assert!(confirm_kill(Ok(GroupDelivery::Gone)).is_ok());
        assert!(confirm_kill(Ok(GroupDelivery::Unavailable)).is_err());
        assert!(confirm_kill(Err(libc::EPERM)).is_err());
    }

    #[test]
    fn an_unconfirmed_group_kill_is_reported() {
        let console = &ConsoleSession::new();
        let log = crate::test_scratch::SCRATCH
            .dir("child_wait", "unconfirmed_group")
            .join("run.log");
        console.open_run_log(std::fs::File::create(&log).expect("run log"));
        kill_reaped_group(console, 42, None);
        console.close_run_log();
        let text = std::fs::read_to_string(log).expect("run log text");
        assert!(
            text.contains("process group 42 may have left processes"),
            "{text}"
        );
    }

    #[test]
    fn a_child_that_does_not_exit_reports_an_incomplete_reap() {
        let mut slept = false;
        let result = poll_reap(42, Instant::now(), Duration::ZERO, &mut || Ok(None), |_| {
            slept = true;
        });
        assert!(!slept, "an expired reap must not wait");
        assert!(matches!(
            result,
            Err(WaitFailure::IncompleteReap { pid: 42, .. })
        ));
    }
}
