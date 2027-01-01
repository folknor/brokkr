//! The root `Cargo.lock` of a `--commit` worktree.
//!
//! A project that does not track its lockfile (pbfhogg ignores it) would
//! otherwise build a worktree against whatever cargo resolved when the slot
//! was cut: the newest compatible versions on that day, frozen for as long as
//! the slot survives and replaced by another day's on a re-cut. The live tree
//! builds against its own lock, so a `--commit` arm compared with it differs
//! in dependency versions as well as in code (brokkr#105). [`seed`] copies the
//! live tree's lock into such a worktree on every admission, cut or reuse, so
//! both start from the same file. Cargo may still amend each copy to fit its
//! manifests; a seed only equalizes the starting bytes. A lock the commit does
//! track is never seeded: `worktree::restore` puts it back to the commit's.
//!
//! Only the conventional layout is seeded: the root `Cargo.toml` is its own
//! workspace root (a `[workspace]` table, or a standalone `[package]`) on
//! both sides. Cargo metadata reports the workspace root, but no stable
//! pre-resolution interface reports the effective lockfile path. The
//! conventional seed keeps existing slots usable without dependency
//! resolution. A `resolver.lockfile-path` override is outside that rule.

use crate::output::ConsoleSession;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::error::DevError;

pub(crate) const ROOT_LOCKFILE: &str = "Cargo.lock";

/// The seed's staging file, in the slot beside the checkout: on the same
/// filesystem, so the rename is atomic, and outside the checkout, so a
/// killed copy cannot leave a file its pristine check would see.
pub(super) const STAGING: &str = ".brokkr-lock-seed";

/// Where a build root's `Cargo.lock` came from, observed before the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The live tree's own.
    Live,
    /// The worktree's commit tracks it, and it held those bytes at admission;
    /// never seeded.
    Tracked,
    /// Copied from the live tree's at this admission.
    Seeded,
    /// Untracked, the live tree has none, and the slot already held one.
    Retained,
    /// Untracked, the live tree has none, and neither does the slot.
    Fresh,
    /// Not the conventional root-lock layout on one side.
    Unmanaged,
}

/// Whether `root/Cargo.toml` is its own workspace root, so its lock is
/// `root/Cargo.lock`. A missing or unreadable manifest is not.
pub fn conventional(root: &Path) -> bool {
    let Ok(text) = read_manifest(&root.join("Cargo.toml")) else {
        return false;
    };
    let Ok(manifest) = text.parse::<toml::Table>() else {
        return false;
    };
    // A package naming no workspace may still be an implicit member of one
    // above it. Scan above the slot container too. An uncertain ancestor
    // makes seeding unsafe, so leave that layout to Cargo.
    own_root(&manifest, || {
        root.ancestors().skip(1).any(may_declare_workspace)
    })
}

/// Whether a manifest is its own workspace root: it declares `[workspace]`,
/// or it is a package naming no workspace with none possible above it.
fn own_root(manifest: &toml::Table, ancestor_may_declare: impl FnOnce() -> bool) -> bool {
    if manifest.contains_key("workspace") {
        return true;
    }
    manifest
        .get("package")
        .and_then(toml::Value::as_table)
        .is_some_and(|package| !package.contains_key("workspace"))
        && !ancestor_may_declare()
}

/// A manifest we cannot inspect cannot establish standalone layout. A
/// dangling manifest symlink is distinct from an absent manifest.
fn may_declare_workspace(dir: &Path) -> bool {
    let path = dir.join("Cargo.toml");
    match read_manifest(&path) {
        Ok(text) => text
            .parse::<toml::Table>()
            .map_or(true, |manifest| manifest.contains_key("workspace")),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            !matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
        }
        Err(_) => true,
    }
}

