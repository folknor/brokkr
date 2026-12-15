//! Open file description (OFD) write locks on one byte of a file.
//!
//! An OFD lock belongs to the open file description, not the process: it
//! conflicts with every other description of the same file, in this process
//! too, follows the description through fork and exec, and is released with
//! its last close, a SIGKILL included. `F_OFD_GETLK` asks whether a lock
//! would conflict without acquiring one, so a reader can observe ownership
//! without ever briefly appearing to hold it. OFD locks and `flock` are
//! independent on Linux.

use std::io;
use std::os::fd::RawFd;

/// Run `command` (`F_OFD_SETLK`, `F_OFD_SETLKW` or `F_OFD_GETLK`) for a
/// write lock on `byte`. For `F_OFD_GETLK`, `true` means another description
/// holds a conflicting lock; the set commands return `true` on success and an
/// error on contention (`EAGAIN` or `EACCES` for `F_OFD_SETLK`). An interrupted
/// call is retried.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the Linux lock constants fit the kernel's c_short fields"
)]
pub(crate) fn byte_lock(fd: RawFd, command: libc::c_int, byte: libc::off_t) -> io::Result<bool> {
    // SAFETY: zero initializes the integer fields, including the required
    // zero l_pid for OFD locks.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    lock.l_start = byte;
    lock.l_len = 1;
    loop {
        // SAFETY: fcntl receives a descriptor the caller keeps open and a
        // pointer to this initialized in/out value.
        if unsafe { libc::fcntl(fd, command, &raw mut lock) } != -1 {
            return Ok(lock.l_type != libc::F_UNLCK as libc::c_short);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Whether a `F_OFD_SETLK` error is contention rather than a failure.
pub(crate) fn is_contention(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EACCES))
}
