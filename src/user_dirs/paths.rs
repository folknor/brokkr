// The per-user home, brokkr state root and lock paths, shared by
// `user_dirs` and the standalone `brokkr-rustc-guard`, which `include!`s
// this file (so no inner doc comment here). The explicit-home `_at` helpers
// let the guard's decision run on injected paths.

use std::ffi::OsString;
use std::path::PathBuf;

#[allow(dead_code)]
mod protocol {
    include!("../lock_protocol.rs");
}

/// Validate HOME before a command uses per-user state. A relative value would
/// give invocations from different directories different locks and stores.
/// An unset or empty HOME leaves the home unavailable.
pub(crate) fn checked_home() -> Result<Option<PathBuf>, &'static str> {
    resolve_home(std::env::var_os(protocol::HOME_ENV))
}

fn resolve_home(value: Option<OsString>) -> Result<Option<PathBuf>, &'static str> {
    let Some(path) = value.filter(|value| !value.is_empty()).map(PathBuf::from) else {
        return Ok(None);
    };
    if path.is_absolute() {
        Ok(Some(path))
    } else {
        Err("HOME is relative. Set HOME to an absolute path")
    }
}

/// The optional directory for callers after startup has checked HOME.
pub(crate) fn home() -> Option<PathBuf> {
    checked_home().ok().flatten()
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

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    #[test]
    fn home_requires_an_absolute_path_and_preserves_native_bytes() {
        assert_eq!(resolve_home(None), Ok(None));
        assert_eq!(resolve_home(Some(OsString::new())), Ok(None));
        for relative in [".", "../user", "user"] {
            assert!(matches!(
                resolve_home(Some(relative.into())),
                Err(error) if error.contains("HOME is relative")
            ));
        }
        let absolute = OsString::from_vec(b"/user-\xff".to_vec());
        assert_eq!(
            resolve_home(Some(absolute.clone())),
            Ok(Some(absolute.into()))
        );
    }
}
