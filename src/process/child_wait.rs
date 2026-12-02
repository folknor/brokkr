//! Bounded reap after a supervisor requests termination of its own child.

use std::io;
use std::os::fd::OwnedFd;
use std::process::{Child, ExitStatus};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::error::WaitFailure;
use crate::output::ConsoleSession;

use super::pidfd::{self, PidfdWait};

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

#[cfg(test)]
mod tests {
    use super::*;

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
