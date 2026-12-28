//! Putting a tracked `Cargo.lock` in a slot back to what its commit holds.
//!
//! A commit whose lockfile does not fit its manifests has the file amended by
//! every unlocked cargo run in its slot, so a build alone makes the checkout
//! one that reuse would refuse and eviction would keep for good (brokkr#318).
//! The lockfile is a build input the commit supplies, so each admission starts
//! from the committed bytes, as an untracked one starts from the live tree's
//! ([`crate::worktree_lock::seed`]). [`lockfiles`] runs at admission, which
//! mends a slot whatever left it changed (a killed run, a cargo command run in
//! it by hand), and after a run, which leaves the slot clean for eviction.
//!
//! No amendment is kept as the slot's lockfile: what a build starts from would
//! then depend on which slots retention had spared. Nor is a build `--locked`:
//! such a commit could never be built, and history cannot be mended.
//!
//! Nothing tells what cargo wrote from what a person wrote, so the change is
//! not judged. The changed file is copied to [`KEPT`] before it is replaced,
//! and the copy lives as long as the slot. Which workspace owns the lockfile
//! is not worked out either: whoever does, the file as committed is right.
//! Only a content change is undone, and only when nothing else in the
//! checkout is changed; anything else is left for admission to refuse.

use std::ffi::OsStr;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use super::cut::{LFS_SKIP, REPOSITORY_ENV, joined, verified_registration};
use super::directory_present;
use crate::error::DevError;
use crate::git::{Commit, TreeState};
use crate::output::{self, ConsoleSession};

/// The slot directory holding replaced lockfiles, each named by its xxh3-128.
pub(super) const KEPT: &str = ".brokkr-lockfiles";

/// A lockfile put back, by its path in the checkout, with where the changed
/// one was copied to.
pub(super) struct Restored {
    pub(super) path: PathBuf,
    pub(super) kept: PathBuf,
}

/// Put back the lockfiles `state` finds changed, or none when it finds other
/// changes too. The path holds the old file or the new one at every moment.
pub(super) fn lockfiles(
    console: &ConsoleSession,
    git_root: &Path,
    slot: &Path,
    checkout: &Path,
    commit: &Commit,
    state: &TreeState,
) -> Result<Vec<Restored>, DevError> {
    let changed = state.restorable_lockfiles(console);
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    // Shown anew each time: what ran in the slot since admission can have
    // moved its HEAD or its gitfile.
    let registration = verified_registration(console, git_root, checkout, commit)?;
    let mut restored = Vec::new();
    for path in changed {
        let dest = checkout.join(&path);
        let mut object = joined(commit.as_str(), OsStr::new(":"));
        object.push(&path);
        // The bytes a checkout writes, so an end-of-line or other filter does
        // not leave the file changed in Git's eyes.
        let committed = crate::git::run_mutation(
            console,
            checkout,
            "cat-file --filters",
            [
                joined("--git-dir=", registration.as_os_str()),
                joined("--work-tree=", checkout.as_os_str()),
                "cat-file".into(),
                "--filters".into(),
                object,
            ],
            &LFS_SKIP,
            &REPOSITORY_ENV,
        )?;
        let Some(mut file) = crate::worktree_lock::open_lock(&dest)? else {
            continue;
        };
        let permissions = file.metadata()?.permissions();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let kept = keep(console, slot, checkout, &bytes)?;
        crate::worktree_lock::install(slot, &dest, &mut committed.as_slice(), Some(permissions))?;
        restored.push(Restored { path, kept });
    }
    Ok(restored)
}

/// Copy a changed lockfile out of the checkout. The slot is writable to
/// whatever runs in it, so an entry already there counts only for its bytes,
/// and a link (a sibling dependency could have this name) is not followed.
fn keep(
    console: &ConsoleSession,
    slot: &Path,
    checkout: &Path,
    bytes: &[u8],
) -> Result<PathBuf, DevError> {
    let dir = slot.join(KEPT);
    if checkout.file_name() == Some(OsStr::new(KEPT)) {
        return Err(DevError::Refused(format!(
            "a checkout named {KEPT} leaves no place to keep its changed Cargo.lock"
        )));
    }
    if !directory_present(&dir)? {
        std::fs::create_dir(&dir)?;
    }
    let path = dir.join(format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes)));
    match path.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            crate::atomic_write::replace_no_follow_logged(console, &path, bytes)
                .map_err(|error| DevError::io_at("cannot keep changed lockfile", &path, error))?;
        }
        Err(error) => return Err(error.into()),
        Ok(_) => {
            let mut held = Vec::new();
            if let Some(mut file) = crate::worktree_lock::open_lock(&path)? {
                file.read_to_end(&mut held)?;
            }
            if held != bytes {
                return Err(DevError::Refused(format!(
                    "{} is not the lockfile its name says; move it away, then rerun",
                    output::path(&path)
                )));
            }
        }
    }
    Ok(path)
}
