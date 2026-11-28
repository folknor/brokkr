//! Temporarily disabling a project's pinned Rust toolchain.
//!
//! A foreign checkout may pin a `rust-toolchain.toml` (or the legacy bare
//! `rust-toolchain`) that we don't have installed, or don't want rustup to
//! honour when brokkr drives cargo against it. When `disable_toolchain` is
//! set in `brokkr.toml`, [`DisabledToolchain::activate`] moves any such file
//! aside while brokkr holds the global lock (see *Serialisation* below) and
//! restores it on drop. brokkr picks *no* replacement - with the file gone,
//! rustup just does its normal fallback (a directory override, then the
//! default toolchain).
//!
//! ## Robustness
//!
//! The guard restores on `Drop`, which covers normal completion, an error
//! return, the cooperative-interrupt path (runs unwind through
//! `DevError::Interrupted`) and a `check`/`test`/`clippy` watchdog kill, which
//! unwinds the same way - and whose exit backstop calls
//! [`crate::tree_policy::restore_active_hold`]. It does **not** cover a hard kill
//! (`brokkr kill --hard`, SIGKILL) or a signal during an unguarded window (a
//! bare `cargo build`), which terminates brokkr with no unwinding - that
//! mirrors how the rest of brokkr
//! treats a hard kill (scratch is left for `brokkr clean`). The next locked
//! command that applies tree policy adopts the leftover sidecar if disabling
//! is still configured, or restores it immediately otherwise. A pin recreated
//! during the hold takes precedence over the saved pin.
//!
//! A `--commit` run builds in a persistent worktree rather than the live build
//! root, so [`with_worktree`](crate::context::with_worktree), which holds the
//! lock across the whole `--commit` run, activates the tree policy on the
//! worktree path itself for the build closure - otherwise the commit's own
//! committed pin would be honoured there. (The worktree path is attached to
//! the active hold for its own lifetime.)
//!
//! ## Serialisation
//!
//! Activation is driven by the global command lock, through
//! [`crate::tree_policy`], which also owns the cargo config strip sharing
//! this lifecycle. The lock context carries the configured build-root path
//! and policy into acquisition. After
//! taking the flock, checking the disk gate and draining compiler leases,
//! acquisition moves the file aside before publishing the hold capability.
//! The returned `LockGuard` restores it just before releasing the flock, so
//! concurrent brokkr invocations cannot observe or race the half-moved state.
//!
//! Every command that runs cargo/rustup against a pinned tree therefore takes
//! the lock so this activation fires - including the ones that aren't builds in
//! the timing sense: `deps` (`cargo metadata` + `ccu`), `env` (its target
//! report's `cargo metadata`), and `fmt` (rustfmt is toolchain-pinned). `fmt` used to
//! construct a [`DisabledToolchain`] guard directly, but a bare guard races a
//! concurrent locked build that already moved the same file aside - it would
//! adopt that build's sidecar and restore it mid-command - so it now rides the
//! lock's activation like the rest. `fmt`, `env` and `install --names` take
//! the lock only when the tree has an active policy or an interrupted edit to
//! recover; with nothing to apply or restore they stay lock-free.

use std::path::{Path, PathBuf};

use crate::cargo_config_strip::transaction::rename_noreplace;
use crate::error::DevError;
use crate::output;

/// Restore the pins for the watchdog backstop.
pub fn restore_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        recover(dir, output::error_forced);
    }
}

/// Restore leftover pins when disabling is off, or when the watchdog exits.
pub fn recover(dir: &Path, report: fn(&str)) {
    for (name, sidecar) in moved_paths() {
        if let Err(error) = restore_pin(&dir.join(sidecar), &dir.join(name)) {
            report(&error.to_string());
        }
    }
}

fn restore_pin(aside: &Path, orig: &Path) -> Result<(), DevError> {
    match rename_noreplace(aside, orig) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // A recreated pin is current. Use the same precedence here as
            // activation uses for a stale sidecar beside a current pin.
            discard_superseded_pin(aside, orig)
        }
        Err(error) => Err(DevError::Io(std::io::Error::new(
            error.kind(),
            format!(
                "disable_toolchain: failed to restore {}: {error}",
                output::path(orig)
            ),
        ))),
    }
}

fn discard_superseded_pin(aside: &Path, orig: &Path) -> Result<(), DevError> {
    match std::fs::remove_file(aside) {
        Ok(()) => {
            output::warn(&format!(
                "disable_toolchain: kept the current {}; discarded {}",
                output::path(orig),
                output::path(aside)
            ));
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DevError::Io(std::io::Error::new(
            error.kind(),
            format!(
                "disable_toolchain: cannot remove stale {}: {error}",
                output::path(aside)
            ),
        ))),
    }
}

fn path_exists(path: &Path) -> Result<bool, DevError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(DevError::Io(std::io::Error::new(
            error.kind(),
            format!("cannot inspect {}: {error}", crate::output::path(path)),
        ))),
    }
}

