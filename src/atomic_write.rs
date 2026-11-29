//! Atomic file replacement for buffered writes ([`replace`]) and writers
//! that fill a staging file themselves ([`Staged`]). The durable tier
//! ([`replace_durable`], [`create_dir_all_durable`]) also confirms the
//! publication survives a crash when the parent directory is durable.
//!
//! A plain `std::fs::write` truncates first and fills second, so a kill (or a
//! full disk) between the two leaves a truncated file no later run can load.
//! Both paths write a sibling temp file, fsync it, rename it over the target
//! and fsync the directory, the last three through one descriptor of the
//! target's directory, so a reader sees the old bytes or the new ones, never
//! a prefix. A leftover at the temp name (a killed run's file, or a link) is
//! removed before anything writes there: a temp file this module fills itself
//! is then created exclusively, never through a link, and written and
//! published through its descriptor, and a streamed writer is handed a name
//! that holds nothing, so it creates a fresh file. Any temp file must still be
//! the inode at its name and linked nowhere else when it is published, or
//! nothing is published, and one found to be another writer's is left to it.
//! A link put at the name while a streamed writer runs is beyond this. This
//! module is the one copy of that sequence; a hand-rolled temp-and-rename
//! elsewhere is a bug.
//!
//! Two tiers, told apart by what survives a crash (power loss, kernel panic),
//! on a journaling filesystem that keeps a rename atomic:
//!
//! - Atomic ([`replace`], [`Staged::commit`]): the temp file is fsynced before
//!   the rename, so after a crash the target holds the old bytes or the new
//!   ones, never a prefix - or is absent, when it did not exist before.
//!   Whether the new bytes survive is best effort: the directory fsync is
//!   attempted, a failure is warned about and the call still succeeds, since
//!   the target has already changed. A filesystem that refuses directory
//!   fsync outright (`EINVAL`, `EOPNOTSUPP`) is not warned about.
//! - Durable ([`replace_durable`]): success also means the directory fsync
//!   happened, so the new bytes survive a crash - provided the directory
//!   itself is durably reachable, which [`create_dir_all_durable`] establishes
//!   below an anchor the caller vouches for. A failure says whether the
//!   target was replaced ([`DurableError`]).

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const PER_PROCESS_STAGE_PREFIX: &str = "tmp-";

/// Atomically replace `path` with `contents`.
///
/// An existing target is resolved through any symlink first, so the link
/// survives and its target is what gets replaced, and the target's permissions
/// carry over. The temp file is `.<name>.tmp-<pid>-<n>` beside the target - hidden
/// and extension-less, so no `*.toml` directory scan ever picks it up - and is
/// removed on any failure before the rename. Crash survival of the new bytes
/// is best effort (the module doc's atomic tier).
pub(crate) fn replace(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut staged = Staged::per_process(path)?;
    let file = staged.write_new(contents)?;
    staged.finish(Some(file))
}

/// Atomically replace the final entry at `path`, using `mode` when supplied.
/// A symlink at that entry is replaced without reading or writing its target.
pub(crate) fn replace_no_follow(
    path: &Path,
    contents: &[u8],
    mode: Option<u32>,
) -> std::io::Result<()> {
    replace_no_follow_with_log_policy(path, contents, mode, false)
}

/// Remove per-process stages for `target` as spelled, without following its
/// final component. The caller must exclude all writers to that target for
/// the duration of the scan and removal. The target itself is kept.
pub(crate) fn clear_per_process_stages(target: &Path) -> std::io::Result<()> {
    let prefix = format!(
        "{}{PER_PROCESS_STAGE_PREFIX}",
        stage_prefix(&file_name(target)?)
    );
    let dir = match open_dir(parent_dir(target)) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut result = Ok(());
    let mut stages = Vec::new();
    // Finish the listing before unlinking and keep both on the opened directory.
    for entry in std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                result = result.and(Err(e));
                continue;
            }
        };
        let name = entry.file_name();
        if let Some(tail) = name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix.as_str()))
            && let Some((pid, n)) = tail.split_once('-')
            && let (Ok(pid), Ok(n)) = (pid.parse::<u32>(), n.parse::<u64>())
            && pid != 0
            && tail == format!("{pid}-{n}")
        {
            stages.push(name);
        }
    }
    for name in stages {
        result = result.and(clear_at(&dir, &name));
    }
    result
}

