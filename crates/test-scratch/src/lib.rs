//! A test scratch allocator for brokkr's workspace members and for sibling
//! projects, which take it as a dev-dependency by path or git.
//!
//! Each crate whose tests need scratch declares one owner, naming its project
//! root relative to its own manifest directory:
//!
//! ```ignore
//! brokkr_test_scratch::declare!(pub(crate) SCRATCH, root = "../..");
//! let dir = crate::SCRATCH.dir("module", "test_name");
//! ```
//!
//! `declare!` captures `CARGO_MANIFEST_DIR` where it expands, so the location
//! always follows the declaring crate, never this allocator's own source. A
//! default anchored on this crate's manifest would put a sibling's scratch in
//! brokkr's checkout (a path dependency) or in Cargo's git checkout cache (a
//! git dependency), which is why there are no free functions. The root is
//! declared, not discovered: walking up to the nearest `[workspace]` manifest
//! gets `package.workspace` and `exclude` wrong. The declared root must exist
//! and hold a `Cargo.toml`, which catches most wrong depths. A reusable
//! fixture in another crate takes the caller's [`Owner`] or a path it
//! allocated; a fixture that declares its own owner writes under its own
//! project.
//!
//! The base under the root is fixed: `.brokkr/test-scratch/`, in brokkr's
//! project state directory, the same name in every project. Nothing configures
//! it; no environment variable or `brokkr.toml` key moves it. It sits outside
//! cargo's target directory, where a custom profile of the same name would
//! build into it. `.brokkr` and the base must be real directories, as the
//! state root's contract requires; a symlink at either is refused, not
//! followed. Older brokkr builds used `target/test-tmp/`; that leftover is not
//! swept, since a matching name there is no proof of ownership, and a
//! whole-target `cargo clean` reclaims it.
//!
//! Each test process claims one `run-TOKEN` directory per base, mode 0700, and
//! holds an exclusive flock on that directory for its whole life. Owners whose
//! roots resolve to one base share that run. The flock is the only liveness
//! record, so there is no separate lock file for a failed cleanup to strand.
//! A flock is per open file description and std opens close on exec, so a
//! child that execs (a test that re-runs its own binary) never holds its
//! parent's lease and claims its own root.
//!
//! Residue: the lifetime is the test process, not the test. An ordinary exit
//! tries to remove every run root the process claimed, while still holding
//! the leases, ignoring a failure, so a failed test whose process exits normally keeps nothing for
//! inspection, and a passing test's files accumulate until its process exits.
//! After an abrupt exit a root stays until the next process claims a root in
//! that base, which may be another test binary of the same run. Each claim
//! tries to sweep, best effort, under a flock on the base held from the sweep
//! through taking the new root's lease, every well-formed `run-TOKEN`
//! directory whose lease it can take. Anything else under the base is never touched. No `keep` is offered:
//! a kept tree would need a second residue protocol, outside the sweep's
//! ownership, with its own rule for when deleting it is allowed.
//!
//! A scratch path belongs to the test that claimed it. A subprocess that uses
//! it must finish before that test process exits: no borrower lease keeps a
//! root alive past its owner, since a dead owner's fixture has no test left to
//! pass. A base nested inside another run's tree (a generated fixture project
//! with its own owner) lives only as long as that outer run. Allocation must
//! not race the process's ordinary exit either: a thread still allocating
//! after the exit callback removed the run could recreate the run directory
//! unleased, where another claim may sweep it.
//!
//! Callers are tests, so a failure to allocate panics at the call site rather
//! than handing every caller an error to unwrap. Linux only: the run token
//! comes from `getrandom`.

#![allow(
    clippy::panic,
    reason = "a dev-only allocator: a failed claim is the test's failure"
)]

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

const RUN_PREFIX: &str = "run-";
const TOKEN_LEN: usize = 32;

/// brokkr's project state directory at the project root.
const STATE_DIR: &str = ".brokkr";
/// This allocator's child of the state directory.
const BASE_NAME: &str = "test-scratch";

/// Declare a crate's scratch owner: `declare!(VIS NAME, root = "REL")`, where
/// `REL` is the project root relative to the declaring crate's manifest
/// directory (`"."` for a package at the root, `"../.."` for `crates/x`).
#[macro_export]
macro_rules! declare {
    ($vis:vis $name:ident, root = $root:literal) => {
        $vis static $name: $crate::Owner =
            $crate::Owner::__declared(::core::env!("CARGO_MANIFEST_DIR"), $root);
    };
}

/// One crate's scratch owner, made by [`declare!`]. Its methods resolve the
/// base on first use; owners of one base share its run root and its names.
pub struct Owner {
    manifest: &'static str,
    root: &'static str,
    base: OnceLock<&'static Base>,
}

