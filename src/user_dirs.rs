//! Per-user directories: the XDG base directories brokkr keeps its own files
//! in, and the cargo home and config files it inspects or edits.
//!
//! Each rule used to be written out at every call site, and the copies drifted:
//! an empty `XDG_DATA_HOME` was taken at its word by each of them, so
//! `history.db` landed in `./brokkr/` under whatever directory brokkr happened
//! to run in, and the sidecar backups became an untracked directory that
//! dirtied the next run's tree. Cargo home resolution takes the caller's cwd
//! and environment. The HOME and state-root rules the standalone guard
//! shares are `brokkr_lock::home`; this module feeds them the startup
//! environment.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(crate) use brokkr_lock::home::state_dir_at as brokkr_state_dir_at;

/// Check the per-user home at command and config entry points.
pub(crate) fn checked_home() -> Result<Option<PathBuf>, crate::error::DevError> {
    brokkr_lock::home::checked_home(crate::startup::var_os)
        .map_err(|error| crate::error::DevError::Config(error.into()))
}

/// The optional directory for callers after startup has checked HOME.
pub(crate) fn home() -> Option<PathBuf> {
    checked_home().ok().flatten()
}

/// The per-user directory for brokkr state shared across projects.
pub(crate) fn brokkr_state_dir() -> Option<PathBuf> {
    brokkr_state_dir_at(home().as_deref())
}

/// An environment variable's value, with an empty value treated as unset.
fn non_empty_var(name: &str) -> Option<OsString> {
    crate::startup::var_os(name).filter(|v| !v.is_empty())
}

/// The bench cell cursor under `home`: the last script-bench iteration this
/// user's brokkr started or ended on this host, beside the lock that
/// serialises the iterations writing it.
pub(crate) fn cell_cursor_at(home: Option<&Path>) -> Option<PathBuf> {
    brokkr_state_dir_at(home).map(|dir| dir.join("bench-cell.json"))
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

/// The per-user stack state: per declared stack, a stable operation lock,
/// the instance record and cancel requests (`crate::stack::state`). Unit
/// tests use a scratch store instead.
pub(crate) fn stacks_dir() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("stacks"))
}

/// Both versions of each source file a convention repair is rewriting in
/// place (`crate::scope`): one file per target inode, gone once the repair
/// or its recovery is done. Unit tests use a scratch directory instead.
pub(crate) fn repairs_dir() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("repairs"))
}

/// Private state for isolated harness and rustdoc output.
pub(crate) fn harness_dir() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("harness"))
}

/// The `[[install]]` ownership registry: one record per copy destination.
pub(crate) fn install_registry() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("install"))
}

/// The target directories that have a build store, one per line
/// (`crate::build_store`).
pub(crate) fn build_stores() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("build-stores"))
}

/// Persistent cargo worktrees shared by every project for this user.
pub(crate) fn worktrees() -> Option<PathBuf> {
    brokkr_state_dir().map(|dir| dir.join("worktrees"))
}

/// The global command-history database. Like the bench store, this path
/// uses an absolute XDG data root or falls back to an absolute HOME.
pub(crate) fn history_db() -> Option<PathBuf> {
    xdg_data_home().map(|dir| dir.join("brokkr").join("history.db"))
}

/// The bench store: every attempted script-bench run of every project.
pub(crate) fn bench_db() -> Option<PathBuf> {
    xdg_data_home().map(|dir| dir.join("brokkr").join("bench.db"))
}

/// Durable outgoing bench publications, beside the local bench store.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn bench_outbox() -> Option<PathBuf> {
    bench_db().map(|path| path.with_file_name("bench-outbox"))
}

/// The retired backups of typed sidecar samples. Nothing reads them; the
/// state inventory reports them until the user removes them.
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

/// Locate the cargo home for the supplied environment and working directory.
/// Callers inspecting a cargo child supply that child's physical cwd.
pub(crate) fn cargo_home(
    cwd: &Path,
    env: impl FnMut(&str) -> Option<OsString>,
) -> Result<PathBuf, crate::error::DevError> {
    resolve_cargo_home(cwd, env, account_home).ok_or_else(|| {
        crate::error::DevError::Config(
            "no cargo home: CARGO_HOME and HOME are unset and the account has no home directory"
                .into(),
        )
    })
}

