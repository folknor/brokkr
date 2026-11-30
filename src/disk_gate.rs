//! Filesystem capacity policy for planned writes and state pressure.
//!
//! Cargo builds check the destinations Cargo reports for their prepared
//! recipe. Writers with their own placement supply the paths they will use.
//! A failed observation warns and admits work. These checks use filesystem
//! headroom at admission. Estimating bytes and inodes would need per-writer
//! models for outputs such as compiler intermediates and script files. The
//! cost of maintaining those models exceeds their value for a check whose
//! observations can change as soon as work starts.

use std::path::Path;
use std::time::Duration;

use crate::error::DevError;
use crate::host::storage::{Space, probe_paths};
use crate::output;
use crate::output::child::{CaptureCap, ProbeFailure};
use crate::process::spawn::FullEnv;

/// Refuse a checked destination below this share available to the caller.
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

/// Inspect the final environment changes after Cargo setup has evaluated
/// configured variables and applied explicit removals.
pub(crate) fn check_prepared_cargo(
    cwd: &Path,
    args: &[&str],
    command: &std::process::Command,
) -> Result<(), DevError> {
    if !is_cargo_build(cwd, args) {
        return Ok(());
    }
    let mut env = FullEnv::inherited();
    env.apply(command);
    check_cargo(cwd, args, &env)
}

/// Query Cargo in the build's own directory, with the same config inputs
/// and environment. Workspace metadata runs no build scripts.
pub(crate) fn check_cargo(cwd: &Path, args: &[&str], env: &FullEnv) -> Result<(), DevError> {
    if !is_cargo_build(cwd, args) {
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

fn is_cargo_build(cwd: &Path, args: &[&str]) -> bool {
    if !crate::cli::invocation().is_ok_and(|id| id.spec().disk_gate) {
        return false;
    }
    match args.first().copied() {
        Some("build" | "run" | "check" | "test" | "clippy" | "rustdoc" | "bench") => true,
        // Install reloads config from the --path package directory while
        // keeping its cwd. The metadata query can model both when the
        // package path and cwd are the same. Publication is checked separately.
        Some("install") => args
            .windows(2)
            .any(|pair| pair[0] == "--path" && Path::new(pair[1]) == cwd),
        _ => false,
    }
}

/// Forward the options that these build recipes use to choose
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

/// Refuse known low byte space or exhausted inodes on named destinations.
/// Use one mount snapshot and report each issue once per mount.
pub(crate) fn check_paths(paths: &[(&str, &Path)]) -> Result<(), DevError> {
    if paths.is_empty() {
        return Ok(());
    }
    let destinations: Vec<_> = paths.iter().map(|&(_, path)| path).collect();
    let mut low_bytes = std::collections::HashSet::new();
    let mut no_inodes = std::collections::HashSet::new();
    let mut failures = Vec::new();
    for ((label, path), probe) in paths.iter().zip(probe_paths(&destinations)) {
        let fs = match probe {
            Ok(fs) => fs,
            Err(error) => {
                output::warn(&format!(
                    "could not read free space for {label} ({}) ({error})",
                    output::path(path),
                ));
                continue;
            }
        };
        match fs.space {
            Ok(space) if below(space, MIN_FREE_PERCENT) && low_bytes.insert(fs.mount_id) => {
                failures.push(format!(
                    "{label} ({}) is on {}, which has {} available of {} ({:.1}%, below {MIN_FREE_PERCENT}%)",
                    output::path(path),
                    output::path(&fs.mount_point),
                    output::format_bytes(space.available),
                    output::format_bytes(space.total.get()),
                    percent(space),
                ));
            }
            Err(error) => output::warn(&format!(
                "could not read free space for {label} ({}) ({error})",
                output::path(path),
            )),
            Ok(_) => {}
        }
        if fs.available_inodes == Some(0) && no_inodes.insert(fs.mount_id) {
            failures.push(format!(
                "{label} ({}) is on {}, which has no available inodes",
                output::path(path),
                output::path(&fs.mount_point),
            ));
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    failures.push(
        "Free space or inodes with `brokkr clean` for scratch, \
         `brokkr clean --cargo` for this package's build artifacts, or \
         `brokkr clean --worktrees` for benchmark worktrees."
            .into(),
    );
    Err(DevError::Preflight(failures))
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
