//! Installing and removing the filtered Cargo config by no-clobber rename.
//!
//! Each base name uses three reserved sidecars: the moved original, scratch
//! on its way to the live name, and the live object moved away for inspection
//! during restore. The names and markers are the on-disk recovery protocol.
//! Recovery works without the policy that installed the copy.
//!
//! A gremlin repair rewrites the moved original in place while a copy of it
//! is installed ([`Refresh`]). The copy is replaced first, by one whose v2
//! marker names the original both before and after the repair, and that
//! replacement is on disk before the original changes. So the installed copy
//! stays recognizable over either whole version of the original at every
//! point. An original cut short between them is the repair journal's to mend,
//! which recovery does before it judges a copy. The journal is never evidence
//! about a copy: it belongs to the inode, which a fixer in another checkout
//! can reach through a hard link and settle first.
//!
//! The two versions are swapped by one exchange, so a concurrent Cargo always
//! finds a filtered config. The displaced name takes part in the exchange
//! rather than the scratch name, because recovery deletes scratch unread and
//! an editor's save may be what the exchange displaces.
//!
//! A directory descriptor pins the target of .cargo for an in-process edit,
//! even when .cargo is a symlink: the tree policy's reservation opens it once,
//! and recovery-first, install, restore and the watchdog's recovery all act
//! through that descriptor. Crash recovery in a later process finds the
//! sidecars through the directory's path. If that spelling is redirected
//! after a crash, use a checkout path that still reaches the directory
//! holding the sidecars. Edits through an already open descriptor and changes
//! to reserved names are outside the transaction's pathname replacement
//! guarantee.

use crate::output::ConsoleSession;
use std::fs::{File, Metadata, Permissions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::DevError;
use crate::output;

use super::directory::{Directory, same_inode};

/// Cargo's legacy extensionless config name, preferred when it opens.
pub(crate) const LEGACY: &str = "config";
/// Cargo's modern config name, read when the legacy one is passed over.
pub(crate) const MODERN: &str = "config.toml";
/// The two names Cargo reads in a .cargo directory, legacy first. Every
/// production reader of either name takes it from here.
pub(crate) const BASES: [&str; 2] = [LEGACY, MODERN];
pub(crate) const ORIGINAL: &str = ".brokkr-original";
const INSTALLING: &str = ".brokkr-installing";
const DISPLACED: &str = ".brokkr-displaced";
const MARKER: &str = "# brokkr strip_rustflags v1 ";
/// Starts the marker of a copy a repair of the original published.
const REPAIR_MARKER: &str = "# brokkr strip_rustflags v2 ";
const HASH_LEN: usize = 32;

/// Installs and restores run under the tree policy's mutation fence, which
/// they share with the toolchain pin and the watchdog's recovery.
fn txn() -> Option<crate::tree_policy::Fence> {
    crate::tree_policy::fence()
}

#[derive(Debug)]
pub(crate) struct Names {
    pub(crate) live: PathBuf,
    pub(crate) original: PathBuf,
    pub(crate) installing: PathBuf,
    pub(crate) displaced: PathBuf,
}

/// Whether `leaf` is one of the names brokkr keeps beside config `base`.
pub(crate) fn is_sidecar_of(base: &str, leaf: &std::ffi::OsStr) -> bool {
    leaf.to_str()
        .and_then(|leaf| leaf.strip_prefix(base))
        .is_some_and(|suffix| [ORIGINAL, INSTALLING, DISPLACED].contains(&suffix))
}

impl Names {
    pub(crate) fn new(cargo_dir: &Path, base: &str) -> Self {
        Self {
            live: cargo_dir.join(base),
            original: cargo_dir.join(format!("{base}{ORIGINAL}")),
            installing: cargo_dir.join(format!("{base}{INSTALLING}")),
            displaced: cargo_dir.join(format!("{base}{DISPLACED}")),
        }
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes))
}

fn marker_line(original: &[u8], body: &[u8]) -> String {
    format!("{MARKER}original={} body={}\n", hash(original), hash(body))
}

/// The marker of a copy filtered from the repaired original. The check covers
/// both hashes with the body. A source matches only one of the two, so
/// without that an edit to the other would go unnoticed.
fn repair_marker_line(original: &str, previous: &str, body: &[u8]) -> String {
    let mut check = xxhash_rust::xxh3::Xxh3::new();
    for part in [
        REPAIR_MARKER.as_bytes(),
        original.as_bytes(),
        previous.as_bytes(),
        body,
    ] {
        check.update(&(part.len() as u64).to_le_bytes());
        check.update(part);
    }
    format!(
        "{REPAIR_MARKER}original={original} previous={previous} check={:032x}\n",
        check.digest128()
    )
}

/// The original and previous hashes a repair marker names, unverified.
fn repair_hashes(line: &[u8]) -> Option<(&str, &str)> {
    let fields = std::str::from_utf8(line)
        .ok()?
        .strip_prefix(REPAIR_MARKER)?;
    let (original, rest) = fields.strip_prefix("original=")?.split_once(' ')?;
    let (previous, _) = rest.strip_prefix("previous=")?.split_once(' ')?;
    let is_hash = |field: &str| {
        field.len() == HASH_LEN
            && field
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    (is_hash(original) && is_hash(previous)).then_some((original, previous))
}

/// Whether recovery would take a file starting like this for an install.
fn starts_marked(bytes: &[u8]) -> bool {
    [MARKER, REPAIR_MARKER]
        .iter()
        .any(|marker| bytes.starts_with(marker.as_bytes()))
}

fn io_error(context: &str, error: &io::Error) -> DevError {
    DevError::Io(io::Error::new(error.kind(), format!("{context}: {error}")))
}

pub(crate) fn open_dir(path: &Path) -> Result<Option<Directory>, DevError> {
    match Directory::open(path) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(
            &format!("cannot open Cargo config directory {}", output::path(path)),
            &error,
        )),
    }
}

