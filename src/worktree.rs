//! Git worktrees for retroactive runs (`--commit`).
//!
//! Creates a persistent worktree at a specific commit so we can build old
//! code while keeping data paths and the results DB in the main tree.
//! Worktrees are reused across runs and garbage-collected via `brokkr clean
//! --worktrees`.
//!
//! ## Placement
//!
//! Every worktree lives under one fixed container, `~/.brokkr/worktrees/`:
//!
//! ```text
//! ~/.brokkr/worktrees/<checkout key>/<commit id>/    the slot
//!     <checkout name>/                                the git worktree
//!     <dep>  ->  <live parent>/<dep>                  one per path dep leaving the repo
//!     .brokkr-target  ->  <effective target>/brokkr-worktrees/<checkout key>/<commit id>
//! ```
//!
//! **One container that exists before the run starts** is the only shape a
//! sandboxed agent's writable roots can express: those are bind mounts of
//! existing directories, so a worktree cut as a sibling of the project
//! (`~/Programs/.brokkr-worktree-*`, the old layout) writes a new entry into
//! `~/Programs` itself, which no grant short of all of `~/Programs` covers.
//! `~/.brokkr` is already granted, since the lock lives there.
//!
//! Not `<project>/.brokkr/worktrees/`, which would be a single grant too: cargo
//! searches *upward* from a package for its workspace root, so a checked-out
//! crate without a `[workspace]` of its own would find the live project's
//! `Cargo.toml` above it and refuse to build. Nothing above `~/.brokkr` has a
//! manifest.
//!
//! **The checkout key** includes a 128-bit hash of the canonical build root.
//! Existing slots under the earlier 32-bit key stay in place so their Git
//! registrations, target links and retention records keep resolving.
//!
//! **The checkout sits one level down in its slot** so relative path
//! dependencies (`../pbfhogg`) keep resolving: `<slot>/<name>/../pbfhogg` is
//! `<slot>/pbfhogg`, a symlink to the live sibling. [`sibling_links`] derives
//! and checks placements from the commit's own manifests on every admission.
//! The slot can supply siblings up to one level outside the repo.
//!
//! **The target dir is not in the slot.** It lives under the live project's
//! *effective* target dir (`cargo metadata`'s `target_directory`, which already
//! accounts for `CARGO_TARGET_DIR`, `build.target-dir` and a `target` symlink),
//! so a worktree build lands on the same disk as every other build of the
//! project. The worktree cut checks the slot parent and Git's registration
//! directory. Slot setup checks the directories it will create or add links
//! to. Cargo builds check the final recipe's directories before compiling.
//! Each worktree still gets its own directory there: sharing one with the
//! live tree lets a reused worktree re-link a stale binary (see
//! `build::cargo_build`). Builds are pinned to the destination constructed
//! under the origin checkout's current target root ([`isolated_target_dir`]);
//! the `.brokkr-target` link is derived from it for people browsing the slot
//! and is read only as a consistency check, never as the place to build.
//!
//! ## Admission and removal
//!
//! Admission checks that the checkout is pristine after cargo config recovery
//! and then finds the tracked files left as LFS pointers
//! ([`crate::worktree_lfs`]). A cut checks capacity before it has Git write
//! the checkout with `GIT_LFS_SKIP_DOWNLOAD_ERRORS=1`, so
//! an object the LFS server can't serve stays a pointer instead of failing
//! the checkout. How the cut is made, and what a cut that was interrupted
//! leaves, is [`cut`].
//!
//! [`remove_one`] is the one slot removal (target dir, worktree, links), used
//! by [`purge_all`], retention eviction and `create`'s stale replacement; the
//! last two first require a readable worktree with no [`unsaved_work`].
//! [`list`] must be given the build root, since the checkout key derives from
//! it.

use crate::output::ConsoleSession;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use crate::error::DevError;
use crate::maintenance::ScanErrors;
use crate::output;

mod cut;
mod restore;

pub(crate) use cut::is_abandoned;
use cut::{CUTTING_MARK, DETACHED_GITFILE};

/// The slot entry linking to the worktree's isolated target dir.
const TARGET_LINK: &str = ".brokkr-target";

/// The directory under the project's effective target dir that holds the
/// worktrees' isolated target dirs.
const TARGET_SUBDIR: &str = crate::target_namespace::WORKTREES;

/// Name prefix of the legacy sibling layout
/// (`<parent>/.brokkr-worktree-<project>-<short>`). Only `clean --worktrees`
/// still looks for these, so worktrees cut before the move are not orphaned.
pub const LEGACY_PREFIX: &str = ".brokkr-worktree-";

/// `~/.brokkr/worktrees`; one scratch directory per process under `cfg(test)`.
fn container() -> Result<PathBuf, DevError> {
    #[cfg(test)]
    {
        static CONTAINER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        Ok(CONTAINER
            .get_or_init(|| crate::test_scratch::SCRATCH.dir("worktree", "container"))
            .clone())
    }
    #[cfg(not(test))]
    crate::user_dirs::worktrees().ok_or_else(|| {
        DevError::Config(
            "$HOME is not set or is empty - cannot locate the worktree container".into(),
        )
    })
}

/// The checkout's directory name (`piners`).
fn checkout_name(git_root: &Path) -> String {
    // Keep the spelling that existing slots, Git registrations and worktree
    // records use for non-UTF-8 checkouts. A new spelling needs layout recovery.
    git_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_owned()
}

/// The current directory for new slots and the earlier directory, in order.
pub(crate) fn checkout_dirs(git_root: &Path) -> Result<[PathBuf; 2], DevError> {
    checkout_dirs_at(&container()?, git_root)
}

fn checkout_dirs_at(root: &Path, git_root: &Path) -> Result<[PathBuf; 2], DevError> {
    let canonical = std::fs::canonicalize(git_root).map_err(|error| {
        DevError::Io(std::io::Error::new(
            error.kind(),
            format!(
                "cannot canonicalize checkout {}: {error}",
                output::path(git_root)
            ),
        ))
    })?;
    let bytes = canonical.as_os_str().as_encoded_bytes();
    // Aliases with different basenames share a hash but can have separate
    // slots because the readable stem comes from the supplied spelling.
    let name = checkout_name(git_root);
    let current = xxhash_rust::xxh3::xxh3_128(bytes);
    let legacy = xxhash_rust::xxh3::xxh3_64(bytes) >> 32;
    // Leave room for the current hash in a 255-byte filename component.
    let stem = &name[..name.floor_char_boundary(255 - 33)];
    Ok([
        root.join(format!("{stem}-{current:032x}")),
        root.join(format!("{name}-{legacy:08x}")),
    ])
}

/// The git worktree inside a slot.
pub fn checkout_in(git_root: &Path, slot: &Path) -> PathBuf {
    slot.join(checkout_name(git_root))
}

/// A slot's name in `.brokkr/worktrees.toml`: `<checkout key>/<commit id>`.
pub fn record_name(slot: &Path) -> Option<String> {
    let id = slot.file_name()?.to_str()?;
    let key = slot.parent()?.file_name()?.to_str()?;
    Some(format!("{key}/{id}"))
}

