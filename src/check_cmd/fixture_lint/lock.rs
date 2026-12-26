//! What the fixture resolves, held against what the product resolves.
//!
//! Two claims, both stated narrowly:
//!
//! - **External identity containment** (with `seed_lock`): every sourced
//!   package in the fixture's lock - registry or git - appears in the main
//!   lock with the same name, version and source (a git rev included). A
//!   package the fixture alone pulls in fails rather than resolving freely.
//!   This is containment, not graph equivalence: where the main lock holds
//!   two versions of a crate, a fixture edge may land on either.
//! - **Path identity** (always): every path package of the fixture resolve
//!   other than its root is a path package of the main resolve - same name,
//!   version and canonical manifest - and every direct dependency of the
//!   fixture root whose RESOLVED package name is a main workspace member
//!   resolves to that member's manifest. The second half catches a registry
//!   or git twin of a product crate (renamed or not), which containment alone
//!   admits whenever the main lock carries that twin for some other reason.
//!
//! Neither reads `[patch]` or `[replace]` tables: cargo applies only the
//! root's overrides, and their effect is visible in the resolved packages,
//! which is what is compared.
//!
//! The seed journal is published before changing the fixture's Cargo.lock.
//! Its removal commits a successful lint or finishes a rollback. The phase
//! runs under the global hold, so a later phase can replay a pending rollback
//! before inspecting any fixture, even after a hard process exit.
//! The journal uses the atomic tier so a directory-fsync limitation does not
//! prevent seeding. Recovery after power loss depends on the filesystem.

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::cargo::metadata::{CargoMetadata, PackageId, PackageSource};
use crate::error::DevError;

#[derive(serde::Serialize, serde::Deserialize)]
enum SavedLock {
    Absent,
    File { bytes: Vec<u8>, mode: u32 },
    Symlink(OsString),
}

