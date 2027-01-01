//! Brokkr's isolated Cargo caches: allocation and removal by ownership.
//!
//! Sweep, unification, member-check, fixture-lint and bench-recipe caches
//! are whole Cargo target trees. They stay on Cargo's resolved target base,
//! the volume the user chose for builds, inside the [`CONTAINER`] directory
//! there, one dot-led leaf each (`crate::target_namespace` names them).
//!
//! A name proves nothing under a shared target root. Plain Cargo can produce
//! any directory name there: a custom profile names a direct child, and a
//! custom target spec reached through `RUST_TARGET_PATH` can name a nested
//! path such as `.brokkr-targets/.fixture-x`. So ownership is a positive
//! record: [`claim`] publishes each leaf complete with its [`MARKER`] by a
//! no-replace rename from a private staging directory, and refuses an
//! existing leaf without one rather than adopting it. [`sweep`] removes only
//! marked leaves and brokkr's own staging names.
//!
//! What the marker proves is who allocated a leaf, not who wrote into it
//! later: a build pointed inside a marked leaf by hand, or through a custom
//! target named after one, is deleted with it. Removal is guaranteed against
//! process interruption, not power loss; a lost marker leaves a named,
//! unremoved directory, never a wrong deletion. A bench shares a lock on
//! the container through store admission. Clean takes it exclusively and checks each
//! store before retirement, including across global lock boundaries. The
//! pathname handed to Cargo assumes its ancestors stay put while Cargo runs.
//!
//! Builds sweep abandoned leaves. Each claim renews the marker even on a
//! warm build, when nothing else in the leaf need change.
//! Cleanup also claims the container against launch reservations. The claim
//! covers retirement. The build store disposes of the private batch later.

use crate::output::ConsoleSession;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::error::DevError;
use crate::removal;

/// The directory under Cargo's target base holding every isolated cache.
pub(crate) const CONTAINER: &str = ".brokkr-targets";

use brokkr_build_store::ISOLATED_MARKER as MARKER;
const OWNER_PREFIX: &[u8] = b"brokkr isolated target v2\n";
const LEGACY_MARKER: &[u8] = b"brokkr isolated target v1\n";

/// Brokkr's private names in the container: a leaf being published, and a
/// leaf being removed. Neither is ever handed to Cargo.
const STAGING: &str = ".claim-";
const RETIRED: &str = ".retire-";

/// Cargo tags the target directories it creates; a leaf brokkr publishes
/// first would otherwise go untagged, since Cargo skips an existing one.
const CACHEDIR_TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by brokkr.\n\
# For information about cache directory tags see https://bford.info/cachedir/\n";

/// The cache path for `leaf` under Cargo's target base. Pure: planning,
/// grouping and artifact lookup derive the same path [`claim`] publishes.
pub(crate) fn path(base: &Path, leaf: &str) -> PathBuf {
    base.join(CONTAINER).join(leaf)
}

