//! Descriptor-relative filesystem access for copy steps: every walk of a
//! source, a destination or a staging container goes through directories
//! already opened and checked, never through a full path looked up again.
//!
//! A [`Dir`] is an `O_PATH` descriptor, so a search-only directory can still
//! anchor lookups; enumeration, fsync and mode changes open a fresh readable
//! description of it (a duplicated descriptor would share the stream offset).
//! The path a `Dir` carries is for messages only.
//!
//! Mount ids (`statx` `STATX_MNT_ID`, Linux 5.8) are how a walk refuses to
//! cross a mount, so a kernel that does not report them refuses copy steps
//! rather than fall back to comparing devices, which a bind mount of the same
//! filesystem passes. Source containment uses `openat2` `RESOLVE_BENEATH`
//! (Linux 5.6).

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

/// Where an object sits in the namespace: its mount, device and inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ident {
    pub mnt: u64,
    pub dev: u64,
    pub ino: u64,
}

impl Ident {
    /// The object, whichever mount it is reached through.
    pub(super) fn object(self) -> (u64, u64) {
        (self.dev, self.ino)
    }
}

/// What `fstatat` reports about one entry, link not followed.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stat {
    mode: u32,
    pub dev: u64,
    pub ino: u64,
}

impl Stat {
    fn of(st: &libc::stat) -> Self {
        Self {
            mode: st.st_mode,
            dev: st.st_dev,
            ino: st.st_ino,
        }
    }

    pub(super) fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }

    pub(super) fn is_file(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFREG
    }

    /// The permission bits, set-ID and sticky included.
    pub(super) fn perm(&self) -> u32 {
        self.mode & 0o7777
    }

    pub(super) fn object(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }
}

/// The system calls a fault plan can fail, one per kind of effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    /// `openat`, including the readable descriptions enumeration, fsync and
    /// mode changes open.
    Open,
    /// `openat2` beneath a directory.
    Beneath,
    /// `statx` for an identity.
    Ident,
    /// `fstatat` and `fstat`.
    Stat,
    Mkdir,
    Unlink,
    Rmdir,
    Rename,
    /// `fsync` of a directory or a staged file.
    Fsync,
}

#[cfg(test)]
impl Op {
    pub(super) const ALL: [Self; 9] = [
        Self::Open,
        Self::Beneath,
        Self::Ident,
        Self::Stat,
        Self::Mkdir,
        Self::Unlink,
        Self::Rmdir,
        Self::Rename,
        Self::Fsync,
    ];
}

#[cfg(not(test))]
mod fault {
    #[inline]
    pub(super) fn hit(_: super::Op) -> Option<i32> {
        None
    }

    #[inline]
    pub(super) fn renamed() {}
}

/// The injected failure for `op`, if the fault plan has one.
#[inline]
fn injected(op: Op) -> io::Result<()> {
    match fault::hit(op) {
        Some(errno) => Err(io::Error::from_raw_os_error(errno)),
        None => Ok(()),
    }
}

/// `fsync` a staged file.
pub(super) fn sync_file(file: &File) -> io::Result<()> {
    injected(Op::Fsync)?;
    crate::fs_sync::sync_all(file)
}

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in a path"))
}

fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

fn openat(dir: RawFd, name: &OsStr, flags: libc::c_int, mode: libc::c_uint) -> io::Result<OwnedFd> {
    let name = cstr(name)?;
    injected(Op::Open)?;
    // SAFETY: a valid directory descriptor (or AT_FDCWD) and a NUL-terminated
    // name; a returned descriptor is owned by nothing else.
    let fd = check(unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC, mode) })?;
    // SAFETY: `fd` was just returned by openat and is not owned elsewhere.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn ident_of(fd: RawFd) -> io::Result<Ident> {
    injected(Op::Ident)?;
    // SAFETY: a zeroed statx is a valid output buffer; the empty path with
    // AT_EMPTY_PATH addresses the descriptor itself.
    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
    check(unsafe {
        libc::statx(
            fd,
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID | libc::STATX_INO,
            &raw mut stx,
        )
    })?;
    if stx.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the kernel does not report mount ids (copy steps need Linux 5.8 or later)",
        ));
    }
    Ok(Ident {
        mnt: stx.stx_mnt_id,
        dev: libc::makedev(stx.stx_dev_major, stx.stx_dev_minor),
        ino: stx.stx_ino,
    })
}

/// The identity of an open file.
pub(super) fn file_ident(file: &File) -> io::Result<Ident> {
    ident_of(file.as_raw_fd())
}

/// An open, checked directory.
pub(super) struct Dir {
    fd: OwnedFd,
    path: PathBuf,
}