impl SavedLock {
    fn capture(path: &Path) -> io::Result<Self> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::Absent),
            Err(e) => return Err(e),
        };
        if metadata.is_symlink() {
            return Ok(Self::Symlink(std::fs::read_link(path)?.into_os_string()));
        }
        if !metadata.is_file() {
            return Err(io::Error::other("expected a regular lockfile or a symlink"));
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other(
                "lockfile changed type while taking its snapshot",
            ));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Self::File {
            bytes,
            mode: metadata.permissions().mode() & 0o7777,
        })
    }

    fn mode(&self) -> Option<u32> {
        match self {
            Self::File { mode, .. } => Some(*mode),
            Self::Absent | Self::Symlink(_) => None,
        }
    }

    fn restore(self, console: &ConsoleSession, path: &Path) -> io::Result<()> {
        match self {
            Self::Absent => match std::fs::remove_file(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            },
            Self::File { bytes, mode } => {
                crate::atomic_write::replace_no_follow(console, path, &bytes, Some(mode))
            }
            Self::Symlink(link) => {
                crate::atomic_write::replace_symlink(console, path, Path::new(&link))
            }
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingSeed {
    fixture: OsString,
    device: u64,
    inode: u64,
    before: SavedLock,
}

/// One journal per checkout, shared by all of its fixture entries. The
/// config directory may govern several checkouts one level below it.
pub(super) struct SeedJournal {
    checkout: PathBuf,
    path: PathBuf,
}

impl SeedJournal {
    pub(super) fn for_checkout(project_root: &Path) -> io::Result<Self> {
        let checkout = project_root.canonicalize()?;
        let state_root = crate::project::find_config_dir(project_root)
            .unwrap_or_else(|| project_root.to_owned());
        let state = crate::clean::layout::ProjectState::new(&state_root);
        // Scope the name within the state root without depending on the
        // checkout's absolute spelling. A nested checkout's name distinguishes it.
        let key = checkout
            .strip_prefix(state_root.canonicalize()?)
            .unwrap_or(&checkout);
        let digest = xxhash_rust::xxh3::xxh3_128(key.as_os_str().as_bytes());
        let path = state
            .root()
            .join(format!("fixture-seed-v1-{digest:032x}.json"));
        Ok(Self { checkout, path })
    }

    pub(super) fn recover(&self, console: &ConsoleSession) -> io::Result<()> {
        // Only a journal in a real state root is ours to consume; a missing
        // root has nothing to recover.
        if let Some(root) = self.path.parent()
            && !crate::clean::layout::ProjectState::existing_store_dir_under(root, root)
                .map_err(|e| self.error("open", &e))?
        {
            return Ok(());
        }
        let file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(self.error("open", &e)),
        };
        self.restore_pending(console, &file)
            .map_err(|e| self.error("recover", &e))
    }

    fn restore_pending(&self, console: &ConsoleSession, file: &fs::File) -> io::Result<()> {
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular journal file"));
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "the previous Cargo seed resolution is still active",
                ));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        let pending: PendingSeed = serde_json::from_reader(BufReader::new(file))?;
        let fixture = Path::new(&pending.fixture);
        if fixture.as_os_str().is_empty()
            || !fixture
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(io::Error::other(
                "expected a fixture path below the checkout",
            ));
        }
        let dir = self.checkout.join(fixture);
        let meta = fs::metadata(&dir)?;
        if !meta.is_dir()
            || meta.dev() != pending.device
            || meta.ino() != pending.inode
            || dir.canonicalize()? != dir
        {
            return Err(io::Error::other(format!(
                "fixture directory {} was replaced or redirected",
                crate::output::path(&dir)
            )));
        }
        let lock = dir.join("Cargo.lock");
        pending.before.restore(console, &lock)?;
        if let Err(e) = crate::atomic_write::clear_per_process_stages(&lock) {
            console.detail(&format!(
                "seed_lock: could not clear interrupted writes to {}: {e}",
                crate::output::path(&lock)
            ));
        }
        self.clear()?;
        console.run_msg(&format!(
            "fixture-lint: restored {} after an interrupted seed",
            crate::output::path(&lock)
        ));
        Ok(())
    }

    fn publish(
        &self,
        console: &ConsoleSession,
        dir: &Path,
        before: SavedLock,
    ) -> io::Result<(fs::File, SavedLock)> {
        // The checkout is canonical; compare the fixture in the same spelling.
        let dir = dir.canonicalize()?;
        let fixture = dir.strip_prefix(&self.checkout).map_err(io::Error::other)?;
        let meta = fs::metadata(&dir)?;
        let record = PendingSeed {
            fixture: fixture.as_os_str().to_os_string(),
            device: meta.dev(),
            inode: meta.ino(),
            before,
        };
        let parent = self
            .path
            .parent()
            .ok_or_else(|| io::Error::other("seed journal has no parent directory"))?;
        // The journal sits in the state root, which must be a real directory.
        crate::clean::layout::store_dir_under(parent, parent)?;
        // The hold serializes publishers, and recovery must clear any prior
        // record. Reuse one staging name so hard exits leave at most one
        // partial record. Preserve private lockfiles' contents in transit.
        match fs::symlink_metadata(&self.path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a seed rollback is already pending",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut staged = crate::atomic_write::Staged::stable_private(console, &self.path)?;
        // The clone keeps the journal's flock across publication.
        let mut file = staged.file().try_clone()?;
        file.try_lock().map_err(io::Error::from)?;
        {
            let mut writer = BufWriter::new(&mut file);
            serde_json::to_writer(&mut writer, &record)?;
            writer.flush()?;
        }
        staged.commit()?;
        Ok((file, record.before))
    }

    fn clear(&self) -> io::Result<()> {
        fs::remove_file(&self.path) // gate: brokkr's own seed journal, under the hold
    }

    fn error(&self, action: &str, e: &io::Error) -> io::Error {
        io::Error::new(
            e.kind(),
            format!(
                "seed_lock: cannot {action} journal {}: {e}",
                crate::output::path(&self.path)
            ),
        )
    }
}

/// Keep the rollback journal locked while the unlocked resolver can write
/// Cargo.lock. A hard-killed brokkr can leave Cargo alive after its global
/// hold is released. The restarted phase checks this lock before restoring.
pub(super) fn inherit_journal_lock(
    command: &mut Command,
    journal: &fs::File,
) -> io::Result<OwnedFd> {
    let inherited = brokkr_exec_fd::duplicate_for_child(journal.as_fd())?;
    let fd = inherited.as_raw_fd();
    // SAFETY: the caller keeps the descriptor until spawn returns, and
    // clear_close_on_exec only uses fcntl on the child's descriptor table.
    unsafe {
        command.pre_exec(move || brokkr_exec_fd::clear_close_on_exec(fd));
    }
    Ok(inherited)
}

