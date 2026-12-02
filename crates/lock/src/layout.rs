//! Lock locations and directory-relative file opens shared with rustc-guard.
//! Only the lock owner creates the state directory. The guard can create the
//! compile lease inside an existing, validated directory.
//!
//! The directory a caller passes to [`LockLayout::lock`] and
//! [`LockLayout::compile`] must be the one that layout's
//! [`LockLayout::directory`] opened; its descriptor stays authoritative after
//! the directory's pathname is replaced.

use std::ffi::{CString, OsStr};
use std::fs::{File, Permissions};
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::Path;

use crate::protocol::{COMPILE_LOCK_FILE, LOCK_FILE, STATE_DIRECTORY};

#[derive(Debug)]
pub struct PrivateDir(File);

impl PrivateDir {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_validated(path, false)
    }

    pub fn create(path: &Path) -> io::Result<Self> {
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        Self::open_validated(path, true)
    }

    fn open_validated(path: &Path, tighten: bool) -> io::Result<Self> {
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid takes no pointers.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "directory has another owner",
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            if !tighten {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "directory is not private",
                ));
            }
            file.set_permissions(Permissions::from_mode(0o700))?;
        }
        Ok(Self(file))
    }

    /// For APIs without a dirfd form, including Unix socket bind and the
    /// queue's shared publication helpers. Keep this directory open while
    /// using the path so replacement of its original name cannot redirect it.
    pub fn fd_path(&self) -> std::path::PathBuf {
        format!("/proc/self/fd/{}", self.0.as_raw_fd()).into()
    }

    fn key(&self) -> io::Result<String> {
        let meta = self.0.metadata()?;
        Ok(format!("brokkr-lock-{:x}-{:x}", meta.dev(), meta.ino()))
    }

    pub fn file(&self, name: &OsStr, create: bool) -> io::Result<File> {
        if Path::new(name).file_name() != Some(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a lock filename",
            ));
        }
        let name = CString::new(name.as_bytes())?;
        let mut flags = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        flags |= if create {
            libc::O_RDWR | libc::O_CREAT
        } else {
            libc::O_RDONLY
        };
        // SAFETY: the directory is held open and name is NUL-terminated.
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), flags, 0o600) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat just returned this owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a regular lock file owned by this user with one link",
            ));
        }
        Ok(file)
    }
}

/// The names derived from a single global lock location. Scratch locks use
/// their own filename to derive independent queue names.
#[derive(Debug)]
pub struct LockLayout {
    lock: std::path::PathBuf,
}

impl LockLayout {
    pub fn home(home: &Path) -> Self {
        Self::at(&home.join(STATE_DIRECTORY).join(LOCK_FILE))
    }

    pub fn at(lock: &Path) -> Self {
        Self {
            lock: lock.to_owned(),
        }
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock
    }

    pub fn queue_name(&self) -> std::ffi::OsString {
        if self.lock.file_name() == Some(OsStr::new(LOCK_FILE)) {
            return "queue".into();
        }
        let mut name = self.lock.file_name().unwrap_or_default().to_owned();
        name.push(".queue");
        name
    }

    pub fn lock(&self, dir: &PrivateDir, create: bool) -> io::Result<File> {
        dir.file(self.lock.file_name().unwrap_or_default(), create)
    }

    pub fn compile_path(&self) -> std::path::PathBuf {
        self.lock.with_file_name(COMPILE_LOCK_FILE)
    }

    pub fn compile(&self, dir: &PrivateDir) -> io::Result<File> {
        dir.file(OsStr::new(COMPILE_LOCK_FILE), true)
    }

    pub fn directory(&self, create: bool) -> io::Result<PrivateDir> {
        let path = self
            .lock
            .parent()
            .ok_or_else(|| io::Error::other("the lock file has no parent directory"))?;
        if create {
            PrivateDir::create(path)
        } else {
            PrivateDir::open(path)
        }
    }

    fn runtime_parent() -> std::path::PathBuf {
        // The logind directory is host-local and the same across a user's
        // sessions. It must be owned by the caller and private.
        Path::new("/run/user").join(unsafe { libc::geteuid() }.to_string())
    }

    pub fn runtime(state: &PrivateDir, create: bool) -> io::Result<PrivateDir> {
        let base = PrivateDir::open(&Self::runtime_parent())?;
        let path = base.fd_path().join(state.key()?);
        if create {
            PrivateDir::create(&path)
        } else {
            PrivateDir::open(&path)
        }
    }

    pub fn socket_fallback(state: &PrivateDir, create: bool) -> io::Result<PrivateDir> {
        let path = state.fd_path().join("lock");
        if create {
            PrivateDir::create(&path)
        } else {
            PrivateDir::open(&path)
        }
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn queue_names_distinguish_locks_in_one_directory() {
        let dir = Path::new("/home/me/state");
        let first = LockLayout::at(&dir.join("one"));
        let second = LockLayout::at(&dir.join("two"));
        assert_ne!(first.queue_name(), second.queue_name());
    }
}
