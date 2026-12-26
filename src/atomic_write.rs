//! Atomic file replacement for buffered writes ([`replace`]) and writers
//! that fill a staging file themselves ([`Staged`]). The durable tier
//! ([`replace_durable`], [`create_dir_all_durable`]) also confirms the
//! publication survives a crash when the parent directory is durable.
//!
//! The transaction keeps the destination directory open from staging through
//! publication and cleanup. Buffered and streamed writers fill an exclusively
//! created sibling with private permissions. Publication sets the selected
//! permission bits, syncs the file, checks the staging entry's identity and
//! link count, renames it and syncs the directory. The new inode gets its
//! owner, group and other filesystem metadata at creation.
//!
//! Stable stages claim their inode until publication or cleanup. The claim
//! coordinates stable writers that share a Linux network namespace and see
//! the same device and inode numbers. Callers must exclude other mutators of
//! the staging and destination entries. Linux rename and unlink take names,
//! so the identity checks cover the instant of the check. The caller also
//! owns any transaction that spans multiple replacements. The caller knows
//! which other writers can reach the directory and can coordinate with them.
//! This module pins a destination and owns its staging entries. A caller
//! targeting reserved data needs a reservation claim too. Fixed service
//! and diagnostic state uses its own store's publication authority.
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
//!   fsync outright (`EINVAL`, `EOPNOTSUPP`) gets a run-log detail.
//! - Durable ([`replace_durable`]): success also means the directory fsync
//!   happened, so the new bytes survive a crash - provided the directory
//!   itself is durably reachable, which [`create_dir_all_durable`] establishes
//!   below an anchor the caller vouches for. A failure says whether the
//!   target was replaced ([`DurableError`]).

use crate::output::ConsoleSession;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Component, Path, PathBuf};

const PRIVATE_MODE: u32 = 0o600;
const PER_PROCESS_STAGE_PREFIX: &str = "tmp-";

/// Resolve an existing target before replacing it and carry over its mode.
/// A dangling final symlink is replaced at its own entry. A new regular file
/// gets the directory's ordinary creation permissions.
pub(crate) fn replace(console: &ConsoleSession, path: &Path, contents: &[u8]) -> io::Result<()> {
    let destination = Destination::open(path, Leaf::FollowExisting)?;
    write(
        console,
        destination,
        contents,
        Mode::Inherit,
        ConsoleSession::warn,
    )
}

/// Replace the final entry, using `mode` or ordinary creation permissions.
/// A symlink at that entry is replaced without reading or writing its target.
pub(crate) fn replace_no_follow(
    console: &ConsoleSession,
    path: &Path,
    contents: &[u8],
    mode: Option<u32>,
) -> io::Result<()> {
    let destination = Destination::open(path, Leaf::Replace)?;
    let mode = mode.map_or(Mode::Create, Mode::Exact);
    write(console, destination, contents, mode, ConsoleSession::warn)
}

/// Whether `tail` is the `PID-N` a per-process stage's name ends in, spelled
/// exactly as this module writes it.
pub(crate) fn is_stage_counter(tail: &str) -> bool {
    tail.split_once('-').is_some_and(|(pid, n)| {
        matches!((pid.parse::<u32>(), n.parse::<u64>()),
            (Ok(pid), Ok(n)) if pid != 0 && tail == format!("{pid}-{n}"))
    })
}

/// Remove per-process stages for `target` as spelled, without following its
/// final component. The caller must exclude all writers to that target for
/// the duration of the scan and removal. The target itself is kept.
pub(crate) fn clear_per_process_stages(target: &Path) -> std::io::Result<()> {
    let prefix = stage_name(&file_name(target)?, PER_PROCESS_STAGE_PREFIX);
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
        if let Some(tail) = name.as_bytes().strip_prefix(prefix.as_bytes())
            && let Ok(tail) = std::str::from_utf8(tail)
            && is_stage_counter(tail)
        {
            stages.push(name);
        }
    }
    for name in stages {
        result = result.and(clear_at(&dir, &name));
    }
    result
}

/// Replace brokkr-owned state, inheriting a regular entry's mode. A final
/// symlink is replaced as an entry. Send sync and cleanup failures to the log.
pub(crate) fn replace_no_follow_logged(
    console: &ConsoleSession,
    path: &Path,
    contents: &[u8],
) -> io::Result<()> {
    let destination = Destination::open(path, Leaf::Replace)?;
    write(
        console,
        destination,
        contents,
        Mode::InheritRegular,
        ConsoleSession::detail,
    )
}

