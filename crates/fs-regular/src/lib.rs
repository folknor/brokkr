//! Regular-file opens that type-check before any readable open.
//!
//! Shared by brokkr, whose `fs_probe` re-exports it, and the results
//! server's deploy loader. Every open here resolves the path with `O_PATH`, which pins
//! the inode without opening a FIFO or invoking a device driver or socket,
//! and reopens only a regular inode through procfs, so reading an accepted
//! file needs procfs. The reopen walks `thread-self/fd/N` from a `/proc`
//! descriptor first checked to be a procfs root (filesystem magic and root
//! inode), so a `/proc` that is a plain directory, or a link into another
//! process's procfs entry, is refused before any readable open. The reopened
//! descriptor is still checked to be the pinned inode (device and inode
//! number) before any caller reads it. An overmount inside a genuine procfs
//! needs mount privilege in our namespace and is not defended against.

use std::ffi::CString;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

/// How to open a symlink at the final path component.
#[derive(Clone, Copy)]
pub enum LeafSymlinks {
    Follow,
    Reject,
}

/// Open a regular file for reading. A non-regular entry (with `Reject`, a
/// leaf symlink too) yields `None` without ever being opened for I/O, so a
/// FIFO cannot block and a device driver or socket is never invoked.
///
/// The path is resolved once with `O_PATH`, and only a regular inode is
/// reopened through `thread-self/fd` under a verified procfs root; the returned metadata is the readable
/// descriptor's. `NotFound` means only the path lookup missed; a failed
/// reopen is an `Other` error naming the reopen.
pub fn open_regular(path: &Path, symlinks: LeafSymlinks) -> io::Result<Option<(File, Metadata)>> {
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
    ProcRoot::acquire()
        .and_then(|root| pin.reopen_verified(&root))
        .map_err(|source| io::Error::other(ReopenError(source)))
}

// The outer kind distinguishes a procfs failure from a missing input path.
// Keep the syscall error available to callers through the source chain.
#[derive(Debug)]
struct ReopenError(io::Error);

impl std::fmt::Display for ReopenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot reopen the pinned file through procfs: {}",
            self.0
        )
    }
}

impl std::error::Error for ReopenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

// The staged API below exists for a caller that checks a deadline after
// every syscall (the sluggrs font sampler): each stage performs exactly one
// syscall, so the caller can stop between them. The stages are opaque types
// so a `RegularPin` can only come from an `O_PATH` pin that inspected as a
// regular file.

/// A path resolved with `O_PATH`: one `open` syscall, no I/O open.
pub struct PathPin(File);

/// What a `PathPin` turned out to be.
pub enum Pinned {
    Regular(RegularPin),
    /// A directory, device, FIFO, socket or (with `Reject`) leaf symlink,
    /// never opened for I/O.
    Other(Metadata),
}

/// A pinned regular inode, the only thing that can be reopened for reading.
pub struct RegularPin {
    anchor: File,
    meta: Metadata,
}

/// A readable descriptor opened from a `RegularPin`, not yet checked to be
/// the pinned inode.
pub struct PendingReopen {
    file: File,
    dev: u64,
    ino: u64,
}

impl PathPin {
    /// Take an O_PATH descriptor resolved under a caller's traversal policy.
    pub fn from_file(file: File) -> Self {
        Self(file)
    }

    pub fn open(path: &Path, symlinks: LeafSymlinks) -> io::Result<Self> {
        let flags = libc::O_PATH
            | match symlinks {
                LeafSymlinks::Follow => 0,
                LeafSymlinks::Reject => libc::O_NOFOLLOW,
            };
        OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .map(Self::from_file)
    }

