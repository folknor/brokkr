//! Descriptor preparation shared by the launcher and the standalone rustc guard.

use std::io;
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};

/// Duplicate above the spawn's own descriptors. Keep close-on-exec set in
/// the parent so only the child explicitly given this fd can inherit it.
pub(crate) fn duplicate_for_child(fd: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    const FIRST_CHILD_FD: RawFd = 10;
    // SAFETY: the borrowed descriptor is live for the call.
    let fd = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, FIRST_CHILD_FD) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl returned a new descriptor owned by this caller.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Clear close-on-exec on a descriptor owned by the caller. Only calls
/// fcntl, so a child can use it between fork and exec.
pub(crate) fn clear_close_on_exec(fd: RawFd) -> io::Result<()> {
    clear_close_on_exec_with(fd, |_, error| error)
}

/// Which operation failed, for the guard's lease diagnostics.
pub(crate) enum FlagOperation {
    Read,
    Write,
}

pub(crate) fn clear_close_on_exec_with<E>(
    fd: RawFd,
    map_error: impl FnOnce(FlagOperation, io::Error) -> E,
) -> Result<(), E> {
    // SAFETY: these fcntl operations use only integer arguments and the
    // kernel checks whether fd is open.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(map_error(FlagOperation::Read, io::Error::last_os_error()));
    }
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(map_error(FlagOperation::Write, io::Error::last_os_error()));
    }
    Ok(())
}
