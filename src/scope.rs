//! Working-tree scope for `brokkr check`.
//!
//! - `unstaged_files` is the working tree against the index, plus untracked
//!   files.
//! - `dirt` classifies the tree (`Unknown`, `Clean`, `ProseOnly`, `Code`)
//!   for the markdown-only shortcut, through `git::TreeState` and the shared
//!   extension policy in `globs`.
//! - `prioritize` puts a phase's errors in files with unstaged changes
//!   first. Every error is shown: there is no cap and no flag to raise one.
//! - `TreeSnapshot` is one check run's file list, status and cached bytes,
//!   shared by the convention scanners. Its byte cache is keyed by canonical
//!   file identity, so a symlink and a spelling with `..` can share one
//!   byte observation. `presence` observes whether a listed path still
//!   exists, since git keeps listing an unstaged deletion.

use crate::output::ConsoleSession;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::DevError;

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
pub(crate) fn test_git_tree(console: &ConsoleSession, module: &str, name: &str) -> PathBuf {
    let root = crate::test_scratch::scratch(module, name);
    let status = crate::output::child::command_status(
        console,
        crate::process::spawn::ChildPolicy::plain_command("git")
            .args(["init", "--quiet", "--template="])
            .current_dir(&root),
    )
    .expect("git is available");
    assert!(status.success(), "git init failed in {}", root.display());
    root
}

/// Files with unstaged changes: modified in the working tree relative to the
/// index, plus untracked files git does not ignore (a new file is unstaged
/// too). Paths are relative to `project_root`, the directory cargo and the
/// scanners report paths against.
///
/// Staged and committed changes do not count: the priority is the edit in
/// progress, and a file staged for commit is one the author has already
/// signed off on.
///
/// `None` when git cannot be asked (not a repository); callers then treat
/// every error as a candidate.
pub fn unstaged_files(console: &ConsoleSession, project_root: &Path) -> Option<HashSet<PathBuf>> {
    match crate::git::TreeState::read_unstaged(console, project_root) {
        Ok(paths) => Some(paths),
        Err(error) => {
            log_status_failure(
                console,
                "cannot prioritize working tree diagnostics for",
                project_root,
                &error,
            );
            None
        }
    }
}

fn log_status_failure(console: &ConsoleSession, action: &str, root: &Path, error: &DevError) {
    if !matches!(error, DevError::Interrupted) {
        console.detail(&format!("{action} {}: {error}", crate::output::path(root)));
    }
}

/// What kind of work is uncommitted in the working tree.
///
/// Drives `check`'s prose-only shortcut: editing documentation cannot break a
/// build, so a tree whose only uncommitted change is markdown does not need the
/// clippy and test phases to prove it still compiles - the last full run
/// already did, on the same code.
///
/// Markdown a Rust source compiles in (`include_str!`'d `man` pages, a
/// `#![doc = include_str!("README.md")]` crate's doctests) still counts as
/// prose here. That is deliberate, not a bug: markdown is never dirt, the
/// cost of a missed doctest or rustdoc break is one later full run, and
/// `--force-rust` asks for the build when a docs edit warrants it. A scan of
/// every source for `include_str!` targets was tried and reverted. The
/// case-insensitive markdown extensions come from the same table gremlins
/// scans, so prose-only changes still receive the text safety scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dirt {
    /// Not a git repo, or git could not be asked. Never shortens a run: the
    /// shortcut is an inference from evidence, and there is none here.
    Unknown,
    /// Nothing uncommitted. A full run - a clean tree is exactly the state a
    /// complete check is *for*, and shortening it would make the common
    /// pre-commit invocation prove nothing.
    Clean,
    /// Every uncommitted path is markdown.
    ProseOnly,
    /// At least one uncommitted path is not markdown.
    Code,
}