/// The same replacement with best-effort durability and cleanup failures
/// sent to the run log. The caller still handles publication errors.
///
/// A regular file at the entry keeps its permissions, read before the temp
/// file exists so the new bytes are never more widely readable than the old
/// ones; a symlink or an absent entry gets the creation default. This is the
/// writer for files brokkr owns under the checkout's `.brokkr`, which a
/// checked-out tree can supply: a link there is replaced, its target never
/// written.
pub(crate) fn replace_no_follow_logged(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mode = regular_mode(path)?;
    replace_no_follow_with_log_policy(path, contents, mode, true)
}

/// The permission bits of the regular file at `path`, not following a final
/// symlink. `None` for a symlink, another file type, or no entry.
fn regular_mode(path: &Path) -> std::io::Result<Option<u32>> {
    let dir = match open_dir(parent_dir(path)) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match stat_at(&dir, &file_name(path)?, false) {
        Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFREG => Ok(Some(st.st_mode & 0o7777)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn replace_no_follow_with_log_policy(
    path: &Path,
    contents: &[u8],
    mode: Option<u32>,
    log_only: bool,
) -> std::io::Result<()> {
    let mut staged = Staged::with_suffix(path, &per_process_suffix(), false)?;
    staged.mode = TargetMode::Explicit(mode);
    staged.log_cleanup_failure = log_only;
    let file = staged.write_new(contents)?;
    staged.finish_with_reporter(
        Some(file),
        if log_only {
            crate::output::detail
        } else {
            crate::output::warn
        },
    )
}

/// Atomically restore a symlink entry with its original link text.
pub(crate) fn replace_symlink(path: &Path, link: &Path) -> std::io::Result<()> {
    let mut staged = Staged::with_suffix(path, &per_process_suffix(), false)?;
    // Keep cleanup on this descriptor even if the directory is moved.
    staged.leave_tmp = true;
    let dir = open_dir(&staged.dir)?;
    let tmp_name = file_name(&staged.tmp)?;
    let target_name = file_name(&staged.target)?;
    clear_at(&dir, &tmp_name)?;
    // If another writer takes the name before creation, symlinkat fails
    // and leaves that entry alone.
    symlink_at(link, &dir, &tmp_name)?;
    let renamed = rename_at(&dir, &tmp_name, &target_name); // gate: brokkr's own file
    if renamed.is_err() {
        drop(clear_at(&dir, &tmp_name));
    }
    renamed?;
    DirSync::sync(&dir).report_if_failed(&staged.target, &staged.dir, crate::output::warn);
    Ok(())
}

/// Why a [`replace_durable`] failed: before the target changed, or after.
#[derive(Debug)]
pub(crate) enum DurableError {
    /// Nothing was published; the target is untouched.
    Unpublished(std::io::Error),
    /// The target already holds the new bytes, but the fsync of `dir` that
    /// makes them survive a crash did not happen.
    Unconfirmed { dir: PathBuf, error: std::io::Error },
}

impl std::fmt::Display for DurableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unpublished(e) => write!(f, "{e}"),
            Self::Unconfirmed { dir, error } => write!(
                f,
                "replaced, but syncing {} failed: {error}; whether the new contents \
                 survive a crash is unconfirmed",
                crate::output::path(dir)
            ),
        }
    }
}

