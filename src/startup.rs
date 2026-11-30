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
    env: OnceLock<BTreeMap<OsString, OsString>>,
    audit_env: OnceLock<BTreeMap<OsString, OsString>>,
}

const AUDIT_PROBE_ENV: [(&str, &str); 3] = [
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("RUSTUP_AUTO_INSTALL", "0"),
    (crate::child_env::RUSTC_INFO_CACHE_ENV, "0"),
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

/// Freeze the audit probe environment before planning starts. Both the
/// snapshot and the implicitly inheriting commands use the same defaults.
pub(crate) fn prepare_audit_environment() {
    inputs().audit_env.get_or_init(|| {
        let mut env = inherited_environment().clone();
        env.extend(AUDIT_PROBE_ENV.map(|(key, value)| (key.into(), value.into())));
        env
    });
}

pub(crate) fn audit_probe_env() -> &'static [(&'static str, &'static str)] {
    if inputs().audit_env.get().is_some() {
        &AUDIT_PROBE_ENV
    } else {
        &[]
    }
}

/// The public CLI scrubs invocation-owned keys before capturing the base.
/// The harness shim snapshots its untouched environment.
pub(crate) fn environment() -> &'static BTreeMap<OsString, OsString> {
    inputs().audit_env.get().unwrap_or_else(inherited_environment)
}

pub(crate) fn var_os(key: &str) -> Option<OsString> {
    environment().get(OsStr::new(key)).cloned()
}

fn inherited_environment() -> &'static BTreeMap<OsString, OsString> {
    inputs().env.get_or_init(|| std::env::vars_os().collect())
}