fn stat(dir: &Directory, path: &Path) -> Result<Option<libc::stat>, DevError> {
    dir.stat(path, false)
        .map_err(|error| io_error(&format!("cannot inspect {}", output::path(path)), &error))
}

fn exists(dir: &Directory, path: &Path) -> Result<bool, DevError> {
    Ok(stat(dir, path)?.is_some())
}

/// Move an object without replacing the destination. Also used by toolchain
/// pinning and the stores, which supply their own path anchors.
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    super::directory::rename_noreplace(from, to)
}

fn mv(dir: &Directory, from: &Path, to: &Path) -> Result<(), DevError> {
    dir.rename(from, to).map_err(|error| {
        io_error(
            &format!(
                "cargo config strip: cannot move {} to {}",
                output::path(from),
                output::path(to)
            ),
            &error,
        )
    })
}

fn remove(dir: &Directory, path: &Path) -> Result<(), DevError> {
    dir.remove(path).map_err(|error| {
        io_error(
            &format!("cargo config strip: cannot remove {}", output::path(path)),
            &error,
        )
    })
}

fn current(dir: &Directory, path: &Path, meta: &Metadata) -> Result<bool, DevError> {
    dir.still_names(path, meta)
        .map_err(|error| io_error(&format!("cannot inspect {}", output::path(path)), &error))
}

/// Keep the descriptor open through the operation using the bytes and mode,
/// so a replacement cannot be mistaken for this inode after its number is reused.
struct Regular {
    _file: File,
    meta: Metadata,
    bytes: Vec<u8>,
}

impl Regular {
    fn mode(&self) -> u32 {
        self.meta.permissions().mode() & 0o7777
    }

    fn text(&self, path: &Path) -> Result<&str, DevError> {
        std::str::from_utf8(&self.bytes).map_err(|_| {
            DevError::Config(format!("Cargo config {} is not UTF-8", output::path(path)))
        })
    }
}

fn regular(dir: &Directory, path: &Path) -> Result<Option<Regular>, DevError> {
    let Some(before) = stat(dir, path)? else {
        return Ok(None);
    };
    if before.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok(None);
    }
    let read_error = |error| io_error(&format!("cannot read {}", output::path(path)), &error);
    // NOFOLLOW and NONBLOCK handle a link or FIFO swapped in after stat.
    let mut file = dir
        .open_file(path, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .map_err(read_error)?;
    let meta = file.metadata().map_err(read_error)?;
    if !meta.is_file() || !same_inode(&before, &meta) {
        return Err(changed(path));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(read_error)?;
    let meta = file.metadata().map_err(read_error)?;
    if !current(dir, path, &meta)? {
        return Err(changed(path));
    }
    Ok(Some(Regular {
        _file: file,
        meta,
        bytes,
    }))
}

fn changed(path: &Path) -> DevError {
    DevError::Refused(format!(
        "strip_rustflags: {} changed while brokkr was inspecting it",
        output::path(path)
    ))
}

fn require_regular(dir: &Directory, path: &Path) -> Result<Regular, DevError> {
    if let Some(file) = regular(dir, path)? {
        return Ok(file);
    }
    let Some(meta) = stat(dir, path)? else {
        return Err(changed(path));
    };
    let shown = output::path(path);
    let description = if meta.st_mode & libc::S_IFMT == libc::S_IFLNK {
        "a symlink"
    } else {
        "not a regular file"
    };
    Err(DevError::Refused(format!(
        "strip_rustflags: {shown} is {description}; brokkr only edits a regular file"
    )))
}

pub(super) fn read_config(dir: &Directory, path: &Path) -> Result<String, DevError> {
    Ok(require_regular(dir, path)?.text(path)?.to_owned())
}

/// How an untouched install relates to the original beside it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Relation {
    /// Filtered from these bytes.
    Current,
    /// Filtered from what a repair was about to make of these bytes.
    Ahead,
}

/// Read the candidate once and verify its bytes and mode against its marker.
fn installed_over(
    dir: &Directory,
    candidate: &Path,
    original: &Regular,
) -> Result<Option<(Regular, Relation)>, DevError> {
    let Some(candidate) = regular(dir, candidate)? else {
        return Ok(None);
    };
    let Some(newline) = candidate.bytes.iter().position(|b| *b == b'\n') else {
        return Ok(None);
    };
    let (line, body) = candidate.bytes.split_at(newline + 1);
    if candidate.mode() != original.mode() {
        return Ok(None);
    }
    let relation = if line == marker_line(&original.bytes, body).as_bytes() {
        Relation::Current
    } else {
        let Some((of, previous)) = repair_hashes(line) else {
            return Ok(None);
        };
        if line != repair_marker_line(of, previous, body).as_bytes() {
            return Ok(None);
        }
        match hash(&original.bytes) {
            source if source == of => Relation::Current,
            source if source == previous => Relation::Ahead,
            _ => return Ok(None),
        }
    };
    Ok(Some((candidate, relation)))
}