/// Replace `path` with `contents` as [`replace`] does, and succeed only once
/// the directory fsync happened, so the new bytes survive a crash provided
/// the directory is durably reachable ([`create_dir_all_durable`]).
///
/// Unlike [`replace`], the target is never resolved: the new file is
/// published at `path` itself, in the directory whose reachability the
/// caller established, and a target found to be a symlink is refused (one
/// that appears after that check is replaced, never followed, since the
/// rename does not follow it). A filesystem refusing directory fsync is
/// [`DurableError::Unconfirmed`], never success.
pub(crate) fn replace_durable(path: &Path, contents: &[u8]) -> Result<(), DurableError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(DurableError::Unpublished(std::io::Error::other(format!(
                "{} is a symlink, which a durable replacement refuses",
                crate::output::path(path)
            ))));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(DurableError::Unpublished(e)),
    }
    let mut staged = Staged::with_suffix(path, &per_process_suffix(), false)
        .map_err(DurableError::Unpublished)?;
    let file = staged
        .write_new(contents)
        .map_err(DurableError::Unpublished)?;
    let dir = staged.dir.clone();
    match staged
        .publish(Some(file))
        .map_err(DurableError::Unpublished)?
    {
        DirSync::Synced => Ok(()),
        DirSync::Unsupported(error) | DirSync::Failed(error) => {
            Err(DurableError::Unconfirmed { dir, error })
        }
    }
}

/// Make `dir` exist, with every directory from `anchor` down to it durable:
/// each is created if missing and fsynced, so its entries - the next one down
/// included - survive a crash. Every call syncs the whole chain, not only the
/// part it created, since an earlier call may have created it and died before
/// its syncs; existence is no evidence of durability.
///
/// `dir` must be `anchor` joined with plain names only. What this cannot
/// establish is assumed, and the caller vouches for it: the anchor (the
/// user's home, in production) is durably reachable; a symlink met on the way
/// is the user's own setup, followed, and it, its resolution and its target's
/// reachability are durable (brokkr never creates one on these paths); and
/// nothing renames a directory on the chain meanwhile. A bind mount or chroot
/// hiding a directory's real parent is outside what any walk can see.
pub(crate) fn create_dir_all_durable(anchor: &Path, dir: &Path) -> std::io::Result<()> {
    let rest = dir.strip_prefix(anchor).map_err(|_| {
        std::io::Error::other(format!(
            "{} is not below {}",
            crate::output::path(dir),
            crate::output::path(anchor)
        ))
    })?;
    let mut names: Vec<OsString> = Vec::new();
    for component in rest.components() {
        match component {
            Component::Normal(name) => names.push(name.to_owned()),
            _ => {
                return Err(std::io::Error::other(format!(
                    "{} has a component below {} that is not a plain name",
                    crate::output::path(dir),
                    crate::output::path(anchor)
                )));
            }
        }
    }
    let mut current = open_dir(anchor)?;
    for name in &names {
        match mkdir_at(&current, name) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        current.sync_all()?;
        let follow = is_symlink_at(&current, name)?;
        current = open_dir_at(&current, name, follow)?;
    }
    current.sync_all()
}

/// A sibling temp file that becomes the target on [`Staged::commit`], for a
/// caller that writes directly to the staging path. Dropped uncommitted, it
/// removes the temp file.
///
/// Target resolution, permission carry-over and the fsync/rename/dir-fsync
/// sequence are the ones [`replace`] documents - `replace` is built on this -
/// and so is its atomic tier.
///
/// The staging sequence operates on files the caller owns outside the
/// reservation layer, so it can complete independently of the lease store.
pub(crate) struct Staged {
    target: PathBuf,
    dir: PathBuf,
    tmp: PathBuf,
    mode: TargetMode,
    committed: bool,
    /// Skip pathname cleanup when `tmp` belongs to another writer or cleanup
    /// uses a directory descriptor.
    leave_tmp: bool,
    log_cleanup_failure: bool,
}

enum TargetMode {
    Inherit,
    Explicit(Option<u32>),
}

