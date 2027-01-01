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
//! committed pin would be honoured there. (The worktree is reserved, so the
//! watchdog can restore it, for its own lifetime.)
//!
//! A worktree's target directory lies under the live checkout's target root,
//! so Cargo is asked for that root in the live checkout, where no edit
//! stands. [`selected_without_pin`] names the toolchain for that query.
//!
//! ## Serialisation
//!
//! Activation is owned by [`crate::tree_policy`], which also owns the cargo
//! config strip sharing this lifecycle, and needs a hold of the global lock:
//! either a fresh hold's acquisition moves the file aside before the hold is
//! published, or dispatch and `with_worktree` move it through
//! `LockGuard::edit_tree` once the hold is live. Either way it is restored
//! before the flock is released, so concurrent brokkr invocations cannot
//! observe or race the half-moved state. Every move is relative to the
//! checkout descriptor the tree policy's reservation opened, and runs under
//! its mutation fence, which the watchdog's recovery shares.
//!
//! Why the pin is moved rather than overridden: `+toolchain` and
//! `RUSTUP_TOOLCHAIN` name one toolchain for every child, including a
//! program that drives cargo in another tree, while removing the file lets
//! rustup resolve as it would without it (a directory override, an
//! ancestor's pin, the default) from each child's own directory.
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

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::cargo_config_strip::Directory;
use crate::error::DevError;
use crate::output;
use crate::tree_policy::Fence;

/// Restore leftover pins in the reserved checkout when disabling is off.
pub(crate) fn recover(console: &ConsoleSession, dir: &Directory) -> Result<(), DevError> {
    let Some(fence) = crate::tree_policy::fence() else {
        return Err(DevError::Interrupted);
    };
    // Finish both attempts before refusing activation. The watchdog instead
    // reports every error because it has no command left to stop.
    let mut errors = recover_fenced(console, dir, &fence).into_iter();
    let result = errors.next().map_or(Ok(()), Err);
    for error in errors {
        console.warn(&error.to_string());
    }
    result
}

/// Restore every leftover pin in the reserved checkout. The caller holds the
/// fence (the watchdog holds the one it took over).
pub(crate) fn recover_fenced(
    console: &ConsoleSession,
    dir: &Directory,
    _fence: &Fence,
) -> Vec<DevError> {
    FILES
        .into_iter()
        .filter_map(|name| restore_pin(console, dir, name).err())
        .collect()
}

pub(crate) fn aside_name(name: &str) -> PathBuf {
    PathBuf::from(format!("{name}{SUFFIX}"))
}

/// Put one pin back, relative to the reserved checkout's descriptor, so a
/// checkout path that now names another directory is never touched.
fn restore_pin(console: &ConsoleSession, dir: &Directory, name: &str) -> Result<(), DevError> {
    let aside = aside_name(name);
    match dir.rename(&aside, Path::new(name)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // A recreated pin is current. Use the same precedence here as
            // activation uses for a stale sidecar beside a current pin.
            discard_superseded_pin(console, dir, name)
        }
        Err(error) => Err(DevError::Io(std::io::Error::new(
            error.kind(),
            format!(
                "disable_toolchain: failed to restore {}: {error}",
                output::path(&dir.path.join(name))
            ),
        ))),
    }
}

fn discard_superseded_pin(
    console: &ConsoleSession,
    dir: &Directory,
    name: &str,
) -> Result<(), DevError> {
    let aside = aside_name(name);
    match dir.remove(&aside) {
        Ok(()) => {
            console.warn(&format!(
                "disable_toolchain: kept the current {}; discarded {}",
                output::path(&dir.path.join(name)),
                output::path(&dir.path.join(&aside))
            ));
            Ok(())
        }
        Err(error) => Err(DevError::Io(std::io::Error::new(
            error.kind(),
            format!(
                "disable_toolchain: cannot remove stale {}: {error}",
                output::path(&dir.path.join(&aside))
            ),
        ))),
    }
}

fn exists(dir: &Directory, name: &Path) -> Result<bool, DevError> {
    dir.stat(name, false)
        .map(|stat| stat.is_some())
        .map_err(|error| {
            DevError::Io(std::io::Error::new(
                error.kind(),
                format!(
                    "cannot inspect {}: {error}",
                    output::path(&dir.path.join(name))
                ),
            ))
        })
}

/// The toolchain files rustup recognises, in the order we disable them.
pub const FILES: [&str; 2] = ["rust-toolchain.toml", "rust-toolchain"];

/// The environment variable that outranks every pin and directory override.
pub(crate) const TOOLCHAIN_ENV: &str = "RUSTUP_TOOLCHAIN";