/// Verify the Git exemption and give the caller the same original bytes and
/// mode the marker was checked against.
pub(crate) fn verified_original(n: &Names) -> Option<(Vec<u8>, u32)> {
    let dir = Directory::open(n.live.parent()?).ok()?;
    if exists(&dir, &n.installing).ok()? || exists(&dir, &n.displaced).ok()? {
        return None;
    }
    let original = regular(&dir, &n.original).ok()??;
    let (live, relation) = installed_over(&dir, &n.live, &original).ok()??;
    // Cargo is reading the repaired flags while the original is still the
    // committed one.
    if relation != Relation::Current {
        return None;
    }
    if !current(&dir, &n.original, &original.meta).ok()?
        || !current(&dir, &n.live, &live.meta).ok()?
        || !dir.still_at_path().ok()?
    {
        return None;
    }
    let mode = original.mode();
    Some((original.bytes, mode))
}

#[cfg(test)]
fn verifies(live: &Path, original: &Path) -> bool {
    let Some(dir) = live.parent().and_then(|dir| Directory::open(dir).ok()) else {
        return false;
    };
    regular(&dir, original)
        .ok()
        .flatten()
        .is_some_and(|original| installed_over(&dir, live, &original).is_ok_and(|f| f.is_some()))
}

fn is_marked(dir: &Directory, path: &Path) -> Result<bool, DevError> {
    Ok(regular(dir, path)?.is_some_and(|file| starts_marked(&file.bytes)))
}

fn conflict(dir: &Directory, n: &Names) -> DevError {
    let present: Vec<String> = [
        (&n.live, "the file Cargo reads"),
        (&n.original, "the original brokkr moved aside"),
        (&n.installing, "the reserved scratch name"),
        (&n.displaced, "an object brokkr moved off the live path"),
    ]
    .iter()
    .filter(|(path, _)| exists(dir, path).unwrap_or(true))
    .map(|(path, role)| format!("{} ({role})", output::path(path)))
    .collect();
    DevError::Refused(format!(
        "strip_rustflags: {} is in a state brokkr will not resolve on its own, so \
         it kept every file. Present: {}. Keep the content you want at {}, without a first line \
         that starts \"# brokkr strip_rustflags\", delete the other brokkr-reserved files, then \
         rerun",
        output::path(&n.live),
        present.join(", "),
        output::path(&n.live),
    ))
}

/// [`mend`] for a caller outside the transaction.
pub(super) fn mend_live(dir: &Directory, path: &Path) -> Result<(), DevError> {
    let Some(_guard) = txn() else {
        return Err(DevError::Interrupted);
    };
    mend(dir, path)
}

/// Finish or undo an interrupted in-place repair of this file's bytes. Only
/// of a regular file: a link's target is not the transaction's to write.
fn mend(dir: &Directory, path: &Path) -> Result<(), DevError> {
    let regular = stat(dir, path)?.is_some_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFREG);
    if !regular {
        return Ok(());
    }
    dir.pinned_entry(path)
        .and_then(|entry| crate::scope::recover_repair(&entry))
        .map_err(|error| {
            io_error(
                &format!("cannot recover the repair of {}", output::path(path)),
                &error,
            )
        })
}

/// Put one name's transaction back to its original. The caller holds the
/// tree policy's fence.
fn recover_name(dir: &Directory, n: &Names) -> Result<(), DevError> {
    let (live, original, displaced) = (
        exists(dir, &n.live)?,
        exists(dir, &n.original)?,
        exists(dir, &n.displaced)?,
    );
    // An original a repair left half written matches no copy. Its journal can
    // also be stale beside a file that is fine, so a failure here decides
    // nothing until the copies have been judged.
    let mended = match (live, original, displaced) {
        (_, true, _) => mend(dir, &n.original),
        (true, false, true) => mend(dir, &n.live),
        _ => Ok(()),
    };
    let resolved = match (live, original, displaced) {
        (false, false, false) => true,
        (true, false, false) => !is_marked(dir, &n.live)?,
        (false, true, false) => {
            // Once the reserved name is gone, no later run knows to retry.
            if mended.is_ok() {
                mv(dir, &n.original, &n.live)?;
            }
            mended.is_ok()
        }
        (true, true, false) => restore_installed(dir, n)?,
        (true, true, true) => discard_exchanged(dir, n)? && restore_installed(dir, n)?,
        (false, true, true) => resume_restore(dir, n)?,
        (true, false, true) => discard_displaced(dir, n)?,
        (false, false, true) => false,
    };
    if !resolved {
        let conflict = conflict(dir, n);
        return Err(match mended {
            Ok(()) => conflict,
            Err(error) => DevError::Refused(format!("{conflict}\n{error}")),
        });
    }
    // An interrupted v1 write may leave an empty or partial regular scratch
    // file. Requiring a complete marker here would strand those transactions.
    // Keep v1 recovery's reserved-name cleanup after resolving the other paths.
    remove(dir, &n.installing)
}

fn restore_installed(dir: &Directory, n: &Names) -> Result<bool, DevError> {
    let Some(original) = regular(dir, &n.original)? else {
        return Ok(false);
    };
    let Some((live, _)) = installed_over(dir, &n.live, &original)? else {
        return Ok(false);
    };
    mv(dir, &n.live, &n.displaced)?;
    if !current(dir, &n.displaced, &live.meta)? {
        // A competing save won before the rename. Put it back without clobbering.
        mv(dir, &n.displaced, &n.live)?;
        return Ok(false);
    }
    restore_displaced(dir, n, &original)
}

