//! Cutting a slot's checkout, and what a cut that was cut short leaves.
//!
//! ## The cut
//!
//! `git worktree add` would do all of this in one command, but it holds the
//! registration locked for as long as the files take to write, and a Git
//! killed in that time leaves the lock behind. So the cut runs Git's own steps
//! apart ([`populate`]):
//!
//! 1. `git worktree add --no-checkout` registers an empty checkout. Git has
//!    taken its lock off again by the time it returns.
//! 2. `git reset --hard` in that checkout writes the files, and the index
//!    last. brokkr's own child is the process that writes, with
//!    `checkout.workers=1` so Git starts no other writer, and it dies with
//!    brokkr. Filters and what they start are outside that.
//! 3. The post-checkout hook, the one the origin checkout selects.
//!
//! [`CUTTING_MARK`] stands in the slot from before the first step until
//! admission, and records whether the first step returned.
//!
//! ## What is left when it is cut short
//!
//! While brokkr lives, a stopped or failed second step removes the checkout,
//! as `git worktree add` does. When brokkr itself was killed, a later run
//! finds a marked checkout with no index that can be shown to be its own. That
//! slot is **abandoned**. Nothing about its files tells a half-written one from
//! an edited one, so brokkr never judges, moves or removes it on the way to a
//! run: the commit is cut again beside it, in the slot's next generation
//! (`<commit id>.2`), and `brokkr clean --worktrees` removes both. A marked
//! checkout with an index is one Git finished, and follows the ordinary dirty
//! rule.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use super::{
    GitFile, Registration, Removal, backlink, canonical_or_given, checkout_in, directory_present,
    git_common_dir, git_file, is_slot_name, registrations, remove_one, same_place,
};
use crate::error::DevError;
use crate::git::{Commit, ReadDeadline};
use crate::output::{self, ConsoleSession};

/// The slot entry marking a cut that has not been admitted yet. Written before
/// Git is asked for the checkout and removed once it passed admission, so a
/// cut that failed or was killed partway is never reused as if it were
/// complete. Its text is a [`Mark`].
pub(super) const CUTTING_MARK: &str = ".brokkr-cutting";

/// Where a gitfile naming a registration that is no longer its checkout's is
/// put, out of the checkout ([`detach_stale_gitfiles`]).
pub(super) const DETACHED_GITFILE: &str = ".brokkr-gitfile";

/// The reason Git gives the lock it holds during `git worktree add`.
const GIT_ADD_LOCK: &[u8] = b"initializing";

const REGISTERED: &str = "registered";
const ABANDONED: &str = "abandoned";

pub(super) const LFS_SKIP: [(&str, &str); 1] = [("GIT_LFS_SKIP_DOWNLOAD_ERRORS", "1")];

/// What Git takes its repository, checkout and index from ahead of where it
/// runs. A caller's values name the live checkout, which `git reset --hard`
/// would then reset, so nothing run to write a slot's checkout inherits them.
pub(super) const REPOSITORY_ENV: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
];

/// What [`CUTTING_MARK`] says. An empty one, which is what a brokkr that let
/// `git worktree add` write the files left, says neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Mark {
    /// `git worktree add` returned, so a lock found on the registration is
    /// not Git's own.
    registered: bool,
    /// A later cut passed this slot over. Final: work someone then does in it
    /// does not make it a candidate for reuse or eviction again.
    abandoned: bool,
}