/// Classify the working tree. Staged, unstaged and untracked-not-ignored paths
/// all count: what matters is whether anything not yet committed could change
/// how the code builds, and an untracked `.rs` file certainly can.
pub fn dirt(console: &ConsoleSession, project_root: &Path) -> Dirt {
    match crate::git::TreeState::read_for_check(console, project_root) {
        Ok(state) => state.for_check(),
        Err(error) => {
            log_status_failure(
                console,
                "cannot classify working tree for",
                project_root,
                &error,
            );
            Dirt::Unknown
        }
    }
}

/// One check invocation's view of the working tree. Git paths are enumerated
/// once, status supplies both dirt and diagnostic priority, and file bytes are
/// cached on first read so every convention scanner judges the same contents.
pub(crate) struct TreeSnapshot {
    root: PathBuf,
    files: Vec<PathBuf>,
    contents: Mutex<HashMap<PathBuf, Option<Arc<[u8]>>>>,
    unstaged: Option<HashSet<PathBuf>>,
}

/// Bytes read for repair and the opened target they came from. Keeping the
/// descriptor open prevents the inode from being reused before the write.
pub(crate) struct EditSource {
    key: PathBuf,
    file: File,
    pub(crate) bytes: Arc<[u8]>,
}

impl TreeSnapshot {
    pub(crate) fn load(
        console: &ConsoleSession,
        project_root: &Path,
    ) -> Result<Self, crate::error::DevError> {
        let files = crate::gremlins::tracked_files(console, project_root)?;
        let unstaged = match crate::git::TreeState::read_unstaged(console, project_root) {
            Ok(paths) => Some(paths),
            Err(crate::error::DevError::Interrupted) => {
                return Err(crate::error::DevError::Interrupted);
            }
            Err(error) => {
                log_status_failure(
                    console,
                    "cannot prioritize working tree diagnostics for",
                    project_root,
                    &error,
                );
                None
            }
        };
        Ok(Self {
            root: project_root.to_path_buf(),
            files,
            contents: Mutex::new(HashMap::new()),
            unstaged,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn files(&self) -> &[PathBuf] {
        &self.files
    }

    pub(crate) fn unstaged_files(&self) -> Option<&HashSet<PathBuf>> {
        self.unstaged.as_ref()
    }

    /// Whether `rel` exists on disk now, observed through its metadata
    /// (following a symlink, so a dangling one is absent, as `read_file`
    /// treats it). Git keeps listing an unstaged deletion, so the inventory
    /// alone cannot say that a selector still selects something. Only
    /// `NotFound` is absence; any other metadata failure is an error, since
    /// an unknown presence is not evidence of a live selector. An observation,
    /// not a lock: the file can still go before a scanner reads it. Uncached.
    pub(crate) fn presence(&self, rel: &Path) -> Result<bool, crate::error::DevError> {
        let path = self.root.join(rel);
        match std::fs::metadata(&path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(DevError::io_at("cannot check the presence of", &path, error)),
        }
    }

    /// The cache key for `rel` (relative to the root, or absolute): the
    /// file's canonical identity, so `a/../b.rs`, a symlinked spelling and the
    /// git spelling of one file share one entry - every reader of this
    /// snapshot sees the same bytes. A path that cannot be canonicalized
    /// (deleted, say) keys by its joined spelling.
    fn key(&self, rel: &Path) -> PathBuf {
        let joined = self.root.join(rel);
        std::fs::canonicalize(&joined).unwrap_or(joined)
    }

    /// Read one path from this snapshot, relative to its root or absolute.
    /// `None` means git listed a file that has since been deleted; every other
    /// read failure is returned. Both the bytes and a missing-file result are
    /// cached, by file identity, so scanners share one read.
    pub(crate) fn read_file(
        &self,
        rel: &Path,
    ) -> Result<Option<Arc<[u8]>>, crate::error::DevError> {
        self.read_selected_file(rel, None)
    }

    /// Read selected text up to a byte limit, passing over a binary prefix.
    /// Callers using the general snapshot read can still read binary files.
    pub(crate) fn read_bounded_text(
        &self,
        rel: &Path,
        max: usize,
        binary_probe: usize,
    ) -> Result<Option<Arc<[u8]>>, DevError> {
        self.read_selected_file(rel, Some((max, binary_probe)))
    }

    fn read_selected_file(
        &self,
        rel: &Path,
        limit: Option<(usize, usize)>,
    ) -> Result<Option<Arc<[u8]>>, DevError> {
        let too_large = |max| {
            DevError::Refused(format!(
                "textlint scan incomplete: {} exceeds its {max}-byte read budget",
                crate::output::path(rel),
            ))
        };
        let binary = |bytes: &[u8], probe: usize| bytes[..bytes.len().min(probe)].contains(&0);
        let key = self.key(rel);
        let mut contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = contents.get(&key) {
            if let (Some(bytes), Some((max, probe))) = (cached, limit) {
                if binary(bytes, probe) {
                    return Ok(None);
                }
                if bytes.len() > max {
                    return Err(too_large(max));
                }
            }
            return Ok(cached.clone());
        }
        let read = || -> io::Result<Option<Vec<u8>>> {
            let mut file =
                crate::fs_probe::open_text_input(&key, crate::fs_probe::LeafSymlinks::Follow)?;
            let mut bytes = Vec::new();
            if let Some((max, probe)) = limit {
                (&mut file).take(probe as u64).read_to_end(&mut bytes)?;
                if binary(&bytes, probe) {
                    return Ok(None);
                }
                if let Some(rest) = max.checked_sub(bytes.len()) {
                    file.take(rest as u64 + 1).read_to_end(&mut bytes)?;
                }
            } else {
                file.read_to_end(&mut bytes)?;
            }
            Ok(Some(bytes))
        };
        let bytes = match read() {
            Ok(Some(bytes)) => {
                if let Some((max, _)) = limit
                    && bytes.len() > max
                {
                    return Err(too_large(max));
                }
                Some(Arc::from(bytes))
            }
            Ok(None) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(DevError::io_at("cannot read", &self.root.join(rel), error));
            }
        };
        contents.insert(key, bytes.clone());
        Ok(bytes)
    }

    /// Read a resolved Rust source without looking up its original spelling
    /// again. Cache the same bytes other convention gates use.
    pub(crate) fn read_resolved_source(&self, key: &Path, max: usize) -> Result<Arc<[u8]>, String> {
        let mut contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = contents.get(key) {
            return match cached {
                Some(bytes) if bytes.len() <= max => Ok(Arc::clone(bytes)),
                Some(_) => Err("exceeds the source byte limit".into()),
                None => Err("disappeared before it could be read".into()),
            };
        }
        let input = crate::fs_probe::open_regular(key, crate::fs_probe::LeafSymlinks::Reject)
            .map_err(|error| format!("cannot be read: {error}"))?;
        let Some((file, _)) = input else {
            return Err("is not a regular source file".into());
        };
        use std::os::fd::AsRawFd as _;
        let opened = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(|error| format!("cannot locate the opened source: {error}"))?;
        if opened != key {
            return Err("resolved source changed while opening it".into());
        }
        let mut bytes = Vec::new();
        file.take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("cannot be read: {error}"))?;
        if bytes.len() > max {
            return Err("exceeds the source byte limit".into());
        }
        let bytes: Arc<[u8]> = Arc::from(bytes);
        contents.insert(key.to_owned(), Some(Arc::clone(&bytes)));
        Ok(bytes)
    }

    /// Read an edit source through the selected path, following stable links.
    /// Cache the bytes for the scan that follows, even when no edit is needed.
    pub(crate) fn read_for_edit(&self, rel: &Path) -> Result<Option<EditSource>, DevError> {
        let read = || -> io::Result<EditSource> {
            let key = std::fs::canonicalize(self.root.join(rel))?;
            let mut file =
                crate::fs_probe::open_text_input(&key, crate::fs_probe::LeafSymlinks::Reject)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(EditSource {
                key,
                file,
                bytes: Arc::from(bytes),
            })
        };
        match read() {
            Ok(source) => {
                let mut contents = self
                    .contents
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                contents.insert(source.key.clone(), Some(Arc::clone(&source.bytes)));
                Ok(Some(source))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DevError::io_at("cannot read", &self.root.join(rel), error)),
        }
    }

    pub(crate) fn write_edit(
        &self,
        rel: &Path,
        source: EditSource,
        bytes: Vec<u8>,
    ) -> Result<(), DevError> {
        let mut contents = self
            .contents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self.write_edit_target(rel, &source, &bytes) {
            Ok(()) => {
                contents.insert(source.key, Some(Arc::from(bytes)));
                Ok(())
            }
            Err(error) => {
                // A failed write can still change the file. Refresh it on
                // the next read instead of returning stale cached bytes.
                contents.remove(&source.key);
                Err(DevError::io_at("cannot rewrite", &self.root.join(rel), error))
            }
        }
    }

    fn write_edit_target(&self, rel: &Path, source: &EditSource, bytes: &[u8]) -> io::Result<()> {
        let changed = || io::Error::other("target changed after the read");
        if std::fs::canonicalize(self.root.join(rel))? != source.key {
            return Err(changed());
        }
        let original = source.file.metadata()?;
        // The path can be swapped for a FIFO before open.
        let mut target = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&source.key)?;
        let opened = target.metadata()?;
        if (original.dev(), original.ino()) != (opened.dev(), opened.ino()) {
            return Err(changed());
        }
        // In-place writes preserve hard links and work for a writable target
        // in a directory where the caller cannot create a sibling temp file.
        if original.is_file() {
            target.set_len(0)?;
        }
        target.write_all(bytes)?;
        Ok(())
    }
}

