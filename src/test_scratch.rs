//! The scratch-directory allocator for this crate's unit tests (the
//! results server, its own binary, has `src/bin/results_server/test_scratch.rs`
//! under `target/test-tmp/results-server`): `scratch` for a
//! directory, `scratch_path` for a file path, and `cargo_fixture` for a
//! project a test builds with cargo, which `worktree::isolated_target_dir`
//! pins to the fixture's own `target` under `cfg(test)`.
//!
//! Each test process exclusively creates a private directory under the
//! crate's gitignored `target/test-tmp/`. Within that directory, each
//! `(module, name)` has one caller. A repeated claim fails at the call site,
//! including when a shared fixture helper picks a fixed name for its callers.
//!
//! The process holds a flock on `run-TOKEN.lock` beside its directory for
//! its whole life, published through `pending_lock`. A later claim removes
//! every run directory whose lock it can take, so an abrupt exit's scratch
//! lasts only until the next test process starts.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

struct InvocationScratch {
    path: PathBuf,
    pid: u32,
    /// The liveness flock that keeps other claims from sweeping `path`.
    _owner: fs::File,
}

const RUN_PREFIX: &str = "run-";
const OWNER_EXT: &str = "lock";

static INVOCATION: OnceLock<InvocationScratch> = OnceLock::new();

/// Every `(module, name)` handed out so far this process.
static TAKEN: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());

/// Claim one private root for the test process. Name collisions fail before
/// the allocator touches a directory owned by anyone else.
fn invocation_root() -> &'static Path {
    &INVOCATION
        .get_or_init(|| {
            let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
            fs::create_dir_all(&base).unwrap_or_else(|e| {
                panic!("could not create scratch base {}: {e}", base.display())
            });
            sweep_dead_runs(&base);
            let token = crate::lockfile::RunToken::try_mint()
                .unwrap_or_else(|e| panic!("could not mint a scratch directory name: {e}"));
            let name = format!("{RUN_PREFIX}{}", token.as_str());
            let path = base.join(&name);
            // Lock first, so no sweep ever sees this directory unowned.
            let owner = crate::pending_lock::publish(
                &base.join(format!("{name}.{}", crate::pending_lock::PENDING_EXT)),
                &base.join(format!("{name}.{OWNER_EXT}")),
                |from, to| fs::rename(from, to),
            )
            .unwrap_or_else(|e| panic!("could not lock scratch root {}: {e}", path.display()));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap_or_else(|e| panic!("could not claim scratch root {}: {e}", path.display()));

            // SAFETY: the callback has a C ABI and accesses only static state.
            let registered = unsafe { libc::atexit(cleanup_invocation) };
            if registered != 0 {
                drop(fs::remove_dir(&path));
                panic!("could not register scratch cleanup for {}", path.display());
            }
            InvocationScratch {
                path,
                pid: std::process::id(),
                _owner: owner,
            }
        })
        .path
}

/// Ordinary exits try to remove the invocation's scratch. An abrupt exit
/// leaves the directory for inspection. Each later invocation gets its own.
extern "C" fn cleanup_invocation() {
    // A forked child inherits the exit callback. The test process owns the
    // files and may still be running when the child exits.
    if let Some(invocation) = INVOCATION.get()
        && invocation.pid == std::process::id()
    {
        drop(fs::remove_dir_all(&invocation.path));
        drop(fs::remove_file(invocation.path.with_extension(OWNER_EXT)));
    }
}

/// Remove run directories whose owner's flock is free, then their locks.
/// Best effort: a failure leaves the entry for a later claim.
fn sweep_dead_runs(base: &Path) {
    use crate::pending_lock::{LockAccess, PENDING_EXT, open_lock, sweep_pending, try_exclusive};
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(stem) = name.strip_prefix(RUN_PREFIX) else {
            continue;
        };
        let path = entry.path();
        if stem.ends_with(&format!(".{PENDING_EXT}")) {
            sweep_pending(&path, LockAccess::ReadWrite, std::time::SystemTime::now);
            continue;
        }
        if !stem.ends_with(&format!(".{OWNER_EXT}")) {
            continue;
        }
        let Ok(lock) = open_lock(&path, LockAccess::ReadWrite) else {
            continue;
        };
        if !matches!(try_exclusive(&lock), Ok(true)) {
            continue;
        }
        let dir = path.with_extension("");
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        drop(fs::remove_file(&path));
    }
}

fn plain_component(value: &str) -> bool {
    !value.is_empty() && !value.contains(['/', '\0']) && !matches!(value, "." | "..")
}

