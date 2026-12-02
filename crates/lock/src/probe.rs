//! Non-blocking observation of the global exclusive lock.

use std::os::fd::{AsRawFd as _, BorrowedFd};

/// Try to take a shared flock on `fd`.
///
/// `Ok(true)` means the shared lock was acquired. It belongs to `fd`'s open
/// file description and is held until the last descriptor of that
/// description closes; flocking a description that already holds a lock
/// converts that lock, so pass a freshly opened observation descriptor.
/// `Ok(false)` means an exclusive holder conflicts with the probe. Other
/// errors do not establish whether the lock is held.
pub fn try_shared(fd: BorrowedFd<'_>) -> std::io::Result<bool> {
    // SAFETY: the borrowed fd is open for the call.
    if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }

    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(error)
    }
}
