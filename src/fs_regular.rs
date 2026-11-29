//! Regular-file opens that type-check before any readable open.
//!
//! Std and libc only, because the results-server bin includes this file by
//! path as well as `fs_probe.rs` re-exporting it; its tests live in
//! `fs_probe.rs`. Every open here resolves the path with `O_PATH`, which pins
//! the inode without opening a FIFO or invoking a device driver or socket,
//! and reopens only a regular inode through `/proc/self/fd`, so reading an
//! accepted file needs procfs. The reopened descriptor is checked to be the
//! pinned inode (device and inode number) before any caller reads it.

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
    let Some(pin) = pin_regular(path, symlinks)? else {
        return Ok(None);
    };
    reopen_named(&pin).map(Some)
}

/// Pin and inspect `path`, keeping it only when it is a regular file.
fn pin_regular(path: &Path, symlinks: LeafSymlinks) -> io::Result<Option<RegularPin>> {
    match PathPin::open(path, symlinks)?.inspect()? {
        Pinned::Regular(pin) => Ok(Some(pin)),
        Pinned::Other(_) => Ok(None),
    }
}

/// Both reopen stages, with any failure an `Other` error naming the reopen,
/// so a procfs `NotFound` cannot read as a missing input path.
fn reopen_named(pin: &RegularPin) -> io::Result<(File, Metadata)> {
    pin.reopen()
        .and_then(PendingReopen::verify)
        .map_err(|e| io::Error::other(format!("cannot reopen the pinned file through procfs: {e}")))
}

// The staged API below exists for a caller that checks a deadline after
// every syscall (the sluggrs font sampler): each stage performs exactly one
// syscall, so the caller can stop between them. The stages are opaque types
// so a `RegularPin` can only come from an `O_PATH` pin that inspected as a
// regular file.

/// A path resolved with `O_PATH`: one `open` syscall, no I/O open.
pub(crate) struct PathPin(File);

/// What a `PathPin` turned out to be.
pub(crate) enum Pinned {
    Regular(RegularPin),
    /// A directory, device, FIFO, socket or (with `Reject`) leaf symlink,
    /// never opened for I/O.
    Other(Metadata),
}

/// A pinned regular inode, the only thing that can be reopened for reading.
pub(crate) struct RegularPin {
    anchor: File,
    meta: Metadata,
}

/// A readable descriptor opened from a `RegularPin`, not yet checked to be
/// the pinned inode.
pub(crate) struct PendingReopen {
    file: File,
    dev: u64,
    ino: u64,
}

impl PathPin {
    pub(crate) fn open(path: &Path, symlinks: LeafSymlinks) -> io::Result<Self> {
        let flags = libc::O_PATH
            | match symlinks {
                LeafSymlinks::Follow => 0,
                LeafSymlinks::Reject => libc::O_NOFOLLOW,
            };
        OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .map(Self)
    }

    /// One `fstat` on the pin.
    pub(crate) fn inspect(self) -> io::Result<Pinned> {
        let meta = self.0.metadata()?;
        Ok(if meta.is_file() {
            Pinned::Regular(RegularPin {
                anchor: self.0,
                meta,
            })
        } else {
            Pinned::Other(meta)
        })
    }
}

impl RegularPin {
    /// The pinned inode's metadata, from the `O_PATH` descriptor.
    pub(crate) fn meta(&self) -> &Metadata {
        &self.meta
    }

    /// One readable `open` through `/proc/self/fd`, nonblocking. The procfs
    /// link resolves to the pinned inode itself, so a rename or replacement
    /// at the path cannot redirect it; `PendingReopen::verify` checks that.
    pub(crate) fn reopen(&self) -> io::Result<PendingReopen> {
        use std::os::unix::fs::MetadataExt as _;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(format!("/proc/self/fd/{}", self.anchor.as_raw_fd()))?;
        Ok(PendingReopen {
            file,
            dev: self.meta.dev(),
            ino: self.meta.ino(),
        })
    }
}

impl PendingReopen {
    /// One `fstat` on the readable descriptor, refusing anything but the
    /// pinned regular inode, so a `/proc` that is not procfs cannot hand a
    /// caller a different file. The readable open of whatever such a `/proc`
    /// resolved has already happened by then.
    pub(crate) fn verify(self) -> io::Result<(File, Metadata)> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = self.file.metadata()?;
        if !meta.is_file() || meta.dev() != self.dev || meta.ino() != self.ino {
            return Err(io::Error::other(
                "the reopened descriptor is not the pinned file",
            ));
        }
        Ok((self.file, meta))
    }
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
    let Some(pin) = pin_regular(path, symlinks)? else {
        return Ok(None);
    };
    let size = pin.meta().len();
    if size > limit {
        return Err(over_limit(limit));
    }
    let (mut file, _) = reopen_named(&pin)?;
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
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
