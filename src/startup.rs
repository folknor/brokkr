//! Native OS inputs shared by the main binary and its private entry points.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

struct Inputs {
    argv: Vec<OsString>,
    cwd: OnceLock<Result<PathBuf, Arc<io::Error>>>,
    cli_argv: OnceLock<Option<Vec<String>>>,
    env: OnceLock<InheritedEnvironment>,
    audit_env: OnceLock<BTreeMap<OsString, OsString>>,
}

struct InheritedEnvironment {
    values: BTreeMap<OsString, OsString>,
    first_path: Option<OsString>,
}

const AUDIT_PROBE_ENV: [(&str, &str); 3] = [
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("RUSTUP_AUTO_INSTALL", "0"),
    (brokkr_child_env::RUSTC_INFO_CACHE_ENV, "0"),
];

fn inputs() -> &'static Inputs {
    static INPUTS: OnceLock<Inputs> = OnceLock::new();
    INPUTS.get_or_init(|| Inputs {
        argv: std::env::args_os().collect(),
        cwd: OnceLock::new(),
        cli_argv: OnceLock::new(),
        env: OnceLock::new(),
        audit_env: OnceLock::new(),
    })
}

pub(crate) fn argv() -> &'static [OsString] {
    &inputs().argv
}

/// Public CLI arguments and history use UTF-8. Private entry points use
/// the original OS strings.
pub(crate) fn cli_argv() -> Option<&'static [String]> {
    inputs()
        .cli_argv
        .get_or_init(|| {
            argv()
                .iter()
                .map(|arg| arg.to_str().map(str::to_owned))
                .collect()
        })
        .as_deref()
}

pub(crate) fn cwd() -> io::Result<&'static Path> {
    inputs()
        .cwd
        .get_or_init(|| std::env::current_dir().map_err(Arc::new))
        .as_deref()
        .map_err(|error| {
            // Preserve getcwd's errno so callers can add their own context.
            error.raw_os_error().map_or_else(
                || io::Error::new(error.kind(), Arc::clone(error)),
                io::Error::from_raw_os_error,
            )
        })
}

/// Freeze the audit probe environment before planning starts.
pub(crate) fn prepare_audit_environment() {
    inputs().audit_env.get_or_init(|| {
        let mut env = inherited_environment().values.clone();
        env.extend(AUDIT_PROBE_ENV.map(|(key, value)| (key.into(), value.into())));
        env
    });
}

/// Give a script check run by the early checks the values it would get under
/// the lock. The compiler cache switch stays, since every child gets it.
pub(crate) fn undo_probe_environment(command: &mut std::process::Command) {
    for (key, _) in AUDIT_PROBE_ENV {
        if key == brokkr_child_env::RUSTC_INFO_CACHE_ENV {
            continue;
        }
        match inherited_environment().values.get(OsStr::new(key)) {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
}

/// The public CLI scrubs invocation-owned keys before capturing the base.
/// The harness shim snapshots its untouched environment.
pub(crate) fn environment() -> &'static BTreeMap<OsString, OsString> {
    inputs()
        .audit_env
        .get()
        .unwrap_or_else(|| &inherited_environment().values)
}

pub(crate) fn var_os(key: &str) -> Option<OsString> {
    value(key).map(OsStr::to_os_string)
}

pub(crate) fn var(key: &str) -> Option<String> {
    value(key)?.to_str().map(str::to_owned)
}

pub(crate) fn value(key: &str) -> Option<&'static OsStr> {
    environment().get(OsStr::new(key)).map(OsString::as_os_str)
}

/// Preserve getenv's first PATH for executable lookup when envp repeats it.
pub(crate) fn lookup_path() -> Option<&'static OsStr> {
    inherited_environment().first_path.as_deref()
}

fn inherited_environment() -> &'static InheritedEnvironment {
    inputs().env.get_or_init(|| {
        let mut values = BTreeMap::new();
        let mut first_path = None;
        for (key, value) in std::env::vars_os() {
            if key == "PATH" && first_path.is_none() {
                first_path = Some(value.clone());
            }
            values.insert(key, value);
        }
        InheritedEnvironment { values, first_path }
    })
}
