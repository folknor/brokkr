//! What brokkr can observe about its own child, and how long it waits for
//! the kernel to hand back a killed one. `owned_child` applies these.

use std::io;
use std::sync::Arc;

use crate::error::WaitFailure;

brokkr_policy::declare! {
    pub(crate) CHILD_WAIT_POLICIES in "src/process/child_wait.rs" {
        pub(super) const REAP_GRACE: Seconds = 2;
        "Child reap grace after SIGKILL";
        pub(super) const REAP_POLL: Milliseconds = 50;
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

/// Whether the child `pid` can be reaped, observed with `WNOWAIT` so it
/// stays an unreaped zombie for a later wait. `Err` means its state could
/// not be read. A tracer can hold the status back after the process ended,
/// so `Ok(false)` does not prove that it still runs.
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