fn write(
    console: &ConsoleSession,
    destination: Destination,
    contents: &[u8],
    mode: Mode,
    report: fn(&ConsoleSession, &str),
) -> io::Result<()> {
    let mut staged = Staged::new(console, destination, StageName::PerProcess, mode)?;
    staged.file().write_all(contents)?;
    staged.commit_with_reporter(report)
}

/// Atomically restore a symlink entry with its original link text.
pub(crate) fn replace_symlink(
    console: &ConsoleSession,
    path: &Path,
    link: &Path,
) -> io::Result<()> {
    let destination = Destination::open(path, Leaf::Replace)?;
    let dir = &destination.dir;
    let name = stage_name(&destination.name, &per_process_suffix());
    clear_at(dir, &name)?;
    symlink_at(link, dir, &name)?;
    let symlink = pin_symlink(dir, &name, || {
        open_at(dir, &name, libc::O_PATH | libc::O_NOFOLLOW)
    })?;
    let meta = process_metadata(dir, &name, &symlink, symlink.metadata())?;
    with_cleanup(dir, &name, &meta, || {
        if !meta.is_symlink() || !same_entry(dir, &name, &meta)? {
            return Err(changed_stage(&destination.path.with_file_name(&name)));
        }
        rename_at(dir, &name, &destination.name)
    })?;
    DirSync::sync(dir).report_if_failed(console, &destination, ConsoleSession::warn);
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
                "replaced, but syncing {} failed: {error}. Crash durability is unconfirmed",
                crate::output::path(dir)
            ),
        }
    }
}

/// Replace the entry at `path` and require a successful directory fsync.
/// Refuse a final symlink in the opened directory before staging. A link
/// installed later can only be replaced as an entry. The caller establishes
/// the durability of the parent path ([`create_dir_all_durable`]).
pub(crate) fn replace_durable(
    console: &ConsoleSession,
    path: &Path,
    contents: &[u8],
) -> Result<(), DurableError> {
    let destination =
        Destination::open(path, Leaf::RefuseSymlink).map_err(DurableError::Unpublished)?;
    let mut staged = Staged::new(console, destination, StageName::PerProcess, Mode::Inherit)
        .map_err(DurableError::Unpublished)?;
    staged
        .file()
        .write_all(contents)
        .map_err(DurableError::Unpublished)?;
    staged.commit_durable()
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
/// The caller knows the layout beyond the anchor and through any symlink
/// targets, so it supplies those durability guarantees.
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
        crate::fs_sync::sync_all(&current)?;
        let follow = is_symlink_at(&current, name)?;
        current = open_dir_at(&current, name, follow)?;
    }
    crate::fs_sync::sync_all(&current)
}

/// How to select the directory and entry a rename may replace.
#[derive(Clone, Copy)]
pub(crate) enum Leaf {
    FollowExisting,
    Replace,
    RefuseSymlink,
}

struct Destination {
    path: PathBuf,
    dir: File,
    name: OsString,
}

