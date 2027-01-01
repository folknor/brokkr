//! One check's Git inventory and per-file convention inputs. Selectors,
//! scanners and the Rust source graph share the first observation of a path.
//! A shortened check verifies its observations again before it can pass.
//!
//! The snapshot is of the project's own files. Under a tree policy it reads
//! and repairs through `tree_policy::View`, so a name here can be stored
//! under another one on disk. Diagnostics keep the project's name.

mod repair;
#[cfg(test)]
pub(crate) use repair::leave_unfinished;
pub(crate) use repair::{read_text as read_repairable_text, recover as recover_repair};

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use crate::error::DevError;
use crate::fs_probe::{self, LeafSymlinks};
use crate::output::{self, ConsoleSession};
use crate::test_code::Source;
use crate::tree_policy::View;

use super::{Dirt, log_status_failure};

const MAX_FILE_BYTES: usize = 128 * 1024 * 1024;
const MAX_CACHED_BYTES: usize = 128 * 1024 * 1024;

pub(crate) struct TreeSnapshot {
    console: ConsoleSession,
    root: PathBuf,
    view: View,
    files: Vec<PathBuf>,
    dirt: Dirt,
    unstaged: Option<HashSet<PathBuf>>,
    paths: RefCell<HashMap<PathBuf, PathObservation>>,
    inodes: RefCell<HashMap<(u64, u64), SharedFile>>,
    cached_bytes: Cell<usize>,
}

type PathObservation = Result<Option<Rc<ObservedPath>>, Arc<DevError>>;
type SharedFile = Rc<RefCell<ObservedFile>>;

struct ObservedPath {
    canonical: PathBuf,
    kind: FileKind,
    file: SharedFile,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Regular,
    Null,
    Directory,
    Other,
}

