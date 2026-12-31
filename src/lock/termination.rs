//! Serializes direct signals with retirement of the named acquisition.
//!
//! The holder owns the first byte's OFD lock for the service lifetime. The
//! second byte serializes its retirement with direct signals. Kernel-owned
//! locks release when either process exits, including on SIGKILL.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use super::service::{removal_warning, remove_file};
use crate::output::ConsoleSession;
use brokkr_lock::AcqId;
use brokkr_lock::{LockLayout, PrivateDir};

const ACTIVE: libc::off_t = 0;
const SIGNAL: libc::off_t = 1;
const SUFFIX: &str = ".stop";

fn path(dir: &PrivateDir, id: &AcqId) -> PathBuf {
    dir.fd_path().join(format!("{}{SUFFIX}", id.as_str()))
}

fn byte_lock(file: &File, command: libc::c_int, byte: libc::off_t) -> io::Result<bool> {
    crate::ofd_lock::byte_lock(file.as_raw_fd(), command, byte)
}

pub(super) struct Owner {
    active: File,
    retirement: File,
    path: PathBuf,
}

impl Owner {
    pub(super) fn start(
        console: &ConsoleSession,
        dir: &PrivateDir,
        id: &AcqId,
    ) -> io::Result<Self> {
        let path = path(dir, id);
        let active = File::options()
            .read(true)
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(&path)?;
        let result = open(&path).and_then(|retirement| {
            byte_lock(&active, libc::F_OFD_SETLK, ACTIVE)?;
            Ok(retirement)
        });
        match result {
            Ok(retirement) => Ok(Self {
                active,
                retirement,
                path,
            }),
            Err(error) => {
                remove_file(console, &path);
                Err(error)
            }
        }
    }

    /// Only failure to exclude signalers requires the process to stop.
    pub(super) fn retire(self) -> (io::Result<()>, Option<String>) {
        let Self {
            active,
            retirement,
            path,
        } = self;
        // Close the active description while still excluding signalers.
        let excluded = byte_lock(&retirement, libc::F_OFD_SETLKW, SIGNAL);
        drop(active);
        let warning = removal_warning(&path);
        drop(retirement);
        (excluded.map(|_| ()), warning)
    }
}

fn open(path: &Path) -> io::Result<File> {
    use crate::pending_lock::{LockAccess, open_lock};

    let file = open_lock(path, LockAccess::ReadWrite)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no pointers.
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a private regular termination file",
        ));
    }
    Ok(file)
}

/// The acquired exclusion lives until the last direct signal has been sent.
pub(crate) struct Permit {
    file: File,
}

impl Permit {
    pub(crate) fn claim(state: &PrivateDir, id: &AcqId) -> io::Result<Option<Self>> {
        let in_dir = |dir: PrivateDir| open(&path(&dir, id));
        let runtime = LockLayout::runtime(state, false).and_then(in_dir);
        let file = match runtime {
            Ok(file) => file,
            Err(runtime_error) => {
                match LockLayout::socket_fallback(state, false).and_then(in_dir) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Err(runtime_error);
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        Self::claim_file(file)
    }

    fn claim_file(file: File) -> io::Result<Option<Self>> {
        byte_lock(&file, libc::F_OFD_SETLK, SIGNAL)?;
        let permit = Self { file };
        Ok(permit.owner_is_active()?.then_some(permit))
    }

    pub(crate) fn owner_is_active(&self) -> io::Result<bool> {
        byte_lock(&self.file, libc::F_OFD_GETLK, ACTIVE)
    }
}

/// The layout's main flock is held while sweeping after an abnormal exit.
pub(super) fn sweep(console: &ConsoleSession, entry: &std::fs::DirEntry, name: &str) {
    let valid = name.strip_suffix(SUFFIX).and_then(AcqId::parse).is_some();
    if valid && entry.file_type().is_ok_and(|kind| kind.is_file()) {
        let path = entry.path();
        if open(&path).is_ok_and(|file| {
            byte_lock(&file, libc::F_OFD_GETLK, ACTIVE).is_ok_and(|active| !active)
        }) {
            remove_file(console, &path);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn retirement_waits_for_the_direct_stop_and_revokes_stale_descriptors() {
        let root = crate::test_scratch::SCRATCH.dir("lock-termination", "retirement");
        let dir = PrivateDir::create(&root).unwrap();
        let id = AcqId::mint().unwrap();
        let owner = Owner::start(&ConsoleSession::new(), &dir, &id).unwrap();
        let name = path(&dir, &id);
        let permit = Permit::claim_file(open(&name).unwrap()).unwrap().unwrap();
        assert!(Permit::claim_file(open(&name).unwrap()).is_err());
        let stale = open(&name).unwrap();
        let (retiring, started) = mpsc::channel();
        let (retired, finished) = mpsc::channel();
        let release = std::thread::spawn(move || {
            retiring.send(()).unwrap();
            retired.send(owner.retire()).unwrap();
        });
        started.recv().unwrap();
        assert_eq!(
            finished
                .recv_timeout(Duration::from_millis(100))
                .unwrap_err(),
            mpsc::RecvTimeoutError::Timeout
        );
        drop(permit);
        let (result, warning) = finished.recv().unwrap();
        result.unwrap();
        assert!(warning.is_none());
        release.join().unwrap();

        let next = AcqId::mint().unwrap();
        let successor = Owner::start(&ConsoleSession::new(), &dir, &next).unwrap();
        assert!(Permit::claim_file(stale).unwrap().is_none());
        assert!(
            Permit::claim_file(open(&path(&dir, &next)).unwrap())
                .unwrap()
                .is_some()
        );
        let (result, warning) = successor.retire();
        result.unwrap();
        assert!(warning.is_none());
    }

    #[test]
    fn failed_unlink_does_not_fail_the_retirement_interlock() {
        let root = crate::test_scratch::SCRATCH.dir("lock-termination", "cleanup");
        let dir = PrivateDir::create(&root).unwrap();
        let id = AcqId::mint().unwrap();
        let owner = Owner::start(&ConsoleSession::new(), &dir, &id).unwrap();
        let name = path(&dir, &id);
        std::fs::rename(&name, root.join("original")).unwrap();
        std::fs::create_dir(&name).unwrap();
        let (result, warning) = owner.retire();
        result.unwrap();
        assert!(
            warning
                .unwrap()
                .contains(&format!("{}{SUFFIX}", id.as_str()))
        );
    }

    #[test]
    fn closed_owner_descriptions_cannot_authorize_a_stop() {
        let root = crate::test_scratch::SCRATCH.dir("lock-termination", "owner-exit");
        let dir = PrivateDir::create(&root).unwrap();
        let id = AcqId::mint().unwrap();
        let owner = Owner::start(&ConsoleSession::new(), &dir, &id).unwrap();
        let name = path(&dir, &id);
        let permit = Permit::claim_file(open(&name).unwrap()).unwrap().unwrap();
        drop(owner);
        assert!(!permit.owner_is_active().unwrap());
        drop(permit);
        assert!(Permit::claim_file(open(&name).unwrap()).unwrap().is_none());
        for entry in std::fs::read_dir(dir.fd_path()).unwrap() {
            let entry = entry.unwrap();
            sweep(
                &ConsoleSession::new(),
                &entry,
                entry.file_name().to_str().unwrap(),
            );
        }
        assert!(!name.exists());
    }
}