impl Mark {
    pub(super) fn read(slot: &Path) -> Result<Option<Self>, DevError> {
        let path = slot.join(CUTTING_MARK);
        match crate::fs_probe::read_regular(&path, crate::fs_probe::LeafSymlinks::Reject, 1024) {
            Ok(bytes) => {
                let bytes = bytes.unwrap_or_default();
                let says = |word: &str| {
                    bytes
                        .split(|byte| *byte == b'\n')
                        .any(|line| line == word.as_bytes())
                };
                Ok(Some(Self {
                    registered: says(REGISTERED),
                    abandoned: says(ABANDONED),
                }))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(DevError::io_at("cannot read cut mark", &path, error)),
        }
    }

    fn write(self, console: &ConsoleSession, slot: &Path) -> Result<(), DevError> {
        let mut text = String::new();
        for (set, word) in [(self.registered, REGISTERED), (self.abandoned, ABANDONED)] {
            if set {
                text.push_str(word);
                text.push('\n');
            }
        }
        let path = slot.join(CUTTING_MARK);
        crate::atomic_write::replace_no_follow_logged(console, &path, text.as_bytes())
            .map_err(|error| DevError::io_at("cannot write cut mark", &path, error))
    }
}

/// How a checkout's gitfile and the origin's registrations agree.
#[derive(Debug, PartialEq, Eq)]
enum Link {
    /// The gitfile and this registration name each other.
    Live(PathBuf),
    /// The gitfile names a registration of the origin that is gone or that
    /// names another checkout.
    Stale,
    /// No gitfile, another repository's, or links that cannot be read.
    Unshown,
}

/// Never an error: metadata that cannot be read shows nothing, and an
/// interrupted cut's must not stop the commit from being cut elsewhere.
fn link(common: &Path, checkout: &Path) -> Link {
    // A checkout entry that is a link leads to a tree the slot does not hold.
    if !std::fs::symlink_metadata(checkout).is_ok_and(|meta| meta.is_dir()) {
        return Link::Unshown;
    }
    let registration = match git_file(checkout) {
        Ok(GitFile::Linked {
            common: named,
            name,
        }) if named == common => common.join("worktrees").join(name),
        _ => return Link::Unshown,
    };
    match std::fs::symlink_metadata(&registration) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Link::Stale,
        Err(_) => return Link::Unshown,
    }
    match backlink(&registration) {
        Ok(Some(named))
            if canonical_or_given(&named) == canonical_or_given(&checkout.join(".git")) =>
        {
            Link::Live(registration)
        }
        Ok(Some(_)) => Link::Stale,
        Ok(None) | Err(_) => Link::Unshown,
    }
}

/// Whether Git finished writing the files: it writes the index after them.
/// Only an index in a registration that names this checkout says so.
fn index_shown(common: &Path, checkout: &Path) -> bool {
    match link(common, checkout) {
        Link::Live(registration) => std::fs::symlink_metadata(registration.join("index")).is_ok(),
        Link::Stale | Link::Unshown => false,
    }
}

/// What a slot carrying a [`Mark`] holds.
#[derive(Debug, PartialEq, Eq)]
enum Unadmitted {
    /// Git finished the checkout, and the hook or admission failed.
    Finished,
    /// No checkout, and no registration at its path.
    Shell,
    Abandoned,
}

fn unadmitted(
    git_root: &Path,
    common: &Path,
    registered: &[Registration],
    slot: &Path,
    mark: Mark,
) -> Result<Unadmitted, DevError> {
    let checkout = checkout_in(git_root, slot);
    let absent = match std::fs::symlink_metadata(&checkout) {
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error.into()),
    };
    if absent && registered_at(registered, &checkout).is_none() {
        return Ok(Unadmitted::Shell);
    }
    if !mark.abandoned && index_shown(common, &checkout) {
        return Ok(Unadmitted::Finished);
    }
    Ok(Unadmitted::Abandoned)
}

fn registered_at<'a>(registered: &'a [Registration], checkout: &Path) -> Option<&'a Registration> {
    registered
        .iter()
        .find(|r| same_place(Path::new(&r.path), checkout))
}

/// Whether a later cut passed this slot over ([`settle`]).
pub(crate) fn is_abandoned(slot: &Path) -> Result<bool, DevError> {
    Ok(Mark::read(slot)?.is_some_and(|mark| mark.abandoned))
}

/// Whether a lock on this slot's registration can be the one Git takes for
/// the length of `git worktree add`: the mark says the add never returned, and
/// no index shows that it did. The lock's reason is the rest of the evidence
/// ([`is_git_add_lock`]).
pub(super) fn add_was_cut_short(
    console: &ConsoleSession,
    git_root: &Path,
    slot: &Path,
) -> Result<bool, DevError> {
    match Mark::read(slot)? {
        Some(mark) if !mark.registered => {
            let common = git_common_dir(console, git_root)?;
            Ok(!index_shown(&common, &checkout_in(git_root, slot)))
        }
        _ => Ok(false),
    }
}

pub(super) fn is_git_add_lock(reason: &[u8]) -> bool {
    reason == GIT_ADD_LOCK
}

/// A generation name after the first: a full commit id, a dot and a number
/// from 2. Only names brokkr writes, since listing one offers it for removal.
fn generation(name: &str) -> Option<(&str, u32)> {
    let (id, number) = name.split_once('.')?;
    let hex = |b: u8| b.is_ascii_digit() || matches!(b, b'a'..=b'f');
    let parsed: u32 = number.parse().ok()?;
    (matches!(id.len(), 40 | 64)
        && id.bytes().all(hex)
        && parsed >= 2
        && parsed.to_string() == number)
        .then_some((id, parsed))
}

