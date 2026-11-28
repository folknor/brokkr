//! Private scratch roots for this binary's loopback and deploy tests. The
//! namespace flock serializes allocation and sweeping. Each process then
//! holds an exclusive flock on its own directory until exit.
//!
//! The main crate's allocator is `src/test_scratch.rs`. This binary keeps its
//! own because that one depends on the lock file's token and `pending_lock`,
//! which the server does not include. Its sweep leaves `results-server/`
//! alone, since that name has no `run-` prefix.

#![allow(clippy::panic)]

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const RUN_PREFIX: &str = "run-";
static RUN: OnceLock<Run> = OnceLock::new();

struct Run {
    path: PathBuf,
    pid: u32,
    _owner: File,
}

/// Claim a fresh fixture directory under this process's root.
pub(crate) fn scratch(name: &str) -> PathBuf {
    assert!(
        !name.is_empty() && !name.contains(['/', '\0']) && !matches!(name, "." | ".."),
        "invalid server test scratch name {name:?}"
    );
    let root =
        RUN.get_or_init(|| claim_run().unwrap_or_else(|e| panic!("server test scratch: {e}")));
    let path = root.path.join(name);
    fs::create_dir(&path)
        .unwrap_or_else(|e| panic!("cannot claim server test scratch {}: {e}", path.display()));
    path
}

fn claim_run() -> io::Result<Run> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp/results-server");
    fs::create_dir_all(&base)?;
    let namespace = open_dir(&base)?;
    // A process killed between mkdir and flock releases this namespace lock.
    // The next allocator can then sweep the directory it left unowned.
    namespace.lock()?;
    sweep(&base);

    let token = crate::identity::fresh_probe().map_err(io::Error::other)?;
    let path = base.join(format!("{RUN_PREFIX}{token}"));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let owner = open_dir(&path)?;
    owner.lock()?;
    // SAFETY: the callback has the C ABI and reads only static state.
    if unsafe { libc::atexit(cleanup) } != 0 {
        drop(fs::remove_dir(&path));
        return Err(io::Error::other(
            "cannot register server test scratch cleanup",
        ));
    }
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

fn sweep(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(token) = name.to_str().and_then(|name| name.strip_prefix(RUN_PREFIX)) else {
            continue;
        };
        if token.len() != 32
            || !token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            continue;
        }
        let path = entry.path();
        if let Ok(owner) = open_dir(&path)
            && owner.try_lock().is_ok()
        {
            drop(fs::remove_dir_all(path));
        }
    }
}

extern "C" fn cleanup() {
    // The exit callback is also inherited by forks. The parent keeps its root.
    if let Some(run) = RUN.get()
        && run.pid == std::process::id()
    {
        drop(fs::remove_dir_all(&run.path));
    }
}
