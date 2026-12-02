//! The test scratch allocator every workspace member's tests share: `scratch`
//! for a directory, `scratch_path` for a file path, and `run_root` for the
//! brokkr binary's cargo fixture pin.
//!
//! The location belongs to this allocator: `target/test-tmp/` at the root of
//! the source checkout the crate was built from, read from this crate's own
//! manifest directory, so every member's tests share one base wherever cargo
//! puts their artifacts. Nothing configures it; no environment variable or
//! `brokkr.toml` key moves it.
//!
//! Each test process claims one `run-TOKEN` directory, mode 0700, and holds an
//! exclusive flock on that directory for its whole life. The flock is the only
//! liveness record, so there is no separate lock file for a failed cleanup to
//! strand. A flock is per open file description and std opens close on exec,
//! so a child that execs (a test that re-runs its own binary) never holds its
//! parent's lease and claims its own root.
//!
//! Residue: an ordinary exit removes the process's root while still holding
//! its lease. After an abrupt exit the root stays until the next process
//! claims a root, which may be another test binary of the same run. Each claim
//! sweeps, under a flock on the base held from the sweep through taking the
//! new root's lease, every well-formed `run-TOKEN` directory whose lease it can
//! take. Anything else under the base is never touched.
//!
//! A scratch path belongs to the test that claimed it. A subprocess that uses
//! it must finish before that test process exits: no borrower lease keeps a
//! root alive past its owner, since a dead owner's fixture has no test left to
//! pass.
//!
//! Callers are tests, so a failure to allocate panics at the call site rather
//! than handing every caller an error to unwrap.

#![allow(
    clippy::panic,
    reason = "a dev-only allocator: a failed claim is the test's failure"
)]

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const RUN_PREFIX: &str = "run-";
const TOKEN_LEN: usize = 32;

struct Run {
    path: PathBuf,
    pid: u32,
    /// The liveness flock that keeps other claims from sweeping `path`.
    _owner: File,
}

static RUN: OnceLock<Run> = OnceLock::new();

/// Every `(module, name)` handed out so far this process.
static TAKEN: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());

/// The shared base: `target/test-tmp` at the checkout root.
fn base() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().and_then(Path::parent).unwrap_or_else(|| {
        panic!("test scratch crate is not two levels below a checkout: {manifest:?}")
    });
    root.join("target/test-tmp")
}

fn run_root_or_claim() -> &'static Path {
    &RUN.get_or_init(|| {
        let base = base();
        claim_run(&base)
            .unwrap_or_else(|e| panic!("could not claim a test scratch root under {base:?}: {e}"))
    })
    .path
}

fn claim_run(base: &Path) -> io::Result<Run> {
    fs::create_dir_all(base)?;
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
    // SAFETY: the callback has the C ABI and reads only static state.
    if unsafe { libc::atexit(cleanup) } != 0 {
        drop(fs::remove_dir(&path));
        return Err(io::Error::other("cannot register test scratch cleanup"));
    }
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

/// An ordinary exit removes the root while the lease is still held.
extern "C" fn cleanup() {
    // A forked child inherits the exit callback; the parent keeps its root.
    if let Some(run) = RUN.get()
        && run.pid == std::process::id()
    {
        drop(fs::remove_dir_all(&run.path));
    }
}

fn plain_component(value: &str) -> bool {
    !value.is_empty() && !value.contains(['/', '\0']) && !matches!(value, "." | "..")
}

/// Claim `(module, name)` and prepare the module directory.
#[track_caller]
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
    let dir = run_root_or_claim().join(module);
    fs::create_dir_all(&dir)
        .unwrap_or_else(|e| panic!("could not create scratch module {dir:?}: {e}"));
    dir.join(name)
}

/// A fresh, empty scratch **directory** for one test.
///
/// `module` groups the directories on disk (pass the module's own name);
/// `name` identifies the test and must be unique within that module.
#[track_caller]
pub fn scratch(module: &str, name: &str) -> PathBuf {
    let dir = claimed_path(module, name);
    fs::create_dir(&dir).unwrap_or_else(|e| panic!("could not create scratch {dir:?}: {e}"));
    dir
}

/// A scratch **file path** for one test. The allocator creates only the
/// parent directory and checks that the path is vacant, for tests where the
/// file's own creation is what is under test.
#[track_caller]
pub fn scratch_path(module: &str, name: &str) -> PathBuf {
    let path = claimed_path(module, name);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => panic!("could not inspect scratch path {path:?}: {e}"),
        Ok(_) => panic!("scratch path {path:?} already exists"),
    }
    path
}

/// This process's root, if a claim has made one. Never allocates.
pub fn run_root() -> Option<&'static Path> {
    RUN.get().map(|run| run.path.as_path())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_directory_comes_back_empty() {
        let dir = scratch("test-scratch", "empty");
        assert!(dir.is_dir());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        assert!(dir.starts_with(run_root().unwrap()));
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

    #[test]
    fn the_root_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        scratch("test-scratch", "private");
        let mode = fs::metadata(run_root().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    // The sweep takes only well-formed run directories whose lease is free:
    // a held lease, a foreign name and a symlink to a run directory survive.
    #[test]
    fn the_sweep_takes_only_unleased_run_directories() {
        let base = scratch("test-scratch", "sweep");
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

    #[test]
    fn a_token_is_lowercase_hex_of_the_run_length() {
        let token = fresh_token().unwrap();
        assert!(is_run_name(&format!("{RUN_PREFIX}{token}")));
        assert_ne!(token, fresh_token().unwrap());
    }
}
