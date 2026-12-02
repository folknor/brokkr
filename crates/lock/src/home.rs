//! The per-user home and brokkr state root. The caller supplies the
//! environment lookup, so the guard's decision can run on injected values
//! and brokkr reads through its startup snapshot.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::protocol;

/// Validate HOME before a command uses per-user state. A relative value would
/// give invocations from different directories different locks and stores.
/// An unset or empty HOME leaves the home unavailable.
pub fn checked_home(
    read: impl FnOnce(&str) -> Option<OsString>,
) -> Result<Option<PathBuf>, &'static str> {
    resolve_home(read(protocol::HOME_ENV))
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

/// The state directory under an explicit home.
pub fn state_dir_at(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|home| home.join(protocol::STATE_DIRECTORY))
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
