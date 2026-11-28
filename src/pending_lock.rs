//! Publication and inspection of token-named flock files. Each store owns
//! its final names, records and durability policy.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// The staging suffix shared by both stores.
pub(crate) const PENDING_EXT: &str = "pending";
const PENDING_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub(crate) enum LockAccess {
    ReadOnly,
    ReadWrite,
}

/// Publish the open file description only after taking its flock. The caller
/// supplies the rename so each store can use its own no-clobber and filesystem
/// requirements.
pub(crate) fn publish(
    pending: &Path,
    final_path: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(pending)?;
    if !try_exclusive(&file)? {
        // The sweeper owns this flock. Leave the pending name to it.
        return Err(io::Error::from_raw_os_error(libc::EWOULDBLOCK));
    }
    // The pending name may already be gone if a sweep won the flock first.
    // Clean up other rename failures while we still hold the flock.
    if let Err(error) = rename(pending, final_path) {
        if error.kind() != io::ErrorKind::NotFound {
            drop(fs::remove_file(pending));
        }
        return Err(error);
    }
    Ok(file)
}

/// Open a regular file without following a final symlink or blocking on a
/// FIFO before we can check its type. An orphan registration can be claimed
/// with read access alone.
pub(crate) fn open_lock(path: &Path, access: LockAccess) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(matches!(access, LockAccess::ReadWrite))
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
    loop {
        // SAFETY: the caller keeps this open descriptor alive.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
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
/// alone. Hold the acquired flock through removal and check that the name
/// still points to the file we aged and locked.
pub(crate) fn sweep_pending(path: &Path, access: LockAccess, now: impl FnOnce() -> SystemTime) {
    let Ok(file) = open_lock(path, access) else {
        return;
    };
    let Ok(metadata) = file.metadata() else {
        return;
    };
    let Ok(modified) = metadata.modified() else {
        return;
    };
    // Allow small clock skew without keeping far-future residue until the
    // clock catches up. The flock still protects a publisher that took it.
    let distance = match now().duration_since(modified) {
        Ok(age) => age,
        Err(ahead) => ahead.duration(),
    };
    if distance < PENDING_GRACE {
        return;
    }
    if matches!(try_exclusive(&file), Ok(true))
        && let Ok(named) = fs::symlink_metadata(path)
        && (named.dev(), named.ino()) == (metadata.dev(), metadata.ino())
    {
        drop(fs::remove_file(path));
    }
}
