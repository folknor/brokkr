//! Installing and removing the filtered Cargo config by no-clobber rename.
//!
//! Each base name uses three reserved sidecars: the moved original, scratch
//! on its way to the live name, and the live object moved away for inspection
//! during restore. The names and v1 marker are the on-disk recovery protocol.
//! Recovery works without the policy that installed the copy.
//!
//! A directory descriptor pins the target of .cargo for an in-process edit,
//! even when .cargo is a symlink. Crash recovery finds the sidecars through
//! the directory's path. If that spelling is redirected after a crash, use
//! a checkout path that still reaches the directory holding the sidecars.
//! Edits through an already open descriptor and changes to reserved names
//! are outside the transaction's pathname replacement guarantee.

use std::fs::{File, Metadata, Permissions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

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

/// Serializes installs and restores in this process, including watchdog recovery.
static TXN: Mutex<()> = Mutex::new(());
static TAKEN_OVER: AtomicBool = AtomicBool::new(false);

fn txn() -> Option<std::sync::MutexGuard<'static, ()>> {
    let guard = TXN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (!TAKEN_OVER.load(Ordering::SeqCst)).then_some(guard)
}

#[derive(Debug)]
pub(crate) struct Names {
    pub(crate) live: PathBuf,
    pub(crate) original: PathBuf,
    pub(crate) installing: PathBuf,
    pub(crate) displaced: PathBuf,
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

fn io_error(context: &str, error: &io::Error) -> DevError {
    DevError::Io(io::Error::new(error.kind(), format!("{context}: {error}")))
}

pub(super) fn open_dir(path: &Path) -> Result<Option<Directory>, DevError> {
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

/// Read the candidate once and verify its bytes and mode against the v1 marker.
fn installed_over(
    dir: &Directory,
    candidate: &Path,
    original: &Regular,
) -> Result<Option<Regular>, DevError> {
    let Some(candidate) = regular(dir, candidate)? else {
        return Ok(None);
    };
    let Some(newline) = candidate.bytes.iter().position(|b| *b == b'\n') else {
        return Ok(None);
    };
    let (line, body) = candidate.bytes.split_at(newline + 1);
    let verified = candidate.mode() == original.mode()
        && line == marker_line(&original.bytes, body).as_bytes();
    Ok(verified.then_some(candidate))
}

/// Verify the Git exemption and give the caller the same original bytes and
/// mode the marker was checked against.
pub(crate) fn verified_original(n: &Names) -> Option<(Vec<u8>, u32)> {
    let dir = Directory::open(n.live.parent()?).ok()?;
    if exists(&dir, &n.installing).ok()? || exists(&dir, &n.displaced).ok()? {
        return None;
    }
    let original = regular(&dir, &n.original).ok()??;
    let live = installed_over(&dir, &n.live, &original).ok()??;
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
    Ok(regular(dir, path)?.is_some_and(|file| file.bytes.starts_with(MARKER.as_bytes())))
}

fn conflict(dir: &Directory, n: &Names) -> DevError {
    let present: Vec<String> = [
        (&n.live, "the file Cargo reads"),
        (&n.original, "the original brokkr moved aside"),
        (&n.installing, "the reserved scratch name"),
        (
            &n.displaced,
            "the object on the live path when a restore began",
        ),
    ]
    .iter()
    .filter(|(path, _)| exists(dir, path).unwrap_or(true))
    .map(|(path, role)| format!("{} ({role})", output::path(path)))
    .collect();
    DevError::Refused(format!(
        "strip_rustflags: {} is in a state brokkr will not resolve on its own, so \
         nothing was changed. Present: {}. Keep the content you want at {}, delete the other \
         brokkr-reserved files, then rerun",
        output::path(&n.live),
        present.join(", "),
        output::path(&n.live),
    ))
}

/// Put one name's transaction back to its original. The caller holds TXN.
fn recover_name(dir: &Directory, n: &Names) -> Result<(), DevError> {
    let (live, original, displaced) = (
        exists(dir, &n.live)?,
        exists(dir, &n.original)?,
        exists(dir, &n.displaced)?,
    );
    let resolved = match (live, original, displaced) {
        (false, false, false) => true,
        (true, false, false) => !is_marked(dir, &n.live)?,
        (false, true, false) => {
            mv(dir, &n.original, &n.live)?;
            true
        }
        (true, true, false) => restore_installed(dir, n)?,
        (false, true, true) => resume_restore(dir, n)?,
        (true, false, true) => discard_displaced(dir, n)?,
        (true, true, true) | (false, false, true) => false,
    };
    if !resolved {
        return Err(conflict(dir, n));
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
    let Some(live) = installed_over(dir, &n.live, &original)? else {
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

fn resume_restore(dir: &Directory, n: &Names) -> Result<bool, DevError> {
    let Some(original) = regular(dir, &n.original)? else {
        return Ok(false);
    };
    restore_displaced(dir, n, &original)
}

fn restore_displaced(dir: &Directory, n: &Names, original: &Regular) -> Result<bool, DevError> {
    let Some(displaced) = installed_over(dir, &n.displaced, original)? else {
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
    let Some(displaced) = installed_over(dir, &n.displaced, &original)? else {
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

fn discard_scratch(dir: &Directory, path: &Path, meta: &Metadata) {
    if let Err(error) = remove_verified(dir, path, meta) {
        output::warn(&error.to_string());
    }
}

fn write_scratch(
    dir: &Directory,
    path: &Path,
    original: &Regular,
    body: &str,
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
        file.write_all(marker_line(&original.bytes, body.as_bytes()).as_bytes())?;
        file.write_all(body.as_bytes())?;
        // The moved original retains its owner, ACLs and extended attributes.
        // The transient copy inherits new-file metadata from this directory.
        // Assigning the original's owner or security attributes can require
        // privileges beyond reading and renaming it.
        file.set_permissions(Permissions::from_mode(original.mode()))?;
        file.sync_all()
    })();
    if let Err(error) = written {
        discard_scratch(dir, path, &meta);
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

/// Recover both reserved name sets before anything reads the tree's Cargo config.
pub fn recover(dir: &Path) -> Result<(), DevError> {
    let Some(_guard) = txn() else {
        return Err(DevError::Interrupted);
    };
    let Some(dir) = open_dir(&dir.join(".cargo"))? else {
        return Ok(());
    };
    let mut failures = recover_names(&dir);
    match (failures.next(), failures.next()) {
        (None, _) => Ok(()),
        (Some(error), None) => Err(error),
        (Some(legacy), Some(modern)) => Err(DevError::Refused(format!("{legacy}\n{modern}"))),
    }
}

/// Take TXN away from a main thread that did not unwind. If it stays busy,
/// next-run recovery handles any state left behind.
pub fn take_over_and_recover(dirs: &[PathBuf]) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let guard = loop {
        match TXN.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    };
    TAKEN_OVER.store(true, Ordering::SeqCst);
    for dir in dirs {
        // The backstop has checkout paths, as next-run recovery does. The
        // foreground guard owns the descriptor used for a normal restore.
        match open_dir(&dir.join(".cargo")) {
            Ok(Some(dir)) => {
                for error in recover_names(&dir) {
                    output::error_forced(&error.to_string());
                }
            }
            Ok(None) => {}
            Err(error) => output::error_forced(&error.to_string()),
        }
    }
    std::mem::forget(guard);
}

/// A filtered config in place. Drop restores through the same directory.
#[derive(Debug)]
pub struct Installed {
    dir: Directory,
    names: Names,
}

impl Drop for Installed {
    fn drop(&mut self) {
        let Some(_guard) = txn() else {
            return;
        };
        if let Err(error) = recover_name(&self.dir, &self.names) {
            output::warn(&error.to_string());
        }
    }
}

/// Apply filter to the actual file moved aside, and install the returned body.
/// Returning None restores the original without installing anything.
pub(super) fn install_selected(
    dir: Directory,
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
    let (_scratch, meta) =
        write_scratch(&dir, &n.installing, &original, &body).map_err(put_back)?;
    let publish = || -> Result<(), DevError> {
        if !current(&dir, &n.installing, &meta)? || !current(&dir, &n.original, &original.meta)? {
            return Err(conflict(&dir, &n));
        }
        mv(&dir, &n.installing, &n.live)
    };
    if let Err(error) = publish() {
        discard_scratch(&dir, &n.installing, &meta);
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
        output::warn(&format!(
            "cargo config strip: cannot sync {}: {error}",
            output::path(&dir.path)
        ));
    }
    Ok(Some(Installed { dir, names: n }))
}

#[cfg(test)]
fn install(
    live: &Path,
    filter: impl FnOnce(&str) -> Result<Option<String>, DevError>,
) -> Result<Option<Installed>, DevError> {
    let cargo_dir = live.parent().ok_or_else(|| changed(live))?;
    let base = live
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| changed(live))?;
    install_selected(
        Directory::open(cargo_dir)?,
        Names::new(cargo_dir, base),
        filter,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn cargo_dir(test: &str) -> PathBuf {
        let root = crate::test_scratch::scratch("cargo_config_strip", test);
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
        let dir = cargo_dir("roundtrip");
        let live = dir.join("config.toml");
        std::fs::write(&live, "a = 1\n").unwrap();
        std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o640)).unwrap();
        let guard = install(&live, upper).unwrap().unwrap();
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
        let dir = cargo_dir("no_match");
        let live = dir.join("config.toml");
        std::fs::write(&live, "a = 1\n").unwrap();
        assert!(install(&live, |_| Ok(None)).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "a = 1\n");
        assert!(!dir.join("config.toml.brokkr-original").exists());
    }

    #[test]
    fn an_edited_install_is_a_conflict_that_keeps_everything() {
        let dir = cargo_dir("edited");
        let live = dir.join("config.toml");
        std::fs::write(&live, "a = 1\n").unwrap();
        let guard = install(&live, upper).unwrap().unwrap();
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
        std::mem::forget(install(&live, upper).unwrap().unwrap());
        recover(dir.parent().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "o\n");

        // Died mid-restore with the install displaced.
        let dir = cargo_dir("state_displaced");
        let live = dir.join("config.toml");
        std::fs::write(&live, "o\n").unwrap();
        std::mem::forget(install(&live, upper).unwrap().unwrap());
        std::fs::rename(&live, dir.join("config.toml.brokkr-displaced")).unwrap();
        recover(dir.parent().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "o\n");
        assert!(!dir.join("config.toml.brokkr-displaced").exists());

        // Restored, died before removing the displaced install.
        let dir = cargo_dir("state_cleanup");
        let live = dir.join("config.toml");
        std::fs::write(&live, "o\n").unwrap();
        std::mem::forget(install(&live, upper).unwrap().unwrap());
        std::fs::rename(&live, dir.join("config.toml.brokkr-displaced")).unwrap();
        std::fs::rename(dir.join("config.toml.brokkr-original"), &live).unwrap();
        recover(dir.parent().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "o\n");
        assert!(!dir.join("config.toml.brokkr-displaced").exists());
    }

    #[test]
    fn a_filtered_file_without_its_original_refuses() {
        let dir = cargo_dir("orphan");
        let live = dir.join("config.toml");
        std::fs::write(&live, "o\n").unwrap();
        std::mem::forget(install(&live, upper).unwrap().unwrap());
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
}