/// The toolchain files rustup recognises, in the order we disable them.
pub const FILES: [&str; 2] = ["rust-toolchain.toml", "rust-toolchain"];

/// Suffix appended to a disabled toolchain file while it is moved aside.
pub const SUFFIX: &str = ".brokkr-disabled";

/// Relative pin and sidecar paths, shared by moves, restoration, and git's
/// cleanliness policies. Consumers do not construct sidecar names themselves.
pub(crate) fn moved_paths() -> impl Iterator<Item = (&'static str, PathBuf)> {
    FILES
        .into_iter()
        .map(|name| (name, PathBuf::from(format!("{name}{SUFFIX}"))))
}

/// Guard that has moved a project's toolchain file(s) aside and restores them
/// when dropped. An empty guard (no files found) is a harmless no-op.
pub struct DisabledToolchain {
    /// `(moved-aside path, original path)` pairs to rename back on drop.
    moved: Vec<(PathBuf, PathBuf)>,
}

impl DisabledToolchain {
    /// Move any toolchain file in `dir` aside, returning a guard that restores
    /// it on drop. `dir` is the code tree where cargo runs (the build root).
    ///
    /// A leftover `*.brokkr-disabled` sidecar from a previously aborted run is
    /// adopted (tracked for restore) even when the original is already gone, so
    /// the next clean run heals it.
    pub fn activate(dir: &Path) -> Result<Self, DevError> {
        // The guard exists before the first move, so an error on a later
        // file drops it and puts back what was already moved.
        let mut guard = Self { moved: Vec::new() };
        let moved = &mut guard.moved;
        for (name, sidecar) in moved_paths() {
            let orig = dir.join(name);
            let aside = dir.join(sidecar);
            if path_exists(&orig)? {
                if path_exists(&aside)? {
                    discard_superseded_pin(&aside, &orig)?;
                }
                // Hide the intact pin for the locked window. A sidecar
                // created concurrently must not be overwritten.
                rename_noreplace(&orig, &aside).map_err(|e| {
                    DevError::Io(std::io::Error::new(
                        e.kind(),
                        format!(
                            "disable_toolchain: cannot move {} aside: {e}",
                            crate::output::path(&orig)
                        ),
                    ))
                })?;
                // Config-derived and identical on every run: the run log when
                // the command keeps one, else the console (most locked
                // commands keep none, and a log-only line would vanish).
                output::detail_or_console(&format!("toolchain disabled: {name} moved aside"));
                moved.push((aside, orig));
            } else if path_exists(&aside)? {
                // Leftover from a hard-killed prior run: adopt so drop restores
                // it. The file stays disabled for this run (its point), then
                // returns to normal afterwards. Worth saying: it means an
                // earlier run did not clean up after itself.
                output::warn(&format!(
                    "adopting stale {name}{SUFFIX} left by an interrupted run; it is restored when this command ends"
                ));
                moved.push((aside, orig));
            }
        }
        Ok(guard)
    }
}