/// Make `dir` (built by [`path`]) a brokkr-owned cache Cargo may build in:
/// a leaf marked for this checkout is accepted, an absent one is published with its
/// marker, and anything else at that name is refused. Keep the returned
/// container lock through the build so clean cannot retire the new leaf
/// before it has a store.
pub(crate) fn claim(console: &ConsoleSession, dir: &Path, owner: &Path) -> Result<File, DevError> {
    let (base, leaf) = split(dir)?;
    std::fs::create_dir_all(base).map_err(|e| io_err("cannot create", base, &e))?;
    let base_fd = open_followed(base).map_err(|e| io_err("cannot open", base, &e))?;
    match mkdirat(&base_fd, OsStr::new(CONTAINER)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_err("cannot create", &base.join(CONTAINER), &e)),
    }
    let container_path = base.join(CONTAINER);
    let container = open_dir_at(&base_fd, OsStr::new(CONTAINER))
        .map_err(|e| not_ownable(&container_path, &e))?;
    container.lock_shared()?;
    // Twice: a concurrent publisher can win the rename, and its leaf is then
    // checked like any existing one.
    for _ in 0..2 {
        match open_dir_at(&container, leaf) {
            Ok(existing) => {
                return if let Some((Marker::Owned(root), file)) =
                    marker(&existing).map_err(|e| io_err("cannot read the marker of", dir, &e))?
                    && root == owner
                {
                    file.set_modified(SystemTime::now())?;
                    Ok(container)
                } else {
                    Err(DevError::Refused(format!(
                        "{} lacks a matching checkout marker. Inspect it and move it away \
                         if nothing else uses it",
                        crate::output::path(dir)
                    )))
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(not_ownable(dir, &e)),
        }
        if publish(console, &container, leaf, owner)
            .map_err(|e| io_err("cannot publish", dir, &e))?
        {
            return Ok(container);
        }
    }
    Err(DevError::Refused(format!(
        "{} kept appearing and disappearing while brokkr claimed it",
        crate::output::path(dir)
    )))
}

/// Stage a marked, tagged leaf and rename it in without replacing anything.
/// `Ok(false)` when something took the name first.
fn publish(
    console: &ConsoleSession,
    container: &File,
    leaf: &OsStr,
    owner: &Path,
) -> io::Result<bool> {
    let token = brokkr_lock::RunToken::try_mint()?;
    let staging = OsString::from(format!("{STAGING}{}", token.as_str()));
    mkdirat(container, &staging)?;
    let staged = (|| {
        let dir = open_dir_at(container, &staging)?;
        // Establish ownership before adding payload so clean can recover
        // even a stage interrupted during the tag write.
        let record = [OWNER_PREFIX, owner.as_os_str().as_bytes(), b"\0"].concat();
        create_file_at(&dir, OsStr::new(MARKER), &record)?;
        create_file_at(&dir, OsStr::new("CACHEDIR.TAG"), CACHEDIR_TAG)?;
        rename(container, &staging, leaf)
    })();
    match staged {
        Ok(()) => Ok(true),
        Err(e) => {
            let lost = matches!(e.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY));
            // Clean keeps a nonempty stage if the marker write failed midway.
            if let Err(cleanup) = std::fs::remove_dir_all(fd_path(container).join(&staging)) {
                console.warn(&format!(
                    "could not remove isolated-target staging {}: {cleanup}",
                    crate::output::path(Path::new(&staging))
                ));
            }
            if lost { Ok(false) } else { Err(e) }
        }
    }
}

