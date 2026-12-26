//! Bench-target discovery via `cargo metadata --no-deps`.
//!
//! The owning package is discovered alongside the target name, and every
//! invocation names both. That is not a convenience: building several bench
//! targets in one cargo invocation can link crates with `panic = "abort"`
//! against a harness compiled to unwind, which fails at link time. Deriving
//! `-p` from the target's own package makes the one-crate-at-a-time rule
//! structural - there is no way to phrase an invocation that violates it.
//!
//! ## What this cannot tell you
//!
//! Nothing here distinguishes a criterion bench from an iai (or plain libtest)
//! one. Both are `kind: ["bench"]` in cargo metadata, and both set
//! `harness = false` in the manifest, so neither source separates them. The
//! only reliable discriminator is behavioural - criterion implements `--list`
//! and iai does not - which costs a build to ask. So the index lists every
//! bench target, and a baseline verb aimed at a non-criterion one fails when
//! the child rejects the flag. See `docs/commands/crit.md`.

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};

use crate::cargo::metadata::{self, Query};
use crate::error::DevError;

/// One `kind: ["bench"]` target and the package that owns it.
pub struct BenchTarget {
    /// Target name, as passed to `cargo bench --bench <name>`.
    pub name: String,
    /// Owning package, as passed to `cargo bench -p <package>`.
    pub package: String,
}

/// Discover every bench target in the workspace, and the Cargo workspace
/// root, whose `Cargo.lock` the build resolves against.
pub fn discover(
    console: &ConsoleSession,
    build_root: &Path,
) -> Result<(Vec<BenchTarget>, PathBuf), DevError> {
    let pins = crate::build_purpose::environment::worktree_env(console, build_root)?;
    let env: Vec<_> = pins
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let metadata = metadata::load(console, build_root, Query::workspace(), &env, None)?;

    let mut out = Vec::new();
    for pkg in &metadata.packages {
        for target in &pkg.targets {
            if !target.kind.iter().any(|kind| kind == "bench") {
                continue;
            }
            out.push(BenchTarget {
                name: target.name.clone(),
                package: pkg.name.clone(),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((out, PathBuf::from(&metadata.workspace_root)))
}

/// [`discover`], refusing a workspace with no bench target.
pub fn discover_some(
    console: &ConsoleSession,
    build_root: &Path,
) -> Result<(Vec<BenchTarget>, PathBuf), DevError> {
    let found = discover(console, build_root)?;
    if found.0.is_empty() {
        return Err(DevError::Refused(
            "no bench targets in this workspace - nothing to benchmark".into(),
        ));
    }
    Ok(found)
}

impl BenchTarget {
    /// How to name this target on the command line: `PACKAGE/TARGET`, which
    /// is unambiguous because neither a package nor a target name can hold a
    /// `/`. The bare target name also works while it is unique.
    pub fn selector(&self) -> String {
        format!("{}/{}", self.package, self.name)
    }
}

/// Resolve a requested target against the discovered set: a bare target
/// name, or `PACKAGE/TARGET` to pick one of several targets sharing a name.
///
/// A bare name matching several targets is an error naming each one's
/// `PACKAGE/TARGET` rather than a silent pick: which package a bench lands in
/// decides what gets linked with it, so guessing here is exactly the wrong
/// move. The target selects the harness only; criterion's stored results
/// are keyed by benchmark id, which two targets can share.
pub fn resolve<'a>(targets: &'a [BenchTarget], wanted: &str) -> Result<&'a BenchTarget, DevError> {
    let matches: Vec<&BenchTarget> = match wanted.split_once('/') {
        Some((package, name)) => targets
            .iter()
            .filter(|t| t.package == package && t.name == name)
            .collect(),
        None => targets.iter().filter(|t| t.name == wanted).collect(),
    };
    match matches.as_slice() {
        [] => Err(DevError::Refused(format!(
            "no bench target '{wanted}'; bare `brokkr crit` lists what exists"
        ))),
        [one] => Ok(*one),
        many => {
            let mut msg = format!("'{wanted}' names {} bench targets:\n", many.len());
            for t in many {
                msg.push_str(&format!("  {}\n", t.selector()));
            }
            msg.push_str("name one as PACKAGE/TARGET");
            Err(DevError::Refused(msg))
        }
    }
}

/// Render the bare-is-an-index listing. A target whose name another target
/// shares is listed as `PACKAGE/TARGET`, the form that selects it.
pub fn index(targets: &[BenchTarget]) -> String {
    let mut msg = format!("{} bench targets:\n", targets.len());
    for t in targets {
        // Bench lists are small. Rescanning keeps this correct for unsorted callers too.
        let shared = targets.iter().filter(|o| o.name == t.name).count() > 1;
        if shared {
            msg.push_str(&format!("  {}\n", t.selector()));
        } else if t.name == t.package {
            msg.push_str(&format!("  {}\n", t.name));
        } else {
            msg.push_str(&format!("  {} ({})\n", t.name, t.package));
        }
    }
    msg.push_str("measure one with `brokkr crit <name>`");
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets() -> Vec<BenchTarget> {
        [("a", "speed"), ("b", "speed"), ("a", "only")]
            .into_iter()
            .map(|(package, name)| BenchTarget {
                name: name.into(),
                package: package.into(),
            })
            .collect()
    }

    /// A shared name refuses bare and resolves as `PACKAGE/TARGET`.
    #[test]
    fn a_shared_name_is_picked_by_package() {
        let targets = targets();
        assert!(matches!(
            resolve(&targets, "speed"),
            Err(DevError::Refused(_))
        ));
        assert_eq!(resolve(&targets, "b/speed").expect("b").package, "b");
        assert_eq!(resolve(&targets, "only").expect("only").package, "a");
        assert!(resolve(&targets, "c/speed").is_err());
        assert!(index(&targets).contains("  a/speed\n"));
    }
}
