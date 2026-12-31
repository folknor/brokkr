//! How long `brokkr build`'s snapshots live, and copies of them for callers.
//!
//! A snapshot is one directory in `.brokkr/artifacts/`, named by the digest of
//! the program in it. Its modification time says when it was last handed out.
//! A day later it goes, unless a process still runs it or names it in its
//! arguments. A caller that needs one for longer asks for a copy.

use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::clean::layout::ProjectState;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};

brokkr_policy::declare! {
    pub(crate) SNAPSHOT_POLICIES in "src/snapshots.rs" {
        /// How long a snapshot is kept after it was last handed out.
        const KEEP: Seconds = 86_400;
        "Build snapshot retention";
    }
}

/// An expired snapshot on its way out, until the lock is released.
const EXPIRED: &str = ".expired-";

/// Note that `snapshot`, a directory of the store, is handed out now.
pub(crate) fn hand_out(snapshot: &Path) -> Result<(), DevError> {
    std::fs::File::open(snapshot)
        .and_then(|dir| dir.set_modified(SystemTime::now()))
        .map_err(|error| DevError::io_at("cannot renew the snapshot", snapshot, error))
}

/// Move the snapshots of a project that nobody needs aside, to be deleted when
/// the lock is released. Runs under a fresh hold. Nothing is touched through a
/// link, which could lead to another project's.
pub(crate) fn expire(console: &ConsoleSession, state: &ProjectState) {
    expire_with_proc(console, state, Path::new("/proc"));
}

fn expire_with_proc(console: &ConsoleSession, state: &ProjectState, proc: &Path) {
    let store = state.artifacts_dir();
    match state.existing_store_dir(&store) {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            console.detail(&format!("leaving build snapshots alone: {error}"));
            return;
        }
    }
    // Processes name it by its absolute path.
    let Ok(store) = std::path::absolute(store) else {
        return;
    };
    let store = store.as_path();
    let entries = match std::fs::read_dir(store) {
        Ok(entries) => entries,
        Err(error) => {
            console.detail(&format!(
                "could not look for expired snapshots in {}: {error}",
                output::path(store)
            ));
            return;
        }
    };
    let old = expired(console, store, entries, SystemTime::now());
    if old.is_empty() {
        return;
    }
    let used = match in_use(store, proc) {
        Ok(used) => used,
        Err(error) => {
            console.warn(&format!(
                "keeping build snapshots because brokkr could not list {}: {error}",
                output::path(proc)
            ));
            return;
        }
    };
    for snapshot in old {
        if used.iter().any(|path| path.starts_with(&snapshot)) {
            continue;
        }
        match retire(console, store, &snapshot) {
            Ok(tree) => crate::build_store::delete_later(tree),
            Err(error) => console.detail(&format!(
                "kept snapshot {}: {error}",
                output::path(&snapshot)
            )),
        }
    }
}

/// The snapshots last handed out more than [`KEEP`] ago. Those an earlier
/// command moved aside and didn't delete are queued again.
fn expired(
    console: &ConsoleSession,
    store: &Path,
    entries: impl IntoIterator<Item = io::Result<std::fs::DirEntry>>,
    now: SystemTime,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in entries {
        match entry {
            Err(error) => console.warn(&format!(
                "cannot read an entry in {}: {error}",
                output::path(store)
            )),
            Ok(entry) => match is_expired(&entry, now) {
                Ok(true) => out.push(entry.path()),
                Ok(false) => {}
                Err(error) => console.warn(&format!(
                    "cannot inspect {}: {error}",
                    output::path(&entry.path())
                )),
            },
        }
    }
    out
}

fn is_expired(entry: &std::fs::DirEntry, now: SystemTime) -> io::Result<bool> {
    let name = entry.file_name();
    let Some(name) = name.to_str() else {
        return Ok(false);
    };
    if !entry.file_type()?.is_dir() {
        return Ok(false);
    }
    if name
        .strip_prefix(EXPIRED)
        .is_some_and(|token| brokkr_lock::RunToken::parse(token).is_some())
    {
        crate::build_store::delete_later(entry.path());
        return Ok(false);
    }
    // A time in the future is no age.
    Ok(crate::runnables::is_snapshot_dir_name(name)
        && now
            .duration_since(entry.metadata()?.modified()?)
            .is_ok_and(|age| age > KEEP))
}

fn retire(console: &ConsoleSession, store: &Path, snapshot: &Path) -> io::Result<PathBuf> {
    // A reserved launch may use it.
    let _claim = crate::reservations::Mutation::claim(console, &[snapshot], &[])?;
    let token = brokkr_lock::RunToken::try_mint()?;
    let tree = store.join(format!("{EXPIRED}{}", token.as_str()));
    std::fs::rename(snapshot, &tree)?;
    Ok(tree)
}

/// Every path below `store` that a process we can read runs, or has in its
/// arguments, alone or as in `--bin=PATH`.
/// A process may exit or deny access, but an incomplete listing leaves every
/// snapshot's use unknown.
fn in_use(store: &Path, proc: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for process in std::fs::read_dir(proc)? {
        let process = process?;
        let name = process.file_name();
        if !name.as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        if let Ok(exe) = std::fs::read_link(process.path().join("exe")) {
            out.push(exe);
        }
        let arguments = std::fs::read(process.path().join("cmdline")).unwrap_or_default();
        out.extend(named(&arguments, store.as_os_str().as_bytes()));
    }
    Ok(out)
}

/// The paths that start with `store` in `text`, each up to the next NUL. One
/// may have more after it; what matters is the snapshot it starts with.
fn named(text: &[u8], store: &[u8]) -> Vec<PathBuf> {
    if store.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for argument in text.split(|&byte| byte == 0) {
        for (at, window) in argument.windows(store.len()).enumerate() {
            if window == store {
                out.push(PathBuf::from(std::ffi::OsStr::from_bytes(&argument[at..])));
            }
        }
    }
    out
}

