//! Descriptor-level filesystem and I/O probes.

use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[path = "process/pipe_capture.rs"]
mod pipe_capture;

/// How to open a symlink at the final path component.
#[derive(Clone, Copy)]
pub(crate) enum LeafSymlinks {
    Follow,
    Reject,
}

/// Open for reading without waiting for a FIFO writer, then inspect the
/// opened file. An opened non-regular file yields `None`.
pub(crate) fn open_regular(
    path: &Path,
    symlinks: LeafSymlinks,
) -> io::Result<Option<(File, Metadata)>> {
    let file = open_nonblocking(path, symlinks)?;
    let meta = file.metadata()?;
    Ok(meta.is_file().then_some((file, meta)))
}

/// Open a text input without waiting for a FIFO writer. Some text inputs
/// deliberately resolve to a device such as /dev/null, so keep those reads.
pub(crate) fn open_text_input(path: &Path, symlinks: LeafSymlinks) -> io::Result<File> {
    let file = open_nonblocking(path, symlinks)?;
    if file.metadata()?.file_type().is_fifo() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input is a FIFO",
        ));
    }
    Ok(file)
}

/// Read a UTF-8 text input, following stable symlinks.
pub(crate) fn read_text_input(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_text_input(path, LeafSymlinks::Follow)?.read_to_string(&mut text)?;
    Ok(text)
}

fn open_nonblocking(path: &Path, symlinks: LeafSymlinks) -> io::Result<File> {
    let flags = libc::O_NONBLOCK
        | match symlinks {
            LeafSymlinks::Follow => 0,
            LeafSymlinks::Reject => libc::O_NOFOLLOW,
        };
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

/// Read a ready chunk. Zero bytes means EOF, and `None` means cancellation.
///
/// Polling with a short timeout makes cancellation observable even while the
/// descriptor is idle. This is used for child pipes whose reader thread must
/// be joined before the owning run finishes.
pub(crate) fn read_unless_cancelled<R: Read + AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> io::Result<Option<usize>> {
    pipe_capture::read_until(pipe, buf, || {
        (!cancel.load(Ordering::Acquire)).then_some(Duration::from_millis(100))
    })
}
