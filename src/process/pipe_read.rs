//! The pipe read primitive shared by the runtime and the Cargo build script.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

pub(crate) enum PipeRead {
    Data(usize),
    Eof,
    Stopped,
}

/// Poll a pipe owned by a single reader. None means an idle poll elapsed.
/// The wait supplier returns None when cancelled or past its deadline.
pub(crate) fn read_or_idle<R: Read + AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    wait: impl Fn() -> Option<Duration>,
) -> io::Result<Option<PipeRead>> {
    while let Some(timeout) = wait() {
        match poll(pipe.as_raw_fd(), timeout) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
            Ok(_) if wait().is_none() => break,
            Ok(false) => return Ok(None),
            Ok(true) => {}
        }
        match pipe.read(buf) {
            Ok(0) => return Ok(Some(PipeRead::Eof)),
            Ok(n) => return Ok(Some(PipeRead::Data(n))),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Some(PipeRead::Stopped))
}

pub(crate) fn read_until<R: Read + AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    wait: impl Fn() -> Option<Duration>,
) -> io::Result<PipeRead> {
    loop {
        if let Some(result) = read_or_idle(pipe, buf, &wait)? {
            return Ok(result);
        }
    }
}

pub(crate) fn poll(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis =
        libc::c_int::try_from(timeout.as_nanos().div_ceil(1_000_000)).unwrap_or(libc::c_int::MAX);
    // SAFETY: one initialized pollfd for the reader's live descriptor.
    match unsafe { libc::poll(&mut pfd, 1, millis) } {
        n if n < 0 => Err(io::Error::last_os_error()),
        _ if pfd.revents & libc::POLLNVAL != 0 => Err(io::Error::from_raw_os_error(libc::EBADF)),
        n => Ok(n != 0),
    }
}