/// A nonempty `CARGO_HOME` takes precedence over `.cargo` under a nonempty
/// `HOME` or the account's passwd home. Anchor relative paths to `cwd` so
/// brokkr can inspect them from outside that directory. Preserve symlinks
/// and `..` components for cargo 1.98's lookup. Cargo 1.99 normalizes the
/// path lexically, which can select a different file at a symlink.
fn resolve_cargo_home(
    cwd: &Path,
    mut env: impl FnMut(&str) -> Option<OsString>,
    account_home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(value) = env("CARGO_HOME").filter(|value| !value.is_empty()) {
        return Some(cwd.join(value));
    }
    let home = env("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(account_home)?;
    Some(cwd.join(home).join(".cargo"))
}

/// The current account's home directory from the passwd database, the
/// fallback std's `home_dir` (and so cargo) uses when `HOME` is unset or
/// empty. `None` when the lookup fails or the entry names no directory.
fn account_home() -> Option<PathBuf> {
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
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    use super::{resolve_cargo_home, resolve_xdg, retry_passwd_lookup};

    #[test]
    fn cargo_home_precedence_and_relative_paths() {
        let cases = [
            (Some("/cargo"), Some("/home"), None, Some("/cargo"), false),
            (
                Some("registry"),
                Some("/home"),
                None,
                Some("/build/registry"),
                false,
            ),
            (None, Some("/home"), None, Some("/home/.cargo"), false),
            (
                Some(""),
                Some("user"),
                None,
                Some("/build/user/.cargo"),
                false,
            ),
            (None, None, Some("/user"), Some("/user/.cargo"), true),
            (
                Some(""),
                Some(""),
                Some("user"),
                Some("/build/user/.cargo"),
                true,
            ),
            (None, None, None, None, true),
        ];
        for (cargo, home, passwd, expected, lookup_expected) in cases {
            let mut looked_up = false;
            let resolved = resolve_cargo_home(
                Path::new("/build"),
                |key| match key {
                    "CARGO_HOME" => cargo.map(OsString::from),
                    "HOME" => home.map(OsString::from),
                    _ => panic!("unexpected environment key {key}"),
                },
                || {
                    looked_up = true;
                    passwd.map(PathBuf::from)
                },
            );
            assert_eq!(
                resolved,
                expected.map(PathBuf::from),
                "{cargo:?}, {home:?}, {passwd:?}"
            );
            assert_eq!(
                looked_up, lookup_expected,
                "{cargo:?}, {home:?}, {passwd:?}"
            );
        }
    }

    #[test]
    fn cargo_home_preserves_non_utf8_path_bytes() {
        let value = OsString::from_vec(b"user-\xff".to_vec());
        let cwd = Path::new("/build");
        for (key, expected) in [
            ("CARGO_HOME", cwd.join(&value)),
            ("HOME", cwd.join(&value).join(".cargo")),
        ] {
            let resolved = resolve_cargo_home(
                cwd,
                |name| (key == name).then(|| value.clone()),
                || panic!("passwd lookup with {key} set"),
            );
            assert_eq!(resolved, Some(expected), "{key}");
        }
    }

    #[test]
    fn cargo_home_preserves_symlink_sensitive_parent_components() -> std::io::Result<()> {
        let cwd = crate::test_scratch::SCRATCH.dir("user_dirs", "cargo_home_symlink");
        std::fs::create_dir_all(cwd.join("storage/nested"))?;
        std::fs::create_dir(cwd.join("storage/registry"))?;
        std::os::unix::fs::symlink("storage/nested", cwd.join("linked"))?;

        let resolved = resolve_cargo_home(
            &cwd,
            |key| (key == "CARGO_HOME").then(|| "linked/../registry".into()),
            || panic!("passwd lookup with CARGO_HOME set"),
        )
        .expect("configured cargo home");
        assert_eq!(resolved, cwd.join("linked/../registry"));
        assert_eq!(
            resolved.canonicalize()?,
            cwd.join("storage/registry").canonicalize()?
        );
        Ok(())
    }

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