/// Claim `(module, name)` and prepare the test's module directory.
fn claimed_path(module: &str, name: &str) -> PathBuf {
    assert!(plain_component(module), "invalid scratch module {module:?}");
    assert!(plain_component(name), "invalid scratch name {name:?}");
    let fresh = TAKEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((module.to_owned(), name.to_owned()));
    assert!(
        fresh,
        "scratch name {name:?} is used twice in module {module:?}. Give each \
         test its own name. Shared helpers can take a path from their caller."
    );
    let root = invocation_root().join(module);
    fs::create_dir_all(&root)
        .unwrap_or_else(|e| panic!("could not create scratch module {}: {e}", root.display()));
    root.join(name)
}

/// A fresh, empty scratch **directory** for one test.
///
/// `module` groups the directories on disk (pass the module's own name);
/// `name` identifies the test and must be unique within that module.
pub(crate) fn scratch(module: &str, name: &str) -> PathBuf {
    let dir = claimed_path(module, name);
    fs::create_dir(&dir)
        .unwrap_or_else(|e| panic!("could not create scratch {}: {e}", dir.display()));
    dir
}

/// A scratch **file path** for one test. The allocator creates only the
/// parent directory and checks that the path is vacant.
///
/// For tests that need a path to a not-yet-existing file rather than a
/// directory to fill - `lockfile`'s per-test lock paths, where the point is
/// that the file's own creation is what is under test.
pub(crate) fn scratch_path(module: &str, name: &str) -> PathBuf {
    let path = claimed_path(module, name);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("could not inspect scratch path {}: {e}", path.display()),
        Ok(_) => panic!("scratch path {} already exists", path.display()),
    }
    path
}

/// The module every cargo fixture's directory is allocated under.
const CARGO_FIXTURES: &str = "cargo-fixtures";

/// A fresh, empty directory for a project a test builds with cargo, named
/// like [`scratch`]. A build root inside one builds in its own `target`
/// ([`cargo_fixture_target`]).
pub(crate) fn cargo_fixture(name: &str) -> PathBuf {
    scratch(CARGO_FIXTURES, name)
}

/// The target directory a build root under the cargo fixtures builds in, its
/// own `target`, or `None` for any other tree. `worktree::isolated_target_dir`
/// answers this first under `cfg(test)`, so every cargo brokkr runs on a
/// fixture is pinned there, whatever `CARGO_TARGET_DIR` or ancestor cargo
/// config the test process inherited: a fixture build never shares the outer
/// test build's target or waits on its lock. Not created here.
pub(crate) fn cargo_fixture_target(build_root: &Path) -> Option<PathBuf> {
    let root = INVOCATION.get()?.path.join(CARGO_FIXTURES);
    let canonical = |path: &Path| fs::canonicalize(path).ok();
    let inside = build_root.starts_with(&root)
        || canonical(build_root)
            .zip(canonical(&root))
            .is_some_and(|(tree, root)| tree.starts_with(root));
    inside.then(|| build_root.join("target"))
}

/// The one lock serialising unit tests that mutate process-global state, such
/// as the compilation capability slot (`hold`).
///
/// One lock for all of them, not one per module: the state is read across
/// modules (a lock acquisition reads it), so per-module locks would serialise
/// each module against itself and nothing against the others. Hold it for the
/// whole test, and restore what you found.
pub(crate) fn process_global_lock() -> std::sync::MutexGuard<'static, ()> {
    static SEQ: Mutex<()> = Mutex::new(());
    SEQ.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod test_scratch_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_directory_comes_back_empty() {
        let dir = scratch("test-scratch", "empty");
        assert!(dir.is_dir());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_path_is_not_created_but_its_parent_is() {
        let path = scratch_path("test-scratch", "not_yet");
        assert!(!path.exists());
        assert!(path.parent().unwrap().is_dir());
    }

    // An occupied name fails at the claim, including for callers that use
    // scratch_path without creating the file straight away.
    #[test]
    #[should_panic(expected = "used twice in module")]
    fn a_repeated_name_is_refused() {
        let _first = scratch("test-scratch", "dupe");
        let _second = scratch("test-scratch", "dupe");
    }

    // Modules are separate namespaces: the same test name in two modules is
    // two directories and must not trip the guard.
    #[test]
    fn the_same_name_in_two_modules_is_fine() {
        let a = scratch("test-scratch-a", "shared_name");
        let b = scratch("test-scratch-b", "shared_name");
        assert_ne!(a, b);
    }
}