/// Resolve an interrupted [`Refresh`]: the live and the displaced name hold
/// its two copies, in an order that does not matter to a restore.
fn discard_exchanged(dir: &Directory, n: &Names) -> Result<bool, DevError> {
    let Some(original) = regular(dir, &n.original)? else {
        return Ok(false);
    };
    if installed_over(dir, &n.live, &original)?.is_none() {
        return Ok(false);
    }
    let Some((displaced, _)) = installed_over(dir, &n.displaced, &original)? else {
        return Ok(false);
    };
    remove_verified(dir, &n.displaced, &displaced.meta)
}

fn resume_restore(dir: &Directory, n: &Names) -> Result<bool, DevError> {
    let Some(original) = regular(dir, &n.original)? else {
        return Ok(false);
    };
    restore_displaced(dir, n, &original)
}

fn restore_displaced(dir: &Directory, n: &Names, original: &Regular) -> Result<bool, DevError> {
    let Some((displaced, _)) = installed_over(dir, &n.displaced, original)? else {
        mv(dir, &n.displaced, &n.live)?;
        return Ok(false);
    };
    if !current(dir, &n.original, &original.meta)? {
        return Ok(false);
    }
    mv(dir, &n.original, &n.live)?;
    if !current(dir, &n.live, &original.meta)? {
        return Ok(false);
    }
    remove_verified(dir, &n.displaced, &displaced.meta)
}

fn discard_displaced(dir: &Directory, n: &Names) -> Result<bool, DevError> {
    let Some(original) = regular(dir, &n.live)? else {
        return Ok(false);
    };
    let Some((displaced, _)) = installed_over(dir, &n.displaced, &original)? else {
        return Ok(false);
    };
    if !current(dir, &n.live, &original.meta)? {
        return Ok(false);
    }
    remove_verified(dir, &n.displaced, &displaced.meta)
}

fn remove_verified(dir: &Directory, path: &Path, meta: &Metadata) -> Result<bool, DevError> {
    // Linux has no conditional unlink by inode. This check detects a change
    // before unlink. Nobody else may write the reserved name between the two.
    if !current(dir, path, meta)? {
        return Ok(false);
    }
    remove(dir, path)?;
    Ok(true)
}

fn discard_scratch(console: &ConsoleSession, dir: &Directory, path: &Path, meta: &Metadata) {
    if let Err(error) = remove_verified(dir, path, meta) {
        console.warn(&error.to_string());
    }
}

fn write_scratch(
    console: &ConsoleSession,
    dir: &Directory,
    path: &Path,
    line: &str,
    body: &str,
    mode: u32,
) -> Result<(File, Metadata), DevError> {
    let shown = output::path(path);
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
    let mut file = dir.open_file(path, flags).map_err(|error| {
        io_error(
            &format!("cargo config strip: cannot create {shown}"),
            &error,
        )
    })?;
    let meta = file
        .metadata()
        .map_err(|error| io_error(&format!("cannot inspect {shown}"), &error))?;
    let written = (|| -> io::Result<()> {
        file.write_all(line.as_bytes())?;
        file.write_all(body.as_bytes())?;
        // The moved original retains its owner, ACLs and extended attributes.
        // The transient copy inherits new-file metadata from this directory.
        // Assigning the original's owner or security attributes can require
        // privileges beyond reading and renaming it.
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()
    })();
    if let Err(error) = written {
        discard_scratch(console, dir, path, &meta);
        return Err(io_error(
            &format!("cargo config strip: cannot write {shown}"),
            &error,
        ));
    }
    Ok((file, meta))
}

/// Whether a locked activation must inspect a reserved name or marker.
/// An unreadable state counts as leftovers.
pub fn has_leftovers(dir: &Path) -> bool {
    let dir = match open_dir(&dir.join(".cargo")) {
        Ok(Some(dir)) => dir,
        Ok(None) => return false,
        Err(_) => return true,
    };
    BASES.iter().any(|base| {
        let n = Names::new(&dir.path, base);
        [&n.original, &n.installing, &n.displaced]
            .iter()
            .any(|path| exists(&dir, path).unwrap_or(true))
            || is_marked(&dir, &n.live).unwrap_or(true)
    })
}

fn recover_names(dir: &Directory) -> impl Iterator<Item = DevError> + '_ {
    BASES
        .into_iter()
        .filter_map(|base| recover_name(dir, &Names::new(&dir.path, base)).err())
}

/// Recover both reserved name sets of the reserved `.cargo` directory before
/// anything reads the tree's Cargo config.
pub(crate) fn recover_at(dir: &Directory) -> Result<(), DevError> {
    let Some(_guard) = txn() else {
        return Err(DevError::Interrupted);
    };
    let mut failures = recover_names(dir);
    match (failures.next(), failures.next()) {
        (None, _) => Ok(()),
        (Some(error), None) => Err(error),
        (Some(legacy), Some(modern)) => Err(DevError::Refused(format!("{legacy}\n{modern}"))),
    }
}

/// The watchdog's recovery of one reserved `.cargo` directory, by its
/// descriptor. The caller holds the fence it took over, so this takes none.
pub(crate) fn recover_fenced(dir: &Directory, _fence: &crate::tree_policy::Fence) -> Vec<DevError> {
    recover_names(dir).collect()
}

