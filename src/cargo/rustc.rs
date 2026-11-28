//! Version information from the rustc selected for a project directory.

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

static CACHE: OnceLock<ProbeCache<(ProbeContext, Vec<String>), RustcInfo>> = OnceLock::new();

/// Read the `rustc` on `PATH` from `root`. A rustup proxy selects its
/// toolchain from that directory tree.
pub(crate) fn load(root: &Path) -> Result<Arc<RustcInfo>, DevError> {
    load_selected(root, "rustc", &[])
}

/// As [`load`], for a compiler chosen by cargo's own precedence rather than
/// the `rustc` on `PATH` (a sweep's `RUSTC`, `build.rustc`).
pub(crate) fn load_selected(
    root: &Path,
    program: &str,
    env: &[(&str, &str)],
) -> Result<Arc<RustcInfo>, DevError> {
    load_chain(root, &[program.to_owned()], env)
}

/// As [`load_selected`], through a wrapper chain as cargo runs it: `chain`'s
/// first word is spawned with the rest, then `-vV`, as arguments.
/// Reuse a successful report only for the same root, command and environment.
/// Callers changing the toolchain on disk need a fresh [`query_chain`].
pub(crate) fn load_chain(
    root: &Path,
    chain: &[String],
    env: &[(&str, &str)],
) -> Result<Arc<RustcInfo>, DevError> {
    let key = (ProbeContext::new(root, env), chain.to_vec());
    CACHE.get_or_init(ProbeCache::new).get_or_probe(key, || {
        query_chain(chain, |program, args| {
            output::run_captured_with_env(program, args, root, env)
        })
    })
}

/// The `-vV` report of `chain` (the compiler last), spawned by `spawn` with
/// its program and arguments: for a caller that must launch it its own way,
/// such as under a complete environment. Not cached.
pub(crate) fn query_chain(
    chain: &[String],
    spawn: impl FnOnce(&str, &[&str]) -> Result<output::CapturedOutput, DevError>,
) -> Result<RustcInfo, DevError> {
    let Some((program, prefix)) = chain.split_first() else {
        return Err(DevError::Internal("empty compiler chain".into()));
    };
    let mut args: Vec<&str> = prefix.iter().map(String::as_str).collect();
    args.push("-vV");
    let captured = spawn(program, &args)?;
    parse_captured(program, &captured)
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
        host: host.ok_or_else(|| {
            DevError::Build(format!("{program} -vV did not report a host triple"))
        })?,
        release: release
            .ok_or_else(|| DevError::Build(format!("{program} -vV did not report a release")))?,
        commit_hash,
    })
}