/// Install a fixture-local seed and keep it only if the whole fixture passes.
pub(super) fn with_seed<T>(
    console: &ConsoleSession,
    journal: &SeedJournal,
    dir: &Path,
    contents: &[u8],
    name: &str,
    run: impl FnOnce(&fs::File) -> Result<Option<T>, DevError>,
) -> Result<Option<T>, DevError> {
    let path = dir.join("Cargo.lock");
    let before = SavedLock::capture(&path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "seed_lock: cannot snapshot {}: {e}",
                crate::output::path(&path)
            ),
        )
    })?;
    let (journal_file, before) = journal
        .publish(console, dir, before)
        .map_err(|e| journal.error("publish", &e))?;
    // Replace the directory entry itself so an existing symlink never sends
    // the seed or Cargo's writes to the original referent.
    let result =
        match crate::atomic_write::replace_no_follow(console, &path, contents, before.mode()) {
            Err(e) => Err(e.into()),
            Ok(()) => {
                let result = run(&journal_file);
                if !matches!(&result, Ok(Some(_)))
                    && let Err(e) = before.restore(console, &path)
                {
                    super::fail(
                        console,
                        name,
                        &format!(
                            "could not restore {} after fixture lint failed: {e}",
                            crate::output::path(&path)
                        ),
                    );
                    result?;
                    return Err(e.into());
                }
                result
            }
        };
    if let Err(e) = journal.clear() {
        let error = journal.error("remove", &e);
        if result.is_err() {
            super::fail(console, name, &error.to_string());
        }
        result?;
        return Err(error.into());
    }
    result
}

/// Preserve a fixture's existing symlink layout while detecting a replacement
/// link even if its referent has the original bytes.
pub(super) struct LockSnapshot {
    link: Option<LockLink>,
    bytes: Vec<u8>,
}

impl LockSnapshot {
    pub(super) fn capture(path: &Path) -> io::Result<Self> {
        let link = lock_link(path)?;
        let mut bytes = Vec::new();
        open_lock(path, link.is_some())?.read_to_end(&mut bytes)?;
        if lock_link(path)? != link {
            return Err(io::Error::other(
                "lockfile entry changed while taking its snapshot",
            ));
        }
        Ok(Self { link, bytes })
    }

    pub(super) fn verify_unchanged(&self, path: &Path) -> Result<(), String> {
        let unchanged = self.matches(path).map_err(|e| {
            format!(
                "cannot read {} after linting: {e}",
                crate::output::path(path)
            )
        })?;
        if !unchanged {
            return Err("the fixture's Cargo.lock changed during the variant".into());
        }
        Ok(())
    }

    fn matches(&self, path: &Path) -> io::Result<bool> {
        if lock_link(path)? != self.link {
            return Ok(false);
        }
        let mut after = Vec::new();
        // One extra byte detects an append without reading an arbitrarily
        // larger replacement under the phase ceiling.
        open_lock(path, self.link.is_some())?
            .take(self.bytes.len() as u64 + 1)
            .read_to_end(&mut after)?;
        Ok(after == self.bytes && lock_link(path)? == self.link)
    }
}

#[derive(PartialEq, Eq)]
struct LockLink {
    device: u64,
    inode: u64,
    target: PathBuf,
}

fn lock_link(path: &Path) -> io::Result<Option<LockLink>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_symlink() {
        return Ok(None);
    }
    Ok(Some(LockLink {
        device: metadata.dev(),
        inode: metadata.ino(),
        target: fs::read_link(path)?,
    }))
}

fn open_lock(path: &Path, follow_link: bool) -> io::Result<fs::File> {
    use crate::fs_probe::{LeafSymlinks, open_regular};

    let symlinks = if follow_link {
        LeafSymlinks::Follow
    } else {
        LeafSymlinks::Reject
    };
    open_regular(path, symlinks)?
        .map(|(file, _)| file)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "expected a regular lockfile"))
}

pub(super) fn read_lock(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_lock(path, true)?.read_to_string(&mut text)?;
    Ok(text)
}

pub(super) type SourcedPackages = BTreeSet<(String, String, String)>;

/// `(name, version, source)` of every sourced package in a `Cargo.lock`.
pub(super) fn sourced_packages(lock: &str) -> Result<SourcedPackages, String> {
    #[derive(serde::Deserialize)]
    struct Lock {
        package: Option<Vec<Entry>>,
        // The original lock format put its workspace root here.
        root: Option<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        name: String,
        version: String,
        source: Option<String>,
    }
    let lock: Lock = toml::from_str(lock).map_err(|e| e.to_string())?;
    if lock.package.is_none() && lock.root.is_none() {
        return Err("missing `[[package]]` inventory or legacy `[root]` entry".into());
    }
    Ok(lock
        .package
        .into_iter()
        .flatten()
        .chain(lock.root)
        .filter_map(|e| Some((e.name, e.version, e.source?)))
        .collect())
}