/// Recovery by checkout path, as a later process sees the tree.
#[cfg(test)]
pub(crate) fn recover(dir: &Path) -> Result<(), DevError> {
    match open_dir(&dir.join(".cargo"))? {
        Some(cargo) => recover_at(&cargo),
        None => Ok(()),
    }
}

/// A filtered config in place. Drop restores through the same directory.
#[derive(Debug)]
pub struct Installed {
    console: ConsoleSession,
    dir: Arc<Directory>,
    names: Names,
}

impl Installed {
    /// The config name the copy stands at.
    pub(crate) fn base(&self) -> Option<&'static str> {
        BASES
            .into_iter()
            .find(|base| self.names.live.file_name() == Some(std::ffi::OsStr::new(base)))
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        let console = &self.console;
        let Some(_guard) = txn() else {
            return;
        };
        if let Err(error) = recover_name(&self.dir, &self.names) {
            console.warn(&error.to_string());
        }
    }
}

/// Apply filter to the actual file moved aside, and install the returned body.
/// Returning None restores the original without installing anything.
pub(super) fn install_selected(
    console: &ConsoleSession,
    dir: Arc<Directory>,
    n: Names,
    filter: impl FnOnce(&str) -> Result<Option<String>, DevError>,
) -> Result<Option<Installed>, DevError> {
    let Some(_guard) = txn() else {
        return Err(DevError::Interrupted);
    };
    let shown = output::path(&n.live);
    if !dir.still_at_path().unwrap_or(false) {
        return Err(changed(&dir.path));
    }
    if exists(&dir, &n.installing)? || exists(&dir, &n.displaced)? {
        return Err(conflict(&dir, &n));
    }
    // The first no-clobber move is itself the capability check. On a mount
    // without RENAME_NOREPLACE it fails before we write scratch or move anything.
    // Checking against an existing target cannot establish filesystem support.
    dir.rename(&n.live, &n.original).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            conflict(&dir, &n)
        } else {
            io_error(
                &format!("cargo config strip: cannot move {shown} aside"),
                &error,
            )
        }
    })?;
    let put_back = |error: DevError| -> DevError {
        match dir.rename(&n.original, &n.live) {
            Ok(()) => error,
            Err(_) => conflict(&dir, &n),
        }
    };
    let original = require_regular(&dir, &n.original).map_err(put_back)?;
    let text = original.text(&n.live).map_err(put_back)?;
    let body = match filter(text).map_err(put_back)? {
        Some(body) => body,
        None => {
            mv(&dir, &n.original, &n.live)?;
            return Ok(None);
        }
    };
    let line = marker_line(&original.bytes, body.as_bytes());
    let (_scratch, meta) =
        write_scratch(console, &dir, &n.installing, &line, &body, original.mode())
            .map_err(put_back)?;
    let publish = || -> Result<(), DevError> {
        if !current(&dir, &n.installing, &meta)? || !current(&dir, &n.original, &original.meta)? {
            return Err(conflict(&dir, &n));
        }
        mv(&dir, &n.installing, &n.live)
    };
    if let Err(error) = publish() {
        discard_scratch(console, &dir, &n.installing, &meta);
        return Err(put_back(error));
    }
    match current(&dir, &n.live, &meta) {
        Ok(true) => {}
        Ok(false) => return Err(put_back(changed(&n.live))),
        Err(error) => {
            recover_name(&dir, &n)?;
            return Err(error);
        }
    }
    if !dir.still_at_path().unwrap_or(false) {
        recover_name(&dir, &n)?;
        return Err(changed(&dir.path));
    }
    // Durability beyond process death is best effort.
    if let Err(error) = dir.sync() {
        console.warn(&format!(
            "cargo config strip: cannot sync {}: {error}",
            output::path(&dir.path)
        ));
    }
    Ok(Some(Installed {
        console: console.clone(),
        dir,
        names: n,
    }))
}

/// An installed copy to replace because a repair is about to rewrite its
/// original. Planned for every affected copy before any is published.
pub(crate) struct Refresh {
    dir: Arc<Directory>,
    names: Names,
    original: Regular,
    live: Regular,
    line: String,
    body: String,
}