/// What the directory fsync after a publication came to.
enum DirSync {
    Synced,
    /// The filesystem offers no directory fsync.
    Unsupported(std::io::Error),
    Failed(std::io::Error),
}

impl DirSync {
    fn sync(dir: &File) -> Self {
        match dir.sync_all() {
            Ok(()) => Self::Synced,
            // ENOTSUP is EOPNOTSUPP on Linux.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP)) => {
                Self::Unsupported(e)
            }
            Err(e) => Self::Failed(e),
        }
    }

    fn report_if_failed(self, target: &Path, dir: &Path, report: fn(&str)) {
        if let Self::Failed(e) = self {
            report(&format!(
                "{} was replaced, but syncing {} failed: {e}; whether the new contents \
                 survive a crash is unconfirmed",
                crate::output::path(target),
                crate::output::path(dir)
            ));
        }
    }
}

impl Staged {
    /// Temp file `.<name>.tmp-<pid>-<n>`: unique per write, so two processes
    /// or two threads replacing the same file never write into one temp
    /// file. A kill leaves it behind under a name a later run only reuses
    /// after the pid comes round again, and then removes first - fine for
    /// small files.
    pub(crate) fn per_process(path: &Path) -> std::io::Result<Self> {
        Self::with_suffix(path, &per_process_suffix(), true)
    }

    /// Temp file `.<name>.partial`: every retry reuses the same name so killed
    /// writes leave at most one partial per target. The caller must serialise
    /// writers to that target because they share the staging path.
    ///
    /// Every streamed constructor removes a leftover at the temp name before
    /// handing the name out, so the writer creates a fresh file rather than
    /// writing through a stale link into a live one.
    pub(crate) fn stable(path: &Path) -> std::io::Result<Self> {
        let staged = Self::with_suffix(path, "partial", true)?;
        clear(&staged.tmp)?;
        Ok(staged)
    }

    /// With `resolve`, an existing target is canonicalized, so a symlinked one
    /// is replaced where it leads; without, `path` is the target as spelled.
    fn with_suffix(path: &Path, suffix: &str, resolve: bool) -> std::io::Result<Self> {
        let target = if resolve {
            match std::fs::canonicalize(path) {
                Ok(p) => p,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
                Err(e) => return Err(e),
            }
        } else {
            path.to_path_buf()
        };
        let dir = parent_dir(&target).to_path_buf();
        let prefix = stage_prefix(target.file_name().unwrap_or_default());
        let tmp = dir.join(format!("{prefix}{suffix}"));
        Ok(Self {
            target,
            dir,
            tmp,
            mode: TargetMode::Inherit,
            committed: false,
            leave_tmp: false,
            log_cleanup_failure: false,
        })
    }

    /// Where the writer puts the new bytes.
    pub(crate) fn tmp_path(&self) -> &Path {
        &self.tmp
    }

    /// Make the temp file the target: carry the target's permissions over,
    /// fsync, rename, fsync the directory. On failure the temp file is removed
    /// (by the drop) and the target is untouched. A failed directory fsync is
    /// not a failure - the target has changed by then - but is warned about:
    /// whether the new bytes survive a crash is unconfirmed.
    pub(crate) fn commit(self) -> std::io::Result<()> {
        self.finish(None)
    }

    /// The atomic tier's commit, of the temp file `file` when this module
    /// filled it, else of the one at the temp name.
    fn finish(self, file: Option<File>) -> std::io::Result<()> {
        self.finish_with_reporter(file, crate::output::warn)
    }

    fn finish_with_reporter(self, file: Option<File>, report: fn(&str)) -> std::io::Result<()> {
        let (target, dir) = (self.target.clone(), self.dir.clone());
        self.publish(file)?.report_if_failed(&target, &dir, report);
        Ok(())
    }