pub(super) fn is_generation_name(name: &str) -> bool {
    generation(name).is_some()
}

fn generation_slot(dir: &Path, commit: &Commit, number: u32) -> PathBuf {
    match number {
        1 => dir.join(commit.as_str()),
        n => dir.join(format!("{}.{n}", commit.as_str())),
    }
}

/// The slot a run at a commit uses.
pub(super) struct Choice {
    pub(super) slot: PathBuf,
    /// Whether the slot is on disk already.
    pub(super) present: bool,
    /// What holds each earlier generation the choice went past.
    passed: Vec<String>,
}

impl Choice {
    pub(super) fn warn(&self, console: &ConsoleSession) {
        for why in &self.passed {
            console.warn(why);
        }
    }
}

/// Pick among the generations of `commit` in `dir`: the first that carries no
/// mark; else the first Git finished, or an empty shell, which are replaced
/// under the ordinary rules; else a new one. A new one goes where nothing is
/// on disk and no locked registration stands, since Git refuses that path and
/// the lock is someone's until they take it off.
pub(super) fn choose(
    console: &ConsoleSession,
    git_root: &Path,
    dir: &Path,
    commit: &Commit,
) -> Result<Choice, DevError> {
    let mut existing = Vec::new();
    if directory_present(dir)? {
        for entry in std::fs::read_dir(dir)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == commit.as_str() {
                existing.push(1);
            } else if let Some((id, number)) = generation(name)
                && id == commit.as_str()
            {
                existing.push(number);
            }
        }
    }
    existing.sort_unstable();
    let present = |slot| Choice {
        slot,
        present: true,
        passed: Vec::new(),
    };
    let mut marked = Vec::new();
    for &number in &existing {
        let slot = generation_slot(dir, commit, number);
        directory_present(&slot)?;
        match Mark::read(&slot)? {
            None => return Ok(present(slot)),
            Some(mark) => marked.push((slot, mark)),
        }
    }
    let registered = registrations(console, git_root)?;
    let mut passed = Vec::new();
    if !marked.is_empty() {
        let common = git_common_dir(console, git_root)?;
        for (slot, mark) in marked {
            if unadmitted(git_root, &common, &registered, &slot, mark)? != Unadmitted::Abandoned {
                return Ok(present(slot));
            }
            let checkout = checkout_in(git_root, &slot);
            let alone = match link(&common, &checkout) {
                Link::Live(_) => format!(
                    "; `git worktree remove --force --force {}` removes it alone",
                    output::path(&checkout)
                ),
                Link::Stale | Link::Unshown => String::new(),
            };
            passed.push(format!(
                "an earlier cut of {} was interrupted; in case it holds work its checkout is kept \
                 at {} (`brokkr clean --worktrees` removes it{alone})",
                commit.short(),
                output::path(&checkout)
            ));
        }
    }
    let mut number = 1;
    let slot = loop {
        let slot = generation_slot(dir, commit, number);
        let checkout = checkout_in(git_root, &slot);
        if !existing.contains(&number) {
            match registered_at(&registered, &checkout) {
                Some(found) if found.lock.is_some() => passed.push(format!(
                    "Git has a locked worktree registered at {}, whose directory is gone; \
                     `git worktree unlock` and `git worktree prune` clear it",
                    output::path(&checkout)
                )),
                _ => break slot,
            }
        }
        number += 1;
    };
    Ok(Choice {
        slot,
        present: false,
        passed,
    })
}

/// Before a cut can take a registration name and before eviction counts the
/// slots of `dir`: record the abandoned ones, remove the shells, and detach
/// gitfiles whose registration is gone. The first two are housekeeping about
/// other slots, so a failure there is a warning. A gitfile that has to go and
/// cannot refuses the cut, which would take the name it holds.
pub(super) fn settle(
    console: &ConsoleSession,
    lock: &crate::lockfile::LockGuard,
    git_root: &Path,
    dir: &Path,
    cutting: &Path,
) -> Result<(), DevError> {
    let common = git_common_dir(console, git_root)?;
    let warn = |slot: &Path, result: Result<(), DevError>| match result {
        Err(DevError::Interrupted) => Err(DevError::Interrupted),
        Err(error) => {
            console.warn(&format!(
                "could not settle the interrupted cut at {}: {error}",
                output::path(slot)
            ));
            Ok(())
        }
        Ok(()) => Ok(()),
    };
    let marked = marked_slots(dir, cutting);
    if !marked.is_empty() {
        let registered = registrations(console, git_root)?;
        for slot in marked {
            let settled = settle_one(console, lock, git_root, &common, &registered, &slot);
            warn(&slot, settled)?;
        }
    }
    // Git shares registration names across the repository, and names one after
    // the checkout directory, so slots under every key are looked at.
    let Some(container) = dir.parent() else {
        return Ok(());
    };
    for key in real_dirs(container).unwrap_or_default() {
        for slot in marked_slots(&key, cutting) {
            detach_stale_gitfiles(console, &common, &slot)?;
        }
    }
    Ok(())
}