impl Destination {
    fn open(path: &Path, leaf: Leaf) -> io::Result<Self> {
        let path = if matches!(leaf, Leaf::FollowExisting) {
            match std::fs::canonicalize(path) {
                Ok(resolved) => resolved,
                Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
                Err(e) => return Err(e),
            }
        } else {
            path.to_path_buf()
        };
        let name = file_name(&path)?;
        let dir = open_dir(parent_dir(&path))?;
        let destination = Self { path, dir, name };
        if matches!(leaf, Leaf::RefuseSymlink)
            && destination
                .stat()?
                .is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFLNK)
        {
            return Err(io::Error::other(format!(
                "{} is a symlink, which a durable replacement refuses",
                crate::output::path(&destination.path)
            )));
        }
        Ok(destination)
    }

    fn stat(&self) -> io::Result<Option<libc::stat>> {
        match stat_at(&self.dir, &self.name) {
            Ok(st) => Ok(Some(st)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Measure what creating a regular file here with `0o666` gives us.
    /// The empty probe accounts for both umask and inherited access control
    /// lists without briefly exposing the writable staging inode.
    fn creation_mode(&self) -> io::Result<u32> {
        let name = stage_name(&self.name, &per_process_suffix());
        let empty = create_at(&self.dir, &name, 0o666)?;
        let meta = process_metadata(&self.dir, &name, &empty, empty.metadata())?;
        clear_owned_at(&self.dir, &name, &meta)?;
        Ok(meta.mode() & 0o7777)
    }
}

/// A sibling file owned by the transaction. Callers fill its descriptor
/// directly. Dropping it before publication removes its entry if still owned.
pub(crate) struct Staged {
    console: ConsoleSession,
    destination: Destination,
    name: OsString,
    _claim: Option<UnixDatagram>,
    file: File,
    mode: u32,
    committed: bool,
}

#[derive(Clone, Copy)]
enum StageName {
    Stable,
    PerProcess,
}

#[derive(Clone, Copy)]
enum Mode {
    /// Preserve the selected entry's mode, with creation defaults for a
    /// missing entry or a final symlink.
    Inherit,
    /// Inherit only from regular files in checkout-owned state.
    InheritRegular,
    /// Ordinary creation permissions in the destination directory.
    Create,
    /// Exact permission bits, after writing.
    Exact(u32),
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
        match crate::fs_sync::sync_all(dir) {
            Ok(()) => Self::Synced,
            // ENOTSUP is EOPNOTSUPP on Linux.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP)) => {
                Self::Unsupported(e)
            }
            Err(e) => Self::Failed(e),
        }
    }

    fn report_if_failed(
        self,
        console: &ConsoleSession,
        destination: &Destination,
        report: fn(&ConsoleSession, &str),
    ) {
        let (error, report) = match self {
            Self::Synced => return,
            Self::Unsupported(e) => (e, ConsoleSession::detail as fn(&ConsoleSession, &str)),
            Self::Failed(e) => (e, report),
        };
        report(
            console,
            &format!(
                "{} was replaced, but syncing {} failed: {error}. Crash durability is unconfirmed",
                crate::output::path(&destination.path),
                crate::output::path(parent_dir(&destination.path))
            ),
        );
    }
}

impl Staged {
    /// Keep at most one interrupted stage per target at `.<name>.partial`.
    /// Return `WouldBlock` when another stable writer claims that entry.
    pub(crate) fn stable(console: &ConsoleSession, path: &Path, leaf: Leaf) -> io::Result<Self> {
        let destination = Destination::open(path, leaf)?;
        Self::new(console, destination, StageName::Stable, Mode::Inherit)
    }

    /// Stage another spelled entry in the same opened directory.
    pub(crate) fn stable_sibling(&self, name: &OsStr) -> io::Result<Self> {
        if Path::new(name).file_name() != Some(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a sibling name",
            ));
        }
        let destination = Destination {
            path: self.destination.path.with_file_name(name),
            dir: self.destination.dir.try_clone()?,
            name: name.to_owned(),
        };
        Self::new(&self.console, destination, StageName::Stable, Mode::Inherit)
    }

    /// Stage private brokkr state at its spelled entry.
    pub(crate) fn stable_private(console: &ConsoleSession, path: &Path) -> io::Result<Self> {
        let destination = Destination::open(path, Leaf::Replace)?;
        Self::new(
            console,
            destination,
            StageName::Stable,
            Mode::Exact(PRIVATE_MODE),
        )
    }

    fn new(
        console: &ConsoleSession,
        destination: Destination,
        stage: StageName,
        mode: Mode,
    ) -> io::Result<Self> {
        let (name, file, claim) = match stage {
            StageName::Stable => {
                let name = stage_name(&destination.name, "partial");
                let path = destination.path.with_file_name(&name);
                let (file, claim) = create_stable_stage(&destination.dir, &name, &path)?;
                (name, file, Some(claim))
            }
            StageName::PerProcess => {
                let name = stage_name(&destination.name, &per_process_suffix());
                let file = create_at(&destination.dir, &name, PRIVATE_MODE)?;
                (name, file, None)
            }
        };
        let mut staged = Self {
            console: console.clone(),
            destination,
            name,
            _claim: claim,
            file,
            mode: PRIVATE_MODE,
            committed: false,
        };
        if staged.file.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::other(format!(
                "{} could not be created with private permissions",
                crate::output::path(&staged.path())
            )));
        }
        let destination = &staged.destination;
        staged.mode = match mode {
            Mode::Inherit | Mode::InheritRegular => {
                let existing = destination
                    .stat()?
                    .filter(|st| match st.st_mode & libc::S_IFMT {
                        libc::S_IFREG => true,
                        libc::S_IFLNK => false,
                        _ => matches!(mode, Mode::Inherit),
                    });
                match existing {
                    Some(st) => st.st_mode & 0o7777,
                    None => destination.creation_mode()?,
                }
            }
            Mode::Create => destination.creation_mode()?,
            Mode::Exact(bits) => bits,
        };
        Ok(staged)
    }

    pub(crate) fn file(&mut self) -> &mut File {
        &mut self.file
    }

    /// A label for errors while filling or validating the stage.
    fn path(&self) -> PathBuf {
        self.destination.path.with_file_name(&self.name)
    }

    /// Retire a commit marker before replacing the files it describes.
    pub(crate) fn retire_target(&self) -> io::Result<()> {
        clear_at(&self.destination.dir, &self.destination.name)
    }

    pub(crate) fn commit(self) -> io::Result<()> {
        self.commit_with_reporter(ConsoleSession::warn)
    }

    /// Require the final name to survive a crash.
    pub(crate) fn commit_durable(mut self) -> Result<(), DurableError> {
        match self.publish().map_err(DurableError::Unpublished)? {
            DirSync::Synced => Ok(()),
            DirSync::Unsupported(error) | DirSync::Failed(error) => {
                Err(DurableError::Unconfirmed {
                    dir: parent_dir(&self.destination.path).to_path_buf(),
                    error,
                })
            }
        }
    }

    fn commit_with_reporter(mut self, report: fn(&ConsoleSession, &str)) -> io::Result<()> {
        self.publish()?
            .report_if_failed(&self.console, &self.destination, report);
        Ok(())
    }

    fn publish(&mut self) -> io::Result<DirSync> {
        let dir = &self.destination.dir;
        let meta = self.file.metadata()?;
        let path = self.path();
        // Check before changing the inode's permissions as well as after sync.
        check_stage(dir, &self.name, &meta, &path)?;
        if self.mode != meta.mode() & 0o7777 {
            self.file
                .set_permissions(std::fs::Permissions::from_mode(self.mode))?;
        }
        crate::fs_sync::sync_all(&self.file)?;
        let published_mode = check_stage(dir, &self.name, &meta, &path)?;
        if self.mode == PRIVATE_MODE && published_mode != PRIVATE_MODE {
            return Err(io::Error::other("could not establish private owner access"));
        }
        rename_at(dir, &self.name, &self.destination.name)?;
        self.committed = true;
        Ok(DirSync::sync(dir))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let console = &self.console;
        if self.committed {
            return;
        }
        let cleanup = self
            .file
            .metadata()
            .and_then(|meta| clear_owned_at(&self.destination.dir, &self.name, &meta));
        if let Err(error) = cleanup {
            console.detail(&format!(
                "could not remove the temporary file {} for {}: {error}",
                crate::output::path(&self.path()),
                crate::output::path(&self.destination.path)
            ));
        }
    }
}

