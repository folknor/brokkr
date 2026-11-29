//! What brokkr changes in a code tree for the locked window, and the guard
//! that changes it back.
//!
//! Two config-derived edits share one lifecycle: `disable_toolchain` moves the
//! tree's toolchain pin aside ([`crate::toolchain`]), and
//! `strip_rustflags` puts a filtered copy of its cargo config
//! in place ([`crate::cargo_config_strip`]). Both are applied when a fresh
//! hold of the global lock is taken (or, under `--commit`, on the worktree the
//! hold builds in) and undone before the flock is released. The unlocked
//! check audit inspects for edits before it probes.
//!
//! Activation always recovers the cargo config first, whatever the current
//! policy says: a run that died mid-transaction leaves the tree in a state
//! only recovery can read, and that must be undone even after the key has
//! been removed from `brokkr.toml`. With no leftovers, recovery only inspects
//! the reserved names and changes nothing. A leftover toolchain pin is also
//! recovered when the current policy has disabling turned off.
//!
//! [`HeldTree`] is the guard: the lock owns it, or `with_worktree` does on a
//! `--commit` checkout. [`restore_active_hold`] is the watchdog backstop's
//! bounded restore of every registered directory.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::cargo_config_strip::{self, Installed};
use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::toolchain::{self, DisabledToolchain};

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

    /// Explain why the live inputs cannot stand in for the locked tree.
    /// Audit can establish that a strip is a no-op by filtering in memory.
    /// Cargo and rustup take their own inputs from disk, so a changed config
    /// or a hidden pin cannot be substituted in their probes here.
    pub(crate) fn audit_probe_block(&self, dir: &Path) -> Result<Option<&'static str>, DevError> {
        if cargo_config_strip::has_leftovers(dir)
            || toolchain::moved_paths().any(|(_, aside)| audit_path_exists(&dir.join(aside)))
        {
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

/// A directory and the policy to apply to it, carried into lock acquisition.
#[derive(Clone, Copy)]
pub struct TreeTarget<'a> {
    pub dir: &'a Path,
    pub policy: &'a TreePolicy,
}

/// The edits in force on one directory. Dropping it undoes them, the cargo
/// config before the toolchain pin (reverse of activation).
pub struct HeldTree {
    // Field order is drop order.
    cargo: Option<Installed>,
    toolchain: Option<DisabledToolchain>,
    dir: PathBuf,
}

impl HeldTree {
    /// Recover leftovers and apply `policy`. An error part-way drops what
    /// was already applied.
    pub fn activate(dir: &Path, policy: &TreePolicy) -> Result<Self, DevError> {
        cargo_config_strip::recover(dir)?;
        let mut held = Self {
            cargo: None,
            toolchain: None,
            dir: dir.to_owned(),
        };
        if policy.disable_toolchain {
            held.toolchain = Some(DisabledToolchain::activate(dir)?);
        } else {
            toolchain::recover(dir, crate::output::warn);
        }
        held.cargo = cargo_config_strip::activate(dir, &policy.strip_rustflags)?;
        Ok(held)
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }
}

impl Drop for HeldTree {
    fn drop(&mut self) {
        drop(self.cargo.take());
        drop(self.toolchain.take());
    }
}

/// Activate the lock context's tree, if any. Lock acquisition calls this after
/// the compiler drain and before publishing the capability.
pub fn activate_for_lock(target: Option<TreeTarget<'_>>) -> Result<Option<HeldTree>, DevError> {
    target
        .map(|target| HeldTree::activate(target.dir, target.policy))
        .transpose()
}

/// Undo the live hold's tree edits for a process about to exit without
/// unwinding - the `check` watchdog's backstop, whose main thread (and so the
/// guards whose drops normally restore) is stuck. Runs on a helper thread and
/// waits for it a bounded time: the backstop must reach its exit whatever the
/// filesystem does, and every state left behind is recoverable next run.
pub fn restore_active_hold() {
    let Some(dirs) = crate::lockfile::current_hold_tree_dirs() else {
        return;
    };
    let (done, finished) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("tree-restore".into())
        .spawn(move || {
            // Match HeldTree drop order, undoing the config edit first.
            cargo_config_strip::take_over_and_recover(&dirs);
            toolchain::restore_dirs(&dirs);
            // A gone receiver means the backstop stopped waiting; fine.
            done.send(()).is_ok()
        });
    if spawned.is_ok() {
        // Finished or timed out, the backstop proceeds to its exit.
        match finished.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(()) | Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_detects_pin_and_recovery_without_moving_either_file() -> Result<(), DevError> {
        let root = crate::test_scratch::scratch("tree_policy", "audit_pin");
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

    #[test]
    fn audit_distinguishes_a_no_op_strip_from_a_config_edit() -> Result<(), DevError> {
        let root = crate::test_scratch::scratch("tree_policy", "audit_strip");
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
