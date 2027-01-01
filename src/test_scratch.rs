//! The brokkr binary's test scratch: its owner in the shared allocator
//! (`SCRATCH`, which tests call directly for plain scratch), `cargo_fixture`
//! for a project a test builds with cargo, which
//! `worktree::isolated_target_dir` pins to the fixture's own `target` under
//! `cfg(test)`, and the lock for tests that mutate process-global state.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// The root package sits at the checkout root.
brokkr_test_scratch::declare!(pub(crate) SCRATCH, root = ".");

/// The module every cargo fixture's directory is allocated under.
const CARGO_FIXTURES: &str = "cargo-fixtures";

/// A fresh, empty directory for a project a test builds with cargo, named
/// like `SCRATCH.dir`. A build root inside one builds in its
/// own `target` ([`cargo_fixture_target`]).
///
/// No reaper targets a fixture build its test left running, by design. Its
/// target sits under the scratch base, outside every build directory
/// `stray::reap_after_lock` scans, and it cannot block a hold through that
/// target, which is the only evidence that reap acts on. Every fixture process
/// ends on its own within seconds: the probe crate has no dependencies, its
/// build script runs one git commit or file write, and its binary sleeps at
/// most ten seconds. A fixture rustc admitted by the guard carries a compile
/// lease share, which the stalled-drain reap already kills wherever it lives.
/// What is left is a fixture stuck on an external tool, such as a hung
/// linker or git, which would hang any build the same way. `brokkr strays
/// --kill` clears it like any other Cargo on the host. A per-test token was
/// rejected, because registering one would write to the real `~/.brokkr` from
/// unit tests.
pub(crate) fn cargo_fixture(name: &str) -> PathBuf {
    crate::test_scratch::SCRATCH.dir(CARGO_FIXTURES, name)
}

/// The target directory a build root under the cargo fixtures builds in, its
/// own `target`, or `None` for any other tree. `worktree::isolated_target_dir`
/// answers this first under `cfg(test)`, so every cargo brokkr runs on a
/// fixture is pinned there, whatever `CARGO_TARGET_DIR` or ancestor cargo
/// config the test process inherited: a fixture build never shares the outer
/// test build's target or waits on its lock. Not created here, and a process
/// that has claimed no scratch has no fixtures.
pub(crate) fn cargo_fixture_target(build_root: &Path) -> Option<PathBuf> {
    let root = SCRATCH.run_root()?.join(CARGO_FIXTURES);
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

#[test]
fn test_builds_refuse_ambient_paths() -> std::io::Result<()> {
    use crate::build_store::check_path as require_private;
    let root = cargo_fixture("boundaries");
    let outside = Path::new(env!("CARGO_MANIFEST_DIR"));
    std::os::unix::fs::symlink(outside, root.join("link"))?;
    assert!(require_private(&root.join("new/target")).is_ok());
    assert!(require_private(&root.join("link/new")).is_err());
    assert!(require_private(&root.join("new/../target")).is_err());
    assert!(require_private(&outside.join("target")).is_err());
    assert!(crate::build_store::budget(&crate::output::ConsoleSession::new()).is_err());
    Ok(())
}
