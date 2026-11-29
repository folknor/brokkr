// The per-user home, brokkr state root and lock paths, shared by
// `user_dirs` and the standalone `brokkr-rustc-guard`, which `include!`s
// this file (so no inner doc comment here). The explicit-home `_at` helpers
// let the guard's decision run on injected paths.

use std::path::PathBuf;

#[allow(dead_code)]
mod protocol {
    include!("../lock_protocol.rs");
}

/// `$HOME`, if set to something non-empty. A relative value is kept, not
/// refused or anchored: brokkr never changes its cwd, so it names one
/// directory throughout a brokkr process, and refusing it would silently drop
/// the history, the user config and the lock of setups that work today. The
/// one consumer in another cwd, the rustc guard, receives the holder's anchor
/// with the capability instead of calling this. No passwd fallback either:
/// an unset home has no defensible lock location (`lock_path`).
pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os(protocol::HOME_ENV)
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// The per-user directory for brokkr state shared across projects.
pub(crate) fn brokkr_state_dir() -> Option<PathBuf> {
    brokkr_state_dir_at(home().as_deref())
}

/// Resolve the state directory from an explicit home, for callers that need
/// deterministic paths without reading the process environment.
pub(crate) fn brokkr_state_dir_at(home: Option<&std::path::Path>) -> Option<PathBuf> {
    home.map(|home| home.join(protocol::STATE_DIRECTORY))
}

/// The global brokkr lock file under `home`.
pub(crate) fn lock_file_at(home: Option<&std::path::Path>) -> Option<PathBuf> {
    brokkr_state_dir_at(home).map(|dir| dir.join(protocol::LOCK_FILE))
}

/// The lock shared by rustc compilers and drained exclusively by a fresh
/// hold, under `home`.
pub(crate) fn compile_lock_at(home: Option<&std::path::Path>) -> Option<PathBuf> {
    brokkr_state_dir_at(home).map(|dir| dir.join(protocol::COMPILE_LOCK_FILE))
}