/// Slot checkouts this process admitted, by canonical path, with the build
/// root each was cut from. Filled by [`Worktree::create`] on both its reuse
/// and cut paths, so a `--commit` run never has to rediscover its origin.
static ADMITTED: std::sync::Mutex<std::collections::BTreeMap<PathBuf, PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn canonical_or_given(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The slot checkout `build_root` is in (itself or a directory inside it),
/// with the canonical container, compared physically on both sides. Slot-ness
/// is positional: only brokkr creates entries three levels into its own
/// container. Without a container (HOME unset or empty) slot-ness cannot be
/// told, which is an error, never "not a slot".
fn slot_checkout(build_root: &Path) -> Result<Option<(PathBuf, PathBuf)>, DevError> {
    let container = canonical_or_given(&container()?);
    let root = canonical_or_given(build_root);
    Ok(root
        .ancestors()
        .find(|dir| {
            dir.parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .is_some_and(|above| above == container)
        })
        .map(|checkout| (checkout.to_owned(), container)))
}

/// Whether `build_root` is inside a worktree slot's checkout; an error when
/// the container cannot be located.
pub(crate) fn in_slot(build_root: &Path) -> Result<bool, DevError> {
    Ok(slot_checkout(build_root)?.is_some())
}

/// Where a build in a tree must put its target, as [`isolated_target_dir_with`]
/// decides it.
pub(crate) enum SlotTarget {
    /// A worktree slot's verified destination.
    Pinned(PathBuf),
    /// Not in a slot: the tree's own config decides.
    Ordinary,
    /// The container cannot be located (HOME unset or empty), so whether the
    /// tree is a slot is unknown. The reason is the container error.
    Undetermined(String),
}

/// The target dir a build in `build_root` must use, when `build_root` is in a
/// worktree brokkr cut; `None` for every other tree, which keeps whatever
/// target dir its own config gives it. When slot-ness cannot be told (no
/// worktree container without HOME) this refuses: a build never guesses
/// ordinary placement for what may be a slot.
///
/// The answer is the destination constructed under the *origin* checkout's
/// current Cargo target root, never the slot's [`TARGET_LINK`] path: the link
/// is read once, as a consistency check against that construction, so
/// repointing it later cannot redirect a build. A link that disagrees (a
/// former target root, a hand edit), a missing link or destination, or an
/// origin that cannot be established refuses the build.
///
/// The origin is the build root [`Worktree::create`] was given in this
/// process, or else, for a command run inside the slot, the checkout whose
/// Git registration this one is, accepted only when the slot's key is that
/// checkout's own. A slot cut from a linked Git worktree, a repo
/// subdirectory or a checkout with a separate Git directory has no such cold
/// origin, so direct commands in it refuse; `--commit` from the origin works.
///
/// Used by the shared Cargo build and discovery helpers and `brokkr crit` to
/// pin `CARGO_TARGET_DIR`, which overrides any inherited `build.target-dir` or
/// exported `CARGO_TARGET_DIR` that would otherwise put the worktree's build
/// in the live tree's target. Only brokkr's own pin is covered: a target dir
/// the operator names explicitly is theirs. Ancestors of the destination
/// replaced by a non-brokkr process between this check and Cargo's use are
/// not defended; the global hold serializes brokkr commands only.
///
/// No allocation marker or separate slot record backs this. Stamping a
/// destination that only sits at the constructed name would turn a placement
/// check into an ownership claim, and a marker naming the slot cannot tell a
/// current allocation from one under a former target root, so it could not
/// authorize removing that one either. Moving the targets into a marked cache
/// root would strand every existing slot's target for the same gain.
pub fn isolated_target_dir(
    console: &ConsoleSession,
    build_root: &Path,
) -> Result<Option<PathBuf>, DevError> {
    match isolated_target_dir_with(build_root, |origin| origin_target_root(console, origin))? {
        SlotTarget::Pinned(dir) => Ok(Some(dir)),
        SlotTarget::Ordinary => Ok(None),
        SlotTarget::Undetermined(reason) => Err(DevError::Config(format!(
            "cannot tell whether {} is a worktree slot: {reason}",
            output::path(build_root)
        ))),
    }
}

/// Cargo's target root in the checkout a slot is cut from.
///
/// The command's tree edits are in the slot, so the origin's own pin is in
/// place here. Under `disable_toolchain` Cargo is given the toolchain rustup
/// selects without it ([`origin_toolchain`]). `strip_rustflags` needs no such
/// care: flags do not decide where the target root is.
pub(crate) fn origin_target_root(
    console: &ConsoleSession,
    origin: &Path,
) -> Result<PathBuf, DevError> {
    let toolchain = origin_toolchain(console, origin)?;
    let env = toolchain
        .as_deref()
        .map(|toolchain| (crate::toolchain::TOOLCHAIN_ENV, toolchain));
    let metadata = crate::cargo::metadata::load(
        console,
        origin,
        crate::cargo::metadata::Query::workspace(),
        env.as_slice(),
        None,
    )?;
    Ok(PathBuf::from(&metadata.target_directory))
}

/// The toolchain to name for a Cargo query in `origin`, `None` where rustup
/// may read the checkout as it is: the config hides no pins, there is none,
/// or this command has already hidden it, as `clean` run from the origin has.
///
/// Cache a successful answer per checkout and command. Asking moves the pin aside for a
/// moment, and a run asks for its target root many times. A command without
/// the lock may not move it and gets `None`.
pub(crate) fn origin_toolchain(
    console: &ConsoleSession,
    origin: &Path,
) -> Result<Option<String>, DevError> {
    type Answer = Result<Option<String>, std::sync::Arc<DevError>>;
    static ASKED: std::sync::Mutex<std::collections::BTreeMap<PathBuf, Answer>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let pinned = || {
        crate::toolchain::FILES
            .iter()
            .any(|name| origin.join(name).symlink_metadata().is_ok())
    };
    if !crate::context::hides_toolchain_pins() {
        return Ok(None);
    }
    // Held while rustup is asked: a second edit of the checkout is refused.
    let mut asked = ASKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(toolchain) = asked.get(origin) {
        return toolchain.as_ref().cloned().map_err(DevError::from_shared);
    }
    if !pinned() || crate::tree_policy::is_reserved(origin) {
        return Ok(None);
    }
    let lock = match crate::lockfile::hold_for_new_work() {
        Ok(lock) => lock,
        Err(crate::lockfile::NoHold::Absent) => return Ok(None),
        Err(crate::lockfile::NoHold::Stopped) => {
            crate::lockfile::announce_stopped(console);
            return Err(DevError::Interrupted);
        }
    };
    // Only env bounds the whole diagnostic to one attempt, including any
    // probe during lock acquisition. Builds can retry a transient failure.
    let answer =
        crate::toolchain::selected_without_pin(console, &lock, origin).map_err(std::sync::Arc::new);
    if answer.is_ok() || matches!(crate::cli::invocation(), Ok(crate::cli::CommandId::Env)) {
        asked.insert(origin.to_owned(), answer.clone());
    }
    answer.map_err(|error| DevError::from_shared(&error))
}

/// [`isolated_target_dir`] with the origin's Cargo target root found by
/// `target_root`, for a caller that bounds its own Cargo query, and with an
/// unlocatable container kept apart from every other failure as
/// [`SlotTarget::Undetermined`], for a read-only caller that may describe
/// ordinary placement under that caveat. An origin or link that cannot be
/// verified is still an error.
pub(crate) fn isolated_target_dir_with(
    build_root: &Path,
    target_root: impl FnOnce(&Path) -> Result<PathBuf, DevError>,
) -> Result<SlotTarget, DevError> {
    // A test's cargo fixture builds in its own target, never the outer
    // test build's (`test_scratch::cargo_fixture_target`).
    #[cfg(test)]
    if let Some(target) = crate::test_scratch::cargo_fixture_target(build_root) {
        return Ok(SlotTarget::Pinned(target));
    }
    let (checkout, container) = match slot_checkout(build_root) {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(SlotTarget::Ordinary),
        Err(DevError::Config(reason)) => return Ok(SlotTarget::Undetermined(reason)),
        Err(error) => return Ok(SlotTarget::Undetermined(error.to_string())),
    };
    let slot = checkout.parent().unwrap_or(&checkout);
    let admitted = ADMITTED
        .lock()
        .ok()
        .and_then(|map| map.get(&checkout).cloned());
    let origin = match admitted {
        Some(origin) => origin,
        None => cold_origin(&container, &checkout)?.ok_or_else(|| {
            DevError::Refused(format!(
                "cannot tell which checkout cut the worktree at {}, so its target dir \
                 cannot be verified; run it with --commit from that checkout instead",
                output::path(&checkout)
            ))
        })?,
    };
    let target_link = slot.join(TARGET_LINK);
    let linked = std::fs::read_link(&target_link).map_err(|error| {
        DevError::Io(io::Error::new(
            error.kind(),
            format!(
                "cannot read worktree target link {}: {error}",
                output::path(&target_link)
            ),
        ))
    })?;
    let base = target_root(&origin)?;
    let dest = target_destination(&base, slot, Some(&linked))?
        .ok_or_else(|| unverified_link(&target_link))?;
    if !directory_present(&dest)? {
        return Err(DevError::Refused(format!(
            "worktree target dir {} is missing; rerun with --commit from {} to recreate it",
            output::path(&dest),
            output::path(&origin)
        )));
    }
    Ok(SlotTarget::Pinned(dest))
}

fn unverified_link(target_link: &Path) -> DevError {
    DevError::Refused(format!(
        "worktree target link {} does not point into Cargo's current target root; \
         remove the link or run `brokkr clean --worktrees`, then rerun",
        output::path(target_link)
    ))
}

/// The build root a slot checkout was cut from, recovered from Git alone:
/// the checkout's registration must point back at it, the repository's
/// common dir must be a `.git` directory, and the slot's key must be the
/// hash of that directory's parent with the checkout named after it.
fn cold_origin(container: &Path, checkout: &Path) -> Result<Option<PathBuf>, DevError> {
    let Some(registration) = git_registration(checkout)? else {
        return Ok(None);
    };
    let Some(named) = backlink(&registration)? else {
        return Ok(None);
    };
    if canonical_or_given(&named) != canonical_or_given(&checkout.join(".git")) {
        return Ok(None);
    }
    let Some(common) = registration.parent().and_then(Path::parent) else {
        return Ok(None);
    };
    if common.file_name() != Some(OsStr::new(".git")) {
        return Ok(None);
    }
    let Some(origin) = common.parent() else {
        return Ok(None);
    };
    let Some(key) = checkout.parent().and_then(Path::parent) else {
        return Ok(None);
    };
    let keyed = checkout_dirs_at(container, origin)?
        .iter()
        .any(|dir| dir == key);
    let named_after = checkout.file_name() == Some(OsStr::new(&checkout_name(origin)));
    Ok((keyed && named_after).then(|| origin.to_owned()))
}

/// The gitfile a registration says is its own; `None` when it says nothing.
fn backlink(registration: &Path) -> Result<Option<PathBuf>, DevError> {
    let named = match crate::fs_probe::read_regular(
        &registration.join("gitdir"),
        crate::fs_probe::LeafSymlinks::Reject,
        GITFILE_LIMIT,
    ) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let named = named.strip_suffix(b"\n").unwrap_or(&named);
    // Git writes a relative backlink against the registration directory
    // under `worktree.useRelativePaths`.
    Ok((!named.is_empty()).then(|| registration.join(OsStr::from_bytes(named))))
}

/// A persistent git worktree checked out at a specific commit.
///
/// Created on demand by `Worktree::create` and reused on subsequent runs at
/// the same commit. Use `brokkr clean --worktrees` to garbage collect.
pub struct Worktree {
    /// Historical build directory inside the Git checkout.
    pub path: PathBuf,
    /// Git registration root immediately below the slot.
    pub checkout: PathBuf,
    /// The commit admission showed the checkout to be at.
    full_commit: crate::git::Commit,
    /// Fixed-width commit abbreviation.
    pub commit: crate::git::ShortCommit,
    /// First line of the commit message.
    pub subject: String,
    /// The slot's key in `.brokkr/worktrees.toml` ([`record_name`]).
    pub record_name: String,
    /// Tracked files left as Git LFS pointers, observed at admission
    /// ([`crate::worktree_lfs`]); empty when there are none.
    pub lfs_pointers: Vec<crate::worktree_lfs::Pointer>,
    /// Where the checkout's root `Cargo.lock` came from, settled at admission
    /// ([`crate::worktree_lock::seed`]).
    pub lockfile: crate::worktree_lock::Source,
}

/// Map the live invocation into the verified checkout without following
/// historical symlinks out of the tree or falling back to an ancestor package.
fn historical_build(
    live_repo: &Path,
    live_build: &Path,
    checkout: &Path,
) -> Result<Option<PathBuf>, DevError> {
    let live = live_build.canonicalize()?;
    let relative = live.strip_prefix(live_repo).map_err(|_| {
        DevError::Config(format!(
            "{} lies outside its Git checkout",
            output::path(&live)
        ))
    })?;
    let mut build = checkout.to_owned();
    for component in relative {
        build.push(component);
        if !directory_present(&build)? {
            return Ok(None);
        }
    }
    Ok(Some(build))
}

impl Worktree {
    /// Create a worktree of `git_root` at the given commit ref (hash, branch,
    /// tag, HEAD~N, etc.), or reuse the one already there.
    ///
    /// Reuse requires the checkout to be **pristine**, but for a tracked
    /// `Cargo.lock`, which cargo rewrites and [`restore`] puts back. The
    /// container is writable to sandboxed agents, so a worktree can be edited
    /// between runs, and a run reusing an edited one would measure modified
    /// code under the commit's name. That fails the run with the path rather
    /// than resetting it: nobody should be working in a worktree, but if
    /// someone is, deleting their work is not brokkr's call.
    ///
    /// `before_cut` runs only when a worktree is about to be *cut* - never on
    /// reuse - and is handed the slot about to be (re)created. It is the
    /// retention hook ([`crate::worktree_record::enforce`]): eviction belongs to
    /// growth, and a reuse does not grow anything. Passing the slot lets
    /// eviction leave it out of the count and out of the victim list, so the
    /// worktree about to be replaced is never evicted as a bystander. The
    /// hook runs after a stale slot is removed, or a lost Git registration at
    /// the checkout path is cleared, so a cut that must refuse evicts nothing.
    ///
    /// A cut checks capacity where Git writes the checkout and registration.
    ///
    /// The caller must hold the global lock: this removes and creates
    /// directories another brokkr may be building in.
    pub fn create(
        console: &ConsoleSession,
        lock: &crate::lockfile::LockGuard,
        git_root: &Path,
        commit_ref: &str,
        before_cut: impl FnOnce(&crate::lockfile::LockGuard, &Path),
    ) -> Result<Self, DevError> {
        // The origin of a slot is a live checkout: a slot cut from inside
        // another would key and place its target from a worktree.
        if in_slot(git_root)? {
            return Err(DevError::Refused(format!(
                "{} is inside a brokkr worktree; run --commit from the checkout it was cut from",
                output::path(git_root)
            )));
        }
        let full_hash = crate::git::resolve_commit(console, git_root, commit_ref)?;
        let short = full_hash.short();
        let subject = crate::git::commit_subject(console, git_root, &full_hash)?;

        let [dir, legacy_dir] = checkout_dirs(git_root)?;
        directory_present(&dir)?;
        // Settled before anything reads the checkout, since an interrupted
        // cut's can hold nothing a later step would accept.
        let choice = cut::choose(console, git_root, &dir, &full_hash)?;
        let stale = choice.present;
        let legacy = if stale {
            None
        } else {
            reusable_legacy_slot(console, git_root, &legacy_dir, &full_hash)?
        };
        let reused_legacy = legacy.is_some();
        let slot = legacy.unwrap_or_else(|| choice.slot.clone());
        let checkout = checkout_in(git_root, &slot);
        let record_name = record_name(&slot).ok_or_else(|| {
            DevError::Config(format!("bad worktree slot {}", crate::output::path(&slot)))
        })?;

        // A run that died while its cargo config was filtered left the
        // checkout in a state only recovery can read; put it back before any
        // cleanliness question is asked of it, or it reads as modified and is
        // refused forever. Policy-independent, and a no-op without leftovers.
        // Under a reservation, so a checkout this command is editing (or one
        // sharing its `.cargo`) refuses instead of having its live edit undone.
        let has_checkout = directory_present(&checkout)?;
        if has_checkout {
            lock.recover_tree(&checkout)?;
            let repo = crate::git::checkout_root(console, git_root)?;
            if let Some(build) = historical_build(&repo, git_root, &checkout)?
                && build != checkout
            {
                lock.recover_tree(&build)?;
            }
        }

        // Reuse path: if a worktree already exists here and its HEAD matches
        // the requested commit, skip remove + re-add.
        if reused_legacy
            || (stale && has_checkout && complete_at(console, &slot, &checkout, &full_hash)?)
        {
            // The caller names the commit once; reuse vs cut is log narration.
            // `detail_or_console`: `run`, `verify` and `sync` take `--commit`
            // without opening a run log.
            console.detail_or_console(&format!("reusing worktree for {short} ({subject})"));
            return Self::admit(console, git_root, &slot, &full_hash, subject, record_name);
        }

        // A missing checkout, a cut that was not admitted or a different
        // commit makes the slot stale. Replacement goes through the same rule
        // eviction obeys, with a failed read refusing replacement.
        // remove_one below also checks active serve pins before removing it.
        if stale
            && has_checkout
            && let Some(work) = unsaved_work(console, git_root, &slot)?
        {
            return Err(DevError::Refused(format!(
                "worktree at {} is not a complete checkout of {short} and has {work}; refusing \
                 to replace it. Put the work on a branch or move it out, then rerun",
                crate::output::path(&checkout)
            )));
        }

        check_cut_capacity(console, git_root, &dir)?;

        // The path is made free before the cut hook, so a replacement that
        // must refuse (a serve pin, a Git lock, a launch lease, a backup)
        // evicts nothing on the way. A slot that is gone can still leave a
        // Git registration at the checkout path, which `git worktree add`
        // refuses, so that is checked on every cut.
        if stale {
            console.run_msg(&format!(
                "removing stale worktree at {}",
                crate::output::path(&slot)
            ));
            if let Removal::Kept { why, .. } = remove_one(console, lock, git_root, &slot)? {
                return Err(DevError::Refused(format!(
                    "cannot replace the stale worktree at {}: {why}",
                    crate::output::path(&slot)
                )));
            }
        } else {
            free_registration(console, git_root, &checkout)?;
        }

        choice.warn(console);
        cut::settle(console, lock, git_root, &dir, &slot)?;
        before_cut(lock, &slot);

        console.detail_or_console(&format!(
            "creating worktree for {short} ({subject}); it is persistent, `brokkr clean --worktrees` removes it"
        ));

        cut::populate(console, lock, git_root, &slot, &full_hash)?;
        let tree = Self::admit(console, git_root, &slot, &full_hash, subject, record_name)?;
        std::fs::remove_file(slot.join(CUTTING_MARK))?;
        Ok(tree)
    }
}

/// Record `git_root` as the origin of an admitted checkout ([`ADMITTED`]).
fn admitted(checkout: &Path, git_root: &Path) {
    if let Ok(mut map) = ADMITTED.lock() {
        map.insert(canonical_or_given(checkout), git_root.to_owned());
    }
}

/// Reuse a legacy slot only when both its Git repository and full HEAD
/// match. Leave stale legacy slots for normal retention or explicit clean.
fn reusable_legacy_slot(
    console: &ConsoleSession,
    git_root: &Path,
    dir: &Path,
    commit: &crate::git::Commit,
) -> Result<Option<PathBuf>, DevError> {
    if !legacy_key_present(dir)? {
        return Ok(None);
    }
    let short = commit.short();
    for id in [commit.as_str(), short.as_str()] {
        let slot = dir.join(id);
        if std::fs::symlink_metadata(&slot).is_ok_and(|meta| meta.is_dir()) {
            let checkout = checkout_in(git_root, &slot);
            if std::fs::symlink_metadata(&checkout).is_ok_and(|meta| meta.is_dir())
                // Anything but a linked checkout is not reusable, and the new
                // cut goes under the current key, so it refuses nothing here.
                && linked_to_origin(console, git_root, &checkout)?
                && complete_at(console, &slot, &checkout, commit)?
            {
                return Ok(Some(slot));
            }
        }
    }
    Ok(None)
}

fn complete_at(
    console: &ConsoleSession,
    slot: &Path,
    checkout: &Path,
    commit: &crate::git::Commit,
) -> Result<bool, DevError> {
    // A matching HEAD alone cannot prove a cut finished admission.
    match std::fs::symlink_metadata(slot.join(CUTTING_MARK)) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // A later clean status cannot establish the missing commit identity.
    let head = crate::git::head(console, checkout, crate::git::ReadDeadline::Standard)?;
    Ok(&head == commit)
}

/// Probe the original spelling even on filesystems supporting longer names.
/// Only the old key can exceed the component limit for a valid current key.
fn legacy_key_present(dir: &Path) -> Result<bool, DevError> {
    match directory_present(dir) {
        Err(DevError::Io(error)) if error.raw_os_error() == Some(libc::ENAMETOOLONG) => Ok(false),
        result => result,
    }
}

/// Permit a missing directory or a real one without following its final link.
fn directory_present(path: &Path) -> Result<bool, DevError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(DevError::Refused(format!(
            "expected a directory at {}",
            output::path(path)
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Settle an admitted checkout's root lock and narrate where it came from.
/// After the status check, so a seeded file never decides the pristine check,
/// and before any cargo call in the checkout.
fn seed_lock(
    console: &ConsoleSession,
    git_root: &Path,
    slot: &Path,
    checkout: &Path,
) -> Result<crate::worktree_lock::Source, DevError> {
    let source = crate::worktree_lock::seed(console, git_root, slot, checkout)?;
    console.detail_or_console(crate::worktree_lock::describe(source));
    Ok(source)
}

/// Admission needs positive evidence even when removal could reclaim an
/// abandoned cut without a gitfile. A clean status describes Git's own HEAD.
fn verify_checkout(
    console: &ConsoleSession,
    git_root: &Path,
    checkout: &Path,
    expected: &crate::git::Commit,
) -> Result<(), DevError> {
    if !linked_to_origin(console, git_root, checkout)? {
        return Err(DevError::Refused(format!(
            "{} is not a linked worktree of {}; refusing to use it. Move any work out, delete \
             the directory by hand, then rerun",
            output::path(checkout),
            output::path(git_root)
        )));
    }
    let head = crate::git::head(console, checkout, crate::git::ReadDeadline::Standard)?;
    if &head != expected {
        return Err(DevError::Refused(format!(
            "worktree at {} has HEAD {}, expected {}: a checkout hook or another process moved \
             it, so a run would measure another commit; refusing to use it",
            output::path(checkout),
            head.as_str(),
            expected.as_str()
        )));
    }
    Ok(())
}

fn linked_to_origin(
    console: &ConsoleSession,
    git_root: &Path,
    checkout: &Path,
) -> Result<bool, DevError> {
    let GitFile::Linked { common, .. } = git_file(checkout)? else {
        return Ok(false);
    };
    Ok(common == git_common_dir(console, git_root)?)
}

impl Worktree {
    fn admit(
        console: &ConsoleSession,
        git_root: &Path,
        slot: &Path,
        expected: &crate::git::Commit,
        subject: String,
        record_name: String,
    ) -> Result<Self, DevError> {
        let path = checkout_in(git_root, slot);
        let checkout = path.as_path();
        let short = expected.short();
        // A successful post-checkout hook can reset to another clean commit.
        verify_checkout(console, git_root, checkout, expected)?;
        // The directory cargo will run in decides which lockfiles are its own.
        let live_repo = crate::git::checkout_root(console, git_root)?;
        let build = historical_build(&live_repo, git_root, checkout)?.ok_or_else(|| {
            DevError::Config(format!(
                "no directory corresponding to {} in {}",
                output::path(git_root),
                output::path(checkout)
            ))
        })?;
        let within = build.strip_prefix(checkout).unwrap_or(Path::new(""));
        let read = || crate::git::TreeState::read_worktree(console, checkout, within);
        let state = read()?;
        let mut dirty = state.for_reuse(console);
        if dirty {
            let restored = restore::lockfiles(console, git_root, slot, checkout, expected, &state)?;
            for lock in &restored {
                console.warn(&format!(
                    "{} differed from the one {short} holds; put the commit's back. The changed \
                     file is kept at {}",
                    output::path(&checkout.join(&lock.path)),
                    output::path(&lock.kept)
                ));
            }
            if !restored.is_empty() {
                dirty = read()?.for_reuse(console);
            }
        }
        if dirty {
            return Err(DevError::Refused(format!(
                "worktree at {} has been modified since brokkr cut it (by a checkout hook, or by \
                 hand), so a run would measure changed code under {short}'s name; refusing to use \
                 it. Remove it with `brokkr clean --worktrees` (or move any work out and delete the \
                 directory), then rerun",
                crate::output::path(checkout)
            )));
        }
        // Derive links only after checking that the manifests belong to this cut.
        furnish(console, git_root, slot, checkout, &live_repo, &build)?;
        let pointers = crate::worktree_lfs::inspect(console, checkout)?;
        if let Some(line) = crate::worktree_lfs::warning(checkout, short.as_str(), &pointers) {
            console.warn(&line);
        }
        let lockfile = seed_lock(console, git_root, slot, &build)?;
        verify_checkout(console, git_root, checkout, expected)?;
        admitted(checkout, git_root);
        Ok(Self {
            checkout: path,
            path: build,
            full_commit: expected.clone(),
            commit: short,
            subject,
            record_name,
            lfs_pointers: pointers,
            lockfile,
        })
    }

    /// After a run, put back a tracked lockfile the run's cargo amended, so
    /// the slot is clean for eviction and the next admission. The run's result
    /// stands whatever happens here, and a stopped run is cleaned up too. It
    /// says so, since the run may then have built what the commit does not
    /// lock. A detached server from this slot sees the change under it, as
    /// `serve` allows.
    pub(crate) fn restore_lockfiles(&self, console: &ConsoleSession, git_root: &Path) {
        let _cleanup = crate::shutdown::CleanupScope::enter();
        let Some(slot) = self.checkout.parent() else {
            return;
        };
        let within = self
            .path
            .strip_prefix(&self.checkout)
            .unwrap_or(Path::new(""));
        let restored = crate::git::TreeState::read_worktree(console, &self.checkout, within)
            .and_then(|state| {
                restore::lockfiles(
                    console,
                    git_root,
                    slot,
                    &self.checkout,
                    &self.full_commit,
                    &state,
                )
            });
        match restored {
            Ok(restored) => {
                for lock in restored {
                    console.warn(&format!(
                        "{} changed during this run, so the build may not have used the versions \
                         {} locks; put the commit's back. The changed file is kept at {}",
                        output::path(&lock.path),
                        self.commit.as_str(),
                        output::path(&lock.kept)
                    ));
                }
            }
            Err(error) => console.warn(&format!(
                "could not check whether the run changed Cargo.lock in {}: {error}",
                output::path(&self.checkout)
            )),
        }
    }
}

/// The only target path this slot may use. Check the constructed descendants
/// of Cargo's target root for symlinks before writing or removing anything.
fn target_destination(
    base: &Path,
    slot: &Path,
    linked: Option<&Path>,
) -> Result<Option<PathBuf>, DevError> {
    let (Some(key), Some(id)) = (slot.parent().and_then(Path::file_name), slot.file_name()) else {
        return Err(DevError::Config(format!(
            "bad worktree slot {}",
            output::path(slot)
        )));
    };
    let canonical = match std::fs::canonicalize(base) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => base.to_owned(),
        Err(error) => return Err(error.into()),
    };
    let namespace = canonical.join(TARGET_SUBDIR);
    let checkout_targets = namespace.join(key);
    let dest = checkout_targets.join(id);
    // A link written before the target root existed can use Cargo's raw
    // spelling. Both spellings must name the same constructed destination.
    if linked.is_some_and(|linked| {
        linked != dest && linked != base.join(TARGET_SUBDIR).join(key).join(id)
    }) {
        return Ok(None);
    }
    for path in [&namespace, &checkout_targets, &dest] {
        directory_present(path)?;
    }
    Ok(Some(dest))
}

/// Create the slot's links and repair an owned dangling target link.
fn furnish(
    console: &ConsoleSession,
    git_root: &Path,
    slot: &Path,
    checkout: &Path,
    live_repo: &Path,
    build: &Path,
) -> Result<(), DevError> {
    let siblings = sibling_links(console, live_repo, slot, checkout, build)?;
    let target_link = slot.join(TARGET_LINK);
    let linked = match std::fs::read_link(&target_link) {
        Ok(path) => Some(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let base = origin_target_root(console, git_root)?;
    let dir = target_destination(&base, slot, linked.as_deref())?
        .ok_or_else(|| unverified_link(&target_link))?;
    let create_target = !directory_present(&dir)?;
    let mut paths = Vec::new();
    if create_target {
        paths.push(("worktree target directory", dir.as_path()));
    }
    if linked.is_none() || !siblings.is_empty() {
        paths.push(("worktree slot links", slot));
    }
    crate::disk_gate::check_paths(console, &paths)?;
    if create_target {
        std::fs::create_dir_all(&dir)?;
    }
    if linked.is_none() {
        std::os::unix::fs::symlink(&dir, &target_link)?;
    }
    for (link, destination) in siblings {
        // A resumed run rechecks each link. Exclusive creation also leaves
        // alone an entry that appeared after inspection.
        std::os::unix::fs::symlink(destination, &link).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot create worktree sibling link {}: {error}",
                    output::path(&link)
                ),
            )
        })?;
    }
    Ok(())
}

/// Plan missing link entries before writing any. The commit manifests and
/// live parent determine placement on each admission. The links record the
/// installed placements, so a separate record would duplicate that state.
fn sibling_links(
    console: &ConsoleSession,
    git_root: &Path,
    slot: &Path,
    checkout: &Path,
    build: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>, DevError> {
    let live_parent = git_root
        .parent()
        .ok_or_else(|| DevError::Config("project root has no parent directory".into()))?;
    let mut missing = Vec::new();
    for dep in outside_path_deps(console, checkout, build)? {
        if checkout.file_name() == Some(dep.as_os_str()) {
            // Re-entering the checkout by its own name uses the requested cut.
            continue;
        }
        let link = slot.join(&dep);
        if [
            TARGET_LINK,
            CUTTING_MARK,
            DETACHED_GITFILE,
            crate::worktree_lock::STAGING,
            restore::KEPT,
        ]
        .into_iter()
        .any(|name| dep == name)
        {
            return Err(DevError::Refused(format!(
                "worktree sibling path {} conflicts with a brokkr slot entry",
                output::path(&link)
            )));
        }
        // A path declaration names a location. Even if the live sibling is
        // absent today, Cargo owns the package checks and the link can await
        // that sibling. A commit gives no revision to pin for this dependency,
        // so a historical build uses today's sibling by design; any pin
        // (by date, or by a declared ref) would be brokkr's guess, not the
        // commit's input. Nor is the sibling's state recorded as provenance: a
        // file the program reads at runtime from a sibling is a bench input
        // to bind and digest, which a sibling HEAD and dirty flag would not
        // identify either.
        let destination = live_parent.join(&dep);
        if !sibling_link_present(slot, &link, &destination)? {
            missing.push((link, destination));
        }
    }
    Ok(missing)
}

/// Accept an existing link to the expected path, including a relative link
/// or an alternate spelling of the same reachable destination.
fn sibling_link_present(slot: &Path, link: &Path, destination: &Path) -> Result<bool, DevError> {
    match link.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => {
            let linked = slot.join(std::fs::read_link(link)?);
            if linked == destination
                || matches!(
                    (linked.canonicalize(), destination.canonicalize()),
                    (Ok(actual), Ok(expected)) if actual == expected
                )
            {
                return Ok(true);
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    Err(DevError::Refused(format!(
        "worktree sibling entry {} must be a symlink to {}; move the entry and rerun",
        output::path(link),
        output::path(destination)
    )))
}

/// The sibling directories the checkout's path dependencies point at: for
/// every `path = "..."` dependency in every tracked `Cargo.toml` that resolves
/// one level above the repo root, the first component out there (`pbfhogg` for
/// `../pbfhogg/crates/x`). A dependency climbing further than one level is an
/// error: the slot is the only level brokkr controls.
fn outside_path_deps(
    console: &ConsoleSession,
    checkout: &Path,
    build: &Path,
) -> Result<Vec<OsString>, DevError> {
    // Cargo config path overrides can come from outside the commit and use
    // Cargo's config-relative paths. This scan supplies links for manifest
    // declarations only.
    let root = checkout.to_path_buf();
    let manifests = crate::git::fold_nul_records(
        console,
        checkout,
        "ls-files Cargo.toml",
        [
            "ls-files",
            "-z",
            "--cached",
            "--deduplicate",
            "--",
            ":(top,glob)**/Cargo.toml",
        ],
        crate::git::DEFAULT_PATHSPECS,
        crate::git::ReadDeadline::Standard,
        Vec::new(),
        move |manifests, record| {
            manifests.push(manifest_path(&root, record)?);
            Ok(())
        },
    )?;
    let mut out = Vec::new();
    for rel in manifests {
        collect_sibling_deps(checkout, &mut out, &rel, build)?;
    }
    Ok(out)
}

fn manifest_path(checkout: &Path, record: &[u8]) -> Result<PathBuf, DevError> {
    let rel = Path::new(OsStr::from_bytes(record));
    if rel.file_name() != Some(OsStr::new("Cargo.toml"))
        || !rel
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(DevError::ContractViolation(format!(
            "git ls-files returned an invalid manifest listing in {}",
            output::path(checkout)
        )));
    }
    Ok(rel.to_path_buf())
}

fn collect_sibling_deps(
    checkout: &Path,
    out: &mut Vec<OsString>,
    rel: &Path,
    build: &Path,
) -> Result<(), DevError> {
    let path = checkout.join(rel);
    let root_manifest = path == build.join("Cargo.toml") || rel == Path::new("Cargo.toml");
    let manifest = match crate::manifest::read_manifest(&path) {
        Ok(manifest) => manifest,
        Err(error) if root_manifest && !path.is_symlink() => {
            return Err(DevError::Config(error));
        }
        // A tracked fixture can be invalid, and a symlinked root manifest
        // can need a sibling link first. Cargo checks the manifests it
        // loads after placement.
        Err(_) => return Ok(()),
    };
    let manifest_dir = rel.parent().unwrap_or(Path::new(""));
    for dep in crate::manifest::dependency_paths(&manifest, root_manifest) {
        match escape_of(manifest_dir, dep) {
            Escape::Inside => {}
            Escape::Sibling(name) => {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            Escape::TooFar => {
                return Err(DevError::Refused(format!(
                    "{} has a path dependency '{dep}' reaching more than one level above \
                     the repository; a --commit worktree can only provide siblings of \
                     the checkout",
                    crate::output::path(rel)
                )));
            }
        }
    }
    Ok(())
}

/// Where a path dependency lands relative to the repo root.
#[derive(Debug, PartialEq, Eq)]
enum Escape {
    /// Inside the repo, or absolute - nothing for the slot to provide.
    Inside,
    /// One level above the root: this sibling directory.
    Sibling(OsString),
    /// Further out than the slot reaches.
    TooFar,
}

/// Lexically resolve `dep` against `manifest_dir` (relative to the repo root),
/// the way cargo joins a path dependency to its manifest's directory.
fn escape_of(manifest_dir: &Path, dep: &str) -> Escape {
    let dep = Path::new(dep);
    if dep.is_absolute() {
        // Absolute dependencies name an explicit host path. Slot links can
        // only affect relative paths. Cargo reads the manifest as authored.
        return Escape::Inside;
    }
    // Normal components, with any unmatched `..` kept at the front.
    let mut parts = Vec::new();
    for part in manifest_dir.components().chain(dep.components()) {
        match part {
            Component::Normal(_) => parts.push(part),
            Component::ParentDir => {
                if matches!(parts.last(), Some(Component::Normal(_))) {
                    parts.pop();
                } else {
                    parts.push(part);
                }
            }
            _ => {}
        }
    }
    match parts.as_slice() {
        [Component::ParentDir, Component::Normal(name), ..] => Escape::Sibling(name.to_os_string()),
        [Component::ParentDir, ..] => Escape::TooFar,
        _ => Escape::Inside,
    }
}

/// Every slot of `git_root`'s checkout, without touching them. `git_root` must
/// be the **build** root - the same root [`Worktree::create`] was given - since
/// the checkout key is derived from it.
pub fn list(console: &ConsoleSession, git_root: &Path) -> Result<Vec<PathBuf>, DevError> {
    Ok(list_at(console, git_root, &checkout_dirs(git_root)?))
}

fn list_at(
    console: &ConsoleSession,
    git_root: &Path,
    [current, legacy]: &[PathBuf; 2],
) -> Vec<PathBuf> {
    let mut scan = ScanErrors::default();
    let found = list_at_with_scan(console, git_root, [current, legacy], &mut scan);
    scan.report("worktree scan", |message| console.detail(message));
    found
}

/// Collect clean's container slots and legacy siblings before removing any.
pub(crate) fn list_for_clean(
    console: &ConsoleSession,
    git_root: &Path,
    scan: &mut ScanErrors,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), DevError> {
    let [current, legacy] = checkout_dirs(git_root)?;
    let slots = list_at_with_scan(console, git_root, [&current, &legacy], scan);
    Ok((slots, list_legacy(git_root, scan)))
}

fn list_at_with_scan(
    console: &ConsoleSession,
    git_root: &Path,
    [current, legacy]: [&Path; 2],
    scan: &mut ScanErrors,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut common_dir = None;
    for (dir, earlier) in [(current, false), (legacy, true)] {
        let present = if earlier {
            legacy_key_present(dir)
        } else {
            directory_present(dir)
        };
        match present {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                scan.entry(dir, io::Error::other(error));
                continue;
            }
        }
        let Some(entries) = scan.read_dir(dir, dir) else {
            continue;
        };
        let slots = scan.matching_dirs(dir, entries, |name| {
            name.to_str().is_some_and(|name| {
                is_slot_name(name) || (!earlier && cut::is_generation_name(name))
            })
        });
        if !earlier {
            found.extend(slots);
            continue;
        }
        // Only the earlier key needs collision filtering. Missing metadata
        // still nominates an abandoned cut for explicit purge.
        for slot in slots {
            let checkout = checkout_in(git_root, &slot);
            match matches_origin(console, git_root, &checkout, &mut common_dir) {
                Ok(true) => found.push(slot),
                Ok(false) => {}
                Err(error) => scan.entry(&checkout.join(".git"), io::Error::other(error)),
            }
        }
    }
    found
}

/// Cache only a successful origin lookup for the duration of a scan.
fn matches_origin(
    console: &ConsoleSession,
    git_root: &Path,
    checkout: &Path,
    common_dir: &mut Option<PathBuf>,
) -> Result<bool, DevError> {
    let Some(repo) = removal_common_dir(checkout)? else {
        return Ok(true);
    };
    if common_dir.is_none() {
        *common_dir = Some(git_common_dir(console, git_root)?);
    }
    Ok(common_dir.as_ref() == Some(&repo))
}

/// A linked checkout's `.git` file points into its repository's `worktrees`
/// directory. The earlier key can coincide across repositories, even when
/// both contain the same commit. An abandoned cut may have no Git metadata.
///
/// Only an absent entry permits the abandoned-cut fallback. A standalone
/// repository, an unsupported gitfile and unreadable metadata all block it.
fn removal_common_dir(checkout: &Path) -> Result<Option<PathBuf>, DevError> {
    match git_file(checkout).map_err(|error| {
        DevError::Refused(format!(
            "cannot establish worktree ownership from {}: {error}",
            output::path(&checkout.join(".git"))
        ))
    })? {
        GitFile::Missing => Ok(None),
        GitFile::Linked { common, .. } => Ok(Some(common)),
        GitFile::Unsupported => Err(DevError::Refused(format!(
            "cannot establish worktree ownership from {}",
            output::path(&checkout.join(".git"))
        ))),
    }
}

/// Far above a `gitdir: ` line holding a `PATH_MAX` path.
const GITFILE_LIMIT: u64 = 64 * 1024;

/// Cold discovery needs positive evidence of a linked checkout.
fn git_registration(checkout: &Path) -> Result<Option<PathBuf>, DevError> {
    Ok(match git_file(checkout)? {
        GitFile::Linked { common, name } => Some(common.join("worktrees").join(name)),
        GitFile::Missing | GitFile::Unsupported => None,
    })
}

enum GitFile {
    Missing,
    Unsupported,
    Linked { common: PathBuf, name: OsString },
}

/// Pin the entry before reading so a FIFO cannot block the ownership check.
fn git_file(checkout: &Path) -> Result<GitFile, DevError> {
    let link = checkout.join(".git");
    let bytes = match crate::fs_probe::read_regular(
        &link,
        crate::fs_probe::LeafSymlinks::Reject,
        GITFILE_LIMIT,
    ) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(GitFile::Unsupported),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(GitFile::Missing),
        Err(error) => {
            return Err(DevError::Io(io::Error::new(
                error.kind(),
                format!("cannot read {}: {error}", crate::output::path(&link)),
            )));
        }
    };
    let Some(raw) = bytes.strip_prefix(b"gitdir: ") else {
        return Ok(GitFile::Unsupported);
    };
    let path = checkout.join(OsStr::from_bytes(raw.strip_suffix(b"\n").unwrap_or(raw)));
    let Some(repo) = path
        .parent()
        .filter(|dir| dir.file_name() == Some(OsStr::new("worktrees")))
        .and_then(Path::parent)
    else {
        return Ok(GitFile::Unsupported);
    };
    let Some(name) = path.file_name() else {
        return Ok(GitFile::Unsupported);
    };
    // Only the common dir must exist; a pruned registration still names it.
    match std::fs::canonicalize(repo) {
        Ok(common) => Ok(GitFile::Linked {
            common,
            name: name.to_owned(),
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(GitFile::Unsupported),
        Err(error) => Err(error.into()),
    }
}

/// The slot parent can be its own mount. Git registers the linked checkout
/// in the origin repository, which can be on a separate filesystem.
/// Hooks and filters run during the cut and can choose their own destinations.
/// Git exposes no write plan for those programs.
fn check_cut_capacity(
    console: &ConsoleSession,
    git_root: &Path,
    slot_parent: &Path,
) -> Result<(), DevError> {
    let mut paths = vec![("worktree slot parent", slot_parent)];
    let registration;
    match git_common_dir(console, git_root) {
        Ok(common) => {
            registration = common.join("worktrees");
            paths.push(("Git worktree registration", &registration));
        }
        Err(DevError::Interrupted) => return Err(DevError::Interrupted),
        Err(error) => console.warn(&format!(
            "could not locate the Git worktree registration directory for {} ({error})",
            output::path(git_root)
        )),
    }
    crate::disk_gate::check_paths(console, &paths)
}

fn git_common_dir(console: &ConsoleSession, git_root: &Path) -> Result<PathBuf, DevError> {
    let bytes = crate::git::run(
        console,
        git_root,
        "rev-parse --git-common-dir",
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let raw = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    Ok(std::fs::canonicalize(OsStr::from_bytes(raw))?)
}

/// Legacy sibling worktrees of `git_root`
/// (`<parent>/.brokkr-worktree-<name>-<short>`), from before the container.
///
/// Found by name, and that is enough to list them: the name is matched by its
/// construction rule ([`is_worktree_name`]), never a bare prefix, and the name
/// only nominates. Ownership is decided at removal ([`remove_legacy`]), which
/// keeps a checkout whose `.git` names another repository, one Git has
/// locked, and one that is a link or not a directory. The sweep stays because
/// hosts that ran an older brokkr still hold these, a whole checkout each.
fn list_legacy(git_root: &Path, scan: &mut ScanErrors) -> Vec<PathBuf> {
    let Some(parent) = git_root.parent() else {
        return Vec::new();
    };
    let prefix = legacy_prefix(git_root);
    let Some(entries) = scan.read_dir(parent, parent) else {
        return Vec::new();
    };
    scan.matching_dirs(parent, entries, |name| {
        name.to_str()
            .is_some_and(|name| is_worktree_name(&prefix, name))
    })
}

/// The legacy sibling-name prefix for `root`: `.brokkr-worktree-<root name>-`.
fn legacy_prefix(root: &Path) -> String {
    format!("{LEGACY_PREFIX}{}-", checkout_name(root))
}

/// A container slot: a full object id, or any abbreviation an older brokkr
/// named one by. Listing feeds eviction and purge, so a narrower rule would
/// strand older slots where `clean --worktrees` never reaches them.
fn is_slot_name(name: &str) -> bool {
    is_worktree_name("", name)
}

/// Whether a record under `prefix` (a checkout key and its slash) names a
/// slot, a later generation of one included.
pub(crate) fn is_record_name(prefix: &str, name: &str) -> bool {
    is_worktree_name(prefix, name)
        || name
            .strip_prefix(prefix)
            .is_some_and(cut::is_generation_name)
}

/// True when `name` is `prefix` followed by a Git object id or abbreviation.
///
/// Matched by construction, not by prefix alone. A prefix test lets checkout
/// `foo` claim checkout `foo-bar`'s legacy worktrees
/// (`.brokkr-worktree-foo-bar-1a2b` starts with `.brokkr-worktree-foo-`), and
/// lets one checkout's records in the shared `worktrees.toml` be read as
/// another's. A short hash is hex with no hyphen, which the other checkout's
/// remainder (`bar-1a2b`) can never be.
pub fn is_worktree_name(prefix: &str, name: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|rest| {
        (4..=64).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    })
}

/// Remove every worktree of `git_root`'s checkout - container slots and legacy
/// siblings alike, counting each one removed into `removed`, which stays
/// right when an error stops the purge partway.
///
/// Unlike retention eviction this does **not** skip dirty worktrees: it is the
/// explicit hammer (`brokkr clean --worktrees`), asked for by name, and a purge
/// that quietly kept some would leave the user believing the disk was clear.
///
/// It leaves `worktrees.toml` alone. A record whose slot is gone orders
/// nothing (eviction only ranks slots on disk) and the next cut of this
/// checkout prunes it, so a second writer of that file would buy nothing.
pub(crate) fn purge_all(
    console: &ConsoleSession,
    lock: &crate::lockfile::LockGuard,
    git_root: &Path,
    slots: &[PathBuf],
    legacy: &[PathBuf],
    removed: &mut usize,
) -> Result<(), DevError> {
    // A stop lets the removal in hand finish and starts no other.
    for slot in slots {
        crate::shutdown::check_stop()?;
        let name = record_name(slot).unwrap_or_else(|| crate::output::path(slot).to_string());
        let result = remove_slot(console, lock, git_root, slot, LeftLock::Take);
        if reported(console, result, &name)? {
            *removed += 1;
        }
    }
    for path in legacy {
        crate::shutdown::check_stop()?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("(unnamed)");
        if reported(
            console,
            remove_legacy(console, lock, git_root, path),
            &format!("legacy {name}"),
        )? {
            *removed += 1;
        }
    }
    Ok(())
}

/// What a removal did. A kept worktree is not an error: a purge or an
/// eviction names it and goes on with the others.
#[derive(Debug)]
pub(crate) enum Removal {
    Removed,
    /// Left in place, with the reason. `target_removed` says the isolated
    /// target dir already went: a Git lock taken after the last check can
    /// refuse the checkout once the target is gone.
    Kept {
        why: String,
        target_removed: bool,
    },
}

impl Removal {
    fn kept(why: impl Into<String>) -> Self {
        Self::Kept {
            why: why.into(),
            target_removed: false,
        }
    }
}

impl std::fmt::Display for Removal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Removed => f.write_str("removed"),
            Self::Kept {
                why,
                target_removed: false,
            } => write!(f, "kept: {why}"),
            Self::Kept {
                why,
                target_removed: true,
            } => write!(f, "kept, its target dir removed: {why}"),
        }
    }
}

/// Report one purge removal and say whether it went. A refusal by the
/// reservation gate (a reserved launch still uses it, or it holds a pbfhogg
/// backup) is a kept worktree too; any other error stops the purge.
fn reported(
    console: &ConsoleSession,
    result: Result<Removal, DevError>,
    name: &str,
) -> Result<bool, DevError> {
    let removal = match result {
        Ok(removal) => removal,
        Err(DevError::Io(e)) if crate::reservations::is_refusal(&e) => Removal::kept(e.to_string()),
        Err(e) => return Err(e),
    };
    match removal {
        Removal::Removed => {
            console.run_msg(&format!("removed worktree {name}"));
            Ok(true)
        }
        kept => {
            console.warn(&format!("worktree {name} {kept}"));
            Ok(false)
        }
    }
}

/// Remove one slot: its isolated target dir, the git worktree, the slot.
///
/// The one removal sequence: shared by `purge_all`, by retention eviction
/// ([`crate::worktree_record::enforce`]) and by `create`'s stale-replacement
/// path. Callers decide *whether* to remove (eviction and `create` ask
/// [`unsaved_work`] first; the purge does not); this decides *how*.
///
/// Only the exact destination constructed under Cargo's current target root
/// is eligible for removal. Unverified links go with the slot itself.
/// A slot an outstanding serve generation was built in is kept
/// ([`served`]), and so is one whose checkout brokkr does not own or Git has
/// locked ([`victim`]); both are decided before anything is deleted.
///
/// The target dir goes first, deliberately: the slot is the only route
/// back to it (no record of the allocation exists), so a removal that fails
/// after the target leaves a slot the next purge finds, where the reverse
/// order could leave a target nothing leads to. An interrupted furnish,
/// between creating the target and writing the slot's link, is the one case
/// that leaves a target no slot names.
pub(crate) fn remove_one(
    console: &ConsoleSession,
    lock: &crate::lockfile::LockGuard,
    git_root: &Path,
    slot: &Path,
) -> Result<Removal, DevError> {
    remove_slot(console, lock, git_root, slot, LeftLock::Keep)
}

/// What a removal does with the lock a killed `git worktree add` left. Its
/// reason is a guess at whose lock it is, so only the purge, which was asked for
/// by name, takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeftLock {
    Keep,
    Take,
}