/// Copy `snapshot` into the directory `to`, replacing a file of its name, and
/// return the copy's absolute path. The copy is the caller's: brokkr never
/// deletes it.
pub(crate) fn copy_to(
    console: &ConsoleSession,
    snapshot: &Path,
    to: &Path,
) -> Result<PathBuf, DevError> {
    let to = std::path::absolute(to)?;
    let name = snapshot
        .file_name()
        .ok_or_else(|| DevError::Internal("a snapshot has no file name".into()))?;
    std::fs::create_dir_all(&to)
        .map_err(|error| DevError::io_at("cannot create the directory", &to, error))?;
    crate::disk_gate::check_paths(console, &[("copy of the build", &to)])?;
    let mut source = std::fs::File::open(snapshot)
        .map_err(|error| DevError::io_at("cannot open the snapshot", snapshot, error))?;
    let (staging, mut copy) = crate::runnables::Staging::create(console, &to)?;
    let fail = |error| DevError::io_at("cannot copy the snapshot into", &to, error);
    io::copy(&mut source, &mut copy).map_err(fail)?;
    copy.set_permissions(source.metadata().map_err(fail)?.permissions())
        .map_err(fail)?;
    let dest = to.join(name);
    staging.publish(&copy, &dest)?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn state(name: &str) -> (ProjectState, PathBuf) {
        let root = crate::test_scratch::SCRATCH.dir("snapshots", name);
        let state = ProjectState::new(&root);
        let store = state.artifacts_dir();
        std::fs::create_dir_all(&store).unwrap();
        (state, store)
    }

    fn snapshot(store: &Path, digit: char, age: std::time::Duration) -> PathBuf {
        let dir = store.join(String::from(digit).repeat(32));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app"), [digit as u8]).unwrap();
        std::fs::File::open(&dir)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
        dir
    }

    #[test]
    fn a_snapshot_expires_a_day_after_it_was_last_handed_out() {
        let (state, store) = state("expired");
        let fresh = snapshot(&store, 'a', KEEP / 2);
        let old = snapshot(&store, 'b', KEEP * 2);
        let renewed = snapshot(&store, 'c', KEEP * 2);
        std::fs::create_dir(store.join("not-a-digest")).unwrap();
        hand_out(&renewed).unwrap();
        let console = &ConsoleSession::new();
        let scan = |now| expired(console, &store, std::fs::read_dir(&store).unwrap(), now);
        assert_eq!(scan(SystemTime::now()), std::slice::from_ref(&old));
        // A clock that was ahead makes nothing old.
        assert!(scan(SystemTime::UNIX_EPOCH).is_empty());
        expire(console, &state);
        assert!(!old.exists());
        assert!(fresh.exists() && renewed.exists());

        // Another project's state, reached through a link.
        let old = snapshot(&store, 'b', KEEP * 2);
        let linked = crate::test_scratch::SCRATCH.dir("snapshots", "linked");
        let there = ProjectState::new(&linked);
        std::os::unix::fs::symlink(state.root(), there.root()).unwrap();
        expire(console, &there);
        assert!(old.exists());
    }

    #[test]
    fn a_failed_process_listing_keeps_expired_snapshots() {
        let (state, store) = state("missing_proc");
        let old = snapshot(&store, 'a', KEEP * 2);
        expire_with_proc(&ConsoleSession::new(), &state, &store.join("missing"));
        assert!(old.exists());
    }

    #[test]
    fn unreadable_entries_do_not_hide_later_snapshots() {
        let (_, store) = state("bad_entries");
        let gone = snapshot(&store, 'a', KEEP * 2);
        let stale = std::fs::read_dir(&store).unwrap().next().unwrap();
        std::fs::remove_file(gone.join("app")).unwrap();
        std::fs::remove_dir(gone).unwrap();
        let old = snapshot(&store, 'b', KEEP * 2);
        let entries = [Err(io::Error::other("bad entry")), stale]
            .into_iter()
            .chain(std::fs::read_dir(&store).unwrap());
        assert_eq!(
            expired(&ConsoleSession::new(), &store, entries, SystemTime::now()),
            [old]
        );
    }

    #[test]
    fn a_snapshot_named_by_a_running_process_is_kept() {
        use std::os::unix::process::CommandExt as _;

        let (state, store) = state("in_use");
        let named = snapshot(&store, 'd', KEEP * 2);
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .arg0(format!("--bin={}/app", named.to_str().unwrap()))
            .spawn()
            .unwrap();
        // Until the exec, the child has our arguments.
        while !in_use(&store, Path::new("/proc"))
            .unwrap()
            .iter()
            .any(|path| path.starts_with(&named))
        {
            std::thread::yield_now();
        }
        expire(&ConsoleSession::new(), &state);
        assert!(named.exists());
        child.kill().unwrap();
        child.wait().unwrap();
        expire(&ConsoleSession::new(), &state);
        assert!(!named.exists());
    }

    #[test]
    fn a_copy_is_the_callers_own_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = crate::test_scratch::SCRATCH.dir("snapshots", "copy");
        let source = snapshot(&root, 'e', KEEP).join("app");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).unwrap();
        let to = root.join("new/place");
        let console = &ConsoleSession::new();
        let copy = copy_to(console, &source, &to).unwrap();
        assert_eq!(copy, to.join("app"));
        std::fs::write(&source, "rebuilt").unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"e");
        assert_eq!(
            std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // Again, over the first.
        copy_to(console, &source, &to).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"rebuilt");
        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 1);
    }
}