/// Preserve Cargo.toml symlinks to files while keeping a FIFO from blocking
/// the layout check, including a replacement between stat and open.
fn read_manifest(path: &Path) -> io::Result<String> {
    if !path.metadata()?.is_file() {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// The live tree's lock source: [`Source::Live`] for the conventional
/// layout, else [`Source::Unmanaged`].
pub fn live(root: &Path) -> Source {
    if conventional(root) {
        Source::Live
    } else {
        Source::Unmanaged
    }
}

/// What occupies a lock path: nothing, a regular file, or something else,
/// which is refused rather than written through or counted as a lock.
fn present(path: &Path) -> Result<bool, DevError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(invalid_lock(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn invalid_lock(path: &Path) -> DevError {
    DevError::Refused(format!(
        "{} is not a regular file; refusing to use it as a lockfile",
        crate::output::path(path)
    ))
}

/// Open the same kind of file that seeding admits. Protect the open as
/// well as the metadata probe: another writer can replace the leaf.
pub(crate) fn open_lock(path: &Path) -> Result<Option<File>, DevError> {
    if !present(path)? {
        return Ok(None);
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(invalid_lock(path)),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid_lock(path));
    }
    Ok(Some(file))
}

/// Whether the commit checked out at `checkout` tracks its root lock.
fn tracked(console: &ConsoleSession, checkout: &Path) -> Result<bool, DevError> {
    let stdout = crate::git::run_read(
        console,
        checkout,
        "ls-tree",
        ["ls-tree", "--name-only", "HEAD", "--", ROOT_LOCKFILE],
        crate::git::DEFAULT_PATHSPECS,
        crate::git::ReadDeadline::Standard,
    )?;
    Ok(!stdout.is_empty())
}

/// Bring the worktree's root lock in line with the live tree's, and say
/// where it came from. Run after admission and before any cargo call in the
/// checkout. The live lock is read now, so an edit to it after this point
/// does not reach this build.
pub fn seed(
    console: &ConsoleSession,
    live_root: &Path,
    slot: &Path,
    checkout: &Path,
) -> Result<Source, DevError> {
    if !conventional(live_root) || !conventional(checkout) {
        return Ok(Source::Unmanaged);
    }
    if tracked(console, checkout)? {
        return Ok(Source::Tracked);
    }
    let dest = checkout.join(ROOT_LOCKFILE);
    let held = present(&dest)?;
    let live_lock = live_root.join(ROOT_LOCKFILE);
    let Some(mut source) = open_lock(&live_lock)? else {
        return Ok(if held {
            Source::Retained
        } else {
            Source::Fresh
        });
    };
    install(slot, &dest, &mut source, None)?;
    Ok(Source::Seeded)
}

/// Put `contents` at a lock path in the slot's checkout in one rename.
///
/// The shared writer stages beside its destination, where an interrupted one
/// could make the next pristine check refuse reuse. This uses the slot's one
/// reserved name, so a killed copy leaves at most one file there. Exclusive
/// creation avoids following links at that name.
pub(crate) fn install(
    slot: &Path,
    dest: &Path,
    contents: &mut impl Read,
    permissions: Option<std::fs::Permissions>,
) -> Result<(), DevError> {
    let staging = slot.join(STAGING);
    match std::fs::remove_file(&staging) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)?;
        std::io::copy(contents, &mut file)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
    }
    std::fs::rename(&staging, dest)?;
    Ok(())
}

/// Admission only inspected the build directory. For a member, use the
/// workspace Cargo identified during target discovery. A worktree's parent
/// lock was never seeded. Only a tracked lock inside this checkout has a
/// known origin there. The store rejects a digest for an unmanaged lock.
pub(crate) fn workspace_source(
    console: &ConsoleSession,
    build_root: &Path,
    workspace: &Path,
    admitted: Source,
    committed: bool,
) -> Source {
    if workspace == build_root {
        return admitted;
    }
    if !committed {
        return Source::Live;
    }
    let inspected = crate::git::checkout_root(console, build_root).and_then(|checkout| {
        if workspace.starts_with(checkout) {
            tracked(console, workspace)
        } else {
            Ok(false)
        }
    });
    match inspected {
        Ok(true) => Source::Tracked,
        Ok(false) => Source::Unmanaged,
        Err(error) => {
            console.warn(&format!(
                "lockfile: cannot establish the origin of {}: {error}",
                crate::output::path(&workspace.join(ROOT_LOCKFILE))
            ));
            Source::Unmanaged
        }
    }
}

/// The xxh3-128 digest of `root/Cargo.lock` once a build there succeeded:
/// `None` for an unmanaged layout, an absent or non-regular lockfile, or a
/// failed read. Read errors are warned about without failing the build.
pub fn digest(console: &ConsoleSession, root: &Path, source: Source) -> Option<String> {
    if source == Source::Unmanaged {
        return None;
    }
    lockfile_digest(console, &root.join(ROOT_LOCKFILE))
}

/// The xxh3-128 digest of the lockfile at `path`, with [`digest`]'s rules
/// for an absent, non-regular or unreadable file, whatever the layout.
pub fn lockfile_digest(console: &ConsoleSession, path: &Path) -> Option<String> {
    let read = || -> Result<Option<String>, DevError> {
        let Some(mut file) = open_lock(path)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Some(format!(
            "{:032x}",
            xxhash_rust::xxh3::xxh3_128(&bytes)
        )))
    };
    match read() {
        Ok(digest) => digest,
        Err(DevError::Refused(_)) => None,
        Err(e) => {
            console.warn(&format!(
                "lockfile: cannot read {}: {e}",
                crate::output::path(path)
            ));
            None
        }
    }
}

