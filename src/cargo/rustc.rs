//! Version information from the rustc selected for a project directory.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use crate::error::DevError;
use crate::output;

use super::metadata::{ProbeCache, ProbeContext};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RustcInfo {
    pub(crate) host: String,
    pub(crate) release: String,
    pub(crate) commit_hash: Option<String>,
}

static CACHE: OnceLock<ProbeCache<(ProbeContext, Vec<OsString>), RustcInfo>> = OnceLock::new();

/// Read the `rustc` on `PATH` from `root`. A rustup proxy selects its
/// toolchain from that directory tree.
pub(crate) fn load(root: &Path) -> Result<Arc<RustcInfo>, DevError> {
    load_selected(root, OsStr::new("rustc"), &[])
}

/// As [`load`], for a compiler chosen by cargo's own precedence rather than
/// the `rustc` on `PATH` (a sweep's `RUSTC`, `build.rustc`).
pub(crate) fn load_selected(
    root: &Path,
    program: &OsStr,
    env: &[(&str, &str)],
) -> Result<Arc<RustcInfo>, DevError> {
    load_chain(root, &[program.to_owned()], env)
}

/// As [`load_selected`], through a wrapper chain as cargo runs it: `chain`'s
/// first word is spawned with the rest, then `-vV`, as arguments.
/// Reuse a successful report for the same root, command, environment and
/// visible executable identities. A rustup proxy or wrapper can dispatch to
/// another file without changing its own identity. Callers editing those
/// inputs need a fresh [`query_chain`].
pub(crate) fn load_chain(
    root: &Path,
    chain: &[OsString],
    env: &[(&str, &str)],
) -> Result<Arc<RustcInfo>, DevError> {
    let native_env: Vec<_> = env.iter().map(|&(k, v)| (k, OsStr::new(v))).collect();
    let query = || {
        query_chain(chain, |program, args| {
            capture(root, program, args, &native_env, None)
        })
        .map_err(|error| match error {
            DevError::Build(message) => {
                DevError::Build(format!("{message} in {}", output::path(root)))
            }
            DevError::Spawn { program, error } => DevError::Spawn {
                program: format!("{program} in {}", output::path(root)),
                error,
            },
            other => other,
        })
    };
    // The metadata cache can stamp text executable names. Byte-valued
    // commands still run with their exact spelling and get a fresh report.
    let Some(programs) = chain
        .iter()
        .map(|word| word.to_str())
        .collect::<Option<Vec<_>>>()
    else {
        return query().map(Arc::new);
    };
    let key = (ProbeContext::new(root, env, programs), chain.to_vec());
    CACHE.get_or_init(ProbeCache::new).get_or_probe(key, query)
}

/// The `-vV` report of `chain` (the compiler last), spawned by `spawn` with
/// its program and arguments: for a caller that must launch it its own way,
/// such as under a complete environment. Not cached.
pub(crate) fn query_chain(
    chain: &[OsString],
    spawn: impl FnOnce(&OsStr, &[&OsStr]) -> Result<output::CapturedOutput, DevError>,
) -> Result<RustcInfo, DevError> {
    let Some((program, prefix)) = chain.split_first() else {
        return Err(DevError::Internal("empty compiler chain".into()));
    };
    let mut args: Vec<&OsStr> = prefix.iter().map(OsString::as_os_str).collect();
    args.push(OsStr::new("-vV"));
    let captured = spawn(program, &args)?;
    parse_captured(&chain.join(OsStr::new(" ")).to_string_lossy(), &captured)
}

/// Compiler and wrapper words may come from an OS environment variable.
/// Apply the plain-child policy when inheriting, or reuse a complete launch
/// environment as supplied by the caller.
pub(crate) fn capture(
    root: &Path,
    program: &OsStr,
    args: &[&OsStr],
    env: &[(&str, &OsStr)],
    full: Option<&crate::process::spawn::FullEnv>,
) -> Result<output::CapturedOutput, DevError> {
    use crate::process::spawn::ChildPolicy;
    use crate::shutdown::ChildIsolation;

    let isolation = ChildIsolation::Inherit;
    let mut cmd = match full {
        Some(env) => ChildPolicy::full_env(program, &[], Some(root), env, isolation),
        None => ChildPolicy::plain_capture(program, root, env),
    };
    cmd.inner.args(args);
    output::child::run_captured_full_env(cmd, None, isolation, output::child::ChildOptions::DEFAULT)
}

pub(crate) fn parse_captured(
    program: &str,
    captured: &output::CapturedOutput,
) -> Result<RustcInfo, DevError> {
    if !captured.success() {
        let stderr = String::from_utf8_lossy(&captured.stderr);
        return Err(DevError::Build(format!("{program} -vV failed: {stderr}")));
    }

    let text = String::from_utf8_lossy(&captured.stdout);
    let mut host = None;
    let mut release = None;
    let mut commit_hash = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("host: ") {
            host = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("release: ") {
            release = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("commit-hash: ") {
            commit_hash = Some(value.trim().to_owned());
        }
    }

    Ok(RustcInfo {
        host: host.filter(|value| !value.is_empty()).ok_or_else(|| {
            DevError::Build(format!("{program} -vV did not report a host triple"))
        })?,
        release: release
            .filter(|value| !value.is_empty())
            .ok_or_else(|| DevError::Build(format!("{program} -vV did not report a release")))?,
        commit_hash: commit_hash.filter(|value| !value.is_empty()),
    })
}