struct ObservedFile {
    stamp: Stamp,
    failed_repair: bool,
    digest: Option<u128>,
    bytes: Option<Arc<[u8]>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    created: Option<std::time::SystemTime>,
    mode: u32,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&Metadata> for Stamp {
    fn from(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            created: meta.created().ok(),
            mode: meta.mode(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

/// The descriptor keeps the source inode alive until the repair is checked.
pub(crate) struct EditSource {
    observed: Rc<ObservedPath>,
    file: File,
    stamp: Stamp,
    pub(crate) bytes: Arc<[u8]>,
}

impl TreeSnapshot {
    pub(crate) fn load(console: &ConsoleSession, project_root: &Path) -> Result<Self, DevError> {
        let root = project_root
            .canonicalize()
            .map_err(|e| DevError::io_at("cannot resolve", project_root, e))?;
        let view = View::current()?;
        let files = inventory(console, &root, &view)?;
        let (dirt, unstaged) = match crate::git::TreeState::read_for_check(console, &root, &view) {
            Ok(status) => (status.dirt, status.unstaged),
            Err(DevError::Interrupted) => return Err(DevError::Interrupted),
            Err(error) => {
                log_status_failure(console, "cannot classify working tree for", &root, &error);
                (Dirt::Unknown, Err(error))
            }
        };
        let unstaged = unstaged
            .inspect_err(|error| {
                log_status_failure(
                    console,
                    "cannot prioritize working tree diagnostics for",
                    &root,
                    error,
                );
            })
            .ok();
        Ok(Self {
            console: console.clone(),
            root,
            view,
            files,
            dirt,
            unstaged,
            paths: RefCell::default(),
            inodes: RefCell::default(),
            cached_bytes: Cell::default(),
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn files(&self) -> &[PathBuf] {
        &self.files
    }

    pub(crate) fn dirt(&self) -> Dirt {
        self.dirt
    }

    pub(crate) fn unstaged_files(&self) -> Option<&HashSet<PathBuf>> {
        self.unstaged.as_ref()
    }

    /// Git's inventory and status are separate commands. Verify the inventory,
    /// observed names and checkout-wide dirt after scripts have finished.
    /// A repair can leave a clean tree. A changing checkout needs a new run.
    pub(crate) fn verify_prose(&self, console: &ConsoleSession) -> Result<(), DevError> {
        let changed = |reason: &str| {
            DevError::Refused(format!(
                "markdown-only check: {reason}. Rerun brokkr check on the current tree."
            ))
        };
        if let Some(reason) = self.change(console)? {
            return Err(changed(&reason));
        }
        let dirt = crate::git::TreeState::read_for_check(console, &self.root, &self.view)?.dirt;
        if !matches!(dirt, Dirt::Clean | Dirt::ProseOnly) {
            return Err(changed("the checkout has non-markdown changes"));
        }
        Ok(())
    }

    /// What changed since this snapshot was taken, in the inventory or in a
    /// path it observed. `None` when nothing did.
    pub(crate) fn change(&self, console: &ConsoleSession) -> Result<Option<String>, DevError> {
        if inventory(console, &self.root, &self.view)? != self.files {
            return Ok(Some(
                "the Git file inventory changed during the run".to_owned(),
            ));
        }
        // The snapshot is used only on the convention thread. Keep the map
        // borrow away from filesystem I/O even during final validation.
        let paths = self.paths.borrow().clone();
        for (rel, result) in paths {
            if crate::shutdown::should_unwind() {
                return Err(DevError::Interrupted);
            }
            let Ok(expected) = result else { continue };
            let now = self.inspect(&rel)?;
            match (expected, now) {
                (None, None) => {}
                (Some(path), Some((canonical, meta)))
                    if path.canonical == canonical
                        && !path.file.borrow().failed_repair
                        && path.file.borrow().stamp == Stamp::from(&meta) => {}
                _ => {
                    return Ok(Some(format!(
                        "{} changed during the run",
                        output::path(&rel)
                    )));
                }
            }
        }
        Ok(None)
    }

    /// Observe every listed path, for a reader whose own reads can't be seen.
    /// Scripts can read any of them, so refuse a torn repair before launch.
    /// From here on [`Self::change`] covers all of them.
    pub(crate) fn observe_all(&self) -> Result<(), DevError> {
        self.check_script_inputs(true)
    }

    /// Only the early worker needs every observation for its change check.
    pub(crate) fn check_script_inputs(&self, require_observation: bool) -> Result<(), DevError> {
        for rel in &self.files {
            if crate::shutdown::should_unwind() {
                return Err(DevError::Interrupted);
            }
            let why = match self.unfinished_repair(rel) {
                Ok(Some(why)) => why,
                Ok(None) => continue,
                Err(DevError::Interrupted) => return Err(DevError::Interrupted),
                Err(error) if require_observation => return Err(error),
                Err(_) => continue,
            };
            return Err(DevError::io_at(
                "cannot run scripts with an unfinished repair",
                &self.root.join(rel),
                why,
            ));
        }
        Ok(())
    }

    pub(crate) fn presence(&self, rel: &Path) -> Result<bool, DevError> {
        self.observe(rel).map(|found| found.is_some())
    }

    /// Only the name is resolved here. Selection can observe a directory or
    /// an unreadable regular file without requiring access to its bytes.
    fn inspect(&self, rel: &Path) -> Result<Option<(PathBuf, Metadata)>, DevError> {
        let path = self.root.join(rel);
        let result = (|| -> io::Result<_> {
            // Resolve the name without opening a device or pipe for I/O.
            // The path and the stamp describe the same opened inode.
            let pin = self.view.open(&path)?;
            let canonical = opened_path(&pin).map_err(io::Error::other)?;
            Ok((canonical, pin.metadata().map_err(io::Error::other)?))
        })();
        match result {
            Ok(found) => Ok(Some(found)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(DevError::io_at("cannot resolve", &path, error)),
        }
    }

    fn observe(&self, rel: &Path) -> Result<Option<Rc<ObservedPath>>, DevError> {
        if rel.is_absolute() {
            return Err(DevError::Internal(
                "expected a relative convention input path".into(),
            ));
        }
        let found = self.paths.borrow().get(rel).cloned();
        let found = found.unwrap_or_else(|| {
            let observed = self.observe_new(rel).map_err(Arc::new);
            self.paths
                .borrow_mut()
                .insert(rel.to_owned(), observed.clone());
            observed
        });
        found.map_err(|error| DevError::from_shared(&error))
    }

    fn observe_new(&self, rel: &Path) -> Result<Option<Rc<ObservedPath>>, DevError> {
        let Some((canonical, meta)) = self.inspect(rel)? else {
            return Ok(None);
        };
        let kind = if meta.is_file() {
            FileKind::Regular
        } else if meta.is_dir() {
            FileKind::Directory
        } else if canonical == Path::new("/dev/null")
            && meta.file_type().is_char_device()
            && (libc::major(meta.rdev()), libc::minor(meta.rdev())) == (1, 3)
        {
            // Keep empty text inputs linked to /dev/null. Other special
            // files have no bounded, repeatable convention content.
            FileKind::Null
        } else {
            FileKind::Other
        };
        let stamp = Stamp::from(&meta);
        let mut inodes = self.inodes.borrow_mut();
        let file = inodes.entry((stamp.dev, stamp.ino)).or_insert_with(|| {
            Rc::new(RefCell::new(ObservedFile {
                stamp,
                failed_repair: false,
                digest: None,
                bytes: None,
            }))
        });
        if file.borrow().stamp != stamp {
            return Err(DevError::io_at(
                "cannot observe",
                &self.root.join(rel),
                input_changed(),
            ));
        }
        Ok(Some(Rc::new(ObservedPath {
            canonical,
            kind,
            file: Rc::clone(file),
        })))
    }

    pub(crate) fn read_file(&self, rel: &Path) -> Result<Option<Arc<[u8]>>, DevError> {
        let Some(observed) = self.observe(rel)? else {
            return Ok(None);
        };
        self.read(rel, &observed, MAX_FILE_BYTES, None)
    }

    pub(crate) fn read_bounded_text(
        &self,
        rel: &Path,
        max: usize,
        binary_probe: usize,
    ) -> Result<Option<Arc<[u8]>>, DevError> {
        let Some(observed) = self.observe(rel)? else {
            return Ok(None);
        };
        self.read(rel, &observed, max, Some(binary_probe))
    }

    pub(crate) fn resolve_source(&self, path: &Path, max: usize) -> Source {
        let outside = || Source::Unsupported("resolves outside the checkout".into());
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return outside();
        };
        let observed = match self.observe(rel) {
            Ok(Some(observed)) => observed,
            Ok(None) => return Source::Absent,
            Err(error) => return Source::Unreadable(error.to_string()),
        };
        if !observed.canonical.starts_with(&self.root) {
            return outside();
        }
        match observed.kind {
            FileKind::Directory => Source::Absent,
            FileKind::Regular => match self.read(rel, &observed, max, None) {
                Ok(Some(bytes)) => Source::Present {
                    canon: observed.canonical.clone(),
                    bytes,
                },
                Ok(None) => Source::Unreadable("has no source bytes".into()),
                Err(error) => Source::Unreadable(error.to_string()),
            },
            _ => Source::Unreadable("is not a regular source file".into()),
        }
    }

    fn read(
        &self,
        rel: &Path,
        observed: &ObservedPath,
        max: usize,
        probe: Option<usize>,
    ) -> Result<Option<Arc<[u8]>>, DevError> {
        if observed.file.borrow().failed_repair {
            return Err(DevError::io_at(
                "cannot read",
                &self.root.join(rel),
                input_changed(),
            ));
        }
        let too_large = || {
            let prefix = if probe.is_some() {
                "textlint scan"
            } else {
                "convention scan"
            };
            DevError::Refused(format!(
                "{prefix} incomplete: {} exceeds its {max}-byte read budget",
                output::path(rel)
            ))
        };
        let binary = |bytes: &[u8]| probe.is_some_and(|n| bytes[..bytes.len().min(n)].contains(&0));
        let cached = observed.file.borrow().bytes.clone();
        if let Some(bytes) = cached {
            if binary(&bytes) {
                return Ok(None);
            }
            return if bytes.len() <= max {
                Ok(Some(bytes))
            } else {
                Err(too_large())
            };
        }
        if observed.kind == FileKind::Null {
            return Ok(Some(Arc::from([])));
        }
        let mut input = self.open(rel, observed)?;
        let io_error = |error| DevError::io_at("cannot read", &self.root.join(rel), error);
        let mut bytes = Vec::new();
        if let Some(probe) = probe {
            (&mut input)
                .take(probe as u64)
                .read_to_end(&mut bytes)
                .map_err(io_error)?;
            if binary(&bytes) {
                observed.check(&input).map_err(io_error)?;
                return Ok(None);
            }
        }
        if bytes.len() <= max {
            (&mut input)
                .take((max - bytes.len()) as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(io_error)?;
        }
        observed.check(&input).map_err(io_error)?;
        if bytes.len() > max {
            return Err(too_large());
        }
        self.remember(observed, bytes).map(Some).map_err(io_error)
    }

    fn open(&self, rel: &Path, observed: &ObservedPath) -> Result<File, DevError> {
        let read = || {
            let Some((file, meta)) =
                fs_probe::open_regular(&observed.canonical, LeafSymlinks::Reject)?
            else {
                return Err(io::Error::other("input is not a regular file"));
            };
            if Stamp::from(&meta) != observed.file.borrow().stamp
                || opened_path(&file)? != observed.canonical
            {
                return Err(input_changed());
            }
            Ok(file)
        };
        read().map_err(|error| DevError::io_at("cannot read", &self.root.join(rel), error))
    }

    /// Keep the first bytes while there is room. Beyond the budget retain
    /// their digest, and verify any reread against the same input observation.
    fn remember(&self, observed: &ObservedPath, bytes: Vec<u8>) -> io::Result<Arc<[u8]>> {
        let digest = xxhash_rust::xxh3::xxh3_128(&bytes);
        let mut file = observed.file.borrow_mut();
        if file.digest.is_some_and(|first| first != digest) {
            return Err(input_changed());
        }
        if let Some(cached) = &file.bytes {
            return Ok(Arc::clone(cached));
        }
        file.digest = Some(digest);
        let bytes: Arc<[u8]> = Arc::from(bytes);
        let retained = self.cached_bytes.get() + bytes.len();
        if retained <= MAX_CACHED_BYTES {
            self.cached_bytes.set(retained);
            file.bytes = Some(Arc::clone(&bytes));
        }
        Ok(bytes)
    }

    /// Whether an interrupted repair of `rel` still waits to be recovered, so
    /// its bytes are not the project's. Reads only.
    pub(crate) fn owes_recovery(&self, rel: &Path) -> Result<bool, DevError> {
        let Some((stored, _)) = self.inspect(rel)? else {
            return Ok(false);
        };
        repair::owes_recovery(&stored)
            .map_err(|e| DevError::io_at("cannot inspect repair", &self.root.join(rel), e))
    }

    /// Why the bytes of `rel` are no version of the project's file, when an
    /// interrupted repair left them so. Narrower than [`Self::owes_recovery`]:
    /// a finished repair that only owes its backup's removal is fine to judge.
    pub(crate) fn unfinished_repair(&self, rel: &Path) -> Result<Option<io::Error>, DevError> {
        let Some(observed) = self.observe(rel)? else {
            return Ok(None);
        };
        if observed.kind != FileKind::Regular {
            return Ok(None);
        }
        let stamp = observed.file.borrow().stamp;
        repair::unfinished(&observed.canonical, stamp)
            .map_err(|e| DevError::io_at("cannot inspect repair", &self.root.join(rel), e))
    }

    pub(crate) fn read_for_edit(&self, rel: &Path) -> Result<Option<EditSource>, DevError> {
        if let Some((stored, _)) = self.inspect(rel)? {
            repair::recover(&stored)
                .map_err(|e| DevError::io_at("cannot recover repair", &self.root.join(rel), e))?;
        }
        let Some(observed) = self.observe(rel)? else {
            return Ok(None);
        };
        if observed.kind == FileKind::Null {
            return Ok(None);
        }
        let mut file = self.open(rel, &observed)?;
        let error = |e| DevError::io_at("cannot read for repair", &self.root.join(rel), e);
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(error)?;
        observed.check(&file).map_err(error)?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(error(io::Error::other(
                "input exceeds the convention read budget",
            )));
        }
        let bytes = self.remember(&observed, bytes).map_err(error)?;
        let stamp = observed.file.borrow().stamp;
        Ok(Some(EditSource {
            observed,
            file,
            stamp,
            bytes,
        }))
    }

    pub(crate) fn write_edit(
        &self,
        rel: &Path,
        source: EditSource,
        bytes: Vec<u8>,
    ) -> Result<(), DevError> {
        self.write_with(rel, source, bytes, |target, output| {
            target.write_all(output)
        })
    }

    fn write_with(
        &self,
        rel: &Path,
        source: EditSource,
        bytes: Vec<u8>,
        write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> Result<(), DevError> {
        let error = |e| DevError::io_at("cannot rewrite", &self.root.join(rel), e);
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| error(io::Error::new(io::ErrorKind::InvalidData, e)))?;
        let _fence = crate::tree_policy::begin_repair(
            &self.console,
            (source.stamp.dev, source.stamp.ino),
            &source.bytes,
            text,
        )?;
        let repaired = self.repair(rel, &source, &bytes, write);
        // One source allows one write, whether or not it succeeded.
        let EditSource { observed, .. } = source;
        let stamp = repaired.map_err(|e| {
            observed.file.borrow_mut().failed_repair = true;
            error(e)
        })?;
        {
            let mut file = observed.file.borrow_mut();
            file.stamp = stamp;
            file.digest = None;
        }
        self.remember(&observed, bytes).map_err(error)?;
        Ok(())
    }
}

impl ObservedPath {
    fn check(&self, file: &File) -> io::Result<()> {
        let observed = self.file.borrow();
        if !observed.failed_repair && Stamp::from(&file.metadata()?) == observed.stamp {
            Ok(())
        } else {
            Err(input_changed())
        }
    }
}

/// Git's list of the project's files, as it would be without the tree
/// policy's edits: no sidecars, and every edited file under its own name.
fn inventory(console: &ConsoleSession, root: &Path, view: &View) -> Result<Vec<PathBuf>, DevError> {
    let listed = crate::git::visible_paths(console, root)?;
    if view.is_plain() {
        return Ok(listed);
    }
    // Git lists a tracked name whether or not the file is there. Moving an
    // untracked one leaves its sidecar listed, or nothing.
    let mut lost = Vec::new();
    for edit in view.edits()? {
        let (live, aside) = edit.names();
        let (Ok(live), Ok(aside)) = (live.strip_prefix(root), aside.strip_prefix(root)) else {
            continue;
        };
        if !listed.iter().any(|rel| rel == live)
            && !crate::git::is_ignored(console, root, live, crate::git::ReadDeadline::Standard)?
        {
            lost.push((live.to_owned(), aside.to_owned()));
        }
    }
    let mut files = Vec::with_capacity(listed.len() + lost.len());
    for rel in listed {
        let path = root.join(&rel);
        if let Some(at) = lost.iter().position(|(_, aside)| *aside == rel) {
            files.push(lost.swap_remove(at).0);
        } else if !view
            .hides(&path)
            .map_err(|e| DevError::io_at("cannot resolve", &path, e))?
        {
            files.push(rel);
        }
    }
    // Git lists untracked files first. Where among them is lost with the
    // sidecar's own entry. The order decides which finding prints first and
    // which file is repaired first, never what is scanned.
    files.splice(0..0, lost.into_iter().map(|(live, _)| live));
    Ok(files)
}

fn opened_path(file: &File) -> io::Result<PathBuf> {
    fs::read_link(format!("/proc/thread-self/fd/{}", file.as_raw_fd()))
}

fn input_changed() -> io::Error {
    io::Error::other("convention input changed after it was observed")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn script_inputs_must_hold_a_whole_version() {
        let console = &ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "scope", "script_inputs");
        let path = root.join("input.md");
        let observe = || TreeSnapshot::load(console, &root).unwrap().observe_all();
        fs::write(&path, "\u{2014} text").unwrap();
        crate::scope::leave_unfinished(&path, b"- text", 1);
        let error = observe().unwrap_err().to_string();
        assert!(
            error.contains("input.md") && error.contains("cut short"),
            "{error}"
        );
        std::os::unix::fs::symlink("bad", root.join("bad")).unwrap();
        let locked = || {
            TreeSnapshot::load(console, &root)
                .unwrap()
                .check_script_inputs(false)
        };
        assert!(locked().unwrap_err().to_string().contains("input.md"));
        fs::write(&path, "- text").unwrap();
        locked().unwrap();
        assert!(observe().is_err());
    }

    #[test]
    fn full_cache_checks_uncached_rereads_against_the_first_observation() {
        let console = &ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "scope", "full_content_cache");
        let rel = Path::new("guide.md");
        fs::write(root.join(rel), b"first").unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();

        // Exercise the fallback without allocating 128 MiB of fixture data.
        tree.cached_bytes.set(MAX_CACHED_BYTES);
        let first = tree.read_file(rel).unwrap().unwrap();
        let second = tree.read_file(rel).unwrap().unwrap();
        assert_eq!(first, second);
        assert!(!Arc::ptr_eq(&first, &second));

        fs::write(root.join(rel), b"changed").unwrap();
        assert!(tree.read_file(rel).is_err());
    }
}