/// One base's process state: its run root, once claimed, and the names
/// handed out in it.
struct Base {
    path: PathBuf,
    run: OnceLock<Run>,
    /// Every `(module, name)` handed out so far this process.
    taken: Mutex<BTreeSet<(String, String)>>,
}

struct Run {
    path: PathBuf,
    pid: u32,
    /// The liveness flock that keeps other claims from sweeping `path`.
    _owner: File,
}

/// Every base this process has resolved. Held only to find or add an entry
/// and by the exit callback, never across a claim, so a blocked flock on one
/// base stalls no other base and never the exit.
// A fork without exec shares its parent's allocator state and is unsupported.
static BASES: Mutex<Vec<&'static Base>> = Mutex::new(Vec::new());

impl Owner {
    #[doc(hidden)]
    pub const fn __declared(manifest: &'static str, root: &'static str) -> Self {
        Self {
            manifest,
            root,
            base: OnceLock::new(),
        }
    }

    /// A fresh, empty scratch **directory** for one test.
    ///
    /// `module` groups the directories on disk (pass the module's own name);
    /// `name` identifies the test and must be unique within that module.
    #[track_caller]
    pub fn dir(&self, module: &str, name: &str) -> PathBuf {
        let dir = self.claimed_path(module, name);
        fs::create_dir(&dir).unwrap_or_else(|e| panic!("could not create scratch {dir:?}: {e}"));
        dir
    }

    /// A scratch **file path** for one test. The allocator creates only the
    /// parent directory and checks that the path is vacant, for tests where
    /// the file's own creation is what is under test.
    #[track_caller]
    pub fn path(&self, module: &str, name: &str) -> PathBuf {
        let path = self.claimed_path(module, name);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => panic!("could not inspect scratch path {path:?}: {e}"),
            Ok(_) => panic!("scratch path {path:?} already exists"),
        }
        path
    }

    /// This process's run root in this owner's base, if a claim has made
    /// one. Never allocates, and never creates the base. An owner not yet
    /// used this process answers `None` even when another owner of the same
    /// base has claimed it.
    pub fn run_root(&self) -> Option<&'static Path> {
        self.base
            .get()
            .and_then(|base| base.run.get())
            .map(|run| run.path.as_path())
    }

    #[track_caller]
    fn resolved(&self) -> &'static Base {
        self.base.get_or_init(|| {
            resolve(Path::new(self.manifest), self.root).unwrap_or_else(|e| {
                panic!(
                    "could not resolve the test scratch base for root {:?} of {:?}: {e}",
                    self.root, self.manifest
                )
            })
        })
    }

    /// Claim `(module, name)` and prepare the module directory.
    #[track_caller]
    fn claimed_path(&self, module: &str, name: &str) -> PathBuf {
        assert!(plain_component(module), "invalid scratch module {module:?}");
        assert!(plain_component(name), "invalid scratch name {name:?}");
        let base = self.resolved();
        let fresh = base
            .taken
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((module.to_owned(), name.to_owned()));
        assert!(
            fresh,
            "scratch name {name:?} is used twice in module {module:?}. Give each \
             test its own name. Shared helpers can take a path from their caller."
        );
        let dir = base.run_root_or_claim().join(module);
        fs::create_dir_all(&dir)
            .unwrap_or_else(|e| panic!("could not create scratch module {dir:?}: {e}"));
        dir.join(name)
    }
}

impl Base {
    fn run_root_or_claim(&self) -> &Path {
        &self
            .run
            .get_or_init(|| {
                claim_run(&self.path).unwrap_or_else(|e| {
                    panic!(
                        "could not claim a test scratch root in {:?}: {e}",
                        self.path
                    )
                })
            })
            .path
    }
}

/// The base for a declared root: the root must be a relative spelling that
/// names a directory holding a `Cargo.toml`; `.brokkr` and the base under it
/// are created as real directories before the base is canonicalized, so a
/// symlink is refused rather than resolved away.
fn resolve(manifest: &Path, root: &str) -> io::Result<&'static Base> {
    if Path::new(root).is_absolute() {
        return Err(io::Error::other("the declared root must be relative"));
    }
    let root = manifest.join(root);
    if !fs::metadata(root.join("Cargo.toml"))?.is_file() {
        return Err(io::Error::other(format!(
            "{root:?} holds no Cargo.toml file"
        )));
    }
    let path = fs::canonicalize(ensure_base(&root)?)?;
    let mut bases = BASES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(base) = bases.iter().find(|base| base.path == path) {
        return Ok(base);
    }
    if bases.is_empty() {
        // SAFETY: the callback has the C ABI and reads only static state.
        if unsafe { libc::atexit(cleanup) } != 0 {
            return Err(io::Error::other("cannot register test scratch cleanup"));
        }
    }
    let base: &'static Base = Box::leak(Box::new(Base {
        path,
        run: OnceLock::new(),
        taken: Mutex::new(BTreeSet::new()),
    }));
    bases.push(base);
    Ok(base)
}