/// One line naming a worktree's lock source, for the run log.
pub fn describe(source: Source) -> &'static str {
    match source {
        Source::Live => "lockfile: the live tree's",
        Source::Tracked => "lockfile: the commit's own Cargo.lock",
        Source::Seeded => "lockfile: seeded from the live tree's Cargo.lock",
        Source::Retained => {
            "lockfile: untracked and the live tree has none; using the one the worktree holds"
        }
        Source::Fresh => "lockfile: untracked and the live tree has none; cargo resolves afresh",
        Source::Unmanaged => {
            "lockfile: not a root-workspace layout on both sides; left to cargo, not seeded"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str, manifest: &str) -> std::path::PathBuf {
        let dir = crate::test_scratch::SCRATCH.dir("worktree_lock", name);
        std::fs::write(dir.join("Cargo.toml"), manifest).expect("manifest");
        dir
    }

    #[test]
    fn a_root_workspace_or_standalone_package_is_conventional() {
        assert!(conventional(&tree("ws", "[workspace]\nmembers = []\n")));
        // The scratch sits inside this checkout, whose root is a workspace,
        // so the package rules are judged apart from the host's ancestors.
        let package: toml::Table = toml::from_str("[package]\nname = \"a\"\n").expect("toml");
        assert!(own_root(&package, || false));
        assert!(!own_root(&package, || true));
        let member: toml::Table =
            toml::from_str("[package]\nname = \"a\"\nworkspace = \"..\"\n").expect("toml");
        assert!(!own_root(&member, || false));
        assert!(!conventional(&tree("none", "[dependencies]\n")));
        let outer = tree("outer", "[workspace]\nmembers = [\"inner\"]\n");
        let inner = outer.join("inner");
        std::fs::create_dir(&inner).expect("inner");
        std::fs::write(inner.join("Cargo.toml"), "[package]\nname = \"a\"\n").expect("member");
        assert!(
            !conventional(&inner),
            "an implicit member is not its own root"
        );
        let empty = crate::test_scratch::SCRATCH.dir("worktree_lock", "missing");
        assert!(!conventional(&empty));
    }

    #[test]
    fn digest_is_absent_for_an_unmanaged_layout_or_a_missing_file() {
        let console = &crate::output::ConsoleSession::new();
        let dir = tree("digest", "[workspace]\n");
        assert_eq!(digest(console, &dir, Source::Live), None);
        std::fs::write(dir.join(ROOT_LOCKFILE), b"version = 4\n").expect("lock");
        assert_eq!(digest(console, &dir, Source::Unmanaged), None);
        let d = digest(console, &dir, Source::Live).expect("digest");
        assert_eq!(d.len(), 32);
    }

    #[test]
    fn member_evidence_uses_the_workspace_lock_without_seeding_it() -> Result<(), DevError> {
        let console = &ConsoleSession::new();
        let root = tree("member_lock", "[workspace]\nmembers = ['member']\n");
        let member = root.join("member");
        std::fs::create_dir(&member)?;
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = 'member'\n")?;
        std::fs::write(root.join(ROOT_LOCKFILE), "workspace")?;
        std::fs::write(member.join(ROOT_LOCKFILE), "stale")?;
        let source = workspace_source(console, &member, &root, live(&member), false);
        assert_eq!(source, Source::Live);
        assert_eq!(
            digest(console, &root, source),
            Some(format!(
                "{:032x}",
                xxhash_rust::xxh3::xxh3_128(b"workspace")
            ))
        );
        let git = |args: &[&str]| crate::git::run(console, &root, "fixture", args.iter().copied());
        git(&["init", "-q", "--template="])?;
        git(&["add", "--force", "Cargo.toml"])?;
        let commit = || {
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "fixture",
            ])
        };
        commit()?;
        let origin = || workspace_source(console, &member, &root, Source::Unmanaged, true);
        assert_eq!(origin(), Source::Unmanaged);
        git(&["add", "--force", ROOT_LOCKFILE])?;
        commit()?;
        assert_eq!(origin(), Source::Tracked);
        assert_eq!(
            workspace_source(console, &root, &root, Source::Seeded, true),
            Source::Seeded
        );
        Ok(())
    }

    #[test]
    fn a_lock_path_that_is_not_a_regular_file_is_refused() {
        let dir = tree("present", "[workspace]\n");
        assert!(!present(&dir.join(ROOT_LOCKFILE)).expect("missing"));
        std::fs::create_dir(dir.join(ROOT_LOCKFILE)).expect("dir");
        assert!(present(&dir.join(ROOT_LOCKFILE)).is_err());
    }
}