fn settle_one(
    console: &ConsoleSession,
    lock: &crate::lockfile::LockGuard,
    git_root: &Path,
    common: &Path,
    registered: &[Registration],
    slot: &Path,
) -> Result<(), DevError> {
    let Some(mark) = Mark::read(slot)? else {
        return Ok(());
    };
    match unadmitted(git_root, common, registered, slot, mark)? {
        Unadmitted::Finished => {}
        Unadmitted::Shell => {
            if let kept @ Removal::Kept { .. } = remove_one(console, lock, git_root, slot)? {
                console.detail(&format!("worktree {} {kept}", output::path(slot)));
            }
        }
        Unadmitted::Abandoned if mark.abandoned => {}
        Unadmitted::Abandoned => {
            let path = slot.join(CUTTING_MARK);
            let _claim = crate::reservations::Mutation::claim(console, &[&path], &[])?;
            Mark {
                abandoned: true,
                ..mark
            }
            .write(console, slot)?;
        }
    }
    Ok(())
}

/// Take a gitfile out of a checkout whose registration is gone. Git gives a
/// free registration name to the next worktree with the same directory name,
/// and the old checkout would then work on the new one's index and HEAD.
fn detach_stale_gitfiles(
    console: &ConsoleSession,
    common: &Path,
    slot: &Path,
) -> Result<(), DevError> {
    let checkouts = real_dirs(slot)
        .map_err(|error| DevError::io_at("cannot list interrupted cut", slot, error))?;
    for checkout in checkouts {
        if link(common, &checkout) != Link::Stale {
            continue;
        }
        let gitfile = checkout.join(".git");
        let detached = (1..)
            .map(|n| match n {
                1 => slot.join(DETACHED_GITFILE),
                n => slot.join(format!("{DETACHED_GITFILE}.{n}")),
            })
            .find(|path| {
                path.symlink_metadata()
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            })
            .ok_or_else(|| DevError::Internal(format!("no free name in {}", output::path(slot))))?;
        let _claim = crate::reservations::Mutation::claim(console, &[&gitfile, &detached], &[])?;
        crate::cargo_config_strip::transaction::rename_noreplace(&gitfile, &detached)
            .map_err(|error| DevError::io_at("cannot detach stale gitfile", &gitfile, error))?;
        console.warn(&format!(
            "{} is no longer registered with Git; its .git file is now {}",
            output::path(&checkout),
            output::path(&detached)
        ));
    }
    Ok(())
}

fn real_dirs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// The slots in a checkout key's directory that carry a mark. A directory
/// under any other name is not brokkr's, whatever is in it. A key that cannot
/// be listed, perhaps another project's, offers none.
fn marked_slots(dir: &Path, cutting: &Path) -> Vec<PathBuf> {
    real_dirs(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|slot| {
            slot.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| is_slot_name(name) || is_generation_name(name))
        })
        .filter(|slot| slot != cutting && slot.join(CUTTING_MARK).symlink_metadata().is_ok())
        .collect()
}