/// The toolchain rustup selects in `dir` without the pin there, for
/// [`TOOLCHAIN_ENV`] of a Cargo that has to run while the pin is in place.
/// `None` when there is nothing to override: no pin, no rustup, or a
/// toolchain already named in the environment.
///
/// The pin is hidden only while rustup is asked. Asking from another
/// directory would miss an override set for `dir` itself.
pub(crate) fn selected_without_pin(
    console: &ConsoleSession,
    lock: &crate::lockfile::LockGuard,
    dir: &Path,
) -> Result<Option<String>, DevError> {
    let env = crate::rustflags::EffectiveEnv::new(&[]);
    if env.contains(TOOLCHAIN_ENV) {
        return Ok(None);
    }
    let pin_only = crate::tree_policy::TreePolicy {
        disable_toolchain: true,
        ..crate::tree_policy::TreePolicy::default()
    };
    let edit = lock.edit_tree(console, dir, &pin_only)?;
    if !edit.moved_a_pin() {
        return Ok(None);
    }
    // Only env can give up on this diagnostic. Other commands need the
    // answer even when rustup has to install the toolchain first.
    let deadline = if matches!(crate::cli::invocation(), Ok(crate::cli::CommandId::Env)) {
        std::time::Duration::from_secs(5)
    } else {
        std::time::Duration::MAX
    };
    crate::target_platform::active_rustup_toolchain(console, dir, env.pairs(), deadline)
}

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
    console: ConsoleSession,
    /// The reserved checkout, whose descriptor every move is relative to.
    dir: Arc<Directory>,
    /// The pin names moved aside (or adopted), to rename back on drop.
    moved: Vec<&'static str>,
}

impl DisabledToolchain {
    /// The pins this guard moved or adopted, by their own names.
    pub(crate) fn moved(&self) -> &[&'static str] {
        &self.moved
    }

    /// Move any toolchain file in the reserved checkout `dir` aside,
    /// returning a guard that restores it on drop. `dir` is the code tree
    /// where cargo runs (the build root).
    ///
    /// A leftover `*.brokkr-disabled` sidecar from a previously aborted run is
    /// adopted (tracked for restore) even when the original is already gone, so
    /// the next clean run heals it.
    ///
    /// The whole activation, and the rollback of a part-way failure, runs
    /// under one hold of the fence, so the watchdog's recovery never
    /// interleaves with a move (it could otherwise delete, as a stale
    /// sidecar, a pin moved into that name after it looked).
    pub(crate) fn activate(
        console: &ConsoleSession,
        dir: &Arc<Directory>,
    ) -> Result<Self, DevError> {
        let Some(fence) = crate::tree_policy::fence() else {
            return Err(DevError::Interrupted);
        };
        let mut moved = Vec::new();
        if let Err(error) = move_aside(console, dir, &mut moved) {
            for name in &moved {
                if let Err(undo) = restore_pin(console, dir, name) {
                    console.warn(&undo.to_string());
                }
            }
            return Err(error);
        }
        drop(fence);
        Ok(Self {
            console: console.clone(),
            dir: Arc::clone(dir),
            moved,
        })
    }
}

fn move_aside(
    console: &ConsoleSession,
    dir: &Directory,
    moved: &mut Vec<&'static str>,
) -> Result<(), DevError> {
    for name in FILES {
        let orig = Path::new(name);
        let aside = aside_name(name);
        if exists(dir, orig)? {
            if exists(dir, &aside)? {
                discard_superseded_pin(console, dir, name)?;
            }
            // Hide the intact pin for the locked window. A sidecar created
            // concurrently must not be overwritten.
            dir.rename(orig, &aside).map_err(|e| {
                DevError::Io(std::io::Error::new(
                    e.kind(),
                    format!(
                        "disable_toolchain: cannot move {} aside: {e}",
                        output::path(&dir.path.join(name))
                    ),
                ))
            })?;
            // Recorded before it is reported, so a failing report never
            // leaves a move the rollback does not know about.
            moved.push(name);
            // Config-derived and identical on every run: the run log when the
            // command keeps one, else the console (most locked commands keep
            // none, and a log-only line would vanish).
            console.detail_or_console(&format!(
                "toolchain disabled: {} moved aside",
                output::path(&dir.path.join(name))
            ));
        } else if exists(dir, &aside)? {
            // Leftover from a hard-killed prior run: adopt so drop restores
            // it. The file stays disabled for this run (its point), then
            // returns to normal afterwards. Worth saying: it means an earlier
            // run did not clean up after itself.
            moved.push(name);
            console.warn(&format!(
                "adopting stale {} left by an interrupted run; it is restored when this command ends",
                output::path(&dir.path.join(&aside))
            ));
        }
    }
    Ok(())
}