/// What [`sweep`] did.
#[derive(Default)]
pub(crate) struct Swept {
    pub(crate) removed: usize,
    pub(crate) preview: Vec<(PathBuf, Option<u64>)>,
    pub(crate) other: Vec<(PathBuf, PathBuf)>,
    pub(crate) blocked: Option<String>,
    /// Entries left in place, each with why.
    pub(crate) kept: Vec<(PathBuf, &'static str)>,
    /// Removals or listings that failed; a leaf whose payload could not all
    /// be removed keeps its marker, so the next clean resumes it.
    pub(crate) failures: Vec<String>,
}

/// Abandoned leaves go in every scope.
#[derive(Clone, Copy)]
pub(crate) enum Selection<'a> {
    Abandoned,
    Checkout(&'a Path),
    All,
}

impl Selection<'_> {
    fn includes(self, owner: &Path) -> bool {
        match self {
            Self::Abandoned => false,
            Self::Checkout(root) => owner == root,
            Self::All => true,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) selection: Selection<'a>,
    pub(crate) preview: bool,
}

pub(crate) fn sweep(console: &ConsoleSession, base: &Path, scope: Scope<'_>) -> Swept {
    let mut out = Swept::default();
    let container_path = base.join(CONTAINER);
    let container = match open_followed(base).and_then(|fd| open_dir_at(&fd, OsStr::new(CONTAINER)))
    {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return out,
        Err(e) if is_not_dir(&e) => {
            out.kept.push((container_path, "not a real directory"));
            return out;
        }
        Err(e) => {
            out.failures.push(format!(
                "cannot open {}: {e}",
                crate::output::path(&container_path)
            ));
            return out;
        }
    };
    let guard = || {
        container.try_lock().map_err(io::Error::from)?;
        crate::reservations::Mutation::try_rename_guard(
            console,
            &container_path,
            &fd_path(&container).join("."),
        )
    };
    let _guard = match (!scope.preview).then(guard).transpose() {
        Ok(guard) => guard,
        Err(e) => {
            if crate::reservations::is_refusal(&e) {
                out.blocked = Some(e.to_string());
            } else {
                out.failures.push(format!(
                    "cannot claim {}: {e}",
                    crate::output::path(&container_path)
                ));
            }
            return out;
        }
    };
    let entries = match std::fs::read_dir(fd_path(&container)) {
        Ok(entries) => entries.collect::<Vec<_>>(),
        Err(e) => {
            out.failures.push(format!(
                "cannot list {}: {e}",
                crate::output::path(&container_path)
            ));
            return out;
        }
    };
    for entry in entries {
        // A stop lets the removal in hand finish and starts no other; the
        // caller sees the stop itself.
        if crate::shutdown::should_unwind() {
            break;
        }
        let name = match entry {
            Ok(entry) => entry.file_name(),
            Err(e) => {
                out.failures.push(format!(
                    "cannot list {}: {e}",
                    crate::output::path(&container_path)
                ));
                continue;
            }
        };
        let shown = container_path.join(&name);
        match visit(&container, &name, &shown, scope) {
            Ok(Action::Removed) => out.removed += 1,
            Ok(Action::Preview(size)) => out.preview.push((shown, size)),
            Ok(Action::Other(owner)) => out.other.push((shown, owner)),
            Ok(Action::Keep(why)) => out.kept.push((shown, why)),
            Err(e) => out.failures.push(format!(
                "cannot process {}: {e}",
                crate::output::path(&shown)
            )),
        }
    }
    out
}

enum Action {
    Removed,
    Preview(Option<u64>),
    Other(PathBuf),
    Keep(&'static str),
}

/// Decide on the pinned directory before retiring it or measuring it.
fn visit(container: &File, name: &OsStr, shown: &Path, scope: Scope<'_>) -> io::Result<Action> {
    let private = private_name(name);
    if !private && !crate::target_namespace::is_isolated_leaf(name) {
        return Ok(Action::Keep("not a name brokkr allocates"));
    }
    let child = match open_dir_at(container, name) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Action::Keep("gone meanwhile")),
        Err(e) if is_not_dir(&e) => return Ok(Action::Keep("not a real directory")),
        Err(e) => return Err(e),
    };
    match marker(&child)? {
        None if private && std::fs::read_dir(fd_path(&child))?.next().is_none() => {
            if !scope.preview {
                std::fs::remove_dir(fd_path(container).join(name))?;
                return Ok(Action::Removed);
            }
        }
        None => return Ok(Action::Keep("no ownership marker")),
        Some((Marker::Owned(owner), file)) if !private && !scope.selection.includes(&owner) => {
            const WEEK: Duration = Duration::from_secs(7 * 24 * 60 * 60);
            let expired = file
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age >= WEEK);
            if !expired && !matches!(owner.try_exists(), Ok(false)) {
                return Ok(Action::Other(owner));
            }
        }
        // Private stages cannot be in use under the exclusive container
        // lock. No recipe can claim an ownerless v1 leaf.
        Some(_) => {}
    }
    if scope.preview {
        return Ok(Action::Preview(removal::Inventory::size(
            &fd_path(container).join(name),
        )));
    }
    if let Err(error) = child.try_lock() {
        return match error {
            std::fs::TryLockError::WouldBlock => Ok(Action::Keep("busy")),
            std::fs::TryLockError::Error(error) => Err(error),
        };
    }
    let _gate =
        brokkr_build_store::idle_store(&fd_path(&child).join(brokkr_build_store::CONTAINER))?;
    let identity = id(&child)?;
    let retired = if name.as_bytes().starts_with(RETIRED.as_bytes()) {
        name.to_owned()
    } else {
        let token = brokkr_lock::RunToken::try_mint()?;
        let retired = OsString::from(format!("{RETIRED}{}", token.as_str()));
        rename(container, name, &retired)?;
        retired
    };
    // A leaf already retired skipped the rename, which a mount refuses, so
    // this open refuses one before the payload is touched.
    let leaf = removal::open_dir(container, &retired)?;
    if id(&leaf)? != identity {
        // Something replaced the name between the check and the rename.
        if retired != name {
            rename(container, &retired, name).map_err(|e| {
                io::Error::other(format!(
                    "it was replaced during clean and left at {}: {e}",
                    crate::output::path(Path::new(&retired))
                ))
            })?;
        }
        return Ok(Action::Keep("replaced during clean"));
    }
    crate::build_store::retire_isolated(shown.with_file_name(retired), identity);
    Ok(Action::Removed)
}

