//! Shared Cargo metadata model and its indexed dependency graph.
//!
//! This file owns the query and its loaders. `cache` decides when an earlier
//! answer serves again, `wire` reads and validates Cargo's JSON, `source`
//! parses package sources, and `graph` holds the snapshot callers query.

mod cache;
mod graph;
mod source;
mod wire;

use std::path::Path;
use std::sync::{Arc, OnceLock};

use self::cache::MetadataKey;
use self::wire::decode;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};

pub(super) use self::cache::{ProbeCache, ProbeContext};
pub(crate) use self::graph::{CargoMetadata, Projection};
#[cfg(test)]
pub(crate) use self::source::GitSource;
pub(crate) use self::source::{GitRef, PackageSource};
#[cfg(test)]
pub(crate) use self::wire::CargoResolve;
pub use self::wire::DependencyKind;
pub(crate) use self::wire::{CargoPackage, CargoTarget, PackageDep, PackageId};

/// The Cargo metadata query whose result a caller needs.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct Query {
    pub(crate) no_deps: bool,
    pub(crate) platform: Option<String>,
    pub(crate) locked: bool,
    pub(crate) offline: bool,
    pub(crate) all_features: bool,
}

impl Query {
    pub(crate) fn workspace() -> Self {
        Self {
            no_deps: true,
            ..Self::default()
        }
    }

    pub(crate) fn resolving() -> Self {
        Self::default()
    }

    /// The cargo argv (without the `cargo` program) this query runs. The one
    /// construction both the loader and `--commands` displays read, so a
    /// displayed line cannot drift from the subprocess.
    pub(crate) fn cargo_args(&self) -> Vec<String> {
        let mut args = vec![
            "metadata".to_owned(),
            "--format-version".to_owned(),
            "1".to_owned(),
        ];
        if self.no_deps {
            args.push("--no-deps".to_owned());
        }
        if let Some(platform) = &self.platform {
            args.push("--filter-platform".to_owned());
            args.push(platform.clone());
        }
        if self.locked {
            args.push("--locked".to_owned());
        }
        if self.offline {
            args.push("--offline".to_owned());
        }
        if self.all_features {
            args.push("--all-features".to_owned());
        }
        args
    }

    /// Render the query from the same arguments the loader uses.
    pub(crate) fn command_line(&self, cwd: &Path, env: &[(&str, &str)]) -> String {
        output::CommandLine::cargo(cwd, &self.cargo_args())
            .with_environment(env.iter().map(|&(key, _)| key), &[])
    }
}

static CACHE: OnceLock<ProbeCache<MetadataKey, CargoMetadata>> = OnceLock::new();

/// Reuse the successful snapshot for callers observing a stable tree and
/// toolchain. The key uses directory and file identities and the text of
/// the selected Cargo config files and their includes. It does not cover
/// member or path manifests, auto-discovered targets or rustup's selected
/// toolchain. Call [`forget`] after running something that may have changed
/// them, or [`load_fresh`] for one uncached answer.
pub(crate) fn load(
    console: &ConsoleSession,
    root: &Path,
    query: Query,
    env: &[(&str, &str)],
    phase: Option<crate::cargo_env::Phase>,
) -> Result<Arc<CargoMetadata>, DevError> {
    let _timer = crate::recording::span("metadata");
    let probe_query = query.clone();
    with_workspace_target(console, root, &probe_query, env, |env| {
        let context = ProbeContext::new(root, env, ["cargo"]);
        let Ok(key) = MetadataKey::new(context, query) else {
            // When discovery cannot model the inputs, let Cargo decide
            // whether the query succeeds and keep that result uncached.
            return load_uncached(console, root, &probe_query, env, phase).map(Arc::new);
        };
        // Metadata skips [cargo_env] evaluation. Phase is attribution for
        // the actual launch, and its failure is returned to that caller.
        CACHE.get_or_init(ProbeCache::new).get_or_probe(key, || {
            load_uncached(console, root, &probe_query, env, phase)
        })
    })
}

/// Drop every cached snapshot, so each query reads the tree again the next
/// time a caller asks. For the points where a run has let something else write
/// the tree, such as a script check. Snapshots already handed out stay as they
/// are, so a caller holding one has to ask again too.
pub(crate) fn forget() {
    if let Some(cache) = CACHE.get() {
        cache.clear();
    }
}