    /// One `fstat` on the pin.
    pub fn inspect(self) -> io::Result<Pinned> {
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
    pub fn meta(&self) -> &Metadata {
        &self.meta
    }

    /// Reopen through a verified procfs root and check the resulting inode.
    pub fn reopen_verified(&self, root: &ProcRoot) -> io::Result<(File, Metadata)> {
        self.reopen(root)?.verify()
    }

    /// One readable nonblocking `openat` of `thread-self/fd/N` under the
    /// verified procfs root. The procfs link resolves to the pinned inode
    /// itself, so a rename or replacement at the path cannot redirect it;
    /// `PendingReopen::verify` checks that. `thread-self` rather than `self`,
    /// so a thread with a private descriptor table reads its own `N`.
    pub fn reopen(&self, root: &ProcRoot) -> io::Result<PendingReopen> {
        use std::os::unix::fs::MetadataExt as _;
        let name = CString::new(format!("thread-self/fd/{}", self.anchor.as_raw_fd()))
            .map_err(io::Error::other)?;
        // SAFETY: a live directory descriptor and a NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                root.0.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_LARGEFILE,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh descriptor this call owns.
        let file = unsafe { File::from_raw_fd(fd) };
        Ok(PendingReopen {
            file,
            dev: self.meta.dev(),
            ino: self.meta.ino(),
        })
    }
}

impl PendingReopen {
    /// One `fstat` on the readable descriptor, refusing anything but the
    /// pinned regular inode with an error `is_not_pinned` identifies. Under a
    /// verified procfs root this is a backstop, not the only defence.
    pub fn verify(self) -> io::Result<(File, Metadata)> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = self.file.metadata()?;
        if !meta.is_file() || meta.dev() != self.dev || meta.ino() != self.ino {
            return Err(io::Error::other(NotPinned));
        }
        Ok((self.file, meta))
    }
}

/// The payload of `verify`'s identity refusal.
#[derive(Debug)]
struct NotPinned;

impl std::fmt::Display for NotPinned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the reopened descriptor is not the pinned file")
    }
}

impl std::error::Error for NotPinned {}

/// Whether `error` is `PendingReopen::verify` refusing a descriptor that is
/// not the pinned inode, rather than a failed `fstat`.
pub fn is_not_pinned(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<NotPinned>().is_some())
}

/// procfs's root inode number, fixed by the kernel UAPI (`PROCFS_ROOT_INO`
/// in `linux/fs.h`); the libc crate does not export it.
const PROCFS_ROOT_INO: u64 = 1;

/// `/proc` pinned with `O_PATH`, not yet checked: one `openat`.
pub struct ProcCandidate(File);

/// A pinned `/proc` whose filesystem is procfs, not yet checked to be the
/// root of that procfs.
pub struct ProcTyped(File);

/// A `/proc` descriptor verified to be a procfs root, so a lookup of
/// `thread-self` under it is the kernel's own, not a planted link.
pub struct ProcRoot(File);

impl ProcCandidate {
    pub fn open() -> io::Result<Self> {
        Self::open_path(Path::new("/proc"))
    }

    /// `open` at another path, so a test can offer a substitute `/proc`.
    pub fn open_path(path: &Path) -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(path)
            .map(Self)
    }

    /// One `fstatfs`: the descriptor must be on procfs.
    pub fn check_type(self) -> io::Result<ProcTyped> {
        // SAFETY: a plain-data out-parameter, fully written on success.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: a live descriptor and a valid out-parameter.
        if unsafe { libc::fstatfs(self.0.as_raw_fd(), &raw mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The field and constant widths differ between libc targets.
        #[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
        if stat.f_type as i128 != libc::PROC_SUPER_MAGIC as i128 {
            return Err(io::Error::other("/proc is not procfs"));
        }
        Ok(ProcTyped(self.0))
    }
}

impl ProcTyped {
    /// One `fstat`: the descriptor must be the procfs root directory, not a
    /// subdirectory such as another process's entry.
    pub fn check_root(self) -> io::Result<ProcRoot> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = self.0.metadata()?;
        if !meta.is_dir() || meta.ino() != PROCFS_ROOT_INO {
            return Err(io::Error::other("/proc is not the root of a procfs"));
        }
        Ok(ProcRoot(self.0))
    }
}