fn remove_slot(
    console: &ConsoleSession,
    _lock: &crate::lockfile::LockGuard,
    git_root: &Path,
    slot: &Path,
    left: LeftLock,
) -> Result<Removal, DevError> {
    if let Some(why) = served(console, slot)? {
        return Ok(Removal::kept(why));
    }
    let checkout = checkout_in(git_root, slot);
    let cut_short = left == LeftLock::Take && cut::add_was_cut_short(console, git_root, slot)?;
    let registered = match victim(console, git_root, &checkout, cut_short)? {
        Ok(registered) => registered,
        Err(why) => return Ok(Removal::kept(why)),
    };
    // The slot's link is the only route back to its target dir. A link that
    // cannot be checked, because the link or Cargo's target root cannot be
    // read right now, keeps the whole slot: removing it would strand the
    // target for good. Only a link checked and found not to match goes with
    // the slot, its destination kept.
    let link = slot.join(TARGET_LINK);
    let dest = match std::fs::read_link(&link) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Ok(Removal::kept(format!(
                "cannot read its target link {}: {e}",
                output::path(&link)
            )));
        }
        Ok(linked) => {
            let candidate = origin_target_root(console, git_root)
                .and_then(|base| target_destination(&base, slot, Some(&linked)));
            match candidate {
                Ok(Some(dest)) => match std::fs::metadata(&dest) {
                    Ok(meta) => meta.is_dir().then_some(dest),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => {
                        return Ok(Removal::kept(format!(
                            "cannot inspect its target dir {}: {e}",
                            output::path(&dest)
                        )));
                    }
                },
                Ok(None) => {
                    console.warn(&format!(
                        "kept unverified worktree target {}",
                        output::path(&linked)
                    ));
                    None
                }
                Err(DevError::Interrupted) => return Err(DevError::Interrupted),
                Err(error) => {
                    return Ok(Removal::kept(format!(
                        "cannot check its target dir {}: {error}",
                        output::path(&linked)
                    )));
                }
            }
        }
    };
    // A reserved launch can read inputs or write outputs anywhere, a
    // worktree included (`crate::reservations`): the whole removal runs under
    // the gate, refused while a lease overlaps the slot or its target dir.
    // Retired verify commands left output under the target dir's `verify`,
    // so that is the one tree searched for a pbfhogg backup. Those copies
    // can still live beside an output under existing pbfhogg configurations.
    let mut targets: Vec<&Path> = vec![slot, &checkout];
    targets.extend(dest.as_deref());
    let verify_out = dest
        .as_ref()
        .map(|dest| dest.join(crate::target_namespace::VERIFY));
    let trees: Vec<&Path> = verify_out.iter().map(PathBuf::as_path).collect();
    let claim = crate::reservations::Mutation::claim(console, &targets, &trees)?;
    if let Some(dest) = &dest {
        claim
            .remove_dir_all(dest)
            .map_err(|e| DevError::io_at("cannot remove worktree target dir", dest, e))?;
    }
    if let Some(why) = remove_checkout(console, &claim, git_root, &checkout, registered)? {
        return Ok(Removal::Kept {
            why,
            target_removed: dest.is_some(),
        });
    }
    // Recursive removal unlinks the dependency links in the slot.
    if slot.symlink_metadata().is_ok() {
        claim
            .remove_dir_all(slot)
            .map_err(|e| DevError::io_at("cannot remove worktree slot", slot, e))?;
    }
    Ok(Removal::Removed)
}

