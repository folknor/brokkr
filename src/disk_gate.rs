//! Free-space policy for build admission and state pressure.
//!
//! Captured Cargo builds check the destinations Cargo reports for their
//! prepared recipe. Other commands still use an early target probe where
//! the hold has no recipe. Worktree cuts supply the checkout container
//! explicitly. A missing observation produces a warning and admits work.

use std::path::Path;
use std::time::Duration;

use crate::error::DevError;
use crate::host::storage::{Space, StorageInfo, probe_paths};
use crate::output;
use crate::output::child::{CaptureCap, ProbeFailure};
use crate::process::spawn::FullEnv;

/// Refuse a known build destination below this share available to the caller.
pub(crate) const MIN_FREE_PERCENT: u64 = 5;

/// Warn about a filesystem holding brokkr state below this share available.
pub(crate) const PRESSURE_FREE_PERCENT: u64 = 10;

pub(crate) fn below(space: Space, floor: u64) -> bool {
    u128::from(space.available) * 100 < u128::from(space.total.get()) * u128::from(floor)
}

#[allow(clippy::cast_precision_loss)] // a display percentage
pub(crate) fn percent(space: Space) -> f64 {
    space.available as f64 * 100.0 / space.total.get() as f64
}

/// The early fallback for commands whose writes are still checked at hold
/// acquisition. A captured-build command waits for the recipe, since the
/// live checkout's default target may be on an unused disk.
pub(crate) fn check(
    command: crate::cli::CommandId,
    build_root: &crate::project::BuildRoot,
) -> Result<(), DevError> {
    use crate::cli::CommandId::{Bench, Build, Run, Serve};

    if !command.spec().disk_gate || matches!(command, Bench | Build | Run | Serve) {
        return Ok(());
    }
    let dir = std::env::var_os("CARGO_TARGET_DIR").filter(|d| !d.is_empty());
    let path = build_root
        .as_path()
        .join(dir.as_deref().unwrap_or(std::ffi::OsStr::new("target")));
    check_paths(&[("target", &path)])
}

/// Inspect the final environment changes after Cargo setup has evaluated
/// configured variables and applied explicit removals.
pub(crate) fn check_prepared_cargo(
    cwd: &Path,
    args: &[&str],
    command: &std::process::Command,
) -> Result<(), DevError> {
    let mut env = FullEnv::inherited();
    env.apply(command);
    check_cargo(cwd, args, &env)
}

/// Query Cargo in the build's own directory, with the same config inputs
/// and environment. Workspace metadata runs no build scripts.
pub(crate) fn check_cargo(cwd: &Path, args: &[&str], env: &FullEnv) -> Result<(), DevError> {
    if !matches!(args.first(), Some(&("build" | "run")))
        || !crate::cli::invocation().is_ok_and(|id| id.spec().disk_gate)
    {
        return Ok(());
    }

    let query = crate::cargo::metadata::Query::workspace().cargo_args();
    let mut metadata_args: Vec<_> = query.iter().map(String::as_str).collect();
    let explicit_target = forward_placement_args(args, &mut metadata_args).map(|dir| cwd.join(dir));
    let mut probe_env = None;
    if let Some(target) = &explicit_target {
        let mut env = env.clone();
        env.insert("CARGO_TARGET_DIR".into(), target.as_os_str().to_owned());
        probe_env = Some(env);
    }
    let result = output::child::run_probe_full_env(
        &metadata_args,
        cwd,
        probe_env.as_ref().unwrap_or(env),
        Duration::from_secs(5),
        CaptureCap::CARGO,
    );
    let metadata = match result {
        Ok(captured) => {
            serde_json::from_slice::<crate::cargo::metadata::CargoMetadata>(&captured.stdout)
                .map_err(|error| format!("invalid cargo metadata ({error})"))
                .and_then(|metadata| {
                    if Path::new(&metadata.target_directory).is_absolute() {
                        Ok(metadata)
                    } else {
                        Err("cargo metadata did not report an absolute target directory".to_owned())
                    }
                })
        }
        Err(ProbeFailure::Interrupted) => return Err(DevError::Interrupted),
        Err(error) => Err(format!("cargo metadata {error}")),
    };
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(reason) => {
            output::warn(&format!(
                "could not resolve Cargo write destinations in {} ({reason})",
                output::path(cwd)
            ));
            return match explicit_target {
                Some(path) => check_paths(&[("Cargo target directory", &path)]),
                None => Ok(()),
            };
        }
    };

    let reported_target = Path::new(&metadata.target_directory);
    let target = explicit_target.as_deref().unwrap_or(reported_target);
    let mut paths = vec![("Cargo target directory", target)];
    if explicit_target.is_some() && target != reported_target {
        output::warn(&format!(
            "could not resolve the Cargo build directory in {} with target directory {}",
            output::path(cwd),
            output::path(target)
        ));
    } else if let Some(build) = metadata.build_directory.as_deref().map(Path::new) {
        if !build.is_absolute() {
            output::warn(&format!(
                "cargo metadata did not report an absolute build directory for {}",
                output::path(cwd)
            ));
        } else if build != target {
            paths.push(("Cargo build directory", build));
        }
    }
    check_paths(&paths)
}