/// What a repair of the file with this identity from `before` to `after`
/// needs for one config name. `None` when it touches neither the original
/// nor the live file, or when an ordinary repair of the live file is enough.
/// `installed` says whether this hold put a copy at the name, whatever files
/// are there now. `filter` is `None` where nothing is stripped from it.
pub(super) fn plan_refresh(
    dir: &Arc<Directory>,
    n: Names,
    installed: bool,
    file: (u64, u64),
    before: &[u8],
    after: &str,
    filter: Option<impl FnOnce(&str) -> Result<Option<String>, DevError>>,
) -> Result<Option<Refresh>, DevError> {
    let names_file = |path: &Path| -> Result<bool, DevError> {
        Ok(stat(dir, path)?.is_some_and(|stat| (stat.st_dev, stat.st_ino) == file))
    };
    let source = if installed { &n.original } else { &n.live };
    if !names_file(source)? {
        if installed && names_file(&n.live)? {
            return Err(refused_repair(
                &n.live,
                "it is brokkr's own filtered copy, reached under another name",
            ));
        }
        return Ok(None);
    }
    if starts_marked(after.as_bytes()) {
        return Err(refused_repair(
            &n.live,
            "its first line would read as brokkr's own strip_rustflags marker",
        ));
    }
    let body = filter
        .map(|filter| filter(after))
        .transpose()
        .map_err(|error| {
            refused_repair(
                &n.live,
                &format!("strip_rustflags cannot filter the result: {error}"),
            )
        })?
        .flatten();
    if !installed {
        // Installing mid-run would take the live name away from a script
        // check that is running Cargo.
        return match body {
            Some(_) => Err(refused_repair(
                &n.live,
                "the result would hold a flag strip_rustflags removes, which only the next \
                 command can strip",
            )),
            None => Ok(None),
        };
    }
    let original = require_regular(dir, &n.original)?;
    if original.bytes != before {
        return Err(changed(&n.original));
    }
    // A write clears these, and the installed copy is compared by mode.
    if original.mode() & (libc::S_ISUID | libc::S_ISGID) != 0 {
        return Err(refused_repair(
            &n.live,
            "a write would clear its set-user-ID or set-group-ID bit",
        ));
    }
    let Some((live, _)) = installed_over(dir, &n.live, &original)? else {
        return Err(conflict(dir, &n));
    };
    if exists(dir, &n.installing)? || exists(dir, &n.displaced)? {
        return Err(conflict(dir, &n));
    }
    let body = body.unwrap_or_else(|| after.to_owned());
    let line = repair_marker_line(&hash(after.as_bytes()), &hash(before), body.as_bytes());
    Ok(Some(Refresh {
        dir: Arc::clone(dir),
        names: n,
        original,
        live,
        line,
        body,
    }))
}

fn refused_repair(path: &Path, why: &str) -> DevError {
    DevError::Refused(format!(
        "{} is unchanged and needs a repair by hand: {why}",
        output::path(path)
    ))
}

impl Refresh {
    /// Put the new copy in place and on disk. The original may be rewritten
    /// only after this returns `Ok`. After an error it is untouched, and
    /// whatever copy is live still restores it.
    pub(crate) fn publish(
        self,
        console: &ConsoleSession,
        _fence: &crate::tree_policy::Fence,
    ) -> Result<(), DevError> {
        self.publish_with(console, |_| {})
    }

    /// `at` runs after each step that changes a name, for the tests.
    fn publish_with(
        self,
        console: &ConsoleSession,
        mut at: impl FnMut(Step),
    ) -> Result<(), DevError> {
        let Self {
            dir,
            names: n,
            original,
            live,
            line,
            body,
        } = self;
        let ours = |path: &Path, meta: &Metadata| -> Result<bool, DevError> {
            // The identity alone would miss an edit made in place.
            Ok(current(&dir, path, meta)? && installed_over(&dir, path, &original)?.is_some())
        };
        let (_scratch, staged) =
            write_scratch(console, &dir, &n.installing, &line, &body, original.mode())?;
        at(Step::Written);
        if let Err(error) = mv(&dir, &n.installing, &n.displaced) {
            discard_scratch(console, &dir, &n.installing, &staged);
            return Err(error);
        }
        at(Step::Staged);
        if let Err(error) = dir.exchange(&n.displaced, &n.live) {
            discard_scratch(console, &dir, &n.displaced, &staged);
            return Err(refused_repair(
                &n.live,
                &format!("cannot swap in a newly filtered copy: {error}"),
            ));
        }
        at(Step::Exchanged);
        if !ours(&n.displaced, &live.meta)? {
            // Someone saved over the live name. Give the name back to them,
            // unless they have already saved there again.
            if current(&dir, &n.live, &staged)? {
                mv_exchange(&dir, &n)?;
                if ours(&n.displaced, &staged)? {
                    remove_verified(&dir, &n.displaced, &staged)?;
                }
            }
            return Err(conflict(&dir, &n));
        }
        if !remove_verified(&dir, &n.displaced, &live.meta)? {
            return Err(conflict(&dir, &n));
        }
        at(Step::Discarded);
        dir.sync().map_err(|error| {
            io_error(
                &format!(
                    "cargo config strip: cannot sync {}",
                    output::path(&dir.path)
                ),
                &error,
            )
        })
    }
}

/// The steps of [`Refresh::publish`] a process can die after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Written,
    Staged,
    Exchanged,
    Discarded,
}

fn mv_exchange(dir: &Directory, n: &Names) -> Result<(), DevError> {
    dir.exchange(&n.displaced, &n.live).map_err(|error| {
        io_error(
            &format!(
                "cargo config strip: cannot swap {} and {}",
                output::path(&n.displaced),
                output::path(&n.live)
            ),
            &error,
        )
    })
}

