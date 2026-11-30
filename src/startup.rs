//! Native OS inputs shared by the main binary and its private entry points.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

struct Inputs {
    argv: Vec<OsString>,
    cwd: OnceLock<Result<PathBuf, Arc<io::Error>>>,
    cli_argv: OnceLock<Option<Vec<String>>>,
    env: OnceLock<BTreeMap<OsString, OsString>>,
}

fn inputs() -> &'static Inputs {
    static INPUTS: OnceLock<Inputs> = OnceLock::new();
    INPUTS.get_or_init(|| Inputs {
        argv: std::env::args_os().collect(),
        cwd: OnceLock::new(),
        cli_argv: OnceLock::new(),
        env: OnceLock::new(),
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

/// The public CLI initializes this after applying its startup environment
/// policy. The harness shim snapshots its untouched environment.
pub(crate) fn environment() -> &'static BTreeMap<OsString, OsString> {
    inputs().env.get_or_init(|| std::env::vars_os().collect())
}
