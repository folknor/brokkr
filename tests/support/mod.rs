//! Run a nested brokkr under a private HOME, outside the enclosing hold.

use std::os::unix::process::CommandExt as _;
use std::process::Command;

pub fn isolate(command: &mut Command) {
    // Keep the orphan reaper's mark, but no lease or hold from the runner.
    for name in std::env::vars_os().map(|(name, _)| name) {
        let text = name.to_string_lossy();
        if (text.starts_with("BROKKR_") && text != brokkr_child_env::TEST_RUN_ENV)
            || text.starts_with("XDG_")
        {
            command.env_remove(&name);
        }
    }
    command
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR");

    // brokkr leaves the test's process group. Kill it with the test even
    // when the runner times out while the child waits for our private lock.
    let parent = std::process::id();
    let signal = libc::c_ulong::from(libc::SIGKILL.unsigned_abs());
    let zero: libc::c_ulong = 0;
    // SAFETY: Only raw syscalls and allocation-free errors between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, signal, zero, zero, zero) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid().unsigned_abs() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}
