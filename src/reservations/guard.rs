//! The mutation gate: every brokkr deletion, rename or replacement that can
//! touch a path a reserved launch uses goes through here, and so does every
//! recursive removal of a configured directory a script-bench iteration can
//! sit under (`reference/bench-resources.md`, Placement and cleanup).
//!
//! A mutation claims its operands under the store transaction, then acts
//! through pinned parents while the claim remains visible as a write lease.
//! Recursive backup checks and filesystem removal run outside the
//! transaction. Git accepts worktree names, which callers recheck before
//! asking Git to remove them under the same claim.

use crate::output::ConsoleSession;
use crate::removal;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use super::paths::{Spelled, pin_at};
use super::store::{Access, Disposition, Lease, Resource, Scan, descriptor_path, identity_of};

/// The name prefix of the backup pbfhogg keeps beside a replaced output.
pub(crate) const BACKUP_PREFIX: &str = ".pbfhogg-backup-";

pub(crate) fn remove_file(console: &ConsoleSession, path: &Path) -> io::Result<()> {
    Mutation::claim(console, &[path], &[])?.remove_file(path)
}

pub(crate) fn remove_dir(console: &ConsoleSession, path: &Path) -> io::Result<()> {
    let mutation = Mutation::claim(console, &[path], &[])?;
    removal::remove_dir(
        console.reclaimed(),
        &mutation.target(path)?.checked_entry()?,
    )
}

pub(crate) fn remove_dir_all(console: &ConsoleSession, path: &Path) -> io::Result<()> {
    Mutation::claim(console, &[path], &[path])?.remove_dir_all(path)
}

/// Remove a configured tree without a pbfhogg backup search.
pub(crate) fn remove_reserved_tree(console: &ConsoleSession, path: &Path) -> io::Result<()> {
    Mutation::claim(console, &[path], &[])?.remove_dir_all(path)
}

/// Exclusive write claim over the paths of a cooperating brokkr mutation.
pub(crate) struct Mutation {
    operands: Vec<Operand>,
    lease: Option<Lease>,
    console: ConsoleSession,
    // Without a configured home there is no store that can admit leases.
    _local: Option<std::sync::MutexGuard<'static, ()>>,
}

static LOCAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Mutation {
    /// Exclude overlapping launches for a rename without waiting for
    /// admission or doing any recursive reclamation.
    pub(crate) fn try_rename_guard(
        console: &ConsoleSession,
        path: &Path,
        pinned: &Path,
    ) -> io::Result<impl Sized + use<>> {
        let inventory = super::store()
            .map(|store| store.try_inventory(console))
            .transpose()?;
        let local = if inventory.is_none() {
            Some(
                LOCAL
                    .try_lock()
                    .map_err(|_| busy("another mutation is active".into()))?,
            )
        } else {
            None
        };
        let operand = Operand::open(path, &std::env::current_dir()?)?;
        same_entry(operand.entry_meta(), std::fs::symlink_metadata(pinned))?;
        if let Some((_, scan)) = &inventory {
            refuse_spelled(scan, [&operand.spelled])?;
        }
        Ok((inventory, local))
    }

    pub(crate) fn claim(
        console: &ConsoleSession,
        paths: &[&Path],
        trees: &[&Path],
    ) -> io::Result<Self> {
        let cwd = paths
            .iter()
            .chain(trees)
            .any(|path| path.is_relative())
            .then(std::env::current_dir)
            .transpose()?;
        let base = cwd.as_deref().unwrap_or(Path::new("/"));
        let store = super::store();
        let tx = store
            .map(|store| store.transaction()?.scan(console))
            .transpose()?;
        let operands = paths
            .iter()
            .map(|path| Operand::open(path, base))
            .collect::<io::Result<Vec<_>>>()?;
        let (lease, local) = match tx {
            Some((tx, scan)) => {
                let targets = operands.iter().map(|operand| &operand.spelled);
                refuse_spelled(&scan, targets)?;
                let resources = operands
                    .iter()
                    .map(|operand| {
                        Resource::new(&operand.spelled, Access::Write, Disposition::Reserve)
                    })
                    .collect();
                (Some(tx.create_mutation(console, resources)?), None)
            }
            None => (
                None,
                Some(
                    LOCAL
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ),
            ),
        };
        let claim = Self {
            operands,
            lease,
            console: console.clone(),
            _local: local,
        };
        // Existing pbfhogg scratch and worktree layouts can contain recovery
        // copies wherever publication staged an output. Keep the legacy walk
        // on those callers until pbfhogg has a separately owned backup store.
        for tree in trees {
            let backup = claim.search_backup(tree, base).map_err(|e| {
                busy(format!(
                    "refusing to remove {}: it could not be searched for a pbfhogg backup: {e}",
                    crate::output::path(tree)
                ))
            })?;
            if let Some(backup) = backup {
                return Err(busy(format!(
                    "refusing to remove {}: it holds {}, which pbfhogg kept as the previous copy of \
                     an output; look at it and remove it by hand",
                    crate::output::path(tree),
                    crate::output::path(&backup)
                )));
            }
        }
        Ok(claim)
    }

    fn target(&self, path: &Path) -> io::Result<&Operand> {
        self.operands
            .iter()
            .find(|operand| operand.path == path)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "{} is outside the mutation claim",
                    crate::output::path(path)
                ))
            })
    }

    fn search_backup(&self, tree: &Path, base: &Path) -> io::Result<Option<PathBuf>> {
        match self.target(tree) {
            Ok(operand) => operand.backup(),
            Err(_) => Operand::open(tree, base)?.backup(),
        }
    }

    /// Remove a directory tree, or a symlink as the link.
    pub(crate) fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        let operand = self.target(path)?;
        operand.checked_entry()?;
        removal::remove_tree(
            self.console.reclaimed(),
            operand.parent()?,
            operand.absolute.file_name().ok_or_else(no_name)?,
            removal::Accept::DirectoryOrLink,
            Some(identity_of(&operand.entry_meta()?)),
            path,
        )
    }

    pub(crate) fn remove_file(&self, path: &Path) -> io::Result<()> {
        removal::unlink(
            self.console.reclaimed(),
            &self.target(path)?.checked_entry()?,
        )
    }

    /// Check that a caller's pinned inventory and the claim name one entry.
    pub(crate) fn check_entry_at(&self, path: &Path, pinned: &Path) -> io::Result<()> {
        let operand = self.target(path)?;
        same_entry(operand.entry_meta(), std::fs::symlink_metadata(pinned))
    }

    /// Git requires its registered pathname. Check the live entry and
    /// parent before handing it that name. The claim excludes brokkr
    /// mutators; it cannot serialize a separate Git or filesystem client.
    pub(crate) fn check_name(&self, path: &Path) -> io::Result<()> {
        let operand = self.target(path)?;
        let entry = match operand.checked_entry() {
            Ok(entry) => entry,
            // Git can remove a stale registration whose parent is gone.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return same_entry(
                    operand.entry_meta(),
                    std::fs::symlink_metadata(&operand.absolute),
                );
            }
            Err(error) => return Err(error),
        };
        match operand.entry_meta() {
            Ok(meta) if !meta.is_dir() => return Err(changed()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let original = std::fs::symlink_metadata(&operand.absolute);
        let pinned = std::fs::symlink_metadata(entry);
        same_entry(original, pinned)?;
        let original_parent = std::fs::metadata(operand.absolute.parent().ok_or_else(no_name)?)?;
        if identity_of(&original_parent) != identity_of(&operand.parent()?.metadata()?) {
            return Err(changed());
        }
        Ok(())
    }
}

impl crate::process::spawn::SpawnLease for Mutation {
    fn child_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.lease.as_ref().and_then(Lease::fd)
    }
}

impl Drop for Mutation {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take()
            && let Err(error) = lease.release(&self.console)
        {
            self.console
                .warn(&format!("could not retire a mutation claim: {error}"));
        }
    }
}

struct Operand {
    path: PathBuf,
    absolute: PathBuf,
    spelled: Spelled,
    parent: Spelled,
    entry: Option<File>,
}