/// Classify the bytes of `git status --porcelain=v1 -z`. Split out so the
/// record format - including the second path a rename record carries - is
/// testable without a repository.
#[cfg(test)]
fn classify_status(stdout: &[u8]) -> Dirt {
    parse_status(stdout).0
}

#[cfg(test)]
fn parse_status(stdout: &[u8]) -> (Dirt, Option<HashSet<PathBuf>>) {
    crate::git::TreeState::check_status(stdout)
}

/// Order a diagnostic list for display.
///
/// Items whose path is in `unstaged` come first - an error in the file being
/// edited is the one to fix first - then every other item; each group keeps
/// its input order. `unstaged = None` (no git) leaves the order unchanged.
/// Nothing is ever dropped.
pub fn prioritize<T, F>(items: Vec<T>, get_path: F, unstaged: Option<&HashSet<PathBuf>>) -> Vec<T>
where
    F: Fn(&T) -> &Path,
{
    let (in_unstaged, elsewhere): (Vec<T>, Vec<T>) = match unstaged {
        Some(set) => items
            .into_iter()
            .partition(|item| set.contains(get_path(item))),
        None => (Vec::new(), items),
    };
    in_unstaged.into_iter().chain(elsewhere).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn item(path: &str) -> (PathBuf, &str) {
        (p(path), path)
    }

    fn shown<'a>(ordered: &[(PathBuf, &'a str)]) -> Vec<&'a str> {
        ordered.iter().map(|t| t.1).collect()
    }

    /// The rule: an error in the file being edited comes first, the rest
    /// follow, and none of them is dropped.
    #[test]
    fn unstaged_errors_come_first() {
        let unstaged: HashSet<PathBuf> = ["b", "d"].iter().map(|s| p(s)).collect();
        let items = vec![item("a"), item("b"), item("c"), item("d"), item("e")];
        let ordered = prioritize(items, |t| t.0.as_path(), Some(&unstaged));
        assert_eq!(shown(&ordered), vec!["b", "d", "a", "c", "e"]);
    }

    /// An unstaged set that matches nothing leaves the input order alone.
    #[test]
    fn no_unstaged_match_keeps_the_input_order() {
        let unstaged: HashSet<PathBuf> = [p("z")].into_iter().collect();
        let items = vec![item("a"), item("b"), item("c"), item("d")];
        let ordered = prioritize(items, |t| t.0.as_path(), Some(&unstaged));
        assert_eq!(shown(&ordered), vec!["a", "b", "c", "d"]);
    }

    /// No git means no scope information, so the order is left untouched.
    #[test]
    fn no_git_keeps_the_input_order() {
        let items = vec![item("a"), item("b"), item("c")];
        let ordered = prioritize(items, |t| t.0.as_path(), None);
        assert_eq!(shown(&ordered), vec!["a", "b", "c"]);
    }

    #[test]
    fn empty_status_is_a_clean_tree() {
        assert_eq!(classify_status(b""), Dirt::Clean);
    }

    #[test]
    fn markdown_only_changes_are_prose() {
        let status = b" M docs/guide.md\0?? notes/todo.MARKDOWN\0A  README.MD\0";
        assert_eq!(classify_status(status), Dirt::ProseOnly);
    }

    #[test]
    fn status_snapshot_prioritizes_worktree_and_untracked_paths_only() {
        let status = b" M src/edit.rs\0M  src/staged.rs\0?? notes/new.md\0";
        let (dirt, unstaged) = parse_status(status);
        assert_eq!(dirt, Dirt::Code);
        assert_eq!(
            unstaged.unwrap(),
            [p("src/edit.rs"), p("notes/new.md")].into_iter().collect()
        );
    }

    #[test]
    fn inventory_and_priority_use_native_paths_relative_to_the_scan_root() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::ffi::OsStrExt as _;

        let root = test_git_tree(console, "scope", "nested_native_inventory");
        crate::git::run(
            console,
            &root,
            "config",
            ["config", "core.excludesFile", "/dev/null"],
        )
        .expect("isolate git ignores");
        let code = root.join("outside.rs");
        std::fs::write(&code, b"outside the scan root").unwrap();
        let nested = root.join("scan\nroot");
        std::fs::create_dir(&nested).unwrap();
        let raw = Path::new(std::ffi::OsStr::from_bytes(b"guide-\xff.MARKDOWN"));
        std::fs::write(nested.join(raw), b"native name").unwrap();
        std::fs::write(nested.join("ordinary.md"), b"ordinary name").unwrap();

        let tree = TreeSnapshot::load(console, &nested).unwrap();
        let expected: HashSet<PathBuf> = [raw.to_owned(), p("ordinary.md")].into_iter().collect();
        assert_eq!(
            tree.files().iter().cloned().collect::<HashSet<_>>(),
            expected
        );
        assert_eq!(tree.unstaged_files(), Some(&expected));
        assert_eq!(
            tree.read_file(raw).unwrap().unwrap().as_ref(),
            b"native name"
        );
        assert_eq!(dirt(console, &nested), Dirt::Code);
        std::fs::remove_file(code).unwrap();
        assert_eq!(dirt(console, &nested), Dirt::ProseOnly);
    }

    #[test]
    fn snapshot_reuses_file_bytes_and_updates_them_after_a_write() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "tree_snapshot");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "before").unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();

        let first = tree.read_file(Path::new("src/lib.rs")).unwrap().unwrap();
        std::fs::write(root.join("src/lib.rs"), "external change").unwrap();
        let repeated = tree.read_file(Path::new("src/lib.rs")).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &repeated));
        assert_eq!(repeated.as_ref(), b"before");

        let rel = Path::new("src/lib.rs");
        let source = tree.read_for_edit(rel).unwrap().unwrap();
        assert_eq!(source.bytes.as_ref(), b"external change");
        tree.write_edit(rel, source, b"fixed".to_vec()).unwrap();
        let fixed = tree.read_file(Path::new("src/lib.rs")).unwrap().unwrap();
        assert_eq!(fixed.as_ref(), b"fixed");
    }

    #[test]
    fn repair_follows_a_stable_link_and_preserves_hard_links() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "stable_repair_link");
        let outside = crate::test_scratch::scratch("scope", "stable_repair_target");
        let target = outside.join("target");
        let alias = outside.join("alias");
        let selected = Path::new("selected.md");
        std::fs::write(&target, b"before").unwrap();
        std::fs::hard_link(&target, &alias).unwrap();
        std::os::unix::fs::symlink(&target, root.join(selected)).unwrap();

        let tree = TreeSnapshot::load(console, &root).unwrap();
        let source = tree.read_for_edit(selected).unwrap().unwrap();
        tree.write_edit(selected, source, b"fixed".to_vec())
            .unwrap();
        assert_eq!(std::fs::read_link(root.join(selected)).unwrap(), target);
        assert_eq!(std::fs::read(&alias).unwrap(), b"fixed");
        assert_eq!(tree.read_file(&target).unwrap().unwrap().as_ref(), b"fixed");
    }

    #[test]
    fn repair_refuses_to_write_through_a_retargeted_link() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "retargeted_repair_link");
        let selected = Path::new("selected.md");
        std::fs::write(root.join("original"), b"before").unwrap();
        std::fs::write(root.join("other"), b"other").unwrap();
        std::os::unix::fs::symlink("original", root.join(selected)).unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        let source = tree.read_for_edit(selected).unwrap().unwrap();

        std::fs::remove_file(root.join(selected)).unwrap();
        std::os::unix::fs::symlink("other", root.join(selected)).unwrap();
        assert!(
            tree.write_edit(selected, source, b"fixed".to_vec())
                .is_err()
        );
        assert_eq!(std::fs::read(root.join("original")).unwrap(), b"before");
        assert_eq!(std::fs::read(root.join("other")).unwrap(), b"other");
    }

    #[test]
    fn repair_refuses_a_replacement_at_the_same_canonical_path() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "replaced_repair_target");
        let selected = Path::new("selected.md");
        std::fs::write(root.join(selected), b"before").unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        let source = tree.read_for_edit(selected).unwrap().unwrap();

        std::fs::rename(root.join(selected), root.join("original")).unwrap();
        std::fs::write(root.join(selected), b"replacement").unwrap();
        assert!(
            tree.write_edit(selected, source, b"fixed".to_vec())
                .is_err()
        );
        assert_eq!(std::fs::read(root.join("original")).unwrap(), b"before");
        assert_eq!(std::fs::read(root.join(selected)).unwrap(), b"replacement");
    }

    #[test]
    fn one_code_file_is_enough_to_make_it_code() {
        let status = b" M docs/guide.md\0 M src/lib.rs\0";
        assert_eq!(classify_status(status), Dirt::Code);
    }

    /// A path with no extension (`Makefile`, `justfile`) is not prose.
    #[test]
    fn extensionless_paths_are_code() {
        assert_eq!(classify_status(b" M Makefile\0"), Dirt::Code);
    }

    /// A rename record carries a second path, and it counts: moving a note on
    /// top of a source file is not a documentation edit.
    #[test]
    fn a_rename_weighs_both_of_its_paths() {
        let renamed = b"R  docs/b.md\0docs/a.md\0";
        assert_eq!(classify_status(renamed), Dirt::ProseOnly);

        let out_of_prose = b"R  src/lib.rs\0notes.md\0";
        assert_eq!(classify_status(out_of_prose), Dirt::Code);

        let into_prose = b"R  docs/a.md\0src/lib.rs\0";
        assert_eq!(classify_status(into_prose), Dirt::Code);
    }

    /// An origin path that happens to look like a status record must be read
    /// as a path, not re-parsed - otherwise its first three bytes vanish.
    #[test]
    fn an_origin_path_is_not_reparsed_as_a_record() {
        // Re-parsing would strip "xy." and leave an extensionless "md".
        let status = b"R  docs/b.md\0xy.md\0";
        assert_eq!(classify_status(status), Dirt::ProseOnly);
    }
}