#[cfg(test)]
fn install(
    console: &ConsoleSession,
    live: &Path,
    filter: impl FnOnce(&str) -> Result<Option<String>, DevError>,
) -> Result<Option<Installed>, DevError> {
    let cargo_dir = live.parent().ok_or_else(|| changed(live))?;
    let base = live
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| changed(live))?;
    install_selected(
        console,
        Arc::new(Directory::open(cargo_dir)?),
        Names::new(cargo_dir, base),
        filter,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn cargo_dir(test: &str) -> PathBuf {
        let root = crate::test_scratch::SCRATCH.dir("cargo_config_strip", test);
        let dir = root.join(".cargo");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn upper(text: &str) -> Result<Option<String>, DevError> {
        Ok(Some(text.to_uppercase()))
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn install_then_drop_restores_bytes_and_mode() {
        let console = &crate::output::ConsoleSession::new();
        let dir = cargo_dir("roundtrip");
        let live = dir.join("config.toml");
        std::fs::write(&live, "a = 1\n").unwrap();
        std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o640)).unwrap();
        let guard = install(console, &live, upper).unwrap().unwrap();
        let installed = std::fs::read_to_string(&live).unwrap();
        assert!(installed.starts_with(MARKER), "{installed}");
        assert!(installed.ends_with("A = 1\n"));
        assert_eq!(mode(&live), 0o640);
        assert!(verifies(&live, &dir.join("config.toml.brokkr-original")));
        drop(guard);
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "a = 1\n");
        assert_eq!(mode(&live), 0o640);
        for suffix in [ORIGINAL, INSTALLING, DISPLACED] {
            assert!(!dir.join(format!("config.toml{suffix}")).exists());
        }
    }

    #[test]
    fn no_match_puts_the_original_back() {
        let console = &crate::output::ConsoleSession::new();
        let dir = cargo_dir("no_match");
        let live = dir.join("config.toml");
        std::fs::write(&live, "a = 1\n").unwrap();
        assert!(install(console, &live, |_| Ok(None)).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "a = 1\n");
        assert!(!dir.join("config.toml.brokkr-original").exists());
    }

    #[test]
    fn an_edited_install_is_a_conflict_that_keeps_everything() {
        let console = &crate::output::ConsoleSession::new();
        let dir = cargo_dir("edited");
        let live = dir.join("config.toml");
        std::fs::write(&live, "a = 1\n").unwrap();
        let guard = install(console, &live, upper).unwrap().unwrap();
        // An editor saving by rename over the live path.
        let staged = dir.join("editor-tmp");
        std::fs::write(&staged, "edited = true\n").unwrap();
        std::fs::rename(&staged, &live).unwrap();
        drop(guard);
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "edited = true\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("config.toml.brokkr-original")).unwrap(),
            "a = 1\n"
        );
        let err = recover(dir.parent().unwrap()).unwrap_err();
        assert!(err.to_string().contains("will not resolve"), "{err}");
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "edited = true\n");
    }

    #[test]
    fn recovery_handles_every_interrupted_state() {
        let console = &crate::output::ConsoleSession::new();
        // Moved aside, never installed.
        let dir = cargo_dir("state_p1");
        std::fs::write(dir.join("config.toml.brokkr-original"), "o\n").unwrap();
        std::fs::write(dir.join("config.toml.brokkr-installing"), "scratch").unwrap();
        recover(dir.parent().unwrap()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("config.toml")).unwrap(),
            "o\n"
        );
        assert!(!dir.join("config.toml.brokkr-installing").exists());

        // Installed, process died.
        let dir = cargo_dir("state_p2");
        let live = dir.join("config.toml");
        std::fs::write(&live, "o\n").unwrap();
        std::mem::forget(install(console, &live, upper).unwrap().unwrap());
        recover(dir.parent().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "o\n");

        // Died mid-restore with the install displaced.
        let dir = cargo_dir("state_displaced");
        let live = dir.join("config.toml");
        std::fs::write(&live, "o\n").unwrap();
        std::mem::forget(install(console, &live, upper).unwrap().unwrap());
        std::fs::rename(&live, dir.join("config.toml.brokkr-displaced")).unwrap();
        recover(dir.parent().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "o\n");
        assert!(!dir.join("config.toml.brokkr-displaced").exists());

        // Restored, died before removing the displaced install.
        let dir = cargo_dir("state_cleanup");
        let live = dir.join("config.toml");
        std::fs::write(&live, "o\n").unwrap();
        std::mem::forget(install(console, &live, upper).unwrap().unwrap());
        std::fs::rename(&live, dir.join("config.toml.brokkr-displaced")).unwrap();
        std::fs::rename(dir.join("config.toml.brokkr-original"), &live).unwrap();
        recover(dir.parent().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "o\n");
        assert!(!dir.join("config.toml.brokkr-displaced").exists());
    }

    #[test]
    fn a_filtered_file_without_its_original_refuses() {
        let console = &crate::output::ConsoleSession::new();
        let dir = cargo_dir("orphan");
        let live = dir.join("config.toml");
        std::fs::write(&live, "o\n").unwrap();
        std::mem::forget(install(console, &live, upper).unwrap().unwrap());
        std::fs::remove_file(dir.join("config.toml.brokkr-original")).unwrap();
        assert!(recover(dir.parent().unwrap()).is_err());
        assert!(live.exists());
    }

    #[test]
    fn conflict_leaves_scratch_alone() {
        let dir = cargo_dir("conflict_scratch");
        std::fs::write(dir.join("config.toml"), "theirs\n").unwrap();
        std::fs::write(dir.join("config.toml.brokkr-original"), "o\n").unwrap();
        std::fs::write(dir.join("config.toml.brokkr-installing"), "scratch").unwrap();
        assert!(recover(dir.parent().unwrap()).is_err());
        assert!(dir.join("config.toml.brokkr-installing").exists());
    }

    /// An installed copy over `a = 1` and the plan of its repair to `a = 2`.
    fn refresh(dir: &Path) -> (Installed, Refresh, PathBuf) {
        let console = &crate::output::ConsoleSession::new();
        let live = dir.join("config.toml");
        std::fs::write(&live, "a = 1\n").unwrap();
        let guard = install(console, &live, upper).unwrap().unwrap();
        let handle = Arc::new(Directory::open(dir).unwrap());
        let names = Names::new(dir, "config.toml");
        let original = names.original.clone();
        let file = stat(&handle, &original).unwrap().unwrap();
        let plan = plan_refresh(
            &handle,
            names,
            true,
            (file.st_dev, file.st_ino),
            b"a = 1\n",
            "a = 2\n",
            Some(upper),
        );
        (guard, plan.unwrap().unwrap(), original)
    }

    fn only_config(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .all(|entry| entry.unwrap().file_name() == "config.toml")
    }

    #[test]
    fn a_refresh_that_dies_at_any_step_restores() {
        let console = &crate::output::ConsoleSession::new();
        for step in [
            Step::Written,
            Step::Staged,
            Step::Exchanged,
            Step::Discarded,
        ] {
            let dir = cargo_dir(&format!("refresh_{step:?}"));
            let live = dir.join("config.toml");
            let (guard, plan, _) = refresh(&dir);
            std::mem::forget(guard);
            let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                plan.publish_with(console, |at| {
                    if at == step {
                        std::panic::resume_unwind(Box::new(()));
                    }
                })
            }));
            assert!(died.is_err());
            // Cargo finds a filtered config whatever happened.
            assert!(std::fs::read_to_string(&live).unwrap().contains("A = "));
            for _ in 0..2 {
                recover(dir.parent().unwrap()).unwrap();
                assert_eq!(std::fs::read_to_string(&live).unwrap(), "a = 1\n");
                assert!(only_config(&dir), "{step:?}");
            }
        }
    }

    #[test]
    fn a_refreshed_copy_restores_either_version_of_the_original_only() {
        let console = &crate::output::ConsoleSession::new();
        for (name, now, restores) in [
            ("before", "a = 1\n", true),
            ("after", "a = 2\n", true),
            ("other", "a = 3\n", false),
        ] {
            let dir = cargo_dir(&format!("refreshed_{name}"));
            let live = dir.join("config.toml");
            let (guard, plan, original) = refresh(&dir);
            plan.publish_with(console, |_| {}).unwrap();
            assert!(std::fs::read_to_string(&live).unwrap().ends_with("A = 2\n"));
            std::fs::write(&original, now).unwrap();
            // Only the version the copy was filtered from can count as clean.
            let names = Names::new(&dir, "config.toml");
            assert_eq!(verified_original(&names).is_some(), name == "after");
            drop(guard);
            assert_eq!(only_config(&dir), restores, "{name}");
            let kept = if restores { &live } else { &original };
            assert_eq!(std::fs::read_to_string(kept).unwrap(), now);
        }
    }

    #[test]
    fn every_edit_to_a_refreshed_copy_is_a_conflict() {
        let console = &crate::output::ConsoleSession::new();
        let flip = |text: &str, field: &str| {
            let at = text.find(field).unwrap() + field.len();
            let digit = if &text[at..=at] == "0" { "1" } else { "0" };
            format!("{}{digit}{}", &text[..at], &text[at + 1..])
        };
        for (at, field) in ["original=", "previous=", "check=", "A ="]
            .into_iter()
            .enumerate()
        {
            // The original as it is before the repair, then after it.
            for repaired in [false, true] {
                let dir = cargo_dir(&format!("refresh_edit_{at}_{repaired}"));
                let live = dir.join("config.toml");
                let (guard, plan, original) = refresh(&dir);
                plan.publish_with(console, |_| {}).unwrap();
                if repaired {
                    std::fs::write(&original, "a = 2\n").unwrap();
                }
                let edited = flip(&std::fs::read_to_string(&live).unwrap(), field);
                std::fs::write(&live, &edited).unwrap();
                drop(guard);
                assert_eq!(std::fs::read_to_string(&live).unwrap(), edited);
                assert!(original.exists());
                assert!(recover(dir.parent().unwrap()).is_err());
            }
        }
    }

    #[test]
    fn a_save_during_a_refresh_survives_it() {
        let console = &crate::output::ConsoleSession::new();
        let save = |live: &Path, text: &str| {
            let staged = live.with_file_name("editor-tmp");
            std::fs::write(&staged, text).unwrap();
            std::fs::rename(staged, live).unwrap();
        };
        for in_place in [false, true] {
            let dir = cargo_dir(&format!("refresh_save_{in_place}"));
            let live = dir.join("config.toml");
            let (guard, plan, original) = refresh(&dir);
            let result = plan.publish_with(console, |at| {
                if at == Step::Staged && in_place {
                    std::fs::write(&live, "saved\n").unwrap();
                } else if at == Step::Staged {
                    save(&live, "saved\n");
                }
            });
            assert!(result.is_err());
            drop(guard);
            // The ordinary conflict: the save is live, the original beside it.
            assert_eq!(std::fs::read_to_string(&live).unwrap(), "saved\n");
            assert_eq!(std::fs::read_to_string(&original).unwrap(), "a = 1\n");
            assert!(!dir.join("config.toml.brokkr-displaced").exists());
        }

        let dir = cargo_dir("refresh_save_twice");
        let live = dir.join("config.toml");
        let (guard, plan, original) = refresh(&dir);
        let result = plan.publish_with(console, |at| match at {
            Step::Staged => save(&live, "first\n"),
            Step::Exchanged => save(&live, "second\n"),
            _ => {}
        });
        assert!(result.is_err());
        drop(guard);
        for (path, text) in [
            (&live, "second\n"),
            (&dir.join("config.toml.brokkr-displaced"), "first\n"),
            (&original, "a = 1\n"),
        ] {
            assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        }
    }
}
