//! Per-user directories: the XDG base directories brokkr keeps its own files
//! in, and the cargo home and config files it inspects or edits.
//!
//! Each rule used to be written out at every call site, and the copies drifted:
//! an empty `XDG_DATA_HOME` was taken at its word by each of them, so
//! `history.db` landed in `./brokkr/` under whatever directory brokkr happened
//! to run in, and the sidecar backups became an untracked directory that
//! dirtied the next run's tree. The cargo config lookup disagreed with itself
//! about which spelling wins. One resolver owns these rules; the standalone
//! guard includes the shared home and lock-path source.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

mod paths;

pub(crate) use paths::{brokkr_state_dir, compile_lock_at, home, lock_file_at};

/// An environment variable's value, with an empty value treated as unset.
fn non_empty_var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// The control-socket directory for live lock acquisitions.
pub(crate) fn socket_dir() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("lock"))
}

/// The lock queue under `home`: one record per brokkr waiting for the global
/// lock, which `brokkr kill` cancels and `brokkr lock` lists.
pub(crate) fn queue_dir_at(home: Option<&Path>) -> Option<PathBuf> {
    paths::brokkr_state_dir_at(home).map(|dir| dir.join("queue"))
}

/// The bench cell cursor under `home`: the last script-bench iteration this
/// user's brokkr started or ended on this host, beside the lock that
/// serialises the iterations writing it.
pub(crate) fn cell_cursor_at(home: Option<&Path>) -> Option<PathBuf> {
    paths::brokkr_state_dir_at(home).map(|dir| dir.join("bench-cell.json"))
}

/// The launch helper's content-addressed copies and the per-launch plan and
/// receipt files (`crate::launch`): kept out of every source and target tree,
/// so no build script can watch them.
pub(crate) fn launch_dir() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("launch"))
}

/// Liveness files used to identify orphaned test processes.
pub(crate) fn test_runs_dir() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("test-runs"))
}

/// The registry of `brokkr serve` generations: one liveness flock, intent
/// record and state file per generation, across every project. Unit tests
/// use a scratch registry instead.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn serves_dir() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("serves"))
}

/// Private state for isolated harness and rustdoc output.
pub(crate) fn harness_dir() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("harness"))
}

/// The `[[install]]` ownership registry: one record per copy destination.
pub(crate) fn install_registry() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("install"))
}

/// Persistent cargo worktrees shared by every project for this user.
pub(crate) fn worktrees() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("worktrees"))
}

/// The global command-history database.
pub(crate) fn history_db() -> Option<PathBuf> {
    xdg_data_home().map(|dir| dir.join("brokkr").join("history.db"))
}

/// The bench store: every attempted script-bench run of every project.
pub(crate) fn bench_db() -> Option<PathBuf> {
    xdg_data_home().map(|dir| dir.join("brokkr").join("bench.db"))
}

/// Durable backups of sidecar samples, stored outside every project tree.
pub(crate) fn sidecar_backups_dir() -> Option<PathBuf> {
    xdg_data_home().map(|dir| dir.join("brokkr").join("sidecar-backups"))
}

/// Versioned cache of the bundled litehtml Node scripts.
pub(crate) fn litehtml_scripts_dir() -> Option<PathBuf> {
    xdg_cache_home().map(|dir| dir.join("brokkr").join("litehtml-prepare"))
}

/// An XDG base directory: `$<var>` when it is set to an absolute path,
/// otherwise `$HOME/<fallback>`.
///
/// The XDG Base Directory spec says an empty value is to be treated as unset
/// and that a relative path is invalid and should be ignored. Both matter
/// here: either one taken literally resolves against the cwd.
fn xdg_dir(var: &str, fallback: &[&str]) -> Option<PathBuf> {
    resolve_xdg(non_empty_var(var), home(), fallback)
}

/// [`xdg_dir`]'s rule over explicit inputs, so it is testable without
/// mutating the process environment.
fn resolve_xdg(
    value: Option<OsString>,
    home: Option<PathBuf>,
    fallback: &[&str],
) -> Option<PathBuf> {
    if let Some(v) = value.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(v);
        if path.is_absolute() {
            return Some(path);
        }
    }
    let mut dir = home?;
    for part in fallback {
        dir.push(part);
    }
    Some(dir)
}

/// `$XDG_DATA_HOME`, falling back to `$HOME/.local/share`. `None` when
/// neither yields a usable directory (a sandbox, typically).
pub(crate) fn xdg_data_home() -> Option<PathBuf> {
    xdg_dir("XDG_DATA_HOME", &[".local", "share"])
}