impl Drop for DisabledToolchain {
    fn drop(&mut self) {
        let console = &self.console;
        // After a watchdog takeover the watchdog restores; skip.
        let Some(_fence) = crate::tree_policy::fence() else {
            return;
        };
        for name in &self.moved {
            if let Err(error) = restore_pin(console, &self.dir, name) {
                console.warn(&error.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::{DisabledToolchain, SUFFIX};
    use crate::cargo_config_strip::Directory;
    use crate::error::DevError;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// A fresh, empty scratch dir for one test. `test_name` must be unique
    /// within this module - the allocator enforces that.
    fn tmpdir(test_name: &str) -> PathBuf {
        crate::test_scratch::SCRATCH.dir("toolchain", test_name)
    }

    fn open(dir: &Path) -> Arc<Directory> {
        Arc::new(Directory::open(dir).unwrap())
    }

    fn activate(
        console: &crate::output::ConsoleSession,
        dir: &Path,
    ) -> Result<DisabledToolchain, DevError> {
        DisabledToolchain::activate(console, &open(dir))
    }

    #[test]
    fn moves_aside_and_restores_on_drop() {
        let console = &crate::output::ConsoleSession::new();
        let dir = tmpdir("roundtrip");
        let toml = dir.join("rust-toolchain.toml");
        fs::write(&toml, "[toolchain]\nchannel = \"nightly\"\n").unwrap();

        {
            let _guard = activate(console, &dir).unwrap();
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
        let console = &crate::output::ConsoleSession::new();
        let dir = tmpdir("noop");
        let guard = activate(console, &dir).unwrap();
        assert!(guard.moved.is_empty());
        drop(guard);
        // Nothing created.
        assert!(!dir.join("rust-toolchain.toml").exists());
    }

    #[test]
    fn handles_both_file_names() {
        let console = &crate::output::ConsoleSession::new();
        let dir = tmpdir("both_names");
        fs::write(dir.join("rust-toolchain.toml"), "a").unwrap();
        fs::write(dir.join("rust-toolchain"), "b").unwrap();
        {
            let _guard = activate(console, &dir).unwrap();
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
        let console = &crate::output::ConsoleSession::new();
        let dir = tmpdir("both_present");
        // A current original plus a stale sidecar from a prior aborted run.
        let toml = dir.join("rust-toolchain.toml");
        let aside = dir.join(format!("rust-toolchain.toml{SUFFIX}"));
        fs::write(&toml, "current").unwrap();
        fs::write(&aside, "stale").unwrap();

        {
            let _guard = activate(console, &dir).unwrap();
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
        let console = &crate::output::ConsoleSession::new();
        let dir = tmpdir("leftover");
        // Simulate a prior hard-killed run: only the sidecar exists.
        let aside = dir.join(format!("rust-toolchain.toml{SUFFIX}"));
        fs::write(&aside, "pinned").unwrap();

        {
            let _guard = activate(console, &dir).unwrap();
            // Still disabled during this run.
            assert!(!dir.join("rust-toolchain.toml").exists());
            assert!(aside.exists());
        }
        // Healed on drop: the real file is back, sidecar gone.
        assert!(dir.join("rust-toolchain.toml").exists());
        assert!(!aside.exists());
    }

    #[test]
    fn drop_and_watchdog_keep_a_recreated_pin() {
        let console = &crate::output::ConsoleSession::new();
        for watchdog in [false, true] {
            let dir = tmpdir(if watchdog {
                "recreated_watchdog"
            } else {
                "recreated_drop"
            });
            let orig = dir.join("rust-toolchain.toml");
            let aside = dir.join(format!("rust-toolchain.toml{SUFFIX}"));
            fs::write(&orig, "saved").unwrap();
            let guard = activate(console, &dir).unwrap();
            fs::write(&orig, "current").unwrap();
            if watchdog {
                let fence = crate::tree_policy::fence().unwrap();
                assert!(super::recover_fenced(console, &open(&dir), &fence).is_empty());
                drop(fence);
                assert!(!aside.exists());
            }
            drop(guard);
            assert_eq!(fs::read_to_string(orig).unwrap(), "current");
            assert!(!aside.exists());
        }
    }

    #[test]
    fn moves_go_to_the_reserved_directory_not_the_path() {
        let console = &crate::output::ConsoleSession::new();
        let root = tmpdir("retarget");
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        fs::write(first.join("rust-toolchain.toml"), "first").unwrap();
        let link = root.join("checkout");
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let guard = activate(console, &link).unwrap();
        // The checkout path now names another directory with its own pin.
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        fs::write(second.join("rust-toolchain.toml"), "second").unwrap();
        drop(guard);
        assert_eq!(
            fs::read_to_string(first.join("rust-toolchain.toml")).unwrap(),
            "first"
        );
        assert_eq!(
            fs::read_to_string(second.join("rust-toolchain.toml")).unwrap(),
            "second"
        );
        assert!(!second.join(format!("rust-toolchain.toml{SUFFIX}")).exists());
    }

    #[test]
    fn a_failed_later_move_puts_back_the_earlier_one() {
        let console = &crate::output::ConsoleSession::new();
        let dir = tmpdir("rollback");
        let toml = dir.join("rust-toolchain.toml");
        fs::write(&toml, "a").unwrap();
        // The legacy pin's sidecar name is a directory, so removing the
        // stale sidecar fails after the first pin has moved.
        fs::write(dir.join("rust-toolchain"), "b").unwrap();
        fs::create_dir(dir.join(format!("rust-toolchain{SUFFIX}"))).unwrap();
        assert!(activate(console, &dir).is_err());
        assert_eq!(fs::read_to_string(&toml).unwrap(), "a");
    }
}
