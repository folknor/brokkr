//! What brokkr changes in a code tree for the locked window, and the one
//! transaction owner that changes it back.
//!
//! Two config-derived edits share one lifecycle: `disable_toolchain` moves the
//! tree's toolchain pin aside ([`crate::toolchain`]), and
//! `strip_rustflags` puts a filtered copy of its cargo config
//! in place ([`crate::cargo_config_strip`]). Both are applied under a hold of
//! the global lock - by a fresh hold's acquisition, by dispatch on the build
//! root, or by `with_worktree` on a `--commit` checkout - and undone before
//! the flock is released. The unlocked check audit inspects for edits before
//! it probes.
//!
//! The lifetime is enforced, not conventional:
//!
//! - [`HeldTree::activate`] needs a `HoldAuthority`, which only the lock
//!   module mints: inside a fresh hold's acquisition (the edit then lives in
//!   the hold and drops before the descriptor closes) or through
//!   `LockGuard::edit_tree`, whose edit borrows the guard, so it cannot
//!   outlive the hold.
//! - A reservation in this module's table is taken before the first
//!   mutation, recovery included, and released only after restoration. It
//!   opens the checkout and its `.cargo` once; every move, the recovery-first
//!   step, the restore and the watchdog's recovery act through those
//!   descriptors, so a checkout path redirected meanwhile never sends a
//!   restore into another directory. A second reservation of a directory
//!   already held (the same checkout, or two checkouts whose `.cargo`
//!   resolves to one directory) is refused: its recovery-first step would
//!   undo the live edit.
//! - Every pin and Cargo config mutation runs under one process-wide
//!   [`fence`]. The watchdog takes it over once; later foreground mutations
//!   see the takeover and refuse or skip.
//!
//! Activation always recovers the cargo config first, whatever the current
//! policy says: a run that died mid-transaction leaves the tree in a state
//! only recovery can read, and that must be undone even after the key has
//! been removed from `brokkr.toml`. With no leftovers, recovery only inspects
//! the reserved names and changes nothing. A leftover toolchain pin is also
//! recovered when the current policy has disabling turned off.
//!
//! Why the edits are physical. Cargo has no layer that subtracts an array
//! element (`--config` and the environment spellings merge, `RUSTFLAGS`
//! replaces every source and its target-table selection), and rustup has no
//! "skip this file" selector: `+toolchain` and `RUSTUP_TOOLCHAIN` name one
//! winner for every child, including programs that drive Cargo in other
//! trees, where removing the file lets each child resolve normally (a
//! directory override, an ancestor's pin, the default). A brokkr-owned copy
//! of the checkout changes its paths and caches. So the edits stay in the
//! checkout, and what does not take the brokkr lock (an editor, Git, a
//! hand-typed cargo) can see them; a read-only checkout refuses at
//! activation.
//!
//! What judges the project's own files reads through the edits instead
//! ([`View`]), and a repair of a Cargo config that has a filtered copy
//! installed goes through [`begin_repair`].
//!
//! [`restore_active_hold`] is the watchdog backstop's restore of every
//! reserved directory.

mod view;
pub(crate) use view::{Edit, View};

use crate::output::ConsoleSession;
brokkr_policy::declare! {
    pub(crate) TREE_POLICY_POLICIES in "src/tree_policy.rs" {
        const TAKEOVER_POLL: Milliseconds = 20;
        "Tree policy takeover poll";
        const WATCHDOG_TAKEOVER_WAIT: Seconds = 2;
        "Watchdog tree restoration takeover budget";
    }
}

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::cargo_config_strip::{self, Directory, Installed};
use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::lockfile::HoldAuthority;
use crate::toolchain::{self, DisabledToolchain};

/// Serializes every tree mutation in this process: pin moves, Cargo config
/// installs and restores, and the watchdog's recovery.
static FENCE: Mutex<()> = Mutex::new(());
/// Set once the watchdog has taken the fence over. Terminal: the process is
/// about to exit and the watchdog has done the restoring.
static TAKEN_OVER: AtomicBool = AtomicBool::new(false);