/// Remove a legacy sibling checkout (from before the container) by the same
/// ownership and Git rules as a slot's. Gated for overlap only: a legacy
/// checkout predates `verify --commit` outputs, and no serve records one.
fn remove_legacy(
    console: &ConsoleSession,
    _lock: &crate::lockfile::LockGuard,
    git_root: &Path,
    path: &Path,
) -> Result<Removal, DevError> {
    let registered = match victim(console, git_root, path, false)? {
        Ok(registered) => registered,
        Err(why) => return Ok(Removal::kept(why)),
    };
    let claim = crate::reservations::Mutation::claim(console, &[path], &[])?;
    match remove_checkout(console, &claim, git_root, path, registered)? {
        Some(why) => Ok(Removal::kept(why)),
        None => Ok(Removal::Removed),
    }
}

/// Why an outstanding serve generation keeps this slot. The served
/// executable is a link of its own, but its saved loader paths and any path
/// its build embedded from `CARGO_MANIFEST_DIR` still lead into the slot and
/// its target dir, so brokkr deleting them would change a running server
/// under it. Only deletion is held off: a rebuild in the same slot, or
/// `cargo clean` reaching its target dir, still changes those files.
fn served(console: &ConsoleSession, slot: &Path) -> Result<Option<String>, DevError> {
    Ok(crate::serve::pinning(console, slot)?.map(|why| format!("in use: {why}")))
}