impl Drop for DisabledToolchain {
    fn drop(&mut self) {
        for (aside, orig) in &self.moved {
            if let Err(error) = restore_pin(aside, orig) {
                output::warn(&error.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::{DisabledToolchain, SUFFIX};
    use std::fs;
    use std::path::PathBuf;

    /// A fresh, empty scratch dir for one test. `test_name` must be unique
    /// within this module - the allocator enforces that.
    fn tmpdir(test_name: &str) -> PathBuf {
        crate::test_scratch::scratch("toolchain", test_name)
    }

    #[test]
    fn moves_aside_and_restores_on_drop() {
        let dir = tmpdir("roundtrip");
        let toml = dir.join("rust-toolchain.toml");
        fs::write(&toml, "[toolchain]\nchannel = \"nightly\"\n").unwrap();

        {
            let _guard = DisabledToolchain::activate(&dir).unwrap();
            // Disabled: original gone, sidecar present.
            assert!(!toml.exists());
            assert!(dir.join(format!("rust-toolchain.toml{SUFFIX}")).exists());
        }
        // Restored on drop, content intact.
        assert!(toml.exists());
        assert!(!dir.join(format!("rust-toolchain.toml{SUFFIX}")).exists());
        assert_eq!(
            fs::read_to_string(&toml).unwrap(),
            "[toolchain]\nchannel = \"nightly\"\n"
        );
    }

    #[test]
    fn no_file_is_a_noop() {
        let dir = tmpdir("noop");
        let guard = DisabledToolchain::activate(&dir).unwrap();
        assert!(guard.moved.is_empty());
        drop(guard);
        // Nothing created.
        assert!(!dir.join("rust-toolchain.toml").exists());
    }

    #[test]
    fn handles_both_file_names() {
        let dir = tmpdir("both_names");
        fs::write(dir.join("rust-toolchain.toml"), "a").unwrap();
        fs::write(dir.join("rust-toolchain"), "b").unwrap();
        {
            let _guard = DisabledToolchain::activate(&dir).unwrap();
            assert!(!dir.join("rust-toolchain.toml").exists());
            assert!(!dir.join("rust-toolchain").exists());
        }
        assert_eq!(
            fs::read_to_string(dir.join("rust-toolchain.toml")).unwrap(),
            "a"
        );
        assert_eq!(fs::read_to_string(dir.join("rust-toolchain")).unwrap(), "b");
    }

    #[test]
    fn stale_sidecar_beside_current_original_is_not_clobbered() {
        let dir = tmpdir("both_present");
        // A current original plus a stale sidecar from a prior aborted run.
        let toml = dir.join("rust-toolchain.toml");
        let aside = dir.join(format!("rust-toolchain.toml{SUFFIX}"));
        fs::write(&toml, "current").unwrap();
        fs::write(&aside, "stale").unwrap();

        {
            let _guard = DisabledToolchain::activate(&dir).unwrap();
            // Disabled during the run: original moved aside.
            assert!(!toml.exists());
            assert!(aside.exists());
        }
        // Restored to the CURRENT file, no sidecar remnant.
        assert_eq!(fs::read_to_string(&toml).unwrap(), "current");
        assert!(!aside.exists());
    }

    #[test]
    fn adopts_leftover_sidecar_from_aborted_run() {
        let dir = tmpdir("leftover");
        // Simulate a prior hard-killed run: only the sidecar exists.
        let aside = dir.join(format!("rust-toolchain.toml{SUFFIX}"));
        fs::write(&aside, "pinned").unwrap();

        {
            let _guard = DisabledToolchain::activate(&dir).unwrap();
            // Still disabled during this run.
            assert!(!dir.join("rust-toolchain.toml").exists());
            assert!(aside.exists());
        }
        // Healed on drop: the real file is back, sidecar gone.
        assert!(dir.join("rust-toolchain.toml").exists());
        assert!(!aside.exists());
    }

    #[test]
    fn explicit_path_drives_lock_activation() {
        let dir = tmpdir("armed");
        let toml = dir.join("rust-toolchain.toml");
        fs::write(&toml, "pinned").unwrap();

        let policy = crate::tree_policy::TreePolicy {
            disable_toolchain: true,
            strip_rustflags: Vec::new(),
        };
        {
            let target = crate::tree_policy::TreeTarget {
                dir: &dir,
                policy: &policy,
            };
            let guard = crate::tree_policy::activate_for_lock(Some(target)).unwrap();
            assert!(guard.is_some());
            assert!(!toml.exists());
            assert!(dir.join(format!("rust-toolchain.toml{SUFFIX}")).exists());
        }
        assert!(toml.exists());

        assert!(
            crate::tree_policy::activate_for_lock(None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn drop_and_watchdog_keep_a_recreated_pin() {
        for watchdog in [false, true] {
            let dir = tmpdir(if watchdog {
                "recreated_watchdog"
            } else {
                "recreated_drop"
            });
            let orig = dir.join("rust-toolchain.toml");
            let aside = dir.join(format!("rust-toolchain.toml{SUFFIX}"));
            fs::write(&orig, "saved").unwrap();
            let guard = DisabledToolchain::activate(&dir).unwrap();
            fs::write(&orig, "current").unwrap();
            if watchdog {
                super::restore_dirs(std::slice::from_ref(&dir));
                assert!(!aside.exists());
            }
            drop(guard);
            assert_eq!(fs::read_to_string(orig).unwrap(), "current");
            assert!(!aside.exists());
        }
    }

    #[test]
    fn inactive_policy_restores_an_abandoned_pin() {
        let dir = tmpdir("inactive_recovery");
        let orig = dir.join("rust-toolchain.toml");
        let aside = dir.join(format!("rust-toolchain.toml{SUFFIX}"));
        fs::write(&aside, "saved").unwrap();
        let _hold = crate::tree_policy::HeldTree::activate(
            &dir,
            &crate::tree_policy::TreePolicy::default(),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(orig).unwrap(), "saved");
        assert!(!aside.exists());
    }

    #[test]
    fn a_failed_later_move_puts_back_the_earlier_one() {
        let dir = tmpdir("rollback");
        let toml = dir.join("rust-toolchain.toml");
        fs::write(&toml, "a").unwrap();
        // The legacy pin's sidecar name is a directory, so removing the
        // stale sidecar fails after the first pin has moved.
        fs::write(dir.join("rust-toolchain"), "b").unwrap();
        fs::create_dir(dir.join(format!("rust-toolchain{SUFFIX}"))).unwrap();
        assert!(DisabledToolchain::activate(&dir).is_err());
        assert_eq!(fs::read_to_string(&toml).unwrap(), "a");
    }
}