/// A hold of the mutation fence.
pub(crate) type Fence = MutexGuard<'static, ()>;

/// The fence, or `None` once the watchdog has taken it over: a foreground
/// activation then refuses and a foreground restore skips.
pub(crate) fn fence() -> Option<Fence> {
    let guard = FENCE.lock().unwrap_or_else(PoisonError::into_inner);
    (!TAKEN_OVER.load(Ordering::SeqCst)).then_some(guard)
}

/// Take the fence from a main thread that did not unwind, waiting a bounded
/// time. The flag is set under the fence, and the guard is released
/// normally afterwards, so a queued foreground caller acquires it, sees the
/// flag and returns instead of waiting forever.
fn take_over(budget: std::time::Duration) -> Option<Fence> {
    let deadline = std::time::Instant::now() + budget;
    let guard = loop {
        match FENCE.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(TAKEOVER_POLL);
            }
        }
    };
    TAKEN_OVER.store(true, Ordering::SeqCst);
    Some(guard)
}

/// One live reservation: the descriptors its edits act through, the flags
/// stripped from its Cargo config, and the edits it made. A name that merely
/// looks edited is somebody else's.
struct Entry {
    token: u64,
    path: PathBuf,
    checkout: Arc<Directory>,
    cargo: Option<Arc<Directory>>,
    strip: Vec<cargo_config_strip::StripSpec>,
    pins: Vec<&'static str>,
    config: Option<&'static str>,
    ids: Vec<(u64, u64)>,
}

/// The reservations of this process. Lock order: this table before the
/// fence, never the reverse. A foreground thread takes the table only to
/// claim, release, record edits or copy entries out, holding no fence; the
/// watchdog holds the table across its takeover and restore, so a release
/// (which comes before the hold's descriptor closes) waits for it, and the
/// watchdog never mutates after the flock is gone.
static TABLE: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

fn table() -> MutexGuard<'static, Vec<Entry>> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A claim on one checkout and the `.cargo` it had when claimed, released on
/// drop. A `.cargo` created after the claim is not this hold's to edit.
struct Reservation {
    token: u64,
    checkout: Arc<Directory>,
    cargo: Option<Arc<Directory>>,
}