fn private_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        [STAGING, RETIRED].iter().any(|prefix| {
            name.strip_prefix(prefix)
                .and_then(brokkr_lock::RunToken::parse)
                .is_some()
        })
    })
}

/// Reopen only the batch we queued, even if a parent was replaced.
pub(crate) fn dispose(path: &Path, identity: (u64, u64)) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other("missing isolated batch name"));
    };
    let container = File::open(parent)?;
    let leaf = match removal::open_dir(&container, name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if id(&leaf)? != identity || marker(&leaf)?.is_none() {
        return Ok(());
    }
    let root = std::fs::read_link(fd_path(&leaf))?;
    let mounts = std::fs::read("/proc/self/mountinfo")?;
    if crate::host::storage::mountinfo::entries(&mounts).any(|mount| mount.point.starts_with(&root))
    {
        return Err(io::Error::other("mount inside isolated target"));
    }
    brokkr_build_store::dispose_marked(&fd_path(&container).join(name), &leaf)
        .map_err(io::Error::other)
}

#[derive(Debug, PartialEq)]
enum Marker {
    Legacy,
    Owned(PathBuf),
}

/// A trailing NUL distinguishes a complete native path from an interrupted write.
fn marker(leaf: &File) -> io::Result<Option<(Marker, File)>> {
    let marker = fd_path(leaf).join(MARKER);
    let Some((file, _)) =
        (match crate::fs_probe::open_regular(&marker, crate::fs_probe::LeafSymlinks::Reject) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        })
    else {
        return Ok(None);
    };
    let limit = OWNER_PREFIX.len() + libc::PATH_MAX as usize;
    let mut bytes = Vec::new();
    (&file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes == LEGACY_MARKER {
        return Ok(Some((Marker::Legacy, file)));
    }
    let owner = bytes
        .strip_prefix(OWNER_PREFIX)
        .and_then(|path| path.strip_suffix(&[0]))
        .filter(|path| bytes.len() <= limit && path.starts_with(b"/") && !path.contains(&0));
    Ok(owner.map(|path| (Marker::Owned(PathBuf::from(OsStr::from_bytes(path))), file)))
}

fn split(dir: &Path) -> Result<(&Path, &OsStr), DevError> {
    let leaf = dir
        .file_name()
        .filter(|l| crate::target_namespace::is_isolated_leaf(l));
    let container = dir
        .parent()
        .filter(|c| c.file_name() == Some(OsStr::new(CONTAINER)));
    match (container.and_then(Path::parent), leaf) {
        (Some(base), Some(leaf)) => Ok((base, leaf)),
        _ => Err(DevError::Internal(format!(
            "{} is not an isolated target path",
            crate::output::path(dir)
        ))),
    }
}

fn io_err(what: &str, path: &Path, e: &io::Error) -> DevError {
    DevError::Io(io::Error::new(
        e.kind(),
        format!("{what} {}: {e}", crate::output::path(path)),
    ))
}

fn not_ownable(path: &Path, e: &io::Error) -> DevError {
    if is_not_dir(e) {
        DevError::Refused(format!(
            "{} is a link or a file, not a directory brokkr can own; move it away",
            crate::output::path(path)
        ))
    } else {
        io_err("cannot open", path, e)
    }
}

fn is_not_dir(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
}

fn id(file: &File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

/// A path that resolves to the pinned directory itself.
fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Cargo's base can follow links, but every entry below it must be real.
fn open_followed(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
}

fn open_dir_at(parent: &File, name: &OsStr) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(fd_path(parent).join(name))
}

fn mkdirat(parent: &File, name: &OsStr) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(fd_path(parent).join(name))
}

fn create_file_at(parent: &File, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(fd_path(parent).join(name))?
        .write_all(bytes)
}