/// `tmp-<pid>-<n>`, with `n` counting this process's writes.
fn per_process_suffix() -> String {
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{PER_PROCESS_STAGE_PREFIX}{}-{n}", std::process::id())
}

fn stage_name(name: &OsStr, suffix: &str) -> OsString {
    let mut bytes = Vec::with_capacity(name.len() + suffix.len() + 2);
    bytes.push(b'.');
    bytes.extend_from_slice(name.as_bytes());
    bytes.push(b'.');
    bytes.extend_from_slice(suffix.as_bytes());
    OsString::from_vec(bytes)
}

fn parent_dir(target: &Path) -> &Path {
    target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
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

/// Claim the existing inode before reclaiming the name. `O_PATH` pins even an
/// unreadable entry or a symlink without opening it for I/O.
fn create_stable_stage(dir: &File, name: &OsStr, path: &Path) -> io::Result<(File, UnixDatagram)> {
    match open_at(dir, name, libc::O_PATH | libc::O_NOFOLLOW) {
        Ok(previous) => {
            let meta = previous.metadata()?;
            let _claim = claim_stable_stage(&meta, path)?;
            if !same_entry(dir, name, &meta)? {
                return Err(busy_stage(path));
            }
            clear_at(dir, name)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // Reserve the claim descriptor before the exclusive open can consume
    // the last available descriptor.
    let claim = UnixDatagram::unbound()?;
    let file = create_exclusive_at(dir, name, PRIVATE_MODE).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => busy_stage(path),
        _ => e,
    })?;
    let meta = file.metadata()?;
    bind_claim(&claim, &meta, path)?;
    // Only the successful claimant can clean up a stable name.
    with_cleanup(dir, name, &meta, || {
        if !same_entry(dir, name, &meta)? {
            return Err(busy_stage(path));
        }
        Ok(())
    })?;
    Ok((file, claim))
}

fn claim_stable_stage(meta: &std::fs::Metadata, path: &Path) -> io::Result<UnixDatagram> {
    let claim = UnixDatagram::unbound()?;
    bind_claim(&claim, meta, path)?;
    Ok(claim)
}

fn bind_claim(claim: &UnixDatagram, meta: &std::fs::Metadata, path: &Path) -> io::Result<()> {
    // The kernel releases an abstract address on close, including on process
    // exit. Key by inode so aliases of a directory or stage contend together.
    let name = format!("brokkr-atomic-stage-{:x}-{:x}", meta.dev(), meta.ino());
    // SAFETY: zero initializes the abstract namespace prefix and padding.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).map_err(io::Error::other)?;
    for (slot, byte) in address.sun_path[1..].iter_mut().zip(name.bytes()) {
        *slot = libc::c_char::from_ne_bytes([byte]);
    }
    let len = libc::socklen_t::try_from(
        std::mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + name.len(),
    )
    .map_err(io::Error::other)?;
    // SAFETY: the two hexadecimal u64s and prefix fit Linux's 108-byte
    // sun_path. Bind borrows the initialized address and the live socket.
    let result = unsafe { libc::bind(claim.as_raw_fd(), std::ptr::from_ref(&address).cast(), len) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::AddrInUse {
        return Err(busy_stage(path));
    }
    Err(error)
}

fn busy_stage(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        format!("staging file {} is busy", crate::output::path(path)),
    )
}

/// Reclaim a stage in this process's own namespace.
fn create_at(dir: &File, name: &OsStr, mode: u32) -> io::Result<File> {
    clear_at(dir, name)?;
    create_exclusive_at(dir, name, mode)
}

fn create_exclusive_at(dir: &File, name: &OsStr, mode: u32) -> io::Result<File> {
    open_at_mode(
        dir,
        name,
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        mode,
    )
}

/// A child directory; a symlink is only followed when `follow`.
fn open_dir_at(dir: &File, name: &OsStr, follow: bool) -> std::io::Result<File> {
    let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
    open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY | nofollow)
}