/// Create `path` if absent and require a real directory there, never a
/// symlink to one.
fn real_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    if fs::symlink_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{path:?} is not a real directory"
        )))
    }
}

/// The base, `.brokkr/test-scratch` at the project root, created as real
/// directories.
fn ensure_base(root: &Path) -> io::Result<PathBuf> {
    let state = root.join(STATE_DIR);
    real_dir(&state)?;
    let base = state.join(BASE_NAME);
    real_dir(&base)?;
    Ok(base)
}

fn claim_run(base: &Path) -> io::Result<Run> {
    let namespace = open_dir(base)?;
    // Held from the sweep until the new root is leased, so no sweep ever sees
    // this root unowned. A process killed in between releases it.
    namespace.lock()?;
    sweep(base);
    let token = fresh_token()?;
    let path = base.join(format!("{RUN_PREFIX}{token}"));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    // The umask can strip owner bits from the create mode; set it outright.
    let owner = fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
        .and_then(|()| open_dir(&path))
        .and_then(|owner| owner.try_lock().map(|()| owner).map_err(io::Error::other));
    let owner = match owner {
        Ok(owner) => owner,
        Err(e) => {
            drop(fs::remove_dir(&path));
            return Err(io::Error::other(format!("cannot lease {path:?}: {e}")));
        }
    };
    drop(namespace);
    Ok(Run {
        path,
        pid: std::process::id(),
        _owner: owner,
    })
}

fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}