fn rename(parent: &File, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let dir = fd_path(parent);
    crate::cargo_config_strip::transaction::rename_noreplace(&dir.join(from), &dir.join(to))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ALL: Scope<'static> = Scope {
        selection: Selection::All,
        preview: false,
    };

    fn leaf(base: &Path, name: &str) -> PathBuf {
        path(base, name)
    }

    #[test]
    fn a_claimed_leaf_is_marked_tagged_and_reclaimable() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "claim");
        let dir = leaf(&base, ".unify-package");
        claim(console, &dir, &base).unwrap();
        claim(console, &dir, &base).unwrap();
        assert!(matches!(
            claim(console, &dir, &base.join("other")),
            Err(DevError::Refused(_))
        ));
        assert_eq!(
            marker(&File::open(&dir).unwrap())
                .unwrap()
                .map(|(marker, _)| marker),
            Some(Marker::Owned(base.clone()))
        );
        assert!(dir.join("CACHEDIR.TAG").is_file());
        std::fs::create_dir_all(dir.join("debug/deps")).unwrap();
        std::fs::write(dir.join("debug/deps/x"), b"x").unwrap();
        let swept = sweep(console, &base, ALL);
        assert_eq!(swept.removed, 1);
        assert!(swept.kept.is_empty() && swept.failures.is_empty());
        assert!(!dir.exists());
    }

    #[test]
    fn reusing_a_recipe_renews_its_marker() {
        let console = &ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "renew");
        let dir = leaf(&base, ".fixture-recipe");
        claim(console, &dir, &base).unwrap();
        File::open(dir.join(MARKER))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        claim(console, &dir, &base).unwrap();
        let swept = sweep(
            console,
            &base,
            Scope {
                selection: Selection::Abandoned,
                preview: false,
            },
        );
        assert_eq!(swept.other, [(dir, base)]);
    }

    #[test]
    fn a_claim_and_then_the_leaf_store_protect_a_cache_without_a_base_store() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "busy");
        let dir = leaf(&base, ".unify-package");
        let claim = claim(console, &dir, &base).unwrap();
        assert_eq!(sweep(console, &base, ALL).failures.len(), 1);
        assert!(dir.is_dir());
        let store = brokkr_build_store::Store::open(&dir, &base.metadata().unwrap()).unwrap();
        drop(claim);
        let swept = sweep(console, &base, ALL);
        assert_eq!(swept.removed, 0);
        assert!(swept.failures[0].contains("build store is in use"));
        assert!(store.root().is_dir());
        drop(store);
        assert_eq!(sweep(console, &base, ALL).removed, 1);
    }

    #[test]
    fn automatic_cleanup_respects_another_lock_on_either_store() {
        let console = &ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "foreign_lock");
        let dir = leaf(&base, ".fixture-busy");
        claim(console, &dir, &base.join("gone")).unwrap();
        let ours = base.metadata().unwrap();
        let theirs = dir.metadata().unwrap();
        for target in [&base, &dir] {
            let store = brokkr_build_store::Store::open(target, &theirs).unwrap();
            let gate = File::open(store.root()).unwrap();
            gate.try_lock().unwrap();
            crate::build_store::sweep_abandoned(console, &base, &ours);
            assert!(dir.is_dir());
            drop(gate);
            crate::build_store::sweep_abandoned(console, &base, &ours);
            assert!(store.root().is_dir() && dir.is_dir());
        }
        crate::build_store::sweep_abandoned(console, &base, &ours);
        assert!(!dir.exists());
    }

    #[test]
    fn a_live_iteration_keeps_a_marked_target_cache() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "leased");
        let dir = leaf(&base, ".unify-package");
        claim(console, &dir, &base).unwrap();
        let iteration = crate::reservations::Iteration::admit(console, &dir, &[]).unwrap();
        let swept = sweep(console, &base, ALL);
        assert_eq!(swept.removed, 0);
        assert!(swept.blocked.is_some());
        assert!(iteration.dir().is_dir());
        iteration.release(console).unwrap();
        assert_eq!(sweep(console, &base, ALL).removed, 1);
    }

    #[test]
    fn an_unmarked_leaf_is_refused_and_kept() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "unmarked");
        let dir = leaf(&base, ".fixture-a");
        std::fs::create_dir_all(dir.join("debug")).unwrap();
        assert!(matches!(
            claim(console, &dir, &base),
            Err(DevError::Refused(_))
        ));
        // An empty unmarked leaf is not adopted either.
        let empty = leaf(&base, ".fixture-empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(matches!(
            claim(console, &empty, &base),
            Err(DevError::Refused(_))
        ));
        let swept = sweep(console, &base, ALL);
        assert_eq!(swept.removed, 0);
        assert_eq!(swept.kept.len(), 2);
        assert!(dir.join("debug").is_dir() && empty.is_dir());
    }

    #[test]
    fn links_and_foreign_names_are_kept() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "links");
        let elsewhere = base.join("elsewhere");
        claim(console, &leaf(&elsewhere, ".unify-package"), &base).unwrap();
        let container = base.join(CONTAINER);
        std::fs::create_dir_all(container.join("debug")).unwrap();
        std::os::unix::fs::symlink(
            elsewhere.join(CONTAINER).join(".unify-package"),
            container.join(".unify-workspace"),
        )
        .unwrap();
        assert!(matches!(
            claim(console, &container.join(".unify-workspace"), &base),
            Err(DevError::Refused(_))
        ));
        let swept = sweep(console, &base, ALL);
        assert_eq!(swept.removed, 0);
        assert_eq!(swept.kept.len(), 2);
        assert!(
            elsewhere
                .join(CONTAINER)
                .join(".unify-package")
                .join(MARKER)
                .is_file()
        );
    }

    #[test]
    fn a_marker_alone_permits_stage_recovery_and_a_cache_tag_alone_does_not() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "stage_order");
        let container = base.join(CONTAINER);
        let owned = container.join(".claim-00000000000000000000000000000000");
        let foreign = container.join(".claim-11111111111111111111111111111111");
        std::fs::create_dir_all(&owned).unwrap();
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(owned.join(MARKER), LEGACY_MARKER).unwrap();
        let tag = foreign.join("CACHEDIR.TAG");
        std::fs::write(&tag, CACHEDIR_TAG).unwrap();

        for name in [".claim-empty", ".retire-foreign", ".rustflags-not-a-recipe"] {
            let path = container.join(name);
            std::fs::create_dir(&path).unwrap();
            if name != ".claim-empty" {
                std::fs::write(path.join(MARKER), LEGACY_MARKER).unwrap();
            }
        }
        let swept = sweep(console, &base, ALL);
        assert_eq!(swept.removed, 1);
        assert_eq!(swept.kept.len(), 4);
        assert!(!owned.exists());
        assert_eq!(std::fs::read(tag).unwrap(), CACHEDIR_TAG);
    }

    #[test]
    fn staging_leftovers_go_and_an_interrupted_removal_resumes() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "leftovers");
        let container = base.join(CONTAINER);
        std::fs::create_dir_all(container.join(".claim-22222222222222222222222222222222")).unwrap();
        let retired = container.join(".retire-33333333333333333333333333333333");
        std::fs::create_dir_all(retired.join("debug")).unwrap();
        std::fs::write(retired.join(MARKER), LEGACY_MARKER).unwrap();
        let partial = container.join(".claim-44444444444444444444444444444444");
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join(MARKER), b"brokkr").unwrap();
        let swept = sweep(console, &base, ALL);
        assert_eq!(swept.removed, 2);
        assert_eq!(swept.kept.len(), 1);
        assert!(partial.is_dir() && retired.is_dir());
        assert_eq!(sweep(console, &base, ALL).removed, 1);
        assert_eq!(std::fs::read_dir(&container).unwrap().count(), 2);
        let batch = File::open(&retired).unwrap();
        let identity = id(&batch).unwrap();
        batch.try_lock().unwrap();
        dispose(&retired, identity).unwrap();
        assert!(retired.join("debug").exists());
        drop(batch);
        let other = File::open(&partial).unwrap();
        brokkr_build_store::dispose_marked(&retired, &other).unwrap();
        assert!(retired.join("debug").exists() && partial.join(MARKER).exists());
        dispose(&retired, identity).unwrap();
        assert!(!retired.exists());
    }

    #[test]
    fn a_path_outside_the_container_is_not_claimed() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("isolated_target", "outside");
        assert!(matches!(
            claim(console, &base.join("unify-package"), &base),
            Err(DevError::Internal(_))
        ));
        assert!(matches!(
            claim(console, &base.join(CONTAINER).join("debug"), &base),
            Err(DevError::Internal(_))
        ));
    }
}