impl ProcRoot {
    /// All three `/proc` stages, for a caller without a deadline.
    pub fn acquire() -> io::Result<Self> {
        ProcCandidate::open()?.check_type()?.check_root()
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
pub fn read_regular(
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
pub fn is_over_limit(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<OverLimit>().is_some())
}

#[cfg(test)]
brokkr_test_scratch::declare!(SCRATCH, root = "../..");

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::FileTypeExt as _;

    #[test]
    fn a_regular_open_refuses_special_files_before_opening_them() {
        let root = crate::SCRATCH.dir("fs_regular", "open_regular");
        let socket = root.join("socket");
        // The scratch path can exceed SUN_LEN, so bind through a short
        // procfs name for the directory.
        let dir = File::open(&root).unwrap();
        let short = format!("/proc/self/fd/{}/socket", dir.as_raw_fd());
        let _listener = std::os::unix::net::UnixListener::bind(short).unwrap();
        assert!(
            std::fs::symlink_metadata(&socket)
                .unwrap()
                .file_type()
                .is_socket()
        );
        // An open for I/O of a socket fails with ENXIO; the pin must not.
        assert!(
            open_regular(&socket, LeafSymlinks::Follow)
                .unwrap()
                .is_none()
        );
        let device = root.join("null");
        std::os::unix::fs::symlink("/dev/null", &device).unwrap();
        assert!(
            open_regular(&device, LeafSymlinks::Follow)
                .unwrap()
                .is_none()
        );
        let fifo = root.join("fifo");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a live NUL-terminated string.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(open_regular(&fifo, LeafSymlinks::Follow).unwrap().is_none());
        let file = root.join("file");
        std::fs::write(&file, b"1234").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(open_regular(&link, LeafSymlinks::Reject).unwrap().is_none());
        let (mut opened, meta) = open_regular(&link, LeafSymlinks::Follow).unwrap().unwrap();
        assert_eq!(meta.len(), 4);
        let mut text = String::new();
        opened.read_to_string(&mut text).unwrap();
        assert_eq!(text, "1234");
        let missing = open_regular(&root.join("missing"), LeafSymlinks::Follow).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_bounded_regular_read_refuses_fifos_and_oversize() {
        let root = crate::SCRATCH.dir("fs_regular", "read_regular");
        let fifo = root.join("fifo");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a live NUL-terminated string.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(
            read_regular(&fifo, LeafSymlinks::Follow, 8)
                .unwrap()
                .is_none()
        );
        let file = root.join("file");
        std::fs::write(&file, b"12345678").unwrap();
        assert_eq!(
            read_regular(&file, LeafSymlinks::Follow, 8)
                .unwrap()
                .unwrap(),
            b"12345678"
        );
        assert_eq!(
            read_regular(&file, LeafSymlinks::Follow, 9)
                .unwrap()
                .unwrap(),
            b"12345678"
        );
        let error = read_regular(&file, LeafSymlinks::Follow, 7).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(is_over_limit(&error));
        assert!(!is_over_limit(&io::Error::new(
            io::ErrorKind::InvalidData,
            "other"
        )));
        let link = root.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(
            read_regular(&link, LeafSymlinks::Reject, 8)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            read_regular(&link, LeafSymlinks::Follow, 8)
                .unwrap()
                .unwrap(),
            b"12345678"
        );
        assert!(
            read_regular(&root, LeafSymlinks::Follow, 8)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_reopen_runs_only_under_a_procfs_root() {
        let root = crate::SCRATCH.dir("fs_regular", "proc_root");
        // A plain directory, as in a chroot without procfs, fails the type.
        assert!(
            ProcCandidate::open_path(&root)
                .unwrap()
                .check_type()
                .is_err()
        );
        // A procfs entry that is not the root, as a planted link to another
        // process's directory would be, fails the root check.
        let typed = ProcCandidate::open_path(Path::new("/proc/self"))
            .unwrap()
            .check_type()
            .unwrap();
        assert!(typed.check_root().is_err());
        let file = root.join("file");
        std::fs::write(&file, b"abc").unwrap();
        let Pinned::Regular(pin) = PathPin::open(&file, LeafSymlinks::Follow)
            .unwrap()
            .inspect()
            .unwrap()
        else {
            panic!("a regular file pins as regular");
        };
        let proc_root = ProcRoot::acquire().unwrap();
        let (mut opened, meta) = pin.reopen(&proc_root).unwrap().verify().unwrap();
        assert_eq!(meta.len(), 3);
        let mut text = String::new();
        opened.read_to_string(&mut text).unwrap();
        assert_eq!(text, "abc");
        assert!(!is_not_pinned(&io::Error::other("other")));
    }
}