impl Reservation {
    fn claim(dir: &Path, strip: &[cargo_config_strip::StripSpec]) -> Result<Self, DevError> {
        let inspect = |path: &Path, error: io::Error| {
            DevError::Io(io::Error::new(
                error.kind(),
                format!(
                    "tree policy: cannot open {}: {error}",
                    crate::output::path(path)
                ),
            ))
        };
        let checkout = Arc::new(Directory::open(dir).map_err(|e| inspect(dir, e))?);
        let cargo = cargo_config_strip::open_dir(&dir.join(".cargo"))?.map(Arc::new);
        let mut ids = vec![checkout.identity().map_err(|e| inspect(dir, e))?];
        if let Some(cargo) = &cargo {
            ids.push(cargo.identity().map_err(|e| inspect(&cargo.path, e))?);
        }
        let mut table = table();
        if let Some(other) = table
            .iter()
            .find(|entry| entry.ids.iter().any(|id| ids.contains(id)))
        {
            return Err(DevError::Refused(format!(
                "tree policy: {} shares a directory with {}, which this command is already \
                 editing; its recovery would undo that edit",
                crate::output::path(dir),
                crate::output::path(&other.path),
            )));
        }
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        table.push(Entry {
            token,
            path: dir.to_owned(),
            checkout: Arc::clone(&checkout),
            cargo: cargo.clone(),
            strip: strip.to_vec(),
            pins: Vec::new(),
            config: None,
            ids,
        });
        Ok(Self {
            token,
            checkout,
            cargo,
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        table().retain(|entry| entry.token != self.token);
    }
}

/// Whether a live edit of this process holds `checkout`, by identity, or a
/// path in it as given: a `--commit` run from a repository subdirectory
/// edits its build directory inside the checkout. Worktree retention skips
/// these.
pub(crate) fn is_reserved(checkout: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = std::fs::metadata(checkout).ok().map(|m| (m.dev(), m.ino()));
    table()
        .iter()
        .any(|entry| entry.path.starts_with(checkout) || id.is_some_and(|id| entry.ids[0] == id))
}

/// Recover interrupted Cargo config edits in a checkout brokkr is about to
/// reuse, under a reservation, so a live edit of the same directory is
/// refused rather than undone.
pub(crate) fn recover_checkout(_: HoldAuthority, dir: &Path) -> Result<(), DevError> {
    let reservation = Reservation::claim(dir, &[])?;
    if let Some(cargo) = &reservation.cargo {
        cargo_config_strip::recover_at(cargo)?;
    }
    Ok(())
}

/// Prepare for rewriting the file with this identity in place, from `before`
/// to `after`. Where a filtered copy of it is installed, a copy filtered from
/// `after` is put in its place first, so Cargo reads what the repair leaves
/// and the copy verifies whether the repair completes or not. An error means
/// the file must not be rewritten.
///
/// Hold the returned fence until the rewrite is over: the watchdog must not
/// restore the config halfway through. `None` for a file no copy depends on.
pub(crate) fn begin_repair(
    console: &ConsoleSession,
    file: (u64, u64),
    before: &[u8],
    after: &str,
) -> Result<Option<Fence>, DevError> {
    let configs: Vec<_> = table()
        .iter()
        .filter_map(|entry| {
            let cargo = Arc::clone(entry.cargo.as_ref()?);
            Some((cargo, entry.strip.clone(), entry.config))
        })
        .collect();
    if configs.is_empty() {
        return Ok(None);
    }
    let Some(fence) = fence() else {
        return Err(DevError::Interrupted);
    };
    // Hard links can make one file the config of several directories. Every
    // copy has to be replaceable before the first one is.
    let mut plans = Vec::new();
    for (dir, strip, installed) in &configs {
        plans.extend(cargo_config_strip::plan_repair(
            dir, strip, *installed, file, before, after,
        )?);
    }
    if plans.is_empty() {
        return Ok(None);
    }
    for plan in plans {
        plan.publish(console, &fence)?;
    }
    Ok(Some(fence))
}

/// The edits a project's config asks for.
#[derive(Debug, Clone, Default)]
pub struct TreePolicy {
    pub disable_toolchain: bool,
    pub strip_rustflags: Vec<cargo_config_strip::StripSpec>,
}

impl TreePolicy {
    pub fn of(config: &crate::config::DevConfig) -> Self {
        Self {
            disable_toolchain: config.disable_toolchain,
            strip_rustflags: config.strip_rustflags.clone(),
        }
    }

    /// Whether this policy edits anything.
    pub fn is_active(&self) -> bool {
        self.disable_toolchain || !self.strip_rustflags.is_empty()
    }

    /// Why a locked run would change or recover something in `dir` before it
    /// reads it. A policy that can't be judged counts as one that would.
    pub(crate) fn owed_edit(&self, dir: &Path) -> Option<String> {
        match self.audit_probe_block(dir) {
            Ok(why) => why.map(str::to_owned),
            Err(error) => Some(error.to_string()),
        }
    }

    /// Explain why the live inputs cannot stand in for the locked tree.
    /// Audit can establish that a strip is a no-op by filtering in memory.
    /// Cargo and rustup take their own inputs from disk, so a changed config
    /// or a hidden pin cannot be substituted in their probes here.
    pub(crate) fn audit_probe_block(&self, dir: &Path) -> Result<Option<&'static str>, DevError> {
        if edits_stand(dir) {
            return Ok(Some(
                "the check would recover or inspect interrupted tree policy edits",
            ));
        }
        if self.disable_toolchain
            && toolchain::FILES
                .iter()
                .any(|name| audit_path_exists(&dir.join(name)))
        {
            return Ok(Some(
                "disable_toolchain would hide a toolchain pin before planning",
            ));
        }
        if self.strip_rustflags.is_empty() {
            return Ok(None);
        }
        let cargo_dir = dir.join(".cargo");
        // Cargo's selector probes the legacy spelling even if it is a
        // symlink or FIFO. Keep the audit's stricter legacy gate before
        // selection. The selected file is checked again on its descriptor.
        let irregular = "strip_rustflags needs a regular, readable Cargo config";
        match std::fs::symlink_metadata(
            cargo_dir.join(crate::cargo_config_strip::transaction::LEGACY),
        ) {
            Ok(meta) if meta.is_file() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Ok(Some(irregular)),
        }
        let Some(path) = crate::rustflags::selected_config_file(&cargo_dir) else {
            return Ok(None);
        };
        let label = crate::output::path(&path);
        let read_error = |error: io::Error| {
            DevError::Io(io::Error::new(
                error.kind(),
                format!("cannot read {label}: {error}"),
            ))
        };
        let mut file = match open_regular(&path, LeafSymlinks::Reject) {
            Ok(Some((file, _))) => file,
            Ok(None) => return Ok(Some(irregular)),
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(Some(irregular)),
            Err(error) => return Err(read_error(error)),
        };
        let mut original = String::new();
        file.read_to_string(&mut original).map_err(read_error)?;
        let edit = cargo_config_strip::matching::filter_document(
            &original,
            &self.strip_rustflags,
            &label.to_string(),
        )?;
        Ok(edit
            .text
            .is_some()
            .then_some("strip_rustflags would change the Cargo config before planning"))
    }
}

fn audit_path_exists(path: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// Whether an edit stands in `dir` now, made by a live hold or left by an
/// interrupted one. What can't be read counts as one.
pub(crate) fn edits_stand(dir: &Path) -> bool {
    cargo_config_strip::has_leftovers(dir)
        || toolchain::moved_paths().any(|(_, aside)| audit_path_exists(&dir.join(aside)))
}

/// Why `files`, Git's list for `root`, may show brokkr's edits instead of the
/// project's own files. For a process without a hold, which has no [`View`]
/// through them. A hold started in a subdirectory edits that one, so every
/// directory in the list counts.
///
/// An untracked pin moved aside in a subdirectory, to a name Git ignores, is
/// in no list and is not found here.
pub(crate) fn edit_in(root: &Path, files: &[PathBuf]) -> Option<String> {
    use cargo_config_strip::transaction::{BASES, is_sidecar_of};

    if edits_stand(root) {
        return Some("brokkr's own edits stand in the checkout".to_owned());
    }
    files.iter().find_map(|rel| {
        let leaf = rel.file_name()?;
        let shown = || crate::output::path(rel);
        if toolchain::moved_paths().any(|(_, aside)| aside.as_os_str() == leaf)
            || BASES.iter().any(|base| is_sidecar_of(base, leaf))
        {
            return Some(format!("{} has a name brokkr moves files to", shown()));
        }
        // Git keeps listing a tracked pin that was moved.
        if toolchain::FILES.iter().any(|name| leaf == *name) && !audit_path_exists(&root.join(rel))
        {
            return Some(format!("{} is listed by Git but absent", shown()));
        }
        let dir = rel.parent()?;
        (BASES.iter().any(|base| leaf == *base)
            && dir.file_name().is_some_and(|name| name == ".cargo")
            && cargo_config_strip::has_leftovers(&root.join(dir.parent()?)))
        .then(|| format!("{} may be brokkr's filtered copy", shown()))
    })
}

/// A directory and the policy to apply to it, carried into lock acquisition.
#[derive(Clone, Copy)]
pub struct TreeTarget<'a> {
    pub dir: &'a Path,
    pub policy: &'a TreePolicy,
}

/// The edits in force on one directory. Dropping it undoes them, the cargo
/// config before the toolchain pin (reverse of activation), and then
/// releases the reservation.
pub struct HeldTree {
    // Field order is drop order.
    cargo: Option<Installed>,
    toolchain: Option<DisabledToolchain>,
    reservation: Reservation,
}

impl HeldTree {
    /// Reserve `dir`, recover leftovers and apply `policy`. An error part-way
    /// drops what was already applied.
    pub(crate) fn activate(
        console: &ConsoleSession,
        _: HoldAuthority,
        dir: &Path,
        policy: &TreePolicy,
    ) -> Result<Self, DevError> {
        let reservation = Reservation::claim(dir, &policy.strip_rustflags)?;
        if let Some(cargo) = &reservation.cargo {
            cargo_config_strip::recover_at(cargo)?;
        }
        let mut held = Self {
            cargo: None,
            toolchain: None,
            reservation,
        };
        if policy.disable_toolchain {
            held.toolchain = Some(DisabledToolchain::activate(
                console,
                &held.reservation.checkout,
            )?);
        } else {
            toolchain::recover(console, &held.reservation.checkout)?;
        }
        held.cargo = cargo_config_strip::activate(
            console,
            dir,
            held.reservation.cargo.as_ref(),
            &policy.strip_rustflags,
        )?;
        held.record();
        Ok(held)
    }

