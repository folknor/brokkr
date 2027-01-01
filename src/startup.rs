//! Native OS inputs shared by the main binary and its private entry points.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::error::DevError;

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

/// The process's own words, for choosing between the private entry points and
/// the public CLI. Everything the public CLI does reads [`cli_argv`].
pub(crate) fn raw_argv() -> &'static [OsString] {
    &inputs().argv
}

/// Replace this process using the pinned executable. Keep `argv[0]`,
/// duplicate environment entries (including PATH) and their order.
/// Startup has already consumed the private queue key and applied -C.
pub(crate) fn restart(exe: &std::fs::File, marker: &str) -> Option<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd as _;
    let args = raw_argv()
        .iter()
        .map(|a| CString::new(a.as_bytes()))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let mut env = Vec::new();
    for (mut key, value) in std::env::vars_os() {
        key.push("=");
        key.push(value);
        env.push(CString::new(key.as_bytes()).ok()?);
    }
    env.push(CString::new(format!("{}={marker}", brokkr_child_env::QUEUE_FIRST_ENV)).ok()?);
    let pointers = |strings: &[CString]| {
        strings
            .iter()
            .map(|s| s.as_ptr())
            .chain([std::ptr::null()])
            .collect::<Vec<_>>()
    };
    // SAFETY: both arrays are null-terminated and all strings and the
    // descriptor live through the call. A successful exec never returns.
    unsafe {
        libc::fexecve(
            exe.as_raw_fd(),
            pointers(&args).as_ptr(),
            pointers(&env).as_ptr(),
        );
    }
    None
}

/// The public invocation: argv without its leading `-C DIR` options, which
/// [`enter_directories`] has acted on. The subcommand is always the word after
/// the program, and what brokkr records reads as if typed in DIR. Public CLI
/// arguments and history use UTF-8; a DIR may be any path.
pub(crate) fn cli_argv() -> Option<&'static [String]> {
    inputs()
        .cli_argv
        .get_or_init(|| {
            raw_argv()
                .iter()
                .take(1)
                .chain(public_words())
                .map(|arg| arg.to_str().map(str::to_owned))
                .collect()
        })
        .as_deref()
}

/// The words after the program and its leading `-C DIR` options, as given.
pub(crate) fn public_words() -> &'static [OsString] {
    split_directories(raw_argv()).1
}

/// The leading `-C DIR`, `-CDIR` and `-C=DIR` options, and the words after
/// them. A `-C` with no word after it stays, for clap to refuse. Only the
/// words before the subcommand are brokkr's to read: a later `-C` can belong to
/// the program a command starts.
fn split_directories(argv: &[OsString]) -> (Vec<&OsStr>, &[OsString]) {
    let mut directories = Vec::new();
    let mut rest = argv.get(1..).unwrap_or_default();
    while let [word, after @ ..] = rest
        && let Some(attached) = word.as_bytes().strip_prefix(b"-C")
    {
        if !attached.is_empty() {
            let directory = attached.strip_prefix(b"=").unwrap_or(attached);
            directories.push(OsStr::from_bytes(directory));
            rest = after;
        } else if let [directory, after @ ..] = after {
            directories.push(directory);
            rest = after;
        } else {
            break;
        }
    }
    (directories, rest)
}

/// Make this process one that was started in the directory `-C` names. The
/// kernel's working directory moves, so every relative path, child and library
/// follows without knowing about the option. Returns the directory entered, or
/// `None` without a `-C`.
///
/// Only `main` calls this: for the public CLI, before it starts a thread or
/// reads [`cwd`] or [`environment`].
pub(crate) fn enter_directories() -> Result<Option<&'static Path>, DevError> {
    let (directories, rest) = split_directories(raw_argv());
    if rest.first().is_some_and(|word| word == "-C") {
        return Err(DevError::Usage("-C needs a directory".into()));
    }
    if directories.is_empty() {
        return Ok(None);
    }
    // Each is relative to the one before, which is also how `push` joins them.
    let mut named = PathBuf::new();
    for directory in directories {
        // An unset shell variable must not mean the current directory.
        if directory.is_empty() {
            return Err(DevError::Usage("-C was given an empty directory".into()));
        }
        named.push(directory);
        std::env::set_current_dir(directory).map_err(|error| cannot_enter(&named, &error))?;
    }
    let entered = cwd().map_err(|error| cannot_enter(&named, &error))?;
    // As a shell's `cd` does, for the children that trust it.
    // SAFETY: called from `main` before brokkr starts any thread, so no other
    // thread can read or write the environment concurrently.
    unsafe { std::env::set_var("PWD", entered) };
    Ok(Some(entered))
}

fn cannot_enter(directory: &Path, error: &io::Error) -> DevError {
    let shown = crate::output::path(directory);
    DevError::Refused(format!("-C: cannot enter {shown}: {error}"))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn split(args: &[&str]) -> (Vec<String>, Vec<String>) {
        let argv: Vec<OsString> = ["brokkr"].iter().chain(args).map(OsString::from).collect();
        let (directories, rest) = split_directories(&argv);
        let text = |word: &OsStr| word.to_string_lossy().into_owned();
        (
            directories.into_iter().map(text).collect(),
            rest.iter().map(|word| text(word)).collect(),
        )
    }

    #[test]
    fn only_leading_directories_are_taken() {
        for (args, directories, rest) in [
            (&["check"][..], &[][..], &["check"][..]),
            (&["-C", "a", "check"], &["a"], &["check"]),
            (&["-Ca", "-C=b", "-C", "c", "wc"], &["a", "b", "c"], &["wc"]),
            (&["-C", "", "wc"], &[""], &["wc"]),
            (&["-C=", "wc"], &[""], &["wc"]),
            (&["-C", "-C", "-V"], &["-C"], &["-V"]),
            (&["-C", "a", "-C"], &["a"], &["-C"]),
            (&["-C"], &[], &["-C"]),
            (&["fmt", "-C", "a"], &[], &["fmt", "-C", "a"]),
            (&["-h", "-C", "a"], &[], &["-h", "-C", "a"]),
            (&[], &[], &[]),
        ] {
            let (taken, left) = split(args);
            assert_eq!(taken, directories, "{args:?}");
            assert_eq!(left, rest, "{args:?}");
        }
    }
}
