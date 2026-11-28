//! Bounded pipe reads for both the runtime and Cargo build-script captures.

use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::time::Duration;

/// Read a ready chunk, retrying poll timeouts and interruptions while
/// `poll_wait` supplies a timeout. The caller owns the only reader.
/// `None` means the caller stopped waiting and zero bytes means EOF.
pub(crate) fn read_until<R: Read + AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    poll_wait: impl Fn() -> Option<Duration>,
) -> io::Result<Option<usize>> {
    let mut pfd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    while let Some(wait) = poll_wait() {
        let millis =
            libc::c_int::try_from(wait.as_nanos().div_ceil(1_000_000)).unwrap_or(libc::c_int::MAX);
        // SAFETY: one initialized pollfd for the reader's live descriptor.
        let ready = unsafe { libc::poll(&mut pfd, 1, millis) };
        let result = match ready {
            i if i < 0 => Err(io::Error::last_os_error()),
            0 => continue,
            _ if poll_wait().is_none() => return Ok(None),
            _ => pipe.read(buf),
        };
        match result {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result.map(Some),
        }
    }
    Ok(None)
}
