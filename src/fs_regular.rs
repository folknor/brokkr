//! Regular-file opens that type-check before any readable open.
//!
//! Std and libc only, because the results-server bin includes this file by
//! path as well as `fs_probe.rs` re-exporting it; its tests live in
//! `fs_probe.rs`. Every open here resolves the path with `O_PATH`, which pins
//! the inode without opening a FIFO or invoking a device driver or socket,
//! and reopens only a regular inode through `/proc/self/fd`, so reading an
//! accepted file needs procfs.

use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

/// How to open a symlink at the final path component.
#[derive(Clone, Copy)]
pub(crate) enum LeafSymlinks {
    Follow,
    Reject,
}

/// Open a regular file for reading. A non-regular entry (with `Reject`, a
/// leaf symlink too) yields `None` without ever being opened for I/O, so a
/// FIFO cannot block and a device driver or socket is never invoked.
///
/// The path is resolved once with `O_PATH`, and only a regular inode is
/// reopened through `/proc/self/fd`; the returned metadata is the readable
/// descriptor's. `NotFound` means only the path lookup missed; a failed
/// reopen is an `Other` error naming the reopen.
pub(crate) fn open_regular(
    path: &Path,
    symlinks: LeafSymlinks,
) -> io::Result<Option<(File, Metadata)>> {
    let Some((anchor, _)) = pin_regular(path, symlinks)? else {
        return Ok(None);
    };
    let file = reopen_pinned(&anchor)?;
    let meta = file.metadata()?;
    Ok(Some((file, meta)))
}

/// Resolve `path` with `O_PATH` and keep it only when it is a regular file.
fn pin_regular(path: &Path, symlinks: LeafSymlinks) -> io::Result<Option<(File, Metadata)>> {
    let flags = libc::O_PATH
        | match symlinks {
            LeafSymlinks::Follow => 0,
            LeafSymlinks::Reject => libc::O_NOFOLLOW,
        };
    let anchor = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    let meta = anchor.metadata()?;
    Ok(meta.is_file().then_some((anchor, meta)))
}

/// Reopen a pinned inode for reading. The procfs link resolves to the pinned
/// inode itself, so a rename or replacement at the path cannot redirect it.
fn reopen_pinned(anchor: &File) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", anchor.as_raw_fd()))
        .map_err(|e| io::Error::other(format!("cannot reopen the pinned file through procfs: {e}")))
}

/// Read a whole regular file of at most `limit` bytes. A non-regular entry
/// (with `Reject`, a leaf symlink too) yields `None`; a longer file is an
/// `InvalidData` error naming the limit, which `is_over_limit` identifies,
/// and no more than `limit` bytes are buffered.
///
/// The pin and reopen are `open_regular`'s, with the size checked on the
/// pinned inode before any readable open, so an oversized file reports its
/// size even when it could not be read. Only a read that fills `limit`
/// probes one byte further. `NotFound` means only the path lookup missed, so
/// a caller cannot mistake an existing file for an absent one.
pub(crate) fn read_regular(
    path: &Path,
    symlinks: LeafSymlinks,
    limit: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some((anchor, meta)) = pin_regular(path, symlinks)? else {
        return Ok(None);
    };
    if meta.len() > limit {
        return Err(over_limit(limit));
    }
    let mut file = reopen_pinned(&anchor)?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    (&mut file).take(limit).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).is_ok_and(|read| read == limit) && probe_byte(&mut file)? {
        return Err(over_limit(limit));
    }
    Ok(Some(bytes))
}

/// Whether one more byte is readable, retrying an interrupted read.
fn probe_byte(file: &mut File) -> io::Result<bool> {
    loop {
        match file.read(&mut [0]) {
            Ok(read) => return Ok(read != 0),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The payload of `read_regular`'s over-limit error.
#[derive(Debug)]
struct OverLimit(u64);

impl std::fmt::Display for OverLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exceeds the {}-byte file limit", self.0)
    }
}

impl std::error::Error for OverLimit {}

fn over_limit(limit: u64) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, OverLimit(limit))
}

/// Whether `error` is `read_regular` refusing a file over its limit, rather
/// than any other `InvalidData` an I/O layer could report.
pub(crate) fn is_over_limit(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<OverLimit>().is_some())
}