    /// Create the temp file afresh and fill it with `contents`, for the
    /// plain writes this module fills itself: a leftover at its name (a
    /// killed run's, or a link put there) is removed first, and the new one
    /// is created exclusively and never through a link, so the bytes land in
    /// an inode nothing else names. The caller publishes this descriptor. A
    /// name taken between the removal and the creation is another writer's
    /// and is left to it.
    fn write_new(&mut self, contents: &[u8]) -> std::io::Result<File> {
        let dir = open_dir(&self.dir)?;
        let name = file_name(&self.tmp)?;
        clear_at(&dir, &name)?;
        // A mode known up front bounds the temp file from creation, so the
        // bytes are never readable more widely than the published file will
        // be; publication then sets the exact mode the umask may have narrowed.
        // Inherited mode is looked up at publication. It shares the creation
        // default with an explicitly absent target mode.
        let creation = match self.mode {
            TargetMode::Explicit(Some(mode)) => mode & 0o666,
            _ => 0o666,
        };
        let created = open_at_mode(
            &dir,
            &name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            creation,
        );
        let mut file = match created {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                self.leave_tmp = true;
                return Err(e);
            }
            other => other?,
        };
        file.write_all(contents)?;
        Ok(file)
    }

    /// The commit sequence, through one descriptor of the directory opened
    /// before anything changes, so the temp file synced, the rename and the
    /// directory fsync all address the same directory. The temp file - `file`,
    /// or the one at the temp name, opened without following a link - must
    /// still be the inode at the temp name and have no other link, or nothing
    /// is published. An `Err` means nothing was published; once the rename
    /// succeeds the write is committed, and the directory fsync's outcome is
    /// returned for the tier to judge.
    fn publish(mut self, file: Option<File>) -> std::io::Result<DirSync> {
        let dir = open_dir(&self.dir)?;
        let tmp_name = file_name(&self.tmp)?;
        let target_name = file_name(&self.target)?;
        let tmp_shown = self.tmp.clone();
        let foreign = std::cell::Cell::new(false);
        let publish = || -> std::io::Result<()> {
            let f = match file {
                Some(f) => f,
                None => open_file_at(&dir, &tmp_name)?,
            };
            let meta = f.metadata()?;
            let at_name = stat_at(&dir, &tmp_name, false)?;
            if (at_name.st_dev, at_name.st_ino) != (meta.dev(), meta.ino()) {
                foreign.set(true);
                return Err(std::io::Error::other(format!(
                    "{} is no longer the temp file this write filled",
                    crate::output::path(&tmp_shown)
                )));
            }
            if meta.nlink() != 1 {
                return Err(std::io::Error::other(format!(
                    "{} has another link, so publishing it would change another file",
                    crate::output::path(&tmp_shown)
                )));
            }
            let mode = match self.mode {
                TargetMode::Inherit => mode_at(&dir, &target_name),
                TargetMode::Explicit(mode) => mode,
            };
            if let Some(mode) = mode {
                f.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            f.sync_all()?;
            drop(f);
            rename_at(&dir, &tmp_name, &target_name) // gate: brokkr's own file
        };
        let published = publish();
        if foreign.get() {
            self.leave_tmp = true;
        }
        published?;
        self.committed = true;
        Ok(DirSync::sync(&dir))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // A temp name left alone belongs to another writer or uses
        // descriptor-based cleanup.
        if self.committed || self.leave_tmp {
            return;
        }
        if let Err(error) = clear(&self.tmp)
            && self.log_cleanup_failure
        {
            crate::output::detail(&format!(
                "could not remove the temporary file {} for {}: {error}",
                crate::output::path(&self.tmp),
                crate::output::path(&self.target)
            ));
        }
    }
}

/// `tmp-<pid>-<n>`, the suffix of [`Staged::per_process`]'s temp name, `n`
/// counting this process's writes.
fn per_process_suffix() -> String {
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{PER_PROCESS_STAGE_PREFIX}{}-{n}", std::process::id())
}

