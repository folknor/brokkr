//! Version information from the rustc selected for a project directory.

use crate::output::ConsoleSession;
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

/// The `-vV` report of the compiler chain cargo runs (wrappers, then the
/// compiler cargo's precedence selects): `chain`'s first word is spawned
/// with the rest, then `-vV`, as arguments.
/// Reuse a successful report for the same root, command, environment and
/// visible executable identities. A rustup proxy or wrapper can dispatch to
/// another file without changing its own identity. Callers editing those
/// inputs need a fresh [`query_chain`].
pub(crate) fn load_chain(
    console: &ConsoleSession,
    root: &Path,
    chain: &[OsString],
    env: &[(&str, &str)],
) -> Result<Arc<RustcInfo>, DevError> {
    let native_env: Vec<_> = env.iter().map(|&(k, v)| (k, OsStr::new(v))).collect();
    let query = || {
        query_chain(chain, |program, args| {
            capture(console, root, program, args, &native_env, None)
        })
        .map_err(|error| match error {
            DevError::Build(message) => {
                DevError::Build(format!("{message} in {}", output::path(root)))
            }
            DevError::Spawn { program, error } => DevError::Spawn {
                program: crate::error::Program::InDirectory(Box::new(program), root.into()),
                error,
            },
            DevError::Wait { program, failure } => DevError::Wait {
                program: crate::error::Program::InDirectory(Box::new(program), root.into()),
                failure,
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
    console: &ConsoleSession,
    root: &Path,
    program: &OsStr,
    args: &[&OsStr],
    env: &[(&str, &OsStr)],
    full: Option<&crate::process::spawn::FullEnv>,
) -> Result<output::CapturedOutput, DevError> {
    capture_unsetting(console, root, program, args, env, full, &[])
}

/// [`capture`] with `unset` removed from the child after `env` is applied,
/// as Cargo removes `RUSTC_LOG` from its target-info query after `[env]`.
pub(crate) fn capture_unsetting(
    console: &ConsoleSession,
    root: &Path,
    program: &OsStr,
    args: &[&OsStr],
    env: &[(&str, &OsStr)],
    full: Option<&crate::process::spawn::FullEnv>,
    unset: &[&str],
) -> Result<output::CapturedOutput, DevError> {
    use crate::process::spawn::ChildPolicy;
    use crate::shutdown::ChildIsolation;

    let isolation = ChildIsolation::Inherit;
    let mut cmd = match full {
        Some(env) => ChildPolicy::full_env(program, &[], Some(root), env, isolation),
        None => ChildPolicy::plain_capture(console, program, root, env),
    };
    cmd.inner.args(args);
    for key in unset {
        cmd.inner.env_remove(key);
    }
    // A probe reads no input. The stdin `-` shape Cargo's cfg query uses
    // makes rustc read to EOF first, so an inherited terminal would stall it.
    cmd.inner.stdin(std::process::Stdio::null());
    output::child::run_captured_full_env(
        console,
        cmd,
        None,
        isolation,
        output::child::ChildOptions::DEFAULT,
    )
}

/// The host Cargo itself was built for, from the `host:` line of `cargo
/// -vV`: what Cargo expands a `host-tuple` target to (its compile-time
/// `RUST_HOST_TARGET`), which need not be the rustc chain's host. Spawned as
/// the literal `cargo` brokkr launches, from `root`, under `env`.
pub(crate) fn cargo_host(
    console: &ConsoleSession,
    root: &Path,
    env: &[(&str, &OsStr)],
    full: Option<&crate::process::spawn::FullEnv>,
) -> Result<String, DevError> {
    let captured = capture(
        console,
        root,
        OsStr::new("cargo"),
        &[OsStr::new("-vV")],
        env,
        full,
    )?;
    Ok(parse_captured("cargo", &captured)?.host)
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
    // The first occurrence of a field is the answer, as in Cargo's decoder,
    // and it is validated below as it stands: a later repeat cannot rescue an
    // empty first value.
    for line in text.lines() {
        let slot = if let Some(value) = line.strip_prefix("host: ") {
            (&mut host, value)
        } else if let Some(value) = line.strip_prefix("release: ") {
            (&mut release, value)
        } else if let Some(value) = line.strip_prefix("commit-hash: ") {
            (&mut commit_hash, value)
        } else {
            continue;
        };
        if slot.0.is_none() {
            *slot.0 = Some(slot.1.trim().to_owned());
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn report(stdout: &str) -> output::CapturedOutput {
        output::CapturedOutput {
            ending: output::Ending::Exited(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
            elapsed: std::time::Duration::ZERO,
        }
    }

    #[test]
    fn the_first_occurrence_of_a_field_decides() {
        let info = parse_captured(
            "rustc",
            &report("release: 1.99.0\nhost: a-b-c\nhost: x-y-z\nrelease: 2.0.0\n"),
        )
        .unwrap();
        assert_eq!(
            (info.host.as_str(), info.release.as_str()),
            ("a-b-c", "1.99.0")
        );
        // An empty first host is not rescued by a repeat.
        assert!(
            parse_captured("rustc", &report("release: 1.99.0\nhost: \nhost: x-y-z\n")).is_err()
        );
    }
}