/// Forward the options that these captured build recipes use to choose
/// their Cargo configuration. Cargo metadata has no --target-dir option,
/// so return its operand separately for the environment and path probes.
fn forward_placement_args<'a>(args: &[&'a str], metadata: &mut Vec<&'a str>) -> Option<&'a str> {
    let mut target = None;
    let mut args = args.iter().copied().skip(1);
    while let Some(arg) = args.next() {
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        match key {
            "--" => break,
            "--target-dir" => target = inline.or_else(|| args.next()),
            "--config" | "--manifest-path" | "-Z" => {
                metadata.push(arg);
                if inline.is_none() {
                    metadata.extend(args.next());
                }
            }
            _ if arg.starts_with("-Z") => metadata.push(arg),
            _ => {}
        }
    }
    target
}

/// Refuse known low space on named destinations. Use one mount snapshot and
/// report each low mount once. Unknown probes warn and leave admission open.
pub(crate) fn check_paths(paths: &[(&str, &Path)]) -> Result<(), DevError> {
    let destinations: Vec<_> = paths.iter().map(|&(_, path)| path).collect();
    let mut reported_low = std::collections::HashSet::new();
    let mut low = Vec::new();
    for ((label, path), probe) in paths.iter().zip(probe_paths(&destinations)) {
        let (mount_id, mount_point, space) = match probe.and_then(|fs| {
            let StorageInfo {
                mount_id,
                mount_point,
                space,
                ..
            } = fs;
            space.map(|space| (mount_id, mount_point, space))
        }) {
            Ok(known) => known,
            Err(error) => {
                output::warn(&format!(
                    "could not read free space for {label} ({}) ({error})",
                    output::path(path),
                ));
                continue;
            }
        };
        if below(space, MIN_FREE_PERCENT) && reported_low.insert(mount_id) {
            low.push(format!(
                "{label} ({}) is on {}, which has {} available of {} ({:.1}%)",
                output::path(path),
                output::path(&mount_point),
                output::format_bytes(space.available),
                output::format_bytes(space.total.get()),
                percent(space),
            ));
        }
    }
    if low.is_empty() {
        return Ok(());
    }
    low.push(format!(
        "refusing to run with less than {MIN_FREE_PERCENT}% free. Free space first: \
         `brokkr clean` (scratch), `brokkr clean --cargo` (this package's build \
         artifacts), `brokkr clean --worktrees` (benchmark worktrees, each with its own \
         target/)"
    ));
    Err(DevError::Preflight(low))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn admission_is_strictly_below_five_percent() {
        let low = |available, total| {
            below(
                Space {
                    available,
                    total: std::num::NonZeroU64::new(total).unwrap(),
                },
                MIN_FREE_PERCENT,
            )
        };
        assert!(low(4, 100));
        assert!(!low(5, 100));
        assert!(!low(50, 100));
        assert!(low(0, u64::MAX));
    }

    #[test]
    fn exempt_commands_skip_the_early_probe() {
        let (_, root) = crate::project::detect_roots().unwrap();
        for command in [
            crate::cli::CommandId::Clean,
            crate::cli::CommandId::Env,
            crate::cli::CommandId::Fstrim,
        ] {
            assert!(!command.spec().disk_gate);
            assert!(check(command, &root).is_ok());
        }
    }

    #[test]
    fn metadata_uses_the_recipe_config_and_manifest_before_forwarded_args() {
        let args = [
            "run",
            "--target-dir=isolated",
            "--config",
            "build.build-dir='where'",
            "--config=x.toml",
            "--manifest-path",
            "workspace/Cargo.toml",
            "-Zunstable-options",
            "--",
            "--config=program-argument",
        ];
        let mut metadata = vec!["metadata"];
        assert_eq!(
            forward_placement_args(&args, &mut metadata),
            Some("isolated")
        );
        assert_eq!(
            metadata,
            [
                "metadata",
                "--config",
                "build.build-dir='where'",
                "--config=x.toml",
                "--manifest-path",
                "workspace/Cargo.toml",
                "-Zunstable-options",
            ]
        );
    }
}