/// `fstatat` of an entry in `dir`, with the final symlink kept as an entry.
fn stat_at(dir: &File, name: &OsStr) -> io::Result<libc::stat> {
    let name = c_name(name)?;
    // SAFETY: zeroed is a valid `stat`, which the call overwrites on success.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor, a NUL-terminated name and a live `stat`.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

/// Whether `name` in `dir` is a symlink. The open that follows tells a
/// symlink apart only by `ENOTDIR`, the same errno as a file, so the type is
/// asked for first.
fn is_symlink_at(dir: &File, name: &OsStr) -> std::io::Result<bool> {
    stat_at(dir, name).map(|st| st.st_mode & libc::S_IFMT == libc::S_IFLNK)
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

fn pin_symlink(
    dir: &File,
    name: &OsStr,
    open: impl FnOnce() -> io::Result<File>,
) -> io::Result<File> {
    open().inspect_err(|_| cleanup_unpinned_symlink(dir, name))
}

// Per-process names exclude competing creators. If descriptor acquisition
// fails, try to identify the new entry without another descriptor.
// Stable names cannot use this fallback because another writer can claim them.
fn cleanup_unpinned_symlink(dir: &File, name: &OsStr) {
    if let Ok(st) = stat_at(dir, name)
        && st.st_mode & libc::S_IFMT == libc::S_IFLNK
        && let Ok(current) = stat_at(dir, name)
        && (current.st_dev, current.st_ino) == (st.st_dev, st.st_ino)
    {
        drop(clear_at(dir, name));
    }
}

fn process_metadata(
    dir: &File,
    name: &OsStr,
    file: &File,
    result: io::Result<std::fs::Metadata>,
) -> io::Result<std::fs::Metadata> {
    result.inspect_err(|_| {
        if let Ok(meta) = file.metadata() {
            drop(clear_owned_at(dir, name, &meta));
        }
    })
}

fn with_cleanup<T>(
    dir: &File,
    name: &OsStr,
    meta: &std::fs::Metadata,
    operation: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    operation().inspect_err(|_| drop(clear_owned_at(dir, name, meta)))
}

fn same_entry(dir: &File, name: &OsStr, meta: &std::fs::Metadata) -> io::Result<bool> {
    match stat_at(dir, name) {
        Ok(at_name) => Ok((at_name.st_dev, at_name.st_ino) == (meta.dev(), meta.ino())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn clear_owned_at(dir: &File, name: &OsStr, meta: &std::fs::Metadata) -> io::Result<()> {
    if same_entry(dir, name, meta)? {
        clear_at(dir, name)?;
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
    check_stage(from_dir, from, &meta, Path::new(from))?;
    rename_between(from_dir, from, to_dir, to)
}

fn changed_stage(path: &Path) -> io::Error {
    io::Error::other(format!(
        "{} is no longer the staging file this write created",
        crate::output::path(path)
    ))
}

fn check_stage(dir: &File, name: &OsStr, meta: &std::fs::Metadata, path: &Path) -> io::Result<u32> {
    let st = match stat_at(dir, name) {
        Ok(st) => st,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(changed_stage(path)),
        Err(e) => return Err(e),
    };
    if !meta.is_file() || (st.st_dev, st.st_ino) != (meta.dev(), meta.ino()) {
        return Err(changed_stage(path));
    }
    if st.st_nlink != 1 {
        return Err(io::Error::other(format!(
            "{} has another link, so publishing it would change another file",
            crate::output::path(path)
        )));
    }
    Ok(st.st_mode & 0o7777)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::{
        DurableError, Leaf, Staged, create_dir_all_durable, replace, replace_durable,
        replace_no_follow_logged,
    };

    #[test]
    fn replaces_contents_and_leaves_no_temp_behind() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "replace");
        let path = dir.join("pins.toml");
        std::fs::write(&path, "old = 1\n").unwrap();

        replace(console, &path, b"new = 2\n").unwrap();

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
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "create");
        let path = dir.join("new.toml");
        replace(console, &path, b"a = 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a = 1\n");
    }

    #[test]
    fn a_symlink_survives_and_its_target_is_replaced() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "symlink");
        let real = dir.join("real.toml");
        let link = dir.join("brokkr.toml");
        std::fs::write(&real, "old\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        replace(console, &link, b"new\n").unwrap();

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
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "logged_no_follow");
        let real = dir.join("elsewhere.txt");
        let link = dir.join("stamp.txt");
        std::fs::write(&real, "theirs\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        replace_no_follow_logged(console, &link, b"ours\n").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "ours\n");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "theirs\n");

        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o600)).unwrap();
        replace_no_follow_logged(console, &link, b"again\n").unwrap();
        let meta = std::fs::metadata(&link).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "again\n");
    }

    #[test]
    fn permissions_carry_over() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "permissions");
        let path = dir.join("run.sh");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        replace(console, &path, b"new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o750);
    }

    use std::io::{ErrorKind, Write as _};
    use std::os::unix::fs::{MetadataExt as _, symlink};

    #[test]
    fn a_link_at_the_temp_name_never_receives_the_bytes() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "temp_alias");
        let path = dir.join("pins.toml");
        let other = dir.join("other.toml");
        std::fs::write(&path, "old").unwrap();
        std::fs::write(&other, "theirs").unwrap();
        let tmp = dir.join(".pins.toml.partial");
        symlink(&path, &tmp).unwrap();
        let mut staged = Staged::stable(console, &path, Leaf::Replace).unwrap();
        staged.file().write_all(b"one").unwrap();
        staged.commit().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        std::fs::hard_link(&other, &tmp).unwrap();
        let mut staged = Staged::stable(console, &path, Leaf::Replace).unwrap();
        staged.file().write_all(b"two").unwrap();
        staged.commit().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "theirs");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn private_publications_reopen_after_owner_bits_were_masked() {
        use std::os::unix::fs::PermissionsExt;

        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "private_reopen");
        for bits in [0o400, 0o200, 0] {
            let path = dir.join(format!("entry-{bits:o}"));
            let mut stage = Staged::stable_private(console, &path).unwrap();
            // Reproduce the effective creation mode without changing the
            // process-wide umask of concurrent tests.
            stage
                .file()
                .set_permissions(std::fs::Permissions::from_mode(bits))
                .unwrap();
            stage.file().write_all(b"pending").unwrap();
            if bits == 0o200 {
                stage.commit_durable().unwrap();
            } else {
                stage.commit().unwrap();
            }
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
            assert_eq!(std::fs::read(&path).unwrap(), b"pending");
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
        }
    }

    #[test]
    fn probe_cleanup_after_metadata_failure_preserves_a_substitute() {
        let root = crate::test_scratch::SCRATCH.dir("atomic_write", "probe_cleanup");
        let dir = super::open_dir(&root).unwrap();
        let name = std::ffi::OsStr::new("probe");
        let path = root.join(name);
        let probe = super::create_at(&dir, name, 0o666).unwrap();
        let fail = || Err(std::io::Error::other("probe failed"));
        assert!(super::process_metadata(&dir, name, &probe, fail()).is_err());
        assert!(!path.exists());
        let probe = super::create_at(&dir, name, 0o666).unwrap();
        super::clear_at(&dir, name).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        let failure = super::process_metadata(&dir, name, &probe, fail());
        assert!(failure.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    }

    #[test]
    fn failed_symlink_pin_and_later_errors_clean_only_the_owned_entry() {
        let root = crate::test_scratch::SCRATCH.dir("atomic_write", "link_cleanup");
        let dir = super::open_dir(&root).unwrap();
        let name = std::ffi::OsStr::new("stage");
        let path = root.join(name);
        symlink("missing", &path).unwrap();
        let error = super::pin_symlink(&dir, name, || {
            Err(std::io::Error::from_raw_os_error(libc::EMFILE))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
        assert_eq!(
            std::fs::symlink_metadata(&path).unwrap_err().kind(),
            ErrorKind::NotFound
        );

        for substitute in [false, true] {
            symlink("original", &path).unwrap();
            let file = super::open_at(&dir, name, libc::O_PATH | libc::O_NOFOLLOW).unwrap();
            let meta = file.metadata().unwrap();
            let result = super::with_cleanup(&dir, name, &meta, || {
                if substitute {
                    super::clear_at(&dir, name)?;
                    symlink("replacement", &path)?;
                }
                Err::<(), _>(std::io::Error::other("identity lookup failed"))
            });
            assert!(result.is_err());
            if substitute {
                assert_eq!(
                    std::fs::read_link(&path).unwrap(),
                    std::path::Path::new("replacement")
                );
            } else {
                assert!(std::fs::symlink_metadata(&path).is_err());
            }
        }
    }

    #[test]
    fn a_failed_second_bind_preserves_the_claimants_entry() {
        let root = crate::test_scratch::SCRATCH.dir("atomic_write", "bind_race");
        let dir = super::open_dir(&root).unwrap();
        let name = std::ffi::OsStr::new(".target.partial");
        let path = root.join(name);
        let mut file = super::create_exclusive_at(&dir, name, super::PRIVATE_MODE).unwrap();
        let meta = file.metadata().unwrap();
        let claim = super::claim_stable_stage(&meta, &path).unwrap();
        let loser = super::UnixDatagram::unbound().unwrap();
        let error = super::bind_claim(&loser, &meta, &path).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        file.write_all(b"owned").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"owned");
        let failure = super::with_cleanup(&dir, name, &meta, || {
            Err::<(), _>(std::io::Error::other("verification failed"))
        });
        assert!(failure.is_err());
        assert!(!path.exists());
        drop(claim);
    }

    #[test]
    fn a_live_stage_excludes_competitors_until_cleanup_or_publication() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "stage_claim");
        let real = dir.join("real");
        let alias = dir.join("alias");
        std::fs::create_dir(&real).unwrap();
        symlink(&real, &alias).unwrap();
        let path = real.join("target");
        let mut first = Staged::stable_private(console, &path).unwrap();
        first.file().write_all(b"first").unwrap();
        let sibling = first.stable_sibling("sibling".as_ref()).unwrap();

        let refused = Staged::stable(console, &alias.join("target"), Leaf::Replace);
        assert_eq!(refused.err().unwrap().kind(), ErrorKind::WouldBlock);
        let refused = sibling.stable_sibling("target".as_ref());
        assert_eq!(refused.err().unwrap().kind(), ErrorKind::WouldBlock);
        assert_eq!(std::fs::read(first.path()).unwrap(), b"first");
        drop(first);

        let mut retry = sibling.stable_sibling("target".as_ref()).unwrap();
        retry.file().write_all(b"retry").unwrap();
        retry.commit().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"retry");
        Staged::stable_private(console, &path)
            .unwrap()
            .commit()
            .unwrap();
    }

    #[test]
    fn commit_refuses_a_hard_link_to_the_stage() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "stream_alias");
        let path = dir.join("tool.jar");
        let mut staged = Staged::stable(console, &path, Leaf::Replace).unwrap();
        staged.file().write_all(b"ours").unwrap();
        let alias = dir.join("alias.jar");
        std::fs::hard_link(staged.path(), &alias).unwrap();

        assert!(staged.commit().is_err());
        assert!(!path.exists());
        assert!(!dir.join(".tool.jar.partial").exists());
        assert_eq!(std::fs::read_to_string(alias).unwrap(), "ours");
    }

    #[test]
    fn a_substituted_stage_is_neither_published_nor_removed() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "foreign_stage");
        let path = dir.join("target");
        let mut staged = Staged::stable(console, &path, Leaf::Replace).unwrap();
        let tmp = staged.path();
        let moved = dir.join("moved");
        std::fs::rename(&tmp, &moved).unwrap();
        std::fs::write(&tmp, "foreign").unwrap();
        staged.file().write_all(b"ours").unwrap();

        assert!(staged.commit().is_err());
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(tmp).unwrap(), "foreign");
        assert_eq!(std::fs::read_to_string(moved).unwrap(), "ours");
    }

    #[test]
    fn directory_rename_keeps_publication_and_cleanup_on_the_opened_directory() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "pinned_parent");
        let original = dir.join("original");
        let moved = dir.join("moved");
        std::fs::create_dir(&original).unwrap();
        let mut publish =
            Staged::stable(console, &original.join("publish"), Leaf::Replace).unwrap();
        let discard = Staged::stable(console, &original.join("discard"), Leaf::Replace).unwrap();
        let discard_name = discard.path().file_name().unwrap().to_owned();
        std::fs::rename(&original, &moved).unwrap();
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join(&discard_name), "foreign").unwrap();

        publish.file().write_all(b"ours").unwrap();
        publish.commit().unwrap();
        drop(discard);

        assert_eq!(
            std::fs::read_to_string(moved.join("publish")).unwrap(),
            "ours"
        );
        assert!(!original.join("publish").exists());
        assert!(!moved.join(&discard_name).exists());
        assert_eq!(
            std::fs::read_to_string(original.join(discard_name)).unwrap(),
            "foreign"
        );
    }

    #[test]
    fn new_files_stage_privately_and_publish_with_ordinary_creation_mode() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "new_mode");
        let path = dir.join("target");
        let control = dir.join("control");
        std::fs::write(&control, "").unwrap();
        let expected = std::fs::metadata(control).unwrap().mode() & 0o7777;
        let mut staged = Staged::stable(console, &path, Leaf::Replace).unwrap();

        assert_eq!(staged.file().metadata().unwrap().mode() & 0o077, 0);
        staged.file().write_all(b"ours").unwrap();
        staged.commit().unwrap();

        assert_eq!(std::fs::metadata(path).unwrap().mode() & 0o7777, expected);
    }

    #[test]
    fn a_dangling_final_symlink_is_replaced_as_an_entry() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "dangling");
        let path = dir.join("target");
        let missing = dir.join("missing");
        symlink(&missing, &path).unwrap();

        replace(console, &path, b"ours").unwrap();

        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "ours");
        assert!(!missing.exists());
    }

    #[test]
    fn a_missing_directory_publishes_nothing() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "no_dir");
        let err = replace(console, &dir.join("gone/x.toml"), b"a").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(!dir.join("gone").exists());
    }

    #[test]
    fn an_uncommitted_stage_leaves_the_target_and_no_temp() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "uncommitted");
        let path = dir.join("planet.osm.pbf");
        std::fs::write(&path, "old").unwrap();
        {
            let mut staged = Staged::stable(console, &path, Leaf::Replace).unwrap();
            // Distinct from the `.with_extension("tmp")` shape, which mapped
            // `a.osm.pbf` and `a.osm.gz` onto one `a.osm.tmp`.
            assert_eq!(
                staged.path().file_name().unwrap(),
                ".planet.osm.pbf.partial"
            );
            staged.file().write_all(b"half").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_committed_stage_replaces_the_target() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "committed");
        let path = dir.join("tool.jar");
        let mut staged = Staged::stable(console, &path, Leaf::Replace).unwrap();
        staged.file().write_all(b"whole").unwrap();
        staged.commit().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "whole");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_durable_replacement_writes_and_refuses_a_symlink() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("atomic_write", "durable");
        let path = dir.join("record.json");
        replace_durable(console, &path, b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");

        let real = dir.join("real.json");
        let link = dir.join("link.json");
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            replace_durable(console, &link, b"new"),
            Err(DurableError::Unpublished(_))
        ));
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "old");
    }

    #[test]
    fn a_durable_chain_is_created_through_a_symlink_and_rewalked() {
        let anchor = crate::test_scratch::SCRATCH.dir("atomic_write", "chain");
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
        let anchor = crate::test_scratch::SCRATCH.dir("atomic_write", "chain_refusals");
        assert!(create_dir_all_durable(&anchor, &anchor.join("a/../b")).is_err());
        assert!(create_dir_all_durable(&anchor.join("x"), &anchor).is_err());
        std::fs::write(anchor.join("file"), "").unwrap();
        assert!(create_dir_all_durable(&anchor, &anchor.join("file/c")).is_err());
        assert!(!anchor.join("b").exists());
    }
}