impl Dir {
    /// Open the directory `path` names, following links on the way: the
    /// anchors (a canonical destination parent, the project root).
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let fd = openat(
            libc::AT_FDCWD,
            path.as_os_str(),
            libc::O_PATH | libc::O_DIRECTORY,
            0,
        )?;
        Ok(Self {
            fd,
            path: path.to_path_buf(),
        })
    }

    /// Open `rel` beneath `self`, the kernel refusing any resolution that
    /// leaves it (`..`, an absolute link, a link out) or uses a magic link.
    pub(super) fn beneath(&self, rel: &Path) -> io::Result<Self> {
        let rel_os = if rel.as_os_str().is_empty() {
            OsStr::new(".")
        } else {
            rel.as_os_str()
        };
        let name = cstr(rel_os)?;
        // SAFETY: open_how is plain integers; all-zero is a valid value.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
        how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS;
        injected(Op::Beneath)?;
        // SAFETY: a valid directory descriptor, a NUL-terminated name and an
        // open_how of the size passed.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.fd.as_raw_fd(),
                name.as_ptr(),
                &raw const how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENOSYS) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the kernel has no openat2 (copy steps need Linux 5.8 or later)",
                ));
            }
            return Err(e);
        }
        let fd = libc::c_int::try_from(rc)
            .map_err(|_| io::Error::other("openat2 returned no descriptor"))?;
        // SAFETY: `fd` was just returned by openat2 and is not owned elsewhere.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self {
            fd,
            path: self.path.join(rel),
        })
    }

    /// The child directory `name`, never through a link.
    pub(super) fn child(&self, name: &OsStr) -> io::Result<Self> {
        let fd = openat(
            self.fd.as_raw_fd(),
            name,
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            0,
        )?;
        Ok(Self {
            fd,
            path: self.path.join(name),
        })
    }

    /// A second handle on this directory.
    pub(super) fn reopen(&self) -> io::Result<Self> {
        let fd = openat(
            self.fd.as_raw_fd(),
            OsStr::new("."),
            libc::O_PATH | libc::O_DIRECTORY,
            0,
        )?;
        Ok(Self {
            fd,
            path: self.path.clone(),
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The display path of the entry `name` in this directory.
    pub(super) fn join(&self, name: &OsStr) -> PathBuf {
        self.path.join(name)
    }

    pub(super) fn ident(&self) -> io::Result<Ident> {
        ident_of(self.fd.as_raw_fd())
    }

    /// The entry `name`, a link not followed; `None` when absent.
    pub(super) fn stat_at(&self, name: &OsStr) -> io::Result<Option<Stat>> {
        let c = cstr(name)?;
        // SAFETY: a zeroed stat is a valid output buffer; valid descriptor
        // and NUL-terminated name.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        injected(Op::Stat)?;
        let rc = unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                &raw mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            return Ok(Some(Stat::of(&st)));
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(e)
        }
    }

    /// This directory's own mode and identity.
    pub(super) fn stat(&self) -> io::Result<Stat> {
        // SAFETY: as in `stat_at`, the descriptor itself.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        injected(Op::Stat)?;
        check(unsafe { libc::fstat(self.fd.as_raw_fd(), &raw mut st) })?;
        Ok(Stat::of(&st))
    }

    /// A fresh readable description of this directory, for enumeration,
    /// fsync and mode changes.
    fn readable(&self) -> io::Result<File> {
        let fd = openat(
            self.fd.as_raw_fd(),
            OsStr::new("."),
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
        )?;
        Ok(File::from(fd))
    }

    /// The entry names, `.` and `..` excluded, in raw byte order.
    pub(super) fn entries(&self) -> io::Result<Vec<OsString>> {
        let file = self.readable()?;
        let fd: OwnedFd = file.into();
        let raw = std::os::fd::IntoRawFd::into_raw_fd(fd);
        // SAFETY: `raw` is a readable directory descriptor whose ownership
        // passes to the stream, which closedir releases.
        let stream = unsafe { libc::fdopendir(raw) };
        if stream.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: fdopendir failed, so `raw` is still ours to close.
            unsafe { libc::close(raw) };
            return Err(e);
        }
        let mut names = Vec::new();
        let result = loop {
            // errno distinguishes the end of the stream from an error.
            // SAFETY: errno is thread-local.
            unsafe { *libc::__errno_location() = 0 };
            // SAFETY: a stream opened above and not yet closed.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                let errno = io::Error::last_os_error();
                break if errno.raw_os_error() == Some(0) {
                    Ok(())
                } else {
                    Err(errno)
                };
            }
            // SAFETY: readdir returned a valid entry whose name is
            // NUL-terminated and lives until the next readdir.
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
            let bytes = name.to_bytes();
            if bytes != b"." && bytes != b".." {
                names.push(OsString::from_vec(bytes.to_vec()));
            }
        };
        // SAFETY: the stream is open; this closes it and its descriptor.
        unsafe { libc::closedir(stream) };
        result?;
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        Ok(names)
    }

    /// Open the regular file `name` for reading, without following a link
    /// and without blocking, and confirm it is the object that was listed
    /// and on mount `mnt`. `None` when it is not: a link, another type, a
    /// replacement or a mount - foreign, never read.
    pub(super) fn open_file(
        &self,
        name: &OsStr,
        listed: &Stat,
        mnt: u64,
    ) -> io::Result<Option<File>> {
        let fd = match openat(
            self.fd.as_raw_fd(),
            name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        ) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
            Err(e) => return Err(e),
        };
        let file = File::from(fd);
        let meta = file.metadata()?;
        let id = file_ident(&file)?;
        use std::os::unix::fs::MetadataExt as _;
        if !meta.is_file() || meta.dev() != listed.dev || meta.ino() != listed.ino || id.mnt != mnt
        {
            return Ok(None);
        }
        Ok(Some(file))
    }

    /// Create the absent regular file `name`, mode 0600, for writing.
    pub(super) fn create_file(&self, name: &OsStr) -> io::Result<File> {
        let fd = openat(
            self.fd.as_raw_fd(),
            name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o600,
        )?;
        Ok(File::from(fd))
    }

    pub(super) fn mkdir(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
        let c = cstr(name)?;
        injected(Op::Mkdir)?;
        // SAFETY: valid descriptor and NUL-terminated name.
        check(unsafe { libc::mkdirat(self.fd.as_raw_fd(), c.as_ptr(), mode) }).map(drop)
    }

    pub(super) fn unlink(&self, name: &OsStr) -> io::Result<()> {
        let c = cstr(name)?;
        injected(Op::Unlink)?;
        // SAFETY: valid descriptor and NUL-terminated name.
        check(unsafe { libc::unlinkat(self.fd.as_raw_fd(), c.as_ptr(), 0) }).map(drop)
    }

    pub(super) fn rmdir(&self, name: &OsStr) -> io::Result<()> {
        let c = cstr(name)?;
        injected(Op::Rmdir)?;
        // SAFETY: valid descriptor and NUL-terminated name.
        check(unsafe { libc::unlinkat(self.fd.as_raw_fd(), c.as_ptr(), libc::AT_REMOVEDIR) })
            .map(drop)
    }

    /// Set this directory's mode and make it durable, through a readable
    /// description, which needs read permission now.
    pub(super) fn set_mode_and_sync(&self, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let file = self.readable()?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        sync_file(&file)
    }

    /// Grant the owner rwx on a directory that may deny reading it, through
    /// procfs: `fchmod` refuses an `O_PATH` descriptor, and `fchmodat` would
    /// follow a link swapped in at the name.
    pub(super) fn grant_owner(&self) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = self.stat()?.perm() | 0o700;
        let proc = PathBuf::from(format!("/proc/self/fd/{}", self.fd.as_raw_fd()));
        std::fs::set_permissions(proc, std::fs::Permissions::from_mode(mode))
    }

    /// Make the entries created or removed in this directory durable.
    pub(super) fn sync(&self) -> io::Result<()> {
        sync_file(&self.readable()?)
    }

    /// Whether `path` still names this directory, through the same mount
    /// (links followed).
    pub(super) fn named_by(&self, path: &Path) -> io::Result<bool> {
        let now = match Self::open(path) {
            Ok(dir) => dir,
            Err(e)
                if matches!(e.kind(), io::ErrorKind::NotFound)
                    || e.raw_os_error() == Some(libc::ENOTDIR) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        Ok(now.ident()? == self.ident()?)
    }

    /// The objects from this directory up to the namespace root, itself
    /// first, by walking `..` from the descriptor. The walk ends where `..`
    /// makes no progress (same mount, device and inode).
    pub(super) fn ancestry(&self) -> io::Result<Vec<(u64, u64)>> {
        let mut chain = Vec::new();
        let mut here = openat(
            self.fd.as_raw_fd(),
            OsStr::new("."),
            libc::O_PATH | libc::O_DIRECTORY,
            0,
        )?;
        let mut id = ident_of(here.as_raw_fd())?;
        for _ in 0..4096 {
            chain.push(id.object());
            let up = openat(
                here.as_raw_fd(),
                OsStr::new(".."),
                libc::O_PATH | libc::O_DIRECTORY,
                0,
            )?;
            let up_id = ident_of(up.as_raw_fd())?;
            if up_id == id {
                return Ok(chain);
            }
            here = up;
            id = up_id;
        }
        Err(io::Error::other(
            "the directory chain has no root within 4096 levels",
        ))
    }

    pub(super) fn raw(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// `renameat2` between two directories.
pub(super) fn rename(
    from: &Dir,
    from_name: &OsStr,
    to: &Dir,
    to_name: &OsStr,
    flags: libc::c_uint,
) -> io::Result<()> {
    let a = cstr(from_name)?;
    let b = cstr(to_name)?;
    injected(Op::Rename)?;
    // SAFETY: valid directory descriptors and NUL-terminated names.
    check(unsafe { libc::renameat2(from.raw(), a.as_ptr(), to.raw(), b.as_ptr(), flags) })?;
    fault::renamed();
    Ok(())
}

/// The fault plan tests arm; a no-op outside tests.
#[cfg(test)]
#[path = "fs_fault.rs"]
pub(super) mod fault;