impl Operand {
    fn open(path: &Path, base: &Path) -> io::Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(no_name());
        }
        let absolute = base.join(path);
        let raw = absolute.as_os_str().as_bytes();
        let last = raw
            .rsplit(|byte| *byte == b'/')
            .find(|part| !part.is_empty());
        if last.is_some_and(|part| part == b".") {
            return Err(no_name());
        }
        let name = absolute.file_name().ok_or_else(no_name)?;
        let parent_name = absolute.parent().ok_or_else(no_name)?;
        let spelled = Spelled::of(&absolute, Path::new("/")).map_err(|e| {
            busy(format!(
                "refusing to change {}: its identity cannot be resolved: {e}",
                crate::output::path(path)
            ))
        })?;
        let parent = Spelled::of(parent_name, Path::new("/"))?;
        let name_c = std::ffi::CString::new(name.as_bytes())?;
        let entry = match parent.pin().and_then(|parent| pin_at(parent, &name_c)) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if raw.ends_with(b"/")
            && let Some(file) = &entry
            && !file.metadata()?.is_dir()
        {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        // Compare the admitted end to the operand reached through the
        // pinned parent. Also check the original path for a missing prefix
        // cancelled by `..` or for pathname resolution that raced the walk.
        let operand = Self {
            path: path.to_owned(),
            absolute,
            spelled,
            parent,
            entry,
        };
        same_entry(
            operand.spelled.pin().and_then(File::metadata),
            std::fs::metadata(&operand.absolute),
        )?;
        if let Ok(entry) = operand.entry_path() {
            same_entry(
                std::fs::metadata(entry),
                std::fs::metadata(&operand.absolute),
            )?;
            same_entry(
                operand.entry_meta(),
                std::fs::symlink_metadata(&operand.absolute),
            )?;
        }
        Ok(operand)
    }

    fn parent(&self) -> io::Result<&File> {
        self.parent.pin()
    }

    fn entry_path(&self) -> io::Result<PathBuf> {
        Ok(descriptor_path(self.parent()?).join(self.absolute.file_name().ok_or_else(no_name)?))
    }

    fn entry_meta(&self) -> io::Result<Metadata> {
        self.entry
            .as_ref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?
            .metadata()
    }

    fn checked_entry(&self) -> io::Result<PathBuf> {
        let entry = self.entry_path()?;
        same_entry(self.entry_meta(), std::fs::symlink_metadata(&entry))?;
        Ok(entry)
    }

    fn backup(&self) -> io::Result<Option<PathBuf>> {
        let entry = match self.checked_entry() {
            Ok(entry) => entry,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(find_backup(&entry)?.map(|backup| {
            backup.strip_prefix(&entry).map_or_else(
                |_| backup.clone(),
                |suffix| {
                    if suffix.as_os_str().is_empty() {
                        self.path.clone()
                    } else {
                        self.path.join(suffix)
                    }
                },
            )
        }))
    }
}

fn same_entry(a: io::Result<Metadata>, b: io::Result<Metadata>) -> io::Result<()> {
    match (a, b) {
        (Ok(a), Ok(b)) if identity_of(&a) == identity_of(&b) => Ok(()),
        (Err(a), Err(b))
            if a.kind() == io::ErrorKind::NotFound && b.kind() == io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        (Err(e), _) | (_, Err(e)) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Err(changed()),
    }
}

fn no_name() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "a mutation needs a named directory entry",
    )
}

fn changed() -> io::Error {
    busy("the mutation operand changed while being checked".to_owned())
}

/// The payload of a refusal, so [`is_refusal`] tells one from a genuine
/// `EBUSY`, which maps to the same [`io::ErrorKind`].
#[derive(Debug)]
struct Refusal(String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refusal {}

pub(super) fn busy(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::ResourceBusy, Refusal(message))
}

/// Whether `error` is the reservation gate's refusal, not an I/O failure.
pub(crate) fn is_refusal(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<Refusal>)
}

#[cfg(test)]
fn refuse_overlaps(scan: &Scan, targets: &[&Path]) -> io::Result<()> {
    let targets = targets
        .iter()
        .map(|target| Spelled::of(target, Path::new("/")))
        .collect::<io::Result<Vec<_>>>()?;
    refuse_spelled(scan, &targets)
}

fn refuse_spelled<'a>(
    scan: &Scan,
    targets: impl IntoIterator<Item = &'a Spelled>,
) -> io::Result<()> {
    if let Some((id, why)) = scan.blocking_unknown() {
        return Err(busy(format!(
            "lease {id} in the launch lease store cannot be established ({why}); nothing it might \
             protect can be changed until it is resolved"
        )));
    }
    for target in targets {
        for reservation in &scan.reservations {
            if let Some(resource) = reservation
                .resources
                .iter()
                .find(|r| r.spelled().overlaps(target))
            {
                let state = match &reservation.retained {
                    None => "is held by a process still running".to_owned(),
                    Some(why) => format!("is kept because its cleanup failed: {why}"),
                };
                return Err(busy(format!(
                    "refusing to change {}: it overlaps {}, which lease {} {state}",
                    crate::output::path(&target.lexical),
                    crate::output::path(&resource.lexical),
                    reservation.id
                )));
            }
        }
    }
    Ok(())
}

