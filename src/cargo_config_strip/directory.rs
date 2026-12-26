//! Descriptor-relative access to a directory brokkr's tree policy edits: the
//! selected Cargo config directory, and the checkout whose toolchain pin
//! `disable_toolchain` moves.

use std::ffi::{CStr, CString};
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(crate) struct Directory {
    pub(crate) path: PathBuf,
    fd: File,
}

impl Directory {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        // Follow a symlinked .cargo as Cargo does. O_PATH needs no directory
        // read permission, and all subsequent operations use this directory.
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(path)?;
        Ok(Self {
            path: path.to_owned(),
            fd,
        })
    }

    pub(super) fn selected_config(&self) -> Option<&'static str> {
        let [legacy, modern] = super::transaction::BASES;
        let legacy_path = Path::new(legacy);
        // Cargo follows the legacy name to decide whether it will open. A
        // socket cannot be opened as a file. A FIFO can, so probe without
        // waiting for a writer. Stripping checks the entry's own type next.
        if self
            .stat(legacy_path, true)
            .ok()
            .flatten()
            .is_some_and(|stat| stat.st_mode & libc::S_IFMT != libc::S_IFSOCK)
            && self
                .open_file(legacy_path, libc::O_RDONLY | libc::O_NONBLOCK)
                .is_ok()
        {
            return Some(legacy);
        }
        self.stat(Path::new(modern), true)
            .ok()
            .flatten()
            .map(|_| modern)
    }

    /// The device and inode of the directory this descriptor holds, whatever
    /// its path names now.
    pub(crate) fn identity(&self) -> io::Result<(u64, u64)> {
        let pinned = self.fd.metadata()?;
        Ok((pinned.dev(), pinned.ino()))
    }

    pub(super) fn still_at_path(&self) -> io::Result<bool> {
        let pinned = self.fd.metadata()?;
        let current = self.path.metadata()?;
        Ok((pinned.dev(), pinned.ino()) == (current.dev(), current.ino()))
    }

    pub(crate) fn stat(&self, path: &Path, follow: bool) -> io::Result<Option<libc::stat>> {
        let name = name(path)?;
        let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: the descriptor and name are live and stat is writable.
        let rc =
            unsafe { libc::fstatat(self.fd.as_raw_fd(), name.as_ptr(), stat.as_mut_ptr(), flags) };
        if rc == 0 {
            // SAFETY: fstatat filled stat on success.
            return Ok(Some(unsafe { stat.assume_init() }));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(error)
        }
    }

    pub(super) fn still_names(&self, path: &Path, meta: &Metadata) -> io::Result<bool> {
        Ok(self
            .stat(path, false)?
            .is_some_and(|stat| same_inode(&stat, meta)))
    }

    /// The path the directory has now, whatever path opened it.
    pub(crate) fn current_path(&self) -> io::Result<PathBuf> {
        std::fs::read_link(self.pinned())
    }

    /// `name`'s last component below this descriptor, for std calls that
    /// take a path. It keeps naming this directory if the checkout is moved
    /// or its spelling redirected, and is no spelling to show anyone.
    pub(crate) fn pinned_entry(&self, name: &Path) -> io::Result<PathBuf> {
        let name = name.file_name().ok_or_else(no_name)?;
        Ok(self.pinned().join(name))
    }

    fn pinned(&self) -> PathBuf {
        PathBuf::from(format!("/proc/thread-self/fd/{}", self.fd.as_raw_fd()))
    }

    pub(crate) fn open_file(&self, path: &Path, flags: libc::c_int) -> io::Result<File> {
        self.open_at(&name(path)?, flags)
    }

    fn open_at(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        // SAFETY: the descriptor and name are live. A create uses mode 0600
        // until the caller has finished writing and applies the final bits.
        let fd = unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
                0o600 as libc::mode_t,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh descriptor we own.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub(crate) fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        rename_at(
            self.fd.as_raw_fd(),
            &name(from)?,
            &name(to)?,
            libc::RENAME_NOREPLACE,
        )
    }

    /// Swap two existing names in one step, so neither is ever missing.
    pub(super) fn exchange(&self, one: &Path, other: &Path) -> io::Result<()> {
        rename_at(
            self.fd.as_raw_fd(),
            &name(one)?,
            &name(other)?,
            libc::RENAME_EXCHANGE,
        )
    }

    pub(crate) fn remove(&self, path: &Path) -> io::Result<()> {
        let name = name(path)?;
        // SAFETY: the descriptor and name are live. unlinkat does not follow
        // a symlink at the final component.
        if unsafe { libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(error)
        }
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        self.open_at(c".", libc::O_RDONLY | libc::O_DIRECTORY)?
            .sync_all()
    }
}

pub(super) fn same_inode(stat: &libc::stat, meta: &Metadata) -> bool {
    (stat.st_dev, stat.st_ino) == (meta.dev(), meta.ino())
}

fn name(path: &Path) -> io::Result<CString> {
    c_path(path.file_name().ok_or_else(no_name)?.as_bytes())
}

fn no_name() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "tree policy path has no file name",
    )
}

fn c_path(path: &[u8]) -> io::Result<CString> {
    CString::new(path).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

pub(super) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    rename_at(
        libc::AT_FDCWD,
        &c_path(from.as_os_str().as_bytes())?,
        &c_path(to.as_os_str().as_bytes())?,
        libc::RENAME_NOREPLACE,
    )
}

fn rename_at(dir: RawFd, from: &CStr, to: &CStr, flags: libc::c_uint) -> io::Result<()> {
    // SAFETY: both names are live and dir is an open descriptor or AT_FDCWD.
    let rc = unsafe { libc::renameat2(dir, from.as_ptr(), dir, to.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