fn stage_prefix(name: &OsStr) -> String {
    format!(".{}.", name.to_string_lossy())
}

fn parent_dir(target: &Path) -> &Path {
    target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Remove whatever is at a temp name before a writer is handed it - a link
/// is removed, never followed; absent is fine.
fn clear(tmp: &Path) -> std::io::Result<()> {
    let removed = std::fs::remove_file(tmp); // gate: under its write's reservation, the gate, or Plain
    match removed {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn file_name(path: &Path) -> std::io::Result<OsString> {
    path.file_name().map(OsStr::to_owned).ok_or_else(|| {
        std::io::Error::other(format!("{} names no file", crate::output::path(path)))
    })
}

fn c_name(name: &OsStr) -> std::io::Result<CString> {
    CString::new(name.as_bytes()).map_err(std::io::Error::other)
}

/// A directory descriptor for fsync and the `*at` calls below.
fn open_dir(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
}

/// `openat` with `flags`, the result owned; a file it creates gets `0o666`
/// less the umask, as `File::create` gives.
fn open_at(dir: &File, name: &OsStr, flags: libc::c_int) -> std::io::Result<File> {
    open_at_mode(dir, name, flags, 0o666)
}

/// [`open_at`] with `mode` as the creation mode, still narrowed by the umask.
fn open_at_mode(
    dir: &File,
    name: &OsStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> std::io::Result<File> {
    let name = c_name(name)?;
    // SAFETY: an open descriptor, a NUL-terminated name and the mode the
    // variadic argument takes; the returned descriptor is checked and then
    // owned by the File alone.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// The temp file, for its permissions and fsync, never through a symlink.
fn open_file_at(dir: &File, name: &OsStr) -> std::io::Result<File> {
    open_at(dir, name, libc::O_WRONLY | libc::O_NOFOLLOW)
}

/// A child directory; a symlink is only followed when `follow`.
fn open_dir_at(dir: &File, name: &OsStr, follow: bool) -> std::io::Result<File> {
    let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
    open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY | nofollow)
}

/// `fstatat` of a name in `dir`, following a symlink only when `follow`.
fn stat_at(dir: &File, name: &OsStr, follow: bool) -> std::io::Result<libc::stat> {
    let name = c_name(name)?;
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: zeroed is a valid `stat`, which the call overwrites on success.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor, a NUL-terminated name and a live `stat`.
    if unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

/// The target's permission bits, when it exists and can be inspected.
fn mode_at(dir: &File, name: &OsStr) -> Option<u32> {
    stat_at(dir, name, true).ok().map(|st| st.st_mode & 0o7777)
}

/// Whether `name` in `dir` is a symlink. The open that follows tells a
/// symlink apart only by `ENOTDIR`, the same errno as a file, so the type is
/// asked for first.
fn is_symlink_at(dir: &File, name: &OsStr) -> std::io::Result<bool> {
    stat_at(dir, name, false).map(|st| st.st_mode & libc::S_IFMT == libc::S_IFLNK)
}

fn mkdir_at(dir: &File, name: &OsStr) -> std::io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: an open descriptor and a NUL-terminated name.
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Remove a non-directory `name` in `dir`, if present, without following links.
fn clear_at(dir: &File, name: &OsStr) -> std::io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: an open descriptor and a NUL-terminated name.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    Ok(())
}

fn symlink_at(link: &Path, dir: &File, name: &OsStr) -> std::io::Result<()> {
    let (link, name) = (c_name(link.as_os_str())?, c_name(name)?);
    // SAFETY: one open descriptor and two NUL-terminated names.
    if unsafe { libc::symlinkat(link.as_ptr(), dir.as_raw_fd(), name.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn rename_at(dir: &File, from: &OsStr, to: &OsStr) -> std::io::Result<()> {
    rename_between(dir, from, dir, to)
}

fn rename_between(from_dir: &File, from: &OsStr, to_dir: &File, to: &OsStr) -> std::io::Result<()> {
    let (from, to) = (c_name(from)?, c_name(to)?);
    // SAFETY: two open descriptors and two NUL-terminated names.
    if unsafe {
        libc::renameat(
            from_dir.as_raw_fd(),
            from.as_ptr(),
            to_dir.as_raw_fd(),
            to.as_ptr(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Publish a file the caller staged and prepared: rename `from` in
/// `from_dir` to `to` in `to_dir`, which may be another directory on the same
/// filesystem. `from` must still name `staged`, a regular file with no other
/// link, or nothing is published. Permissions and syncing stay with the
/// caller, whose stage may need a mode or durability this writer's own
/// stages do not give.
pub(crate) fn publish_prepared(
    from_dir: &File,
    from: &OsStr,
    staged: &File,
    to_dir: &File,
    to: &OsStr,
) -> std::io::Result<()> {
    let meta = staged.metadata()?;
    let at_name = stat_at(from_dir, from, false)?;
    let shown = Path::new(from).display();
    if !meta.is_file() || (at_name.st_dev, at_name.st_ino) != (meta.dev(), meta.ino()) {
        return Err(std::io::Error::other(format!(
            "staged file {shown} is no longer the file this write filled"
        )));
    }
    if meta.nlink() != 1 {
        return Err(std::io::Error::other(format!(
            "staged file {shown} has another link, so publishing it would change another file"
        )));
    }
    rename_between(from_dir, from, to_dir, to)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::{
        DurableError, Staged, create_dir_all_durable, replace, replace_durable,
        replace_no_follow_logged,
    };

    #[test]
    fn replaces_contents_and_leaves_no_temp_behind() {
        let dir = crate::test_scratch::scratch("atomic_write", "replace");
        let path = dir.join("pins.toml");
        std::fs::write(&path, "old = 1\n").unwrap();

        replace(&path, b"new = 2\n").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new = 2\n");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name() != "pins.toml")
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
    }

    #[test]
    fn creates_a_missing_file() {
        let dir = crate::test_scratch::scratch("atomic_write", "create");
        let path = dir.join("new.toml");
        replace(&path, b"a = 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a = 1\n");
    }

    #[test]
    fn a_symlink_survives_and_its_target_is_replaced() {
        let dir = crate::test_scratch::scratch("atomic_write", "symlink");
        let real = dir.join("real.toml");
        let link = dir.join("brokkr.toml");
        std::fs::write(&real, "old\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        replace(&link, b"new\n").unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new\n");
    }

    #[test]
    fn a_logged_no_follow_replacement_replaces_a_link_and_keeps_a_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_scratch::scratch("atomic_write", "logged_no_follow");
        let real = dir.join("elsewhere.txt");
        let link = dir.join("stamp.txt");
        std::fs::write(&real, "theirs\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        replace_no_follow_logged(&link, b"ours\n").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "ours\n");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "theirs\n");

        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o600)).unwrap();
        replace_no_follow_logged(&link, b"again\n").unwrap();
        let meta = std::fs::metadata(&link).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "again\n");
    }

    #[test]
    fn permissions_carry_over() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_scratch::scratch("atomic_write", "permissions");
        let path = dir.join("run.sh");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        replace(&path, b"new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o750);
    }

    #[test]
    fn a_link_at_the_temp_name_never_receives_the_bytes() {
        let dir = crate::test_scratch::scratch("atomic_write", "temp_alias");
        let path = dir.join("pins.toml");
        let other = dir.join("other.toml");
        std::fs::write(&path, "old").unwrap();
        std::fs::write(&other, "theirs").unwrap();
        let mut staged = Staged::per_process(&path).unwrap();
        std::os::unix::fs::symlink(&path, staged.tmp_path()).unwrap();
        let file = staged.write_new(b"one").unwrap();
        staged.finish(Some(file)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        let mut staged = Staged::per_process(&path).unwrap();
        std::fs::hard_link(&other, staged.tmp_path()).unwrap();
        let file = staged.write_new(b"two").unwrap();
        staged.finish(Some(file)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "theirs");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn a_stream_temp_name_is_cleared_and_a_linked_one_never_published() {
        let dir = crate::test_scratch::scratch("atomic_write", "stream_alias");
        let path = dir.join("tool.jar");
        let other = dir.join("other.jar");
        std::fs::write(&other, "theirs").unwrap();
        std::fs::hard_link(&other, dir.join(".tool.jar.partial")).unwrap();
        // The constructor removes the leftover link before any writer runs.
        let staged = Staged::stable(&path).unwrap();
        assert!(!staged.tmp_path().exists());
        // One linked after the writer ran is refused at commit.
        std::fs::hard_link(&other, staged.tmp_path()).unwrap();
        assert!(staged.commit().is_err());
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "theirs");
    }

    #[test]
    fn a_missing_directory_publishes_nothing() {
        let dir = crate::test_scratch::scratch("atomic_write", "no_dir");
        let err = replace(&dir.join("gone/x.toml"), b"a").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(!dir.join("gone").exists());
    }

    #[test]
    fn an_uncommitted_stage_leaves_the_target_and_no_temp() {
        let dir = crate::test_scratch::scratch("atomic_write", "uncommitted");
        let path = dir.join("planet.osm.pbf");
        std::fs::write(&path, "old").unwrap();
        {
            let staged = Staged::stable(&path).unwrap();
            // Distinct from the `.with_extension("tmp")` shape, which mapped
            // `a.osm.pbf` and `a.osm.gz` onto one `a.osm.tmp`.
            assert_eq!(
                staged.tmp_path().file_name().unwrap(),
                ".planet.osm.pbf.partial"
            );
            std::fs::write(staged.tmp_path(), "half").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_committed_stage_replaces_the_target() {
        let dir = crate::test_scratch::scratch("atomic_write", "committed");
        let path = dir.join("tool.jar");
        let staged = Staged::stable(&path).unwrap();
        std::fs::write(staged.tmp_path(), "whole").unwrap();
        staged.commit().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "whole");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_durable_replacement_writes_and_refuses_a_symlink() {
        let dir = crate::test_scratch::scratch("atomic_write", "durable");
        let path = dir.join("record.json");
        replace_durable(&path, b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");

        let real = dir.join("real.json");
        let link = dir.join("link.json");
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            replace_durable(&link, b"new"),
            Err(DurableError::Unpublished(_))
        ));
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "old");
    }

    #[test]
    fn a_durable_chain_is_created_through_a_symlink_and_rewalked() {
        let anchor = crate::test_scratch::scratch("atomic_write", "chain");
        std::fs::create_dir(anchor.join("real")).unwrap();
        std::os::unix::fs::symlink(anchor.join("real"), anchor.join("link")).unwrap();
        let dir = anchor.join("link/a/b");
        create_dir_all_durable(&anchor, &dir).unwrap();
        assert!(anchor.join("real/a/b").is_dir());
        // A second call over an existing chain syncs it again and succeeds.
        create_dir_all_durable(&anchor, &dir).unwrap();
        create_dir_all_durable(&anchor, &anchor).unwrap();
    }

    #[test]
    fn a_durable_chain_refuses_an_escape_or_a_file() {
        let anchor = crate::test_scratch::scratch("atomic_write", "chain_refusals");
        assert!(create_dir_all_durable(&anchor, &anchor.join("a/../b")).is_err());
        assert!(create_dir_all_durable(&anchor.join("x"), &anchor).is_err());
        std::fs::write(anchor.join("file"), "").unwrap();
        assert!(create_dir_all_durable(&anchor, &anchor.join("file/c")).is_err());
        assert!(!anchor.join("b").exists());
    }
}