/// Every sourced fixture package the main lock does not hold identically.
pub(super) fn containment_failures(
    main: &SourcedPackages,
    fixture: &str,
) -> Result<Vec<String>, String> {
    let fixture = sourced_packages(fixture).map_err(|e| format!("fixture Cargo.lock: {e}"))?;
    Ok(fixture
        .difference(main)
        .map(|(name, version, source)| {
            format!("{name} {version} ({source}) is in the fixture's lock but not the main lock")
        })
        .collect())
}

fn canonical(path: &str) -> PathBuf {
    let p = Path::new(path);
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// The path-identity failures of a fixture resolve against the main one.
pub(super) fn path_failures(
    main: &CargoMetadata,
    fixture: &CargoMetadata,
    root: &PackageId,
) -> Vec<String> {
    let mut failures = Vec::new();
    let main_paths: BTreeSet<(&str, &str, PathBuf)> = main
        .packages
        .iter()
        .filter(|p| {
            matches!(
                main.source(&p.id),
                Some(PackageSource::Member | PackageSource::Path)
            )
        })
        .map(|p| {
            (
                p.name.as_str(),
                p.version.as_str(),
                canonical(&p.manifest_path),
            )
        })
        .collect();
    for p in fixture.packages.iter().filter(|p| {
        &p.id != root
            && matches!(
                fixture.source(&p.id),
                Some(PackageSource::Member | PackageSource::Path)
            )
    }) {
        let key = (
            p.name.as_str(),
            p.version.as_str(),
            canonical(&p.manifest_path),
        );
        if !main_paths.contains(&key) {
            failures.push(format!(
                "path package {} {} ({}) is not a path package of the main resolve",
                p.name,
                p.version,
                crate::output::path(&key.2)
            ));
        }
    }
    let members: BTreeMap<&str, PathBuf> = main
        .packages
        .iter()
        .filter(|p| main.is_member(&p.id))
        .map(|p| (p.name.as_str(), canonical(&p.manifest_path)))
        .collect();
    for id in fixture.direct_dependency_ids(root) {
        let Some(p) = fixture.package(id) else {
            continue;
        };
        let Some(member) = members.get(p.name.as_str()) else {
            continue;
        };
        let got = canonical(&p.manifest_path);
        if &got != member {
            // Preserve Cargo's wire spelling in identity diagnostics, as in
            // the raw name, version and source comparison of the lockfiles.
            failures.push(format!(
                "the fixture depends on {} from {} - not the workspace member at {}",
                p.name,
                p.source
                    .as_deref()
                    .unwrap_or_else(|| got.to_str().unwrap_or("?")),
                crate::output::path(member)
            ));
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn journal_publication_refusal_precedes_lock_replacement() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("fixture_lint", "journal_refusal");
        let journal = SeedJournal::for_checkout(&dir).unwrap();
        fs::create_dir_all(journal.path.parent().unwrap()).unwrap();
        fs::write(&journal.path, b"pending").unwrap();
        let lock = dir.join("Cargo.lock");
        fs::write(&lock, b"original").unwrap();
        let before = fs::metadata(&lock).unwrap();
        let result = with_seed::<()>(console, &journal, &dir, b"seed", "fixture", |_| {
            panic!("resolver ran after journal refusal")
        });
        assert!(result.is_err());
        assert_eq!(fs::metadata(&lock).unwrap().ino(), before.ino());
        assert_eq!(fs::read(lock).unwrap(), b"original");
        assert_eq!(fs::read(journal.path).unwrap(), b"pending");
    }

    #[test]
    fn fixture_findings_restore_absence_or_original_file() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("fixture_lint", "seed_rollback");
        let journal = SeedJournal::for_checkout(&dir).unwrap();
        let path = dir.join("Cargo.lock");
        let other = dir.join("unrelated.lock");
        std::fs::write(&other, "unrelated").unwrap();
        let failing_validation = |_: &fs::File| {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed");
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("unrelated.lock", &path).unwrap();
            Ok::<Option<()>, DevError>(None)
        };
        assert!(
            with_seed(
                console,
                &journal,
                &dir,
                b"seed",
                "fixture",
                failing_validation
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            std::fs::symlink_metadata(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        std::fs::write(&path, "old lock").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(
            with_seed(
                console,
                &journal,
                &dir,
                b"seed",
                "fixture",
                failing_validation
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old lock");
        let restored = std::fs::symlink_metadata(&path).unwrap();
        assert!(restored.is_file());
        assert_eq!(restored.permissions().mode() & 0o7777, 0o640);
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "unrelated");
    }

    #[test]
    fn interrupted_fixture_restores_original_link_and_leaves_its_target_alone() {
        let dir = crate::test_scratch::SCRATCH.dir("fixture_lint", "seed_symlink_rollback");
        let journal = SeedJournal::for_checkout(&dir).unwrap();
        let fixture = dir.join("fixture");
        std::fs::create_dir(&fixture).unwrap();
        let path = fixture.join("Cargo.lock");
        let other = dir.join("original.lock");
        std::fs::write(&other, "unrelated").unwrap();
        let target = Path::new(".././original.lock");
        std::os::unix::fs::symlink(target, &path).unwrap();

        let console = &crate::output::ConsoleSession::new();
        let result = with_seed::<()>(console, &journal, &fixture, b"seed", "fixture", |_| {
            assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "seed");
            std::fs::write(&path, "resolved lock").unwrap();
            Err(DevError::Interrupted)
        });

        assert!(matches!(result, Err(DevError::Interrupted)));
        assert_eq!(
            std::fs::read_link(&path).unwrap().as_os_str(),
            target.as_os_str()
        );
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "unrelated");
    }

    #[test]
    fn passing_fixture_keeps_the_local_resolved_lock() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("fixture_lint", "seed_commit");
        let journal = SeedJournal::for_checkout(&dir).unwrap();
        let path = dir.join("Cargo.lock");
        let other = dir.join("original.lock");
        std::fs::write(&other, "original lock").unwrap();
        std::os::unix::fs::symlink("original.lock", &path).unwrap();

        let result = with_seed(console, &journal, &dir, b"seed", "fixture", |_| {
            std::fs::write(&path, "resolved lock")?;
            Ok(Some("passed"))
        });

        assert_eq!(result.unwrap(), Some("passed"));
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "resolved lock");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "original lock");
    }

    #[test]
    fn unreadable_seed_path_is_not_a_missing_lock() {
        let dir = crate::test_scratch::SCRATCH.dir("fixture_lint", "seed_read_failure");
        let path = dir.join("Cargo.lock");
        assert_eq!(
            read_lock(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            read_lock(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(SavedLock::capture(&path).is_err());
    }

    #[test]
    fn lock_stability_requires_matching_readable_bytes() {
        let dir = crate::test_scratch::SCRATCH.dir("fixture_lint", "lock_stability");
        let path = dir.join("Cargo.lock");
        std::fs::write(&path, "before").unwrap();
        let before = LockSnapshot::capture(&path).unwrap();
        assert!(before.verify_unchanged(&path).is_ok());
        std::fs::write(&path, "after").unwrap();
        assert!(
            before
                .verify_unchanged(&path)
                .unwrap_err()
                .contains("changed")
        );
        std::fs::remove_file(&path).unwrap();
        assert!(
            before
                .verify_unchanged(&path)
                .unwrap_err()
                .contains("cannot read")
        );
    }

    const MAIN: &str = r#"
version = 4
[[package]]
name = "product"
version = "0.1.0"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "nautilus-model"
version = "0.62.0"
source = "git+https://github.com/x/nautilus?rev=abc#abc"
"#;

    #[test]
    fn missing_lock_inventory_is_distinct_from_a_lock_with_only_path_packages() {
        let main = sourced_packages(MAIN).unwrap();
        let error = containment_failures(&main, "version = 4\n").unwrap_err();
        assert!(error.contains("fixture Cargo.lock") && error.contains("missing"));

        let legacy = "[root]\nname = 'product'\nversion = '0.1.0'\n";
        assert!(sourced_packages(legacy).unwrap().is_empty());
    }

    #[test]
    fn identical_sourced_packages_are_contained_and_path_packages_ignored() {
        let fixture = r#"
version = 4
[[package]]
name = "origin-seal"
version = "0.0.0"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        let main = sourced_packages(MAIN).unwrap();
        assert!(containment_failures(&main, fixture).unwrap().is_empty());
    }

    // A version drift, a source drift (another git rev), and a package the
    // fixture alone pulls in: all three fail.
    #[test]
    fn drift_and_fixture_only_packages_fail() {
        let fixture = r#"
version = 4
[[package]]
name = "serde"
version = "1.0.1"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "nautilus-model"
version = "0.62.0"
source = "git+https://github.com/x/nautilus?rev=def#def"

[[package]]
name = "fixture-only"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        let main = sourced_packages(MAIN).unwrap();
        assert_eq!(containment_failures(&main, fixture).unwrap().len(), 3);
    }
}
