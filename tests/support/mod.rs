//! Run a nested brokkr under a private HOME, outside the enclosing hold.

use std::os::unix::process::CommandExt as _;
use std::process::Command;

pub fn isolate(command: &mut Command) {
    // The executable under test must find the support build beside it.
    // Refuse a missing sibling before a nested command can search PATH.
    let dir = std::path::PathBuf::from(std::env::var_os("BROKKR_TEST_BIN_DIR").unwrap());
    assert_eq!(
        std::path::Path::new(env!("CARGO_BIN_EXE_brokkr")).parent(),
        Some(dir.as_path())
    );
    assert!(
        dir.join("brokkr-cargo").is_file(),
        "missing front end in {dir:?}"
    );
    let root = crate::SCRATCH.run_root().unwrap().canonicalize().unwrap();
    command
        .env_remove("CARGO_HOME")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env_remove("CARGO_INSTALL_ROOT");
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
        .env(brokkr_child_env::TEST_SCRATCH_ENV, root)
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