/// `$XDG_CACHE_HOME`, falling back to `$HOME/.cache`. For regenerable
/// material only - a swept cache dir must cost a reinstall, never data.
pub(crate) fn xdg_cache_home() -> Option<PathBuf> {
    xdg_dir("XDG_CACHE_HOME", &[".cache"])
}

/// `$XDG_CONFIG_HOME`, falling back to `$HOME/.config`.
pub(crate) fn xdg_config_home() -> Option<PathBuf> {
    xdg_dir("XDG_CONFIG_HOME", &[".config"])
}

/// The cargo home: `$CARGO_HOME`, falling back to `.cargo` under `$HOME`,
/// then under the account's passwd home.
///
/// Mirrors cargo's own resolution (the `home` crate over std's `home_dir`):
/// an empty `CARGO_HOME` or `HOME` is ignored, and a relative one is taken
/// relative to the cwd, which is what cargo itself would read.
pub(crate) fn cargo_home() -> Option<PathBuf> {
    if let Some(v) = non_empty_var("CARGO_HOME") {
        let path = PathBuf::from(v);
        if path.is_absolute() {
            return Some(path);
        }
        return std::env::current_dir().ok().map(|cwd| cwd.join(path));
    }
    home().or_else(account_home).map(|h| h.join(".cargo"))
}

/// The current account's home directory from the passwd database, the
/// fallback std's `home_dir` (and so cargo) uses when `HOME` is unset or
/// empty. `None` when the lookup fails or the entry names no directory.
pub(crate) fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    // SAFETY: sysconf takes no pointers.
    let size = match unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) } {
        n if n > 0 => usize::try_from(n).unwrap_or(16384),
        _ => 16384,
    };
    // SAFETY: getuid takes no pointers.
    let uid = unsafe { libc::getuid() };
    retry_passwd_lookup(size, |buf| {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer refers to live storage of the stated size.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if status != 0 {
            return Err(status);
        }
        if result.is_null() {
            return Ok(None);
        }
        // SAFETY: a non-null result points at the initialized entry.
        let dir = unsafe { (*result).pw_dir };
        if dir.is_null() {
            return Ok(None);
        }
        // SAFETY: pw_dir is a NUL-terminated string inside the live buffer.
        let bytes = unsafe { std::ffi::CStr::from_ptr(dir) }.to_bytes();
        Ok((!bytes.is_empty()).then(|| PathBuf::from(OsString::from_vec(bytes.to_vec()))))
    })
}

/// The sysconf size is a starting hint. NSS can need more space for a record.
fn retry_passwd_lookup<T>(
    mut size: usize,
    mut lookup: impl FnMut(&mut [libc::c_char]) -> Result<Option<T>, libc::c_int>,
) -> Option<T> {
    let mut buf = Vec::new();
    loop {
        buf.try_reserve_exact(size - buf.len()).ok()?;
        buf.resize(size, 0);
        match lookup(&mut buf) {
            Ok(value) => return value,
            Err(libc::ERANGE) => size = size.checked_mul(2)?,
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::{resolve_xdg, retry_passwd_lookup};

    #[test]
    fn passwd_lookup_grows_the_buffer_until_the_record_fits() {
        let mut sizes = Vec::new();
        let result = retry_passwd_lookup(4, |buf| {
            sizes.push(buf.len());
            if buf.len() < 16 {
                Err(libc::ERANGE)
            } else {
                Ok(Some(PathBuf::from("/home/u")))
            }
        });
        assert_eq!(sizes, [4, 8, 16]);
        assert_eq!(result, Some(PathBuf::from("/home/u")));
    }

    #[test]
    fn passwd_lookup_stops_on_absence_or_other_errors() {
        for response in [Ok(None), Err(libc::EIO)] {
            let mut calls = 0;
            let result = retry_passwd_lookup::<()>(4, |_| {
                calls += 1;
                response
            });
            assert_eq!(result, None);
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn xdg_empty_or_relative_value_falls_back_to_home() {
        let home = Some(PathBuf::from("/home/u"));
        let want = Some(PathBuf::from("/home/u/.local/share"));
        let fallback = [".local", "share"];
        assert_eq!(resolve_xdg(None, home.clone(), &fallback), want);
        assert_eq!(
            resolve_xdg(Some(OsString::new()), home.clone(), &fallback),
            want
        );
        assert_eq!(
            resolve_xdg(Some("rel/dir".into()), home.clone(), &fallback),
            want
        );
        assert_eq!(
            resolve_xdg(Some("/xdg/data".into()), home, &fallback),
            Some(PathBuf::from("/xdg/data"))
        );
        assert_eq!(resolve_xdg(Some(OsString::new()), None, &fallback), None);
    }
}