/// 128 random bits as lowercase hex.
fn fresh_token() -> io::Result<String> {
    let mut bytes = [0_u8; TOKEN_LEN / 2];
    let mut filled = 0;
    while filled < bytes.len() {
        let rest = &mut bytes[filled..];
        // SAFETY: the pointer and length describe `rest`, which outlives the call.
        let got = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        match usize::try_from(got) {
            Ok(n) => filled += n,
            Err(_) => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn is_run_name(name: &str) -> bool {
    name.strip_prefix(RUN_PREFIX).is_some_and(|token| {
        token.len() == TOKEN_LEN
            && token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Remove every well-formed run directory whose lease is free. Best effort:
/// a busy, unreadable or unremovable entry stays for a later claim.
fn sweep(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(is_run_name) {
            continue;
        }
        let path = entry.path();
        if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        if let Ok(owner) = open_dir(&path)
            && owner.try_lock().is_ok()
        {
            drop(fs::remove_dir_all(&path));
        }
    }
}

/// An ordinary exit removes every claimed root while its lease is still held.
/// A claim still in flight is not waited for: its root, published or not, is
/// residue the next claim sweeps.
extern "C" fn cleanup() {
    let bases = BASES.lock().unwrap_or_else(PoisonError::into_inner);
    for base in bases.iter() {
        // A forked child inherits the exit callback; the parent keeps its root.
        if let Some(run) = base.run.get()
            && run.pid == std::process::id()
        {
            drop(fs::remove_dir_all(&run.path));
        }
    }
}

fn plain_component(value: &str) -> bool {
    !value.is_empty() && !value.contains(['/', '\0']) && !matches!(value, "." | "..")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    crate::declare!(SCRATCH, root = "../..");
    // The same base spelled another way: it shares SCRATCH's run and names.
    crate::declare!(ALIAS, root = "../../crates/..");

    fn leaked(path: &Path) -> &'static str {
        Box::leak(path.to_str().unwrap().to_owned().into_boxed_str())
    }

    #[test]
    fn a_directory_comes_back_empty() {
        let dir = SCRATCH.dir("test-scratch", "empty");
        assert!(dir.is_dir());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        assert!(dir.starts_with(SCRATCH.run_root().unwrap()));
    }

    #[test]
    fn a_path_is_not_created_but_its_parent_is() {
        let path = SCRATCH.path("test-scratch", "not_yet");
        assert!(!path.exists());
        assert!(path.parent().unwrap().is_dir());
    }

    // An occupied name fails at the claim, including for callers that use
    // path without creating the file straight away.
    #[test]
    #[should_panic(expected = "used twice in module")]
    fn a_repeated_name_is_refused() {
        let _first = SCRATCH.dir("test-scratch", "dupe");
        let _second = SCRATCH.dir("test-scratch", "dupe");
    }

    // Modules are separate namespaces: the same test name in two modules is
    // two directories and must not trip the guard.
    #[test]
    fn the_same_name_in_two_modules_is_fine() {
        let a = SCRATCH.dir("test-scratch-a", "shared_name");
        let b = SCRATCH.dir("test-scratch-b", "shared_name");
        assert_ne!(a, b);
    }

    #[test]
    fn the_root_is_private() {
        SCRATCH.dir("test-scratch", "private");
        let mode = fs::metadata(SCRATCH.run_root().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    // The sweep takes only well-formed run directories whose lease is free:
    // a held lease, a foreign name and a symlink to a run directory survive.
    #[test]
    fn the_sweep_takes_only_unleased_run_directories() {
        let base = SCRATCH.dir("test-scratch", "sweep");
        let dead = base.join(format!("{RUN_PREFIX}{}", "a".repeat(TOKEN_LEN)));
        let live = base.join(format!("{RUN_PREFIX}{}", "b".repeat(TOKEN_LEN)));
        let foreign = base.join("run-not-a-token");
        let target = base.join("kept");
        let link = base.join(format!("{RUN_PREFIX}{}", "c".repeat(TOKEN_LEN)));
        for dir in [&dead, &live, &foreign, &target] {
            fs::create_dir_all(dir.join("inner")).unwrap();
        }
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let lease = open_dir(&live).unwrap();
        lease.try_lock().unwrap();

        sweep(&base);

        assert!(!dead.exists());
        assert!(live.join("inner").is_dir());
        assert!(foreign.join("inner").is_dir());
        assert!(target.join("inner").is_dir());
        assert!(fs::symlink_metadata(&link).is_ok());
    }

    // The base follows the declaring crate's manifest, not this crate's
    // source: here they coincide, so the run sits under this checkout.
    #[test]
    fn the_base_is_the_declared_roots_state_directory_child() {
        SCRATCH.dir("test-scratch", "anchored");
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let expected = fs::canonicalize(checkout)
            .unwrap()
            .join(".brokkr/test-scratch");
        assert!(SCRATCH.run_root().unwrap().starts_with(expected));
    }

    // Two owners whose roots name one base share its run and its names.
    #[test]
    fn owners_of_one_base_share_the_run() {
        SCRATCH.dir("test-scratch-alias", "primed");
        let dir = ALIAS.dir("test-scratch-alias", "shared");
        assert_eq!(ALIAS.run_root(), SCRATCH.run_root());
        assert!(dir.starts_with(SCRATCH.run_root().unwrap()));
        let again = std::panic::catch_unwind(|| SCRATCH.dir("test-scratch-alias", "shared"));
        let payload = again.unwrap_err();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap();
        assert!(message.contains("used twice in module"), "{message}");
    }

    // A different project root gets its own base, run and names, and the
    // first claim creates its state directory there.
    #[test]
    fn another_root_gets_its_own_run() {
        let project = SCRATCH.dir("test-scratch", "other_project");
        fs::write(project.join("Cargo.toml"), "").unwrap();
        let crate_dir = project.join("crates/member");
        fs::create_dir_all(&crate_dir).unwrap();
        let other = Owner::__declared(leaked(&crate_dir), "../..");
        let dir = other.dir("test-scratch", "other_project");
        let base = fs::canonicalize(project.join(".brokkr/test-scratch")).unwrap();
        assert!(other.run_root().unwrap().starts_with(base));
        assert!(dir.starts_with(other.run_root().unwrap()));
        assert_ne!(other.run_root(), SCRATCH.run_root());
    }

    // A wrong depth lands on a directory with no manifest and is refused, as
    // is an absolute root.
    #[test]
    fn a_root_without_a_manifest_or_absolute_is_refused() {
        let project = SCRATCH.dir("test-scratch", "no_manifest");
        assert!(resolve(&project, ".").is_err());
        assert!(!project.join(STATE_DIR).exists());
        assert!(resolve(&project, "/").is_err());
    }

    #[test]
    fn run_root_never_allocates() {
        let project = SCRATCH.dir("test-scratch", "unclaimed");
        fs::write(project.join("Cargo.toml"), "").unwrap();
        let other = Owner::__declared(leaked(&project), ".");
        assert!(other.run_root().is_none());
        assert!(!project.join(STATE_DIR).exists());
    }

    // A symlinked state directory or base is refused, and nothing is created
    // at the symlink's destination.
    #[test]
    fn a_symlinked_state_directory_or_base_is_refused() {
        let root = SCRATCH.dir("test-scratch", "linked_state");
        let elsewhere = root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join(STATE_DIR)).unwrap();
        assert!(ensure_base(&root).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);

        let root = SCRATCH.dir("test-scratch", "linked_base");
        fs::create_dir_all(root.join(STATE_DIR)).unwrap();
        let elsewhere = root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join(STATE_DIR).join(BASE_NAME)).unwrap();
        assert!(ensure_base(&root).is_err());
    }

    #[test]
    fn a_token_is_lowercase_hex_of_the_run_length() {
        let token = fresh_token().unwrap();
        assert!(is_run_name(&format!("{RUN_PREFIX}{token}")));
        assert_ne!(token, fresh_token().unwrap());
    }
}
