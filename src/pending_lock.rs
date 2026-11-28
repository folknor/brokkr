//! Publication and inspection of flock files. Each store owns
//! its final names, records and durability policy.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// The staging suffix for a lock file that has yet to be published.
pub(crate) const PENDING_EXT: &str = "pending";
const PENDING_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
#[expect(
    clippy::enum_variant_names,
    reason = "the variants name open modes, which all read"
)]
pub(crate) enum LockAccess {
    ReadOnly,
    ReadWrite,
    ReadWriteCreate,
}

/// Publish the open file description only after taking its flock. The caller
/// supplies the rename so each store can use its own no-clobber and filesystem
/// requirements.
pub(crate) fn publish(
    pending: &Path,
    final_path: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<File> {
    publish_with(pending, final_path, |_| Ok(()), rename).map_err(|error| match error {
        PublishError::Raced(error) | PublishError::Failed(error) => error,
    })
}

pub(crate) enum PublishError {
    /// A sweeper holds the pending flock or the pending name is already gone.
    Raced(io::Error),
    Failed(io::Error),
}

/// Initialize the record after taking the flock and before publishing its
/// name. Report a sweep race separately so callers can retry on a fresh name.
pub(crate) fn publish_with(
    pending: &Path,
    final_path: &Path,
    prepare: impl FnOnce(&mut File) -> io::Result<()>,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<File, PublishError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(pending)
        .map_err(PublishError::Failed)?;
    // A flock error gives us no lock ownership. Leave the name for a later
    // sweep, just as when a sweeper already holds it.
    if !try_exclusive(&file).map_err(PublishError::Failed)? {
        return Err(PublishError::Raced(io::Error::from_raw_os_error(
            libc::EWOULDBLOCK,
        )));
    }
    if let Err(error) = prepare(&mut file) {
        drop(fs::remove_file(pending));
        return Err(PublishError::Failed(error));
    }
    // The pending name may already be gone if a sweep won the flock first.
    // Clean up other rename failures while we still hold the flock.
    if let Err(error) = rename(pending, final_path) {
        if error.kind() == io::ErrorKind::NotFound {
            return Err(PublishError::Raced(error));
        }
        drop(fs::remove_file(pending));
        return Err(PublishError::Failed(error));
    }
    Ok(file)
}

/// Open a regular file without following a final symlink or blocking on a
/// FIFO before we can check its type. A permanent mutex can be created if
/// absent. An orphan registration can be claimed with read access alone.
pub(crate) fn open_lock(path: &Path, access: LockAccess) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(!matches!(access, LockAccess::ReadOnly))
        .create(matches!(access, LockAccess::ReadWriteCreate))
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular file",
            crate::output::path(path)
        )));
    }
    Ok(file)
}

/// `Ok(false)` establishes contention. Other errors convey no liveness proof.
pub(crate) fn try_exclusive(file: &File) -> io::Result<bool> {
    try_flock(file, libc::LOCK_EX)
}

/// A shared probe conflicts with an exclusive holder, even with other shared
/// probes in progress.
pub(crate) fn try_shared(file: &File) -> io::Result<bool> {
    try_flock(file, libc::LOCK_SH)
}

fn try_flock(file: &File, operation: libc::c_int) -> io::Result<bool> {
    loop {
        // SAFETY: the caller keeps this open descriptor alive.
        if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EWOULDBLOCK) => return Ok(false),
            _ => return Err(error),
        }
    }
}

/// Best effort. Check age before flocking so a sweep leaves fresh publishers
/// alone.
pub(crate) fn sweep_pending(path: &Path, access: LockAccess, now: impl FnOnce() -> SystemTime) {
    sweep_if(path, access, |metadata| {
        let Ok(modified) = metadata.modified() else {
            return false;
        };
        // Allow small clock skew without keeping far-future residue until the
        // clock catches up. The flock still protects a publisher that took it.
        let distance = match now().duration_since(modified) {
            Ok(age) => age,
            Err(ahead) => ahead.duration(),
        };
        distance >= PENDING_GRACE
    });
}

/// Best-effort removal of a published record whose exclusive flock is free.
pub(crate) fn sweep_unlocked(path: &Path, access: LockAccess) {
    sweep_if(path, access, |_| true);
}

fn sweep_if(path: &Path, access: LockAccess, eligible: impl FnOnce(&Metadata) -> bool) {
    let Ok(file) = open_lock(path, access) else {
        return;
    };
    let Ok(metadata) = file.metadata() else {
        return;
    };
    // Hold the flock through removal of the same file we inspected.
    if eligible(&metadata)
        && matches!(try_exclusive(&file), Ok(true))
        && let Ok(named) = fs::symlink_metadata(path)
        && (named.dev(), named.ino()) == (metadata.dev(), metadata.ino())
    {
        drop(fs::remove_file(path));
    }
}