/// Make the checkout of `commit` in an absent slot. The mark stays, for the
/// caller to remove after admission.
pub(super) fn populate(
    console: &ConsoleSession,
    lock: &crate::lockfile::LockGuard,
    git_root: &Path,
    slot: &Path,
    commit: &Commit,
) -> Result<(), DevError> {
    let checkout = checkout_in(git_root, slot);
    std::fs::create_dir_all(slot)?;
    Mark::default().write(console, slot)?;
    crate::git::run_mutation(
        console,
        git_root,
        "worktree add",
        [
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--no-checkout"),
            OsStr::new("--detach"),
            OsStr::new("--"),
            checkout.as_os_str(),
            OsStr::new(commit.as_str()),
        ],
        &LFS_SKIP,
        &[],
    )?;
    let registration = verified_registration(console, git_root, &checkout, commit)?;
    Mark {
        registered: true,
        ..Mark::default()
    }
    .write(console, slot)?;
    // A suppressed LFS download error can leave pointer text in a usable
    // checkout. `admit` reports the pointer text it finds.
    let written = crate::git::run_mutation(
        console,
        &checkout,
        "reset --hard",
        [
            joined("--git-dir=", registration.as_os_str()),
            joined("--work-tree=", checkout.as_os_str()),
            "-c".into(),
            "checkout.workers=1".into(),
            "reset".into(),
            "--hard".into(),
            "--no-recurse-submodules".into(),
        ],
        &LFS_SKIP,
        &REPOSITORY_ENV,
    );
    if let Err(error) = written {
        // Both say that no child writes there: it was reaped, or a stop
        // refused its launch. No other failure can promise that.
        if matches!(error, DevError::Interrupted | DevError::Subprocess { .. })
            && std::fs::symlink_metadata(registration.join("index"))
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            discard(console, lock, git_root, slot);
        }
        return Err(error);
    }
    post_checkout(console, git_root, &checkout, commit)
}

/// The registration of `checkout`, shown to be its own and at `commit`: a Git
/// command that writes files, `git reset --hard` above all, must have no way to
/// reach any other checkout.
pub(super) fn verified_registration(
    console: &ConsoleSession,
    git_root: &Path,
    checkout: &Path,
    commit: &Commit,
) -> Result<PathBuf, DevError> {
    let common = git_common_dir(console, git_root)?;
    let Link::Live(registration) = link(&common, checkout) else {
        return Err(DevError::Refused(format!(
            "Git has no worktree of {} registered at {}",
            output::path(git_root),
            output::path(checkout)
        )));
    };
    let head = crate::git::run_mutation(
        console,
        checkout,
        "rev-parse HEAD",
        [
            joined("--git-dir=", registration.as_os_str()),
            "rev-parse".into(),
            "--verify".into(),
            "HEAD".into(),
        ],
        &[],
        &REPOSITORY_ENV,
    )?;
    if head.trim_ascii_end() != commit.as_str().as_bytes() {
        return Err(DevError::Refused(format!(
            "the worktree Git registered at {} is not at {}",
            output::path(checkout),
            commit.as_str()
        )));
    }
    Ok(registration)
}

/// Remove what a stopped or failed checkout wrote, as `git worktree add` does.
/// It is not a stop's to cancel, and a second signal still ends brokkr. What
/// stays then is an abandoned slot.
fn discard(
    console: &ConsoleSession,
    lock: &crate::lockfile::LockGuard,
    git_root: &Path,
    slot: &Path,
) {
    let _cleanup = crate::shutdown::CleanupScope::enter();
    let why = match remove_one(console, lock, git_root, slot) {
        Ok(Removal::Removed) => return,
        Ok(kept) => kept.to_string(),
        Err(error) => error.to_string(),
    };
    console.warn(&format!(
        "the unfinished worktree at {} was not removed ({why})",
        output::path(slot)
    ));
}

/// Run the post-checkout hook as `git worktree add` does after a checkout: the
/// hook the origin checkout selects, not one the commit holds, standing in the
/// new checkout, with the null ID as the previous HEAD.
fn post_checkout(
    console: &ConsoleSession,
    git_root: &Path,
    checkout: &Path,
    commit: &Commit,
) -> Result<(), DevError> {
    let hooks = crate::git::run_read(
        console,
        git_root,
        "rev-parse --git-path hooks",
        ["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
        &[],
        ReadDeadline::Standard,
    )?;
    let hooks = hooks.strip_suffix(b"\n").unwrap_or(&hooks);
    crate::git::run_mutation(
        console,
        checkout,
        "hook run post-checkout",
        [
            OsString::from("-c"),
            joined("core.hooksPath=", OsStr::from_bytes(hooks)),
            "hook".into(),
            "run".into(),
            "--ignore-missing".into(),
            "post-checkout".into(),
            "--".into(),
            "0".repeat(commit.as_str().len()).into(),
            commit.as_str().into(),
            "1".into(),
        ],
        &LFS_SKIP,
        &REPOSITORY_ENV,
    )?;
    Ok(())
}

pub(super) fn joined(prefix: &str, value: &OsStr) -> OsString {
    let mut arg = OsString::from(prefix);
    arg.push(value);
    arg
}

#[cfg(test)]
mod tests;