/// Whether brokkr may remove `checkout`, decided before anything is deleted:
/// `Ok` when it may, with what the origin repository has registered at that
/// path; `Err(why)` when it must keep it. `cut_short` says the slot's cut died
/// before `git worktree add` returned, which makes a lock with Git's own reason
/// for that time no one's: Git keeps it when it is killed.
///
/// Kept: a checkout entry that is a symlink or not a directory (Git would
/// resolve the whole operand and could remove the worktree it leads to), a
/// checkout whose `.git` names another repository or does not show which one
/// it belongs to, as a standalone repository's does not (a slot's key says where
/// brokkr put it, not what was put there since), and a registration Git has
/// locked (a removal would leave a locked registration that prune keeps and
/// that makes every later cut of the path fail). The registration is read
/// from the origin's own list, so a checkout with its `.git` file gone still
/// matches; a list that cannot be read is an error, not an absence.
fn victim(
    console: &ConsoleSession,
    git_root: &Path,
    checkout: &Path,
    cut_short: bool,
) -> Result<Result<Registered, String>, DevError> {
    match checkout.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {
            match matches_origin(console, git_root, checkout, &mut None) {
                Ok(true) => {}
                Ok(false) => {
                    return Ok(Err(format!(
                        "the checkout at {} belongs to another repository",
                        output::path(checkout)
                    )));
                }
                // Ownership that cannot be shown keeps this checkout. An
                // error would stop the purge short of the others.
                Err(DevError::Refused(why)) => return Ok(Err(why)),
                Err(error) => return Err(error),
            }
        }
        Ok(_) => {
            return Ok(Err(format!(
                "{} is not a directory",
                output::path(checkout)
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(match registration(console, git_root, checkout)? {
        Some(Registration {
            lock: Some(reason), ..
        }) if cut_short && cut::is_git_add_lock(&reason) => Ok(Registered::LeftLocked),
        Some(Registration { lock: Some(_), .. }) => {
            Err("Git has it locked; run `git worktree unlock` to let it go".to_owned())
        }
        Some(_) => Ok(Registered::Yes),
        None => Ok(Registered::No),
    })
}

/// What the origin has registered where a checkout brokkr may remove is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Registered {
    No,
    Yes,
    /// Still under the lock a killed `git worktree add` left.
    LeftLocked,
}

/// One worktree from `git worktree list --porcelain -z`.
#[derive(Debug, Default)]
struct Registration {
    path: OsString,
    /// The reason of the lock on it, empty when none was given.
    lock: Option<Vec<u8>>,
}

/// The origin's registration at `checkout`, if any.
fn registration(
    console: &ConsoleSession,
    git_root: &Path,
    checkout: &Path,
) -> Result<Option<Registration>, DevError> {
    Ok(registrations(console, git_root)?
        .into_iter()
        .find(|r| same_place(Path::new(&r.path), checkout)))
}

/// Every worktree the origin repository has registered, its own checkout
/// included. Read through the streaming runner in native bytes.
fn registrations(console: &ConsoleSession, git_root: &Path) -> Result<Vec<Registration>, DevError> {
    crate::git::fold_nul_records(
        console,
        git_root,
        "worktree list",
        ["worktree", "list", "--porcelain", "-z"],
        &[],
        crate::git::ReadDeadline::Standard,
        Vec::new(),
        |found: &mut Vec<Registration>, record| {
            parse_registration_record(found, record);
            Ok(())
        },
    )
}

/// Fold one porcelain record: `worktree PATH` opens an entry, a bare
/// `locked` or `locked REASON` locks it; the other attributes and the empty
/// record between entries are ignored.
fn parse_registration_record(found: &mut Vec<Registration>, record: &[u8]) {
    if let Some(path) = record.strip_prefix(b"worktree ") {
        found.push(Registration {
            path: OsStr::from_bytes(path).to_owned(),
            lock: None,
        });
    } else if let Some(reason) = record.strip_prefix(b"locked")
        && (reason.is_empty() || reason.starts_with(b" "))
        && let Some(last) = found.last_mut()
    {
        last.lock = Some(reason.strip_prefix(b" ").unwrap_or(reason).to_vec());
    }
}

/// Whether two spellings name one place: equal as given, or one name in
/// directories that canonicalize alike. The leaf itself is never resolved,
/// since it may be absent or a link.
fn same_place(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let (Some(an), Some(bn)) = (a.file_name(), b.file_name()) else {
        return false;
    };
    an == bn
        && matches!(
            (a.parent().map(std::fs::canonicalize), b.parent().map(std::fs::canonicalize)),
            (Some(Ok(ap)), Some(Ok(bp))) if ap == bp
        )
}

/// Before cutting where no slot exists, clear a Git registration a lost slot
/// left at the checkout path, which `git worktree add` refuses. A locked one
/// refuses the cut; an unlocked one is removed by its exact path and must be
/// gone afterwards.
fn free_registration(
    console: &ConsoleSession,
    git_root: &Path,
    checkout: &Path,
) -> Result<(), DevError> {
    let Some(found) = registration(console, git_root, checkout)? else {
        return Ok(());
    };
    if found.lock.is_some() {
        return Err(DevError::Refused(format!(
            "Git has a locked worktree registered at {}, whose directory is gone; run \
             `git worktree unlock` and `git worktree prune`, then rerun",
            output::path(checkout)
        )));
    }
    let _cleanup = crate::shutdown::CleanupScope::enter();
    let registered = Path::new(&found.path);
    let claim = crate::reservations::Mutation::claim(console, &[registered], &[])?;
    claim.check_name(registered)?;
    let removed = crate::git::run_reserved_mutation(
        console,
        git_root,
        "worktree remove",
        [
            OsStr::new("worktree"),
            OsStr::new("remove"),
            OsStr::new("--force"),
            OsStr::new("--"),
            found.path.as_os_str(),
        ],
        &claim,
    );
    if matches!(removed, Err(DevError::Interrupted)) {
        return Err(DevError::Interrupted);
    }
    if registration(console, git_root, checkout)?.is_some() {
        let why = removed.err().map_or_else(String::new, |e| format!(": {e}"));
        return Err(DevError::Refused(format!(
            "Git still has a worktree registered at {}, whose directory is gone{why}",
            output::path(checkout)
        )));
    }
    Ok(())
}

/// Remove a checkout [`victim`] admitted. A registered one goes through
/// `git worktree remove`; an unregistered one (an abandoned cut, a
/// registration already pruned) is removed from the filesystem alone.
///
/// When Git refuses a registered one, the list is read again: a lock taken
/// since keeps the checkout (`Ok(Some(why))`), never the filesystem fallback.
/// Any other Git failure still falls back to a directory removal, because
/// Git's exit code does not tell its reasons apart; the Git error is carried
/// into the error when the fallback fails too. A lock taken after that
/// re-read is outside what brokkr can see, since it cannot serialize Git run
/// by anyone else. After a fallback, prune runs and the exact registration
/// must then be gone, or a later cut of the path would fail.
fn remove_checkout(
    console: &ConsoleSession,
    claim: &crate::reservations::Mutation,
    git_root: &Path,
    path: &Path,
    registered: Registered,
) -> Result<Option<String>, DevError> {
    // Removal is cleanup: it must still run while a stop unwinds the command.
    let _cleanup = crate::shutdown::CleanupScope::enter();
    if registered == Registered::No {
        if path.symlink_metadata().is_ok() {
            claim.remove_dir_all(path).map_err(|e| {
                DevError::Io(io::Error::new(
                    e.kind(),
                    format!("cannot remove worktree at {}: {e}", output::path(path)),
                ))
            })?;
        }
        return Ok(None);
    }
    if registered == Registered::LeftLocked {
        // Git's unlock takes any lock, so the reason is read again right
        // before it. Another Git client can still replace the lock between.
        if !registration(console, git_root, path)?
            .and_then(|r| r.lock)
            .is_some_and(|reason| cut::is_git_add_lock(&reason))
        {
            return Ok(Some("its Git lock changed while it was removed".to_owned()));
        }
        crate::git::run_reserved_mutation(
            console,
            git_root,
            "worktree unlock",
            [
                OsStr::new("worktree"),
                OsStr::new("unlock"),
                OsStr::new("--"),
                path.as_os_str(),
            ],
            claim,
        )?;
    }
    // Git does the unlinking, so what it frees is measured around it. The
    // walk comes before the name check, which must stay next to the call.
    let tally = console.reclaimed();
    let before = tally.inventory(path);
    claim.check_name(path)?;
    let git = crate::git::run_reserved_mutation(
        console,
        git_root,
        "worktree remove",
        [
            OsStr::new("worktree"),
            OsStr::new("remove"),
            OsStr::new("--force"),
            OsStr::new("--"),
            path.as_os_str(),
        ],
        claim,
    );
    if matches!(git, Err(DevError::Interrupted)) {
        return Err(DevError::Interrupted);
    }
    // A refusing Git can have removed a part; the fallback counts the rest.
    tally.settle(before, path);
    let Err(git_error) = git else {
        return Ok(None);
    };
    if registration(console, git_root, path)?.is_some_and(|r| r.lock.is_some()) {
        return Ok(Some(format!(
            "Git has it locked; run `git worktree unlock` to let it go ({git_error})"
        )));
    }
    if path.symlink_metadata().is_ok()
        && let Err(e) = claim.remove_dir_all(path)
    {
        return Err(DevError::Io(io::Error::new(
            e.kind(),
            format!(
                "cannot remove worktree at {}: {e} (git worktree remove also failed: {git_error})",
                output::path(path)
            ),
        )));
    }
    let pruned = crate::git::run_reserved_mutation(
        console,
        git_root,
        "worktree prune",
        ["worktree", "prune"],
        claim,
    );
    if matches!(pruned, Err(DevError::Interrupted)) {
        return Err(DevError::Interrupted);
    }
    if registration(console, git_root, path)?.is_some() {
        let why = pruned.err().map_or_else(String::new, |e| format!(": {e}"));
        return Err(DevError::Io(io::Error::other(format!(
            "removed the checkout at {}, but Git still has it registered{why}; run `git worktree prune`",
            output::path(path)
        ))));
    }
    Ok(None)
}

/// The work deleting this slot's checkout would lose, as a phrase for a
/// message: what eviction and stale replacement keep a slot for. A checkout
/// that cannot be read is an error, so a caller can tell it from one with work.
///
/// Only the commit HEAD is at is looked at. One HEAD has moved away from is in
/// the reflog alone, which can't tell work from what a rebase or an amend
/// discarded.
pub(crate) fn unsaved_work(
    console: &ConsoleSession,
    git_root: &Path,
    slot: &Path,
) -> Result<Option<String>, DevError> {
    // The answer gates a removal, itself cleanup, so the reads must also run
    // while a stop unwinds the command.
    let _cleanup = crate::shutdown::CleanupScope::enter();
    let checkout = checkout_in(git_root, slot);
    if is_dirty(console, &checkout)? {
        return Ok(Some("uncommitted work".to_owned()));
    }
    Ok(unreferenced_head(console, git_root, slot, &checkout)?
        .map(|head| format!("commit {}, which no branch or tag holds", head.short())))
}

fn is_dirty(console: &ConsoleSession, checkout: &Path) -> Result<bool, DevError> {
    crate::git::TreeState::read_worktree(console, checkout, Path::new(""))
        .map(|state| state.for_deletion())
}

/// The checkout's HEAD, when removing the checkout would leave nothing that
/// keeps it from Git's collection. The slot's own commit and its ancestors are
/// what brokkr was asked to cut, not work done here.
fn unreferenced_head(
    console: &ConsoleSession,
    git_root: &Path,
    slot: &Path,
    checkout: &Path,
) -> Result<Option<crate::git::Commit>, DevError> {
    let head = crate::git::head(console, checkout, crate::git::ReadDeadline::Standard)?;
    // A slot is named by a full ID, an abbreviation or `<ID>.<generation>`.
    let cut = slot
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.split('.').next())
        .filter(|id| is_slot_name(id))
        .ok_or_else(|| DevError::Config(format!("bad worktree slot {}", output::path(slot))))?;
    if head.as_str().starts_with(cut) {
        return Ok(None);
    }
    // Asked in the origin, whose HEAD and refs outlive the slot. Without
    // `--single-worktree`, `--all` counts every worktree's HEAD, this one's
    // included. A cut commit Git no longer has excludes nothing.
    let found = crate::git::run(
        console,
        git_root,
        "rev-list",
        [
            "rev-list",
            "--ignore-missing",
            "--single-worktree",
            "--max-count=1",
            head.as_str(),
            "--not",
            cut,
            "--all",
            "--",
        ],
    )?;
    Ok((!found.is_empty()).then_some(head))
}

#[cfg(test)]
mod tests {
    use super::{
        Escape, checkout_dirs_at, cold_origin, escape_of, is_slot_name, is_worktree_name,
        legacy_prefix, list_at, reusable_legacy_slot, target_destination,
    };
    use std::path::Path;

    #[test]
    fn admission_refreshes_retains_or_preserves_the_slots_lockfile() {
        let console = &crate::output::ConsoleSession::new();
        use crate::worktree_lock::{ROOT_LOCKFILE, Source};

        let slot = crate::test_scratch::SCRATCH.dir("worktree", "seed_slot");
        let checkout = slot.join("checkout");
        let live = slot.join("live");
        for root in [&live, &checkout] {
            std::fs::create_dir(root).expect("create fixture tree");
            std::fs::write(root.join("Cargo.toml"), "[workspace]\n").expect("write manifest");
        }
        crate::git::run(
            console,
            &checkout,
            "init",
            ["init", "--quiet", "--template="],
        )
        .expect("init fixture checkout");
        let commit = |message: &str| {
            crate::git::run(
                console,
                &checkout,
                "commit",
                [
                    "-c",
                    "user.name=Tester",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "commit",
                    "--quiet",
                    "--no-gpg-sign",
                    "-m",
                    message,
                ],
            )
            .expect("commit fixture");
        };
        crate::git::run(console, &checkout, "add", ["add", "--force", "Cargo.toml"])
            .expect("stage manifest");
        commit("Untracked lockfile");

        let live_lock = live.join(ROOT_LOCKFILE);
        let slot_lock = checkout.join(ROOT_LOCKFILE);
        let seed = || super::seed_lock(console, &live, &slot, &checkout).expect("seed lockfile");
        std::fs::write(&live_lock, b"initial seed\n").expect("write live lock");
        assert_eq!(seed(), Source::Seeded);
        assert_eq!(
            std::fs::read(&slot_lock).expect("initial lock"),
            b"initial seed\n"
        );

        std::fs::write(&live_lock, b"updated seed\n").expect("update live lock");
        assert_eq!(seed(), Source::Seeded);
        assert_eq!(
            std::fs::read(&slot_lock).expect("refreshed lock"),
            b"updated seed\n"
        );

        std::fs::remove_file(&live_lock).expect("remove live lock");
        assert_eq!(seed(), Source::Retained);
        assert_eq!(
            std::fs::read(&slot_lock).expect("retained lock"),
            b"updated seed\n"
        );

        std::fs::write(&slot_lock, b"committed lock\n").expect("write tracked lock");
        crate::git::run(console, &checkout, "add", ["add", "--force", ROOT_LOCKFILE])
            .expect("stage lockfile");
        commit("Tracked lockfile");
        std::fs::write(&live_lock, b"different live lock\n").expect("restore live lock");
        assert_eq!(seed(), Source::Tracked);
        assert_eq!(
            std::fs::read(&slot_lock).expect("tracked lock"),
            b"committed lock\n"
        );
    }

    #[test]
    fn existing_sibling_entries_must_link_to_the_live_sibling() {
        let root = crate::test_scratch::SCRATCH.dir("worktree", "sibling_links");
        let slot = root.join("slot");
        let destination = root.join("sibling");
        std::fs::create_dir(&slot).expect("slot directory");
        std::fs::create_dir(&destination).expect("live sibling");
        let link = slot.join("sibling");

        assert!(!super::sibling_link_present(&slot, &link, &destination).expect("missing entry"));

        std::fs::write(&link, b"occupied").expect("regular entry");
        assert!(matches!(
            super::sibling_link_present(&slot, &link, &destination),
            Err(crate::error::DevError::Refused(_))
        ));
        std::fs::remove_file(&link).expect("remove regular entry");

        let other = root.join("other");
        std::fs::create_dir(&other).expect("other checkout");
        std::os::unix::fs::symlink(&other, &link).expect("misdirected link");
        assert!(matches!(
            super::sibling_link_present(&slot, &link, &destination),
            Err(crate::error::DevError::Refused(_))
        ));
        std::fs::remove_file(&link).expect("remove misdirected link");

        std::os::unix::fs::symlink("../sibling", &link).expect("relative link");
        assert!(super::sibling_link_present(&slot, &link, &destination).expect("correct link"));
    }

    #[test]
    fn porcelain_records_keep_the_reason_of_a_lock() {
        let mut found = Vec::new();
        for record in [
            &b"worktree /src/foo"[..],
            b"HEAD 0123",
            b"branch refs/heads/main",
            b"",
            b"worktree /w/a\xff",
            b"detached",
            b"locked",
            b"",
            b"worktree /w/b",
            b"locked kept for a study",
            b"",
            b"worktree /w/c",
            b"prunable gitdir file points to non-existent location",
        ] {
            super::parse_registration_record(&mut found, record);
        }
        let locks: Vec<_> = found.iter().map(|r| r.lock.as_deref()).collect();
        assert_eq!(
            locks,
            [None, Some(&b""[..]), Some(b"kept for a study"), None]
        );
        assert_eq!(
            std::os::unix::ffi::OsStrExt::as_bytes(found[1].path.as_os_str()),
            b"/w/a\xff"
        );
    }

    #[test]
    fn same_place_resolves_parents_but_never_the_leaf() {
        let dir = crate::test_scratch::SCRATCH.dir("worktree", "same_place");
        let real = dir.join("real");
        std::fs::create_dir_all(&real).expect("real");
        std::os::unix::fs::symlink(&real, dir.join("alias")).expect("alias");
        assert!(super::same_place(&real.join("x"), &dir.join("alias/x")));
        assert!(!super::same_place(&real.join("x"), &real.join("y")));
        assert!(!super::same_place(&real, &dir.join("alias")));
    }

    #[test]
    fn legacy_worktree_name_is_prefix_plus_short_hash() {
        let prefix = legacy_prefix(Path::new("/src/foo"));
        assert_eq!(prefix, ".brokkr-worktree-foo-");
        assert!(is_worktree_name(&prefix, ".brokkr-worktree-foo-1a2b3c4"));
        assert!(!is_worktree_name(&prefix, ".brokkr-worktree-foo-"));
        assert!(!is_worktree_name(&prefix, ".brokkr-worktree-bar-1a2b3c4"));
    }

    #[test]
    fn a_checkout_does_not_claim_a_hyphen_extended_siblings_worktrees() {
        // `foo` and `foo-bar` share a parent under the config-one-level-up
        // layout; a bare prefix test would let `foo` purge these.
        let prefix = legacy_prefix(Path::new("/src/foo"));
        assert!(!is_worktree_name(
            &prefix,
            ".brokkr-worktree-foo-bar-1a2b3c4"
        ));
        assert!(!is_worktree_name(
            &prefix,
            ".brokkr-worktree-foo-beef-1a2b3c4"
        ));
    }

    #[test]
    fn slot_names_match_full_ids_and_older_abbreviations() {
        assert!(is_slot_name("a5cc1f812"));
        assert!(is_slot_name(&"a".repeat(40)));
        assert!(is_slot_name(&"b".repeat(64)));
        assert!(is_slot_name("a5cc1f8"));
        assert!(!is_slot_name("A5CC1F8"));
        assert!(!is_slot_name(".brokkr-target"));
        assert!(!is_slot_name(""));
    }

    #[test]
    fn checkout_keys_require_a_canonical_path() {
        let missing = crate::test_scratch::SCRATCH.path("worktree", "missing_checkout");
        assert!(checkout_dirs_at(Path::new("/slots"), &missing).is_err());
    }

    #[test]
    fn long_checkout_names_probe_the_original_key_and_list_current_slots() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("worktree", "long_keys");
        for len in [246, 247] {
            let origin = root.join(format!("{}é{}", "x".repeat(221), "y".repeat(len - 223)));
            std::fs::create_dir(&origin).expect("origin");
            let dirs = checkout_dirs_at(&root.join("slots"), &origin).expect("keys");
            assert_eq!(dirs[0].file_name().expect("current").len(), 254);
            assert_eq!(dirs[1].file_name().expect("legacy").len(), len + 9);
            let current = dirs[0].join("abcd");
            std::fs::create_dir_all(&current).expect("current slot");
            assert!(!super::legacy_key_present(&dirs[1]).expect("first cut"));
            let mut expected = vec![current];
            if len == 246 {
                let old = dirs[1].join("beef");
                std::fs::create_dir_all(&old).expect("earlier slot");
                assert!(super::legacy_key_present(&dirs[1]).expect("earlier key"));
                expected.push(old);
            }
            let mut scan = super::ScanErrors::default();
            let slots = super::list_at_with_scan(console, &origin, [&dirs[0], &dirs[1]], &mut scan);
            assert_eq!(slots, expected);
            assert!(!scan.incomplete());
        }
    }

    #[test]
    fn scan_retains_confirmed_slots_across_independent_failures() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("worktree", "partial_inventory");
        let origin = root.join("live");
        let current = root.join("current");
        let legacy = root.join("earlier");
        let good = current.join("abcd");
        std::fs::create_dir_all(&good).expect("current slot");
        std::fs::write(&legacy, b"occupied").expect("blocked key");
        std::fs::write(&origin, b"occupied").expect("blocked sibling parent");
        let mut scan = super::ScanErrors::default();
        assert_eq!(
            super::list_at_with_scan(console, &origin, [&current, &legacy], &mut scan),
            std::slice::from_ref(&good)
        );
        assert!(super::list_legacy(&origin.join("child"), &mut scan).is_empty());
        scan.report("inventory", |message| {
            assert!(message.contains("1 directory failure and 1 entry failure"));
            assert!(message.contains("earlier"));
        });

        std::fs::remove_file(&legacy).expect("clear key");
        let abandoned = legacy.join("beef");
        let suspect = legacy.join("dead/live");
        std::fs::create_dir_all(&abandoned).expect("abandoned slot");
        std::fs::create_dir_all(&suspect).expect("uncertain checkout");
        std::fs::write(suspect.join(".git"), vec![0; 65537]).expect("oversized metadata");
        let mut scan = super::ScanErrors::default();
        assert_eq!(
            super::list_at_with_scan(console, &origin, [&current, &legacy], &mut scan),
            [good, abandoned]
        );
        assert!(scan.incomplete());
        scan.report("inventory", |message| {
            assert!(message.contains("1 entry failure"));
            assert!(message.contains("dead/live/.git"));
        });
    }

    #[test]
    fn standalone_and_indeterminate_checkouts_fail_the_pre_target_removal_gate() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("worktree", "foreign_checkout");
        let origin = root.join("live");
        for checkout in [
            root.join(".brokkr-worktree-live-abcd"),
            root.join("abcd/live"),
        ] {
            let link = checkout.join(".git");
            std::fs::create_dir_all(&link).expect("standalone Git directory");
            let refused = || {
                // Kept with a reason, so a purge goes on with the others.
                assert!(matches!(
                    super::victim(console, &origin, &checkout, false),
                    Ok(Err(_))
                ));
            };
            refused();
            std::fs::remove_dir(&link).expect("clear Git directory");
            std::fs::write(&link, "gitdir: ../separate.git\n").expect("separate Git directory");
            refused();
            std::fs::write(&link, "invalid").expect("malformed gitfile");
            refused();
            std::fs::write(&link, vec![0; 65537]).expect("oversized gitfile");
            refused();
        }
    }

    #[test]
    fn current_and_earlier_keys_are_both_listed_without_moving_slots() {
        let console = &crate::output::ConsoleSession::new();
        let scratch = crate::test_scratch::SCRATCH.dir("worktree", "list_both_keys");
        let git_root = scratch.join("checkout");
        std::fs::create_dir(&git_root).expect("checkout directory");
        let slots = scratch.join("slots");
        let dirs = checkout_dirs_at(&slots, &git_root).expect("checkout keys");
        let canonical = std::fs::canonicalize(&git_root).expect("canonical root");
        let old_hash = xxhash_rust::xxh3::xxh3_64(canonical.as_os_str().as_encoded_bytes()) >> 32;
        assert_eq!(dirs[1], slots.join(format!("checkout-{old_hash:08x}")));
        assert_eq!(
            dirs[0].file_name().expect("key name").len(),
            "checkout-".len() + 32
        );

        let current = dirs[0].join("a".repeat(40));
        let earlier = dirs[1].join("b".repeat(40));
        let earlier_short = dirs[1].join("abcde1234");
        for slot in [&current, &earlier, &earlier_short] {
            std::fs::create_dir_all(slot).expect("slot directory");
        }
        let target = scratch.join("target");
        let earlier_target = target
            .join(super::TARGET_SUBDIR)
            .join(dirs[1].file_name().expect("earlier key"))
            .join(earlier.file_name().expect("slot ID"));
        assert_eq!(
            target_destination(&target, &earlier, Some(&earlier_target)).expect("earlier target"),
            Some(earlier_target)
        );

        let mut listed = list_at(console, &git_root, &dirs);
        listed.sort();
        let mut expected = vec![current, earlier, earlier_short];
        expected.sort();
        assert_eq!(listed, expected);
    }

    #[test]
    fn a_colliding_legacy_slot_of_another_repo_is_skipped_even_at_the_same_commit() {
        let console = &crate::output::ConsoleSession::new();
        let scratch = crate::test_scratch::SCRATCH.dir("worktree", "colliding_legacy_key");
        let git_root = scratch.join("mine/checkout");
        std::fs::create_dir_all(&git_root).expect("checkout directory");
        crate::git::run(
            console,
            &git_root,
            "init",
            ["init", "--quiet", "--template="],
        )
        .expect("init Git repo");
        crate::git::run(
            console,
            &git_root,
            "commit",
            [
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--quiet",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "initial commit",
            ],
        )
        .expect("commit");
        let commit = crate::git::resolve_commit(console, &git_root, "HEAD").expect("resolve HEAD");
        let other_parent = scratch.join("theirs");
        std::fs::create_dir(&other_parent).expect("clone parent");
        let other = other_parent.join("checkout");
        crate::git::run(
            console,
            &scratch,
            "clone",
            [
                "clone",
                "--quiet",
                "--local",
                "--template=",
                git_root.to_str().expect("root path"),
                other.to_str().expect("clone path"),
            ],
        )
        .expect("clone Git repo");

        let dirs = checkout_dirs_at(&scratch.join("slots"), &git_root).expect("checkout keys");
        let slot = dirs[1].join(commit.as_str());
        std::fs::create_dir_all(&slot).expect("slot directory");
        let checkout = super::checkout_in(&git_root, &slot);
        crate::git::run(
            console,
            &other,
            "worktree add",
            [
                "worktree",
                "add",
                "--detach",
                checkout.to_str().expect("checkout path"),
                commit.as_str(),
            ],
        )
        .expect("linked worktree");
        assert_eq!(
            reusable_legacy_slot(console, &other, &dirs[1], &commit).expect("own slot"),
            Some(slot.clone())
        );
        assert!(
            reusable_legacy_slot(console, &git_root, &dirs[1], &commit)
                .expect("foreign slot")
                .is_none()
        );
        assert!(list_at(console, &git_root, &dirs).is_empty());
        assert_eq!(list_at(console, &other, &dirs), vec![slot.clone()]);
        assert!(super::verify_checkout(console, &other, &checkout, &commit).is_ok());
        assert!(super::verify_checkout(console, &git_root, &checkout, &commit).is_err());
        std::fs::remove_file(checkout.join(".git")).expect("lose checkout metadata");
        assert_eq!(
            super::victim(console, &other, &checkout, false).expect("origin registration"),
            Ok(super::Registered::Yes)
        );
        // A standalone repository in the slot is not reused, and does not
        // refuse a cut that goes under the current key.
        std::fs::create_dir(checkout.join(".git")).expect("standalone Git directory");
        assert!(
            reusable_legacy_slot(console, &other, &dirs[1], &commit)
                .expect("standalone slot")
                .is_none()
        );
    }

    #[test]
    fn admission_rejects_a_standalone_clone_and_a_clean_reset_by_a_hook() {
        use std::os::unix::fs::PermissionsExt as _;

        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("worktree", "admission_identity");
        let origin = root.join("live");
        std::fs::create_dir(&origin).expect("origin");
        let git = |args: &[&str]| {
            crate::git::run(console, &origin, "fixture", args.iter().copied()).expect("git");
        };
        git(&["init", "--quiet", "--template="]);
        for message in ["first", "second"] {
            git(&[
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                message,
            ]);
        }
        let expected = crate::git::resolve_commit(console, &origin, "HEAD").expect("HEAD");
        let slot = root.join(expected.as_str());
        let checkout = super::checkout_in(&origin, &slot);
        std::fs::create_dir(&slot).expect("slot");
        let path = checkout.to_str().expect("checkout path");
        git(&["clone", "--template=", ".", path]);
        assert!(super::complete_at(console, &slot, &checkout, &expected).expect("reuse probe"));
        let admit = || {
            super::Worktree::admit(
                console,
                &origin,
                &slot,
                &expected,
                "second".into(),
                "fixture".into(),
            )
        };
        assert!(matches!(
            admit(),
            Err(crate::error::DevError::Refused(why)) if why.contains("linked worktree")
        ));
        std::fs::rename(&checkout, root.join("clone")).expect("move clone");

        let hooks = root.join("hooks");
        std::fs::create_dir(&hooks).expect("hooks");
        let hook = hooks.join("post-checkout");
        std::fs::write(&hook, "#!/bin/sh\nexec git reset --hard HEAD^\n").expect("hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::fs::write(slot.join(super::CUTTING_MARK), b"").expect("cut marker");
        git(&[
            "-c",
            &format!("core.hooksPath={}", hooks.display()),
            "worktree",
            "add",
            "--detach",
            path,
            expected.as_str(),
        ]);
        let parent = crate::git::resolve_commit(console, &origin, "HEAD^").expect("parent");
        assert!(super::verify_checkout(console, &origin, &checkout, &parent).is_ok());
        assert!(matches!(
            admit(),
            Err(crate::error::DevError::Refused(why)) if why.contains("has HEAD")
        ));
        assert!(slot.join(super::CUTTING_MARK).exists());
    }

    #[test]
    fn target_ownership_checks_the_root_and_rejects_redirected_components() {
        let scratch = crate::test_scratch::SCRATCH.dir("worktree", "target_ownership");
        let base = scratch.join("target");
        let slot = Path::new("/slots/checkout/012345678");
        let relative = Path::new(super::TARGET_SUBDIR).join("checkout/012345678");
        let owned = base.join(&relative);
        let foreign = scratch.join("foreign").join(&relative);
        assert_eq!(
            target_destination(&base, slot, Some(&foreign)).expect("foreign link"),
            None
        );
        assert_eq!(
            target_destination(&base, slot, Some(&relative)).expect("relative link"),
            None
        );
        assert_eq!(
            target_destination(&base, slot, Some(&owned)).expect("owned dangling link"),
            Some(owned.clone())
        );

        std::fs::create_dir_all(&foreign).expect("foreign directory");
        std::fs::create_dir(&base).expect("target root");
        std::os::unix::fs::symlink(
            scratch.join("foreign").join(super::TARGET_SUBDIR),
            base.join(super::TARGET_SUBDIR),
        )
        .expect("redirect target namespace");
        assert!(target_destination(&base, slot, Some(&owned)).is_err());
    }

    #[test]
    fn a_cold_origin_needs_the_backlink_the_key_and_the_name() {
        let scratch = crate::test_scratch::SCRATCH.dir("worktree", "cold_origin");
        let origin = scratch.join("live");
        let registration = origin.join(".git/worktrees/x");
        std::fs::create_dir_all(&registration).expect("registration");
        let origin = std::fs::canonicalize(&origin).expect("canonical origin");
        let container = scratch.join("container");
        let [key, _] = checkout_dirs_at(&container, &origin).expect("key");
        let checkout = key.join("0123456789").join("live");
        std::fs::create_dir_all(&checkout).expect("checkout");
        std::fs::write(
            checkout.join(".git"),
            format!("gitdir: {}\n", registration.display()),
        )
        .expect("git file");
        let backlink = registration.join("gitdir");

        std::fs::write(&backlink, format!("{}\n", checkout.join(".git").display()))
            .expect("backlink");
        assert_eq!(
            cold_origin(&container, &checkout).expect("origin"),
            Some(origin.clone())
        );

        // `worktree.useRelativePaths` writes the backlink relative to the
        // registration.
        let relative = Path::new("../../..")
            .join(checkout.strip_prefix(&scratch).expect("under scratch"))
            .join(".git");
        let registration_depth = registration.strip_prefix(&scratch).expect("under scratch");
        assert_eq!(registration_depth.components().count(), 4);
        std::fs::write(&backlink, format!("../{}\n", relative.display())).expect("relative");
        assert_eq!(
            cold_origin(&container, &checkout).expect("relative origin"),
            Some(origin.clone())
        );

        let other = key.join("0123456789").join("renamed");
        std::fs::create_dir_all(&other).expect("other checkout");
        std::fs::copy(checkout.join(".git"), other.join(".git")).expect("git file");
        assert_eq!(cold_origin(&container, &other).expect("misnamed"), None);

        let elsewhere = scratch.join("elsewhere");
        assert_eq!(cold_origin(&elsewhere, &checkout).expect("wrong key"), None);

        std::fs::write(&backlink, "/somewhere/else/.git\n").expect("foreign backlink");
        assert_eq!(cold_origin(&container, &checkout).expect("foreign"), None);
    }

    #[test]
    fn historical_package_stays_nested_even_with_a_matching_root_target() {
        let root = crate::test_scratch::SCRATCH.dir("worktree", "nested_build");
        let live = root.join("live");
        let checkout = root.join("cut");
        let nested = checkout.join("tools/client");
        std::fs::create_dir_all(live.join("tools/client")).expect("live package");
        std::fs::create_dir_all(&nested).expect("historical package");
        let repo = live.canonicalize().expect("repo");
        let select = || super::historical_build(&repo, &live.join("tools/client"), &checkout);
        let manifest = "[package]\nname = 'client'\nversion = '1.0.0'\n";
        std::fs::write(nested.join("Cargo.toml"), manifest).expect("nested manifest");
        assert_eq!(select().expect("standalone"), Some(nested.clone()));
        std::fs::write(checkout.join("Cargo.toml"), manifest).expect("root manifest");
        assert_eq!(select().expect("same name"), Some(nested.clone()));
        std::fs::rename(&nested, root.join("away")).expect("remove package");
        assert_eq!(select().expect("absent"), None);
        std::os::unix::fs::symlink(root.join("away"), &nested).expect("redirect");
        assert!(select().is_err());
    }

    #[test]
    fn path_deps_resolve_lexically_against_the_manifest_dir() {
        let root = Path::new("");
        assert_eq!(escape_of(root, "crates/x"), Escape::Inside);
        assert_eq!(
            escape_of(root, "../pbfhogg"),
            Escape::Sibling("pbfhogg".into())
        );
        assert_eq!(
            escape_of(root, "../pbfhogg/crates/core"),
            Escape::Sibling("pbfhogg".into())
        );
        // A member crate two deep climbing three levels lands one level out.
        let member = Path::new("crates/x");
        assert_eq!(escape_of(member, "../y"), Escape::Inside);
        assert_eq!(
            escape_of(member, "../../../pbfhogg"),
            Escape::Sibling("pbfhogg".into())
        );
        assert_eq!(escape_of(root, "../../far"), Escape::TooFar);
        assert_eq!(escape_of(root, ".."), Escape::TooFar);
        assert_eq!(escape_of(root, "/abs/dep"), Escape::Inside);
    }

    #[test]
    fn path_deps_are_read_from_manifests_under_native_filenames() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::ffi::OsStrExt as _;

        let root = crate::scope::test_git_tree(console, "worktree", "native_manifest_parent");
        let parent = root.join(std::ffi::OsStr::from_bytes(b"crate-\xff\nname"));
        std::fs::create_dir(&parent).expect("manifest directory");
        std::fs::write(
            parent.join("Cargo.toml"),
            b"[dependencies]\npeer = { path = '../../peer' }\n",
        )
        .expect("manifest");
        crate::git::run(console, &root, "add", ["add", "--force", "--all"])
            .expect("stage manifest");
        assert_eq!(
            super::outside_path_deps(console, &root, &root).expect("path deps"),
            ["peer"]
        );
    }

    #[test]
    fn dep_paths_are_found_in_every_dependency_table() {
        let manifest: toml_edit::DocumentMut = r#"
            [dependencies]
            a = { path = "../a" }
            reg = "1"
            [dev-dependencies]
            b = { path = "../b" }
            [target.'cfg(unix)'.build-dependencies]
            c = { path = "../c" }
            [workspace.dependencies]
            d = { path = "../d" }
            [patch.crates-io]
            e = { path = "../e" }
            [package]
            build = "../not-a-dep/build.rs"
        "#
        .parse()
        .expect("toml");
        let mut paths: Vec<_> = crate::manifest::dependency_paths(&manifest, true).collect();
        paths.sort();
        assert_eq!(paths, vec!["../a", "../b", "../c", "../d", "../e"]);
    }
}