    pub(crate) fn moved_a_pin(&self) -> bool {
        self.toolchain
            .as_ref()
            .is_some_and(|pins| !pins.moved().is_empty())
    }

    /// Tell [`View`] and [`begin_repair`] which edits are this hold's.
    fn record(&self) {
        if let Some(entry) = table()
            .iter_mut()
            .find(|entry| entry.token == self.reservation.token)
        {
            entry.pins = self
                .toolchain
                .as_ref()
                .map_or_else(Vec::new, |pins| pins.moved().to_vec());
            entry.config = self.cargo.as_ref().and_then(Installed::base);
        }
    }
}

impl Drop for HeldTree {
    fn drop(&mut self) {
        drop(self.cargo.take());
        drop(self.toolchain.take());
    }
}

/// Activate the lock context's tree, if any. A fresh hold's acquisition calls
/// this after the compiler drain and before the hold is published, so a
/// re-entering acquisition never finds a half-edited hold; the reservation
/// makes the edit visible to the watchdog before the first mutation.
pub(crate) fn activate_for_lock(
    console: &ConsoleSession,
    authority: HoldAuthority,
    target: Option<TreeTarget<'_>>,
) -> Result<Option<HeldTree>, DevError> {
    target
        .map(|target| HeldTree::activate(console, authority, target.dir, target.policy))
        .transpose()
}

/// Undo this process's tree edits for a process about to exit without
/// unwinding - the `check` watchdog's backstop, whose main thread (and so the
/// guards whose drops normally restore) is stuck. It runs on the backstop's
/// bounded cleanup worker, which the backstop stops waiting for at its
/// budget; every state left behind is recoverable by the next locked command
/// in that tree.
///
/// It holds the reservation table throughout, so a foreground release
/// waits and the flock stays held while this mutates, and it takes the
/// fence over for a bounded time: a foreground mutation still running past
/// that is left alone, and nothing is restored. The cargo config goes first,
/// matching `HeldTree`'s drop order. Diagnostics print after both are
/// released.
pub fn restore_active_hold(console: &ConsoleSession) {
    let table = table();
    if table.is_empty() {
        return;
    }
    let Some(fence) = take_over(WATCHDOG_TAKEOVER_WAIT) else {
        drop(table);
        console.error_forced(
            "tree policy: an edit was still in progress, so the watchdog restored nothing; \
             the next locked command in the tree recovers it",
        );
        return;
    };
    let mut errors = Vec::new();
    for entry in table.iter() {
        if let Some(cargo) = &entry.cargo {
            errors.extend(cargo_config_strip::recover_fenced(cargo, &fence));
        }
    }
    for entry in table.iter() {
        errors.extend(toolchain::recover_fenced(console, &entry.checkout, &fence));
    }
    drop(fence);
    drop(table);
    for error in errors {
        console.error_forced(&error.to_string());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn hold(console: &crate::output::ConsoleSession) -> crate::lockfile::LockGuard {
        let (project, build) = crate::project::detect_roots().unwrap();
        crate::lockfile::test_hold(console, &project, &build)
    }

    fn pin_policy() -> TreePolicy {
        TreePolicy {
            disable_toolchain: true,
            ..TreePolicy::default()
        }
    }

    #[test]
    fn an_edit_applies_under_the_hold_and_restores_on_drop() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("tree_policy", "edit_roundtrip");
        let pin = dir.join("rust-toolchain.toml");
        std::fs::write(&pin, "pinned").unwrap();
        let lock = hold(console);
        let edit = lock.edit_tree(console, &dir, &pin_policy()).unwrap();
        assert!(!pin.exists());
        assert!(is_reserved(&dir));
        // Retention asks about the checkout around a nested build directory.
        assert!(is_reserved(dir.parent().unwrap()));
        assert!(!is_reserved(&dir.join("inside")));
        drop(edit);
        assert_eq!(std::fs::read_to_string(&pin).unwrap(), "pinned");
        assert!(!is_reserved(&dir));
    }

    #[test]
    fn inactive_policy_restores_an_abandoned_pin() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("tree_policy", "inactive_recovery");
        let orig = dir.join("rust-toolchain.toml");
        let aside = dir.join(format!("rust-toolchain.toml{}", toolchain::SUFFIX));
        std::fs::write(&aside, "saved").unwrap();
        let lock = hold(console);
        let _edit = lock
            .edit_tree(console, &dir, &TreePolicy::default())
            .unwrap();
        assert_eq!(std::fs::read_to_string(orig).unwrap(), "saved");
        assert!(!aside.exists());
    }