/// Run the query now, neither reading nor filling the cache, for a caller
/// that asks the same question repeatedly within one invocation and needs
/// each answer to reflect the tree at that moment.
pub(crate) fn load_fresh(
    console: &ConsoleSession,
    root: &Path,
    query: &Query,
    env: &[(&str, &str)],
    phase: Option<crate::cargo_env::Phase>,
) -> Result<CargoMetadata, DevError> {
    let _timer = crate::recording::span("metadata");
    with_workspace_target(console, root, query, env, |env| {
        load_uncached(console, root, query, env, phase)
    })
}

fn with_workspace_target<T>(
    console: &ConsoleSession,
    root: &Path,
    query: &Query,
    env: &[(&str, &str)],
    run: impl FnOnce(&[(&str, &str)]) -> Result<T, DevError>,
) -> Result<T, DevError> {
    // Workspace discovery should report the build's worktree directories,
    // the same pair the builds pin. A caller can already have pinned a more
    // specific target dir; any key the caller supplied keeps its value.
    if !query.no_deps || env.iter().any(|&(key, _)| key == "CARGO_TARGET_DIR") {
        return run(env);
    }
    let pins = crate::build_purpose::environment::metadata_worktree_env(console, root)?;
    if pins.is_empty() {
        return run(env);
    }
    let mut merged = env.to_vec();
    for (key, value) in &pins {
        if !env.iter().any(|&(supplied, _)| supplied == key.as_str()) {
            merged.push((key.as_str(), value.as_str()));
        }
    }
    run(&merged)
}

fn load_uncached(
    console: &ConsoleSession,
    root: &Path,
    query: &Query,
    env: &[(&str, &str)],
    phase: Option<crate::cargo_env::Phase>,
) -> Result<CargoMetadata, DevError> {
    if !root.ancestors().any(|dir| dir.join("Cargo.toml").exists()) {
        let mut message = format!(
            "no Cargo.toml in {} or any parent - brokkr runs cargo in the working \
             directory, and this one is not a Rust tree",
            crate::output::path(root)
        );
        if root.join("brokkr.toml").exists() {
            message.push_str(
                ". This directory holds the brokkr.toml governing a checkout beside it; \
                 run the command from inside that checkout, not from here",
            );
        }
        return Err(DevError::Usage(message));
    }

    let args = query.cargo_args();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let invocation = format!("cargo {} in {}", args.join(" "), output::path(root));
    let captured = output::run_cargo(console, &args, root, env, phase)
        .and_then(|captured| {
            captured.check_success("cargo")?;
            Ok(captured)
        })
        .map_err(|error| metadata_command_error(error, &invocation, query.locked))?;
    decode(&captured.stdout, query, &invocation)
}

fn metadata_command_error(error: DevError, invocation: &str, locked: bool) -> DevError {
    match error {
        DevError::Subprocess {
            ending, mut stderr, ..
        } => {
            if locked {
                if !stderr.is_empty() {
                    stderr.push('\n');
                }
                stderr.push_str(
                    "This `--locked` query leaves Cargo.lock unchanged. If Cargo reports a missing \
                     or out-of-date lockfile, update it in the queried workspace before retrying.",
                );
            }
            DevError::Subprocess {
                program: invocation.to_owned().into(),
                ending,
                stderr,
            }
        }
        DevError::Spawn { error, .. } => DevError::Spawn {
            program: invocation.to_owned().into(),
            error,
        },
        DevError::Wait { failure, .. } => DevError::Wait {
            program: invocation.to_owned().into(),
            failure,
        },
        DevError::ChildFailure { failure, .. } => DevError::ChildFailure {
            program: invocation.to_owned().into(),
            failure,
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn workspace_probes_preserve_explicit_target_dirs() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::cargo_fixture("metadata-workspace-target");
        let expected = root.join("target");
        with_workspace_target(console, &root, &Query::workspace(), &[], |env| {
            let dir = expected.to_str().unwrap();
            assert_eq!(
                env,
                &[("CARGO_TARGET_DIR", dir), ("CARGO_BUILD_BUILD_DIR", dir)]
            );
            Ok(())
        })
        .unwrap();
        let explicit = [("CARGO_TARGET_DIR", "/explicit-target")];
        with_workspace_target(console, &root, &Query::workspace(), &explicit, |env| {
            assert_eq!(env, explicit.as_slice());
            Ok(())
        })
        .unwrap();
        with_workspace_target(console, &root, &Query::resolving(), &[], |env| {
            assert!(env.is_empty());
            Ok(())
        })
        .unwrap();
    }
}