/// The first `.pbfhogg-backup-*` entry at or under `root`. A root that does
/// not exist holds none; any other error is returned, since an unread
/// directory may hold one.
fn find_backup(root: &Path) -> io::Result<Option<PathBuf>> {
    let meta = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if is_backup(root) {
        return Ok(Some(root.to_path_buf()));
    }
    if !meta.is_dir() {
        return Ok(None);
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if is_backup(&path) {
                return Ok(Some(path));
            }
            if entry.file_type()?.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(None)
}

/// By the name's bytes: a backup of an output with a non-UTF-8 name is a
/// backup all the same.
fn is_backup(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    path.file_name()
        .is_some_and(|name| name.as_bytes().starts_with(BACKUP_PREFIX.as_bytes()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::store::{Access, Disposition, Reservation, Resource, Scan};
    use super::*;

    #[test]
    fn a_claim_excludes_aliases_without_holding_the_store_lock() {
        let console = &crate::output::ConsoleSession::new();
        let _process = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "claim-alias");
        let file = root.join("input");
        let alias = root.join("alias");
        let other = root.join("other");
        std::fs::write(&file, b"input").unwrap();
        std::fs::hard_link(&file, &alias).unwrap();
        std::fs::write(&other, b"other").unwrap();

        let claim = Mutation::claim(console, &[&file], &[]).unwrap();
        assert!(is_refusal(&remove_file(console, &alias).unwrap_err()));
        remove_file(console, &other).unwrap();
        drop(claim);
        remove_file(console, &alias).unwrap();
    }

    #[test]
    fn a_mutation_uses_the_admitted_parent_after_rename() {
        let console = &crate::output::ConsoleSession::new();
        let _process = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "claim-parent");
        let parent = root.join("parent");
        let moved = root.join("moved");
        let file = parent.join("input");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(&file, b"original").unwrap();
        let claim = Mutation::claim(console, &[&file], &[]).unwrap();

        std::fs::rename(&parent, &moved).unwrap();
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(&file, b"replacement").unwrap();

        claim.remove_file(&file).unwrap();
        assert!(!moved.join("input").exists());
        assert_eq!(std::fs::read(&file).unwrap(), b"replacement");
    }

    #[test]
    fn a_reservation_blocks_its_paths_their_ancestors_and_their_contents() {
        let root = crate::test_scratch::SCRATCH.dir("reservations", "guard-check");
        let input = root.join("data/in.pbf");
        let scan = Scan {
            reservations: vec![Reservation {
                id: "x".into(),
                resources: vec![Resource::new(
                    &Spelled::of(&input, &root).unwrap(),
                    Access::Read,
                    Disposition::Reserve,
                )],
                retained: None,
            }],
            ..Scan::default()
        };
        let refused = refuse_overlaps(&scan, &[&input]).unwrap_err();
        assert!(is_refusal(&refused), "{refused}");
        assert!(
            !is_refusal(&io::Error::from_raw_os_error(libc::EBUSY)),
            "a real EBUSY is no refusal"
        );
        assert!(
            refuse_overlaps(&scan, &[&root.join("data")]).is_err(),
            "an enclosing directory"
        );
        assert!(
            refuse_overlaps(&scan, &[&root.join("data/in.pbf/x")]).is_err(),
            "a path inside it"
        );
        assert!(
            refuse_overlaps(&scan, &[&root.join("other.pbf")]).is_ok(),
            "an unrelated path"
        );
        let unknown = Scan {
            unknown: vec![("y".into(), "unreadable".into())],
            ..Scan::default()
        };
        assert!(
            refuse_overlaps(&unknown, &[&root.join("other.pbf")]).is_err(),
            "an unknown lease blocks all"
        );
    }

    #[test]
    fn a_tree_holding_a_backup_is_never_removed() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "guard-backup");
        let tree = root.join("multi-extract");
        std::fs::create_dir_all(tree.join("a")).unwrap();
        std::fs::write(
            tree.join("a").join(format!("{BACKUP_PREFIX}1-0.out.pbf")),
            b"",
        )
        .unwrap();
        let err = remove_dir_all(console, &tree).unwrap_err();
        assert!(is_refusal(&err), "{err}");
        assert!(err.to_string().contains(BACKUP_PREFIX), "{err}");
        assert!(tree.exists());
        std::fs::remove_dir_all(tree.join("a")).unwrap();
        remove_dir_all(console, &tree).unwrap();
        assert!(!tree.exists());
    }

    #[test]
    fn a_non_utf8_entry_can_be_claimed_and_removed() {
        use std::os::unix::ffi::OsStrExt as _;
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "claim-bytes");
        let file = root.join(std::ffi::OsStr::from_bytes(b"input-\xff"));
        std::fs::write(&file, b"").unwrap();
        let claim = Mutation::claim(console, &[&file], &[]).unwrap();
        assert!(is_refusal(&remove_file(console, &file).unwrap_err()));
        claim.remove_file(&file).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn a_backup_with_a_non_utf8_name_is_still_a_backup() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::ffi::OsStrExt as _;
        let root = crate::test_scratch::SCRATCH.dir("reservations", "guard-backup-bytes");
        let mut name = BACKUP_PREFIX.as_bytes().to_vec();
        name.extend_from_slice(b"1-0.\xff.pbf");
        let tree = root.join("t");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join(std::ffi::OsStr::from_bytes(&name)), b"").unwrap();
        assert!(remove_dir_all(console, &tree).is_err());
        assert!(tree.exists());
    }
}