    #[test]
    fn failed_pin_recovery_blocks_activation_until_retry() {
        use std::os::unix::fs::PermissionsExt as _;

        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("tree_policy", "blocked_recovery");
        let pin = dir.join("rust-toolchain.toml");
        let saved = dir.join(format!("rust-toolchain.toml{}", toolchain::SUFFIX));
        std::fs::write(&saved, "saved").unwrap();
        let lock = hold(console);
        let policy = TreePolicy::default();
        let permissions = std::fs::metadata(&dir).unwrap().permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let activation = lock.edit_tree(console, &dir, &policy);
        std::fs::set_permissions(&dir, permissions).unwrap();
        if pin.exists() {
            // A privileged test runner can rename even in a read-only directory.
            drop(activation.unwrap());
            std::fs::rename(&pin, &saved).unwrap();
        } else {
            assert!(activation.is_err());
            assert!(!is_reserved(&dir));
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), "saved");
        }

        // Force an error even as root. Recovery must still try the second name.
        std::fs::create_dir(&pin).unwrap();
        let legacy = dir.join("rust-toolchain");
        let legacy_saved = dir.join(format!("rust-toolchain{}", toolchain::SUFFIX));
        std::fs::write(&legacy_saved, "legacy").unwrap();
        std::fs::remove_file(&saved).unwrap();
        std::fs::create_dir(&saved).unwrap();
        assert!(lock.edit_tree(console, &dir, &policy).is_err());
        assert_eq!(std::fs::read_to_string(legacy).unwrap(), "legacy");
        std::fs::remove_dir(&pin).unwrap();
        std::fs::remove_dir(&saved).unwrap();
        std::fs::write(&saved, "saved").unwrap();
        let _edit = lock.edit_tree(console, &dir, &policy).unwrap();
        assert_eq!(std::fs::read_to_string(pin).unwrap(), "saved");
    }

    #[test]
    fn a_second_edit_of_a_held_directory_is_refused_and_undoes_nothing() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("tree_policy", "overlap");
        let first = root.join("first");
        let second = root.join("second");
        std::fs::create_dir_all(first.join(".cargo")).unwrap();
        std::fs::create_dir(&second).unwrap();
        // Two checkouts whose .cargo is one directory.
        std::os::unix::fs::symlink(first.join(".cargo"), second.join(".cargo")).unwrap();
        let pin = first.join("rust-toolchain.toml");
        std::fs::write(&pin, "pinned").unwrap();
        let lock = hold(console);
        let _edit = lock.edit_tree(console, &first, &pin_policy()).unwrap();
        for dir in [&first, &second] {
            let error = lock
                .edit_tree(console, dir, &TreePolicy::default())
                .err()
                .unwrap();
            assert!(error.to_string().contains("already editing"), "{error}");
            let error = lock.recover_tree(dir).unwrap_err();
            assert!(error.to_string().contains("already editing"), "{error}");
        }
        // The live edit is intact: the refused recovery did not put the pin back.
        assert!(!pin.exists());
    }

    #[test]
    fn audit_detects_pin_and_recovery_without_moving_either_file() -> Result<(), DevError> {
        let root = crate::test_scratch::SCRATCH.dir("tree_policy", "audit_pin");
        let policy = TreePolicy {
            disable_toolchain: true,
            ..TreePolicy::default()
        };
        assert_eq!(policy.audit_probe_block(&root)?, None);

        let pin = root.join("rust-toolchain.toml");
        let original = "[toolchain]\nchannel = 'nightly'\n";
        std::fs::write(&pin, original)?;
        assert!(
            policy
                .audit_probe_block(&root)?
                .is_some_and(|reason| reason.contains("hide"))
        );
        assert_eq!(std::fs::read_to_string(&pin)?, original);

        let aside = root.join(format!("rust-toolchain.toml{}", toolchain::SUFFIX));
        std::fs::rename(&pin, &aside)?;
        assert!(
            TreePolicy::default()
                .audit_probe_block(&root)?
                .is_some_and(|reason| reason.contains("recover"))
        );
        assert_eq!(std::fs::read_to_string(&aside)?, original);
        assert!(!pin.exists());
        Ok(())
    }

    /// A hold started in `member` edits that directory, so its edits show
    /// only through the list.
    #[test]
    fn an_edit_in_a_subdirectory_shows_in_the_file_list() -> Result<(), DevError> {
        use crate::cargo_config_strip::transaction::{MODERN, ORIGINAL};

        let root = crate::test_scratch::SCRATCH.dir("tree_policy", "edit_in");
        let cargo_dir = root.join("member/.cargo");
        std::fs::create_dir_all(&cargo_dir)?;
        let config = Path::new("member/.cargo").join(MODERN);
        let pin = Path::new("member").join(toolchain::FILES[0]);
        std::fs::write(root.join(&config), "[build]\n")?;
        std::fs::write(root.join(&pin), "[toolchain]\n")?;
        let files = [config.clone(), pin.clone()];
        assert_eq!(edit_in(&root, &files), None);

        let aside = Path::new("member").join(toolchain::aside_name(toolchain::FILES[0]));
        std::fs::rename(root.join(&pin), root.join(&aside))?;
        assert!(edit_in(&root, &files).is_some_and(|why| why.contains("absent")));
        assert!(edit_in(&root, std::slice::from_ref(&aside)).is_some());
        std::fs::rename(root.join(&aside), root.join(&pin))?;
        assert_eq!(edit_in(&root, &files), None);

        std::fs::write(cargo_dir.join(format!("{MODERN}{ORIGINAL}")), "[build]\n")?;
        assert!(edit_in(&root, &files).is_some_and(|why| why.contains("filtered copy")));
        Ok(())
    }

    #[test]
    fn audit_distinguishes_a_no_op_strip_from_a_config_edit() -> Result<(), DevError> {
        let root = crate::test_scratch::SCRATCH.dir("tree_policy", "audit_strip");
        let cargo_dir = root.join(".cargo");
        std::fs::create_dir(&cargo_dir)?;
        let path = cargo_dir.join("config.toml");
        let original = "[build]\nrustflags = ['-Dwarnings']\n";
        std::fs::write(&path, original)?;

        let policy = |flag: &str| -> Result<TreePolicy, DevError> {
            Ok(TreePolicy {
                strip_rustflags: vec![cargo_config_strip::StripSpec::parse(&toml::Value::String(
                    flag.into(),
                ))?],
                ..TreePolicy::default()
            })
        };
        assert_eq!(policy("-Ddead_code")?.audit_probe_block(&root)?, None);
        assert!(
            policy("-Dwarnings")?
                .audit_probe_block(&root)?
                .is_some_and(|reason| reason.contains("change"))
        );
        assert_eq!(std::fs::read_to_string(&path)?, original);
        assert_eq!(std::fs::read_dir(&cargo_dir)?.count(), 1);
        Ok(())
    }
}
