//! Filesystem capacity policy for planned writes and state pressure.
//!
//! Cargo builds check the destinations Cargo reports for their prepared
//! recipe. Writers with their own placement supply the paths they will use.
//! A failed observation warns and admits work. These checks use filesystem
//! headroom at admission. Estimating bytes and inodes would need per-writer
//! models for outputs such as compiler intermediates and script files. The
//! cost of maintaining those models exceeds their value for a check whose
//! observations can change as soon as work starts.
//!
//! A build script can pick paths outside Cargo's reported directories at
//! runtime. Discovering those writes requires executing the script, so
//! Cargo's placement is the boundary of the build preflight. Routine state
//! such as history and logs stays advisory so it can record failures and
//! commands can reclaim space while the state filesystem is under pressure.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::host::storage::{Space, probe_paths};
use crate::output;
use crate::output::child::{CaptureCap, ProbeFailure};
use crate::process::spawn::FullEnv;

brokkr_policy::declare! {
    pub(crate) DISK_GATE_POLICIES in "src/disk_gate.rs" {
        /// Refuse a checked destination below this share available to the caller.
        pub(crate) const MIN_FREE_PERCENT: Percent(u64) = 5;
        "Build minimum free space";
        /// Warn about a filesystem holding brokkr state below this share available.
        pub(crate) const PRESSURE_FREE_PERCENT: Percent(u64) = 10;
        "State storage pressure warning threshold";
        const DESTINATION_PROBE_BUDGET: Seconds = 5;
        "Cargo destination probe deadline";
    }
}

pub(crate) fn below(space: Space, floor: u64) -> bool {
    u128::from(space.available) * 100 < u128::from(space.total.get()) * u128::from(floor)
}

/// The free share as shown beside a floor: `4.9%`. Cut to a tenth, never
/// rounded, so for a floor in whole percent the figure is under it exactly
/// when [`below`] says so. Rounded, 4.96% would read `5.0%, below 5%`.
pub(crate) fn percent(space: Space) -> String {
    let tenths = u128::from(space.available) * 1000 / u128::from(space.total.get());
    format!("{}.{}%", tenths / 10, tenths % 10)
}

/// Inspect the final environment after Cargo setup has evaluated
/// configured variables and applied explicit removals.
pub(crate) fn check_prepared_cargo(
    console: &ConsoleSession,
    cwd: &Path,
    args: &[&str],
    command: &std::process::Command,
) -> Result<(), DevError> {
    let env = FullEnv::from_snapshot_command(command);
    check_cargo(console, cwd, args, &env)
}

/// Check routed guards and query build destinations before the launch.
/// The workspace metadata query uses the prepared build's config inputs
/// and environment and runs no build scripts.
pub(crate) fn check_cargo(
    console: &ConsoleSession,
    cwd: &Path,
    args: &[&str],
    env: &FullEnv,
) -> Result<(), DevError> {
    check_build(console, cwd, args, env, None)
}

/// The front end puts both kinds of output under the store's assigned
/// directory. Keep protecting the original Cargo destinations too, even
/// when a nested mount separates them from the store.
pub(crate) fn check_build(
    console: &ConsoleSession,
    cwd: &Path,
    args: &[&str],
    env: &FullEnv,
    assigned: Option<&Path>,
) -> Result<(), DevError> {
    let Some(build) = cargo_build(args) else {
        return Ok(());
    };
    if build == CargoBuild::Workspace {
        // This is the final Cargo environment, including lane overrides and
        // evaluated [cargo_env]. An advisory handshake may use it even when
        // preparing this build never needed to query the compiler.
        let effective = crate::rustflags::EffectiveEnv::full(env);
        drop(crate::target_platform::check_cargo_guards(
            console, cwd, effective,
        ));
    }
    if !crate::cli::invocation().is_ok_and(|id| id.spec().disk_gate) {
        return Ok(());
    }

    let mut forwarded = Vec::new();
    let placement = forward_placement_args(args, &mut forwarded);
    let mut paths = Vec::new();
    if let Some(dir) = assigned {
        paths.push(("Build store output directory", dir));
        if build == CargoBuild::Workspace
            && let Some(target) = pinned_output(cwd, env, &placement, &forwarded)
        {
            paths.push(("Cargo target directory", target));
            return check_paths(console, &paths);
        }
    }
    let explicit_target = placement.target_dir.map(|dir| cwd.join(dir));
    if build == CargoBuild::Install {
        let Some(package) = placement.install_path else {
            return Ok(());
        };
        if !metadata_matches_install(cwd, package) {
            // Install discovers config from --path while retaining its launch
            // cwd and Cargo home. A metadata probe has one cwd for both. Cargo
            // needs a read-only query for the install layout before we can gate
            // its config-selected paths here.
            console.warn(&format!(
                "could not resolve all Cargo build destinations for install --path {} from {}",
                output::path(&cwd.join(package)),
                output::path(cwd),
            ));
            let target = explicit_target.or_else(|| env_target_dir(cwd, env));
            return match target {
                Some(path) => check_paths(console, &[("Cargo target directory", &path)]),
                None => Ok(()),
            };
        }
    }
    let query = crate::cargo::metadata::Query::workspace().cargo_args();
    let mut metadata_args: Vec<_> = query.iter().map(String::as_str).collect();
    metadata_args.extend(forwarded);
    let mut probe_env = None;
    if let Some(target) = &explicit_target {
        let mut env = env.clone();
        env.insert("CARGO_TARGET_DIR".into(), target.as_os_str().to_owned());
        probe_env = Some(env);
    }
    let metadata = match cargo_metadata_for_env(
        console,
        &metadata_args,
        cwd,
        probe_env.as_ref().unwrap_or(env),
    ) {
        Ok(metadata) => metadata,
        Err(DevError::Interrupted) => return Err(DevError::Interrupted),
        Err(reason) => {
            console.warn(&format!(
                "could not resolve Cargo write destinations in {} ({reason})",
                output::path(cwd)
            ));
            if let Some(path) = &explicit_target {
                paths.push(("Cargo target directory", path));
            }
            return check_paths(console, &paths);
        }
    };

    let reported_target = Path::new(&metadata.target_directory);
    let target = explicit_target.as_deref().unwrap_or(reported_target);
    paths.push(("Cargo target directory", target));
    if explicit_target.is_some() && target != reported_target {
        console.warn(&format!(
            "could not resolve the Cargo build directory in {} with target directory {}",
            output::path(cwd),
            output::path(target)
        ));
    } else if let Some(build) = metadata.build_directory.as_deref().map(Path::new) {
        if !build.is_absolute() {
            console.warn(&format!(
                "cargo metadata did not report an absolute build directory for {}",
                output::path(cwd)
            ));
        } else if build != target {
            paths.push(("Cargo build directory", build));
        }
    }
    check_paths(console, &paths)
}

/// Without command-line overrides, both pins beat file config. Require
/// a literal build-dir template and leave arbitrary PATH shims to metadata.
fn pinned_output<'a>(
    cwd: &Path,
    env: &'a FullEnv,
    placement: &PlacementArgs<'_>,
    forwarded: &[&str],
) -> Option<&'a Path> {
    if placement.target_dir.is_some() || !forwarded.is_empty() {
        return None;
    }
    let target = env.get(OsStr::new("CARGO_TARGET_DIR"))?;
    let build = env.get(OsStr::new("CARGO_BUILD_BUILD_DIR"))?;
    if target != build || !Path::new(target).is_absolute() || build.to_str()?.contains(['{', '}']) {
        return None;
    }
    let path = env.get(OsStr::new("PATH"))?;
    let cargo = crate::process::spawn::lookup_executable("cargo", cwd, Some(path)).ok()?;
    crate::target_platform::is_rustup_proxy(&cargo).then_some(Path::new(target))
}

/// Resolve destinations using the already prepared Cargo environment.
pub(crate) fn cargo_metadata_for_env(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &FullEnv,
) -> Result<crate::cargo::metadata::CargoMetadata, DevError> {
    let result = output::child::run_probe_full_env(
        console,
        "cargo",
        args,
        cwd,
        env,
        DESTINATION_PROBE_BUDGET,
        CaptureCap::CARGO,
    );
    let captured = match result {
        Ok(captured) => captured,
        Err(ProbeFailure::Interrupted) => return Err(DevError::Interrupted),
        Err(error) => return Err(DevError::Refused(format!("cargo metadata {error}"))),
    };
    let metadata: crate::cargo::metadata::CargoMetadata = serde_json::from_slice(&captured.stdout)
        .map_err(|error| {
            DevError::ContractViolation(format!("invalid cargo metadata ({error})"))
        })?;
    if !Path::new(&metadata.target_directory).is_absolute() {
        return Err(DevError::ContractViolation(
            "cargo metadata did not report an absolute target directory".to_owned(),
        ));
    }
    Ok(metadata)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CargoBuild {
    Workspace,
    Install,
}

fn cargo_build(args: &[&str]) -> Option<CargoBuild> {
    match args.first().copied()? {
        "build" | "run" | "check" | "test" | "clippy" | "doc" | "rustdoc" | "bench" => {
            Some(CargoBuild::Workspace)
        }
        "install" => Some(CargoBuild::Install),
        _ => None,
    }
}

fn env_target_dir(cwd: &Path, env: &FullEnv) -> Option<PathBuf> {
    // Cargo reads this override as a native path, ahead of build.target-dir.
    env.get(OsStr::new("CARGO_TARGET_DIR"))
        .filter(|dir| !dir.is_empty())
        .map(|dir| cwd.join(dir))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PlacementArgs<'a> {
    target_dir: Option<&'a str>,
    install_path: Option<&'a str>,
}

fn metadata_matches_install(cwd: &Path, package: &str) -> bool {
    // Compare the spelled install path to Cargo's physical cwd. A
    // symlink alias can reach the cwd through a different config chain.
    cwd.canonicalize()
        .is_ok_and(|physical| physical.join(package) == physical)
}

/// Forward the options that these build recipes use to choose
/// their Cargo configuration. Cargo metadata has no --target-dir option,
/// and `install --path` changes config discovery as well as the manifest.
fn forward_placement_args<'a>(args: &[&'a str], metadata: &mut Vec<&'a str>) -> PlacementArgs<'a> {
    let mut placement = PlacementArgs::default();
    let args_are_install = args.first() == Some(&"install");
    let mut args = args.iter().copied().skip(1);
    while let Some(arg) = args.next() {
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        match key {
            "--" => break,
            "--target-dir" => placement.target_dir = inline.or_else(|| args.next()),
            "--path" if args_are_install => placement.install_path = inline.or_else(|| args.next()),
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
    placement
}

/// Refuse known low byte space or exhausted inodes on named destinations.
/// Use one mount snapshot and report each issue once per mount.
pub(crate) fn check_paths(
    console: &ConsoleSession,
    paths: &[(&str, &Path)],
) -> Result<(), DevError> {
    check_with_probe(console, paths, probe_paths)
}

fn check_with_probe(
    console: &ConsoleSession,
    paths: &[(&str, &Path)],
    probe: impl FnOnce(&[&Path]) -> Vec<crate::host::storage::StorageProbe>,
) -> Result<(), DevError> {
    if paths.is_empty() {
        return Ok(());
    }
    let destinations: Vec<_> = paths.iter().map(|&(_, path)| path).collect();
    let mut low_bytes = std::collections::HashSet::new();
    let mut no_inodes = std::collections::HashSet::new();
    let mut failures = Vec::new();
    for ((label, path), probe) in paths.iter().zip(probe(&destinations)) {
        let fs = match probe {
            Ok(fs) => fs,
            Err(error) => {
                console.warn(&format!(
                    "could not read free space for {label} ({}) ({error})",
                    output::path(path),
                ));
                continue;
            }
        };
        match fs.space {
            Ok(space) if below(space, MIN_FREE_PERCENT) && low_bytes.insert(fs.mount_id) => {
                failures.push(format!(
                    "{label} ({}) is on {}, which has {} available of {} ({}, below {MIN_FREE_PERCENT}%)",
                    output::path(path),
                    output::path(&fs.mount_point),
                    output::format_bytes(space.available),
                    output::format_bytes(space.total.get()),
                    percent(space),
                ));
            }
            Err(error) => console.warn(&format!(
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
         `brokkr clean --cargo` for the workspace's own build artifacts, or \
         `brokkr clean --worktrees` for benchmark worktrees."
            .into(),
    );
    Err(DevError::Preflight(failures))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) fn assert_diagnostic_admission(args: &[String]) {
    let refs: Vec<_> = args.iter().map(String::as_str).collect();
    assert!(cargo_build(&refs) == Some(CargoBuild::Workspace));
    let paths = [
        ("Cargo target directory", Path::new("/target")),
        ("Cargo build directory", Path::new("/intermediate")),
    ];
    let result = check_with_probe(&ConsoleSession::new(), &paths, |destinations| {
        use crate::host::storage::{MountId, StorageInfo};

        assert_eq!(destinations, &[paths[0].1, paths[1].1]);
        let mount = |id, path: &Path, available, inodes| {
            Ok(StorageInfo {
                mount_id: MountId(id),
                mount_point: path.to_owned(),
                device: String::new(),
                fstype: String::new(),
                options: String::new(),
                model: None,
                rotational: None,
                space: Ok(Space {
                    available,
                    total: std::num::NonZeroU64::new(100).expect("positive capacity"),
                }),
                available_inodes: Some(inodes),
            })
        };
        vec![mount(1, paths[0].1, 4, 1), mount(2, paths[1].1, 100, 0)]
    });
    let Err(DevError::Preflight(errors)) = result else {
        panic!("diagnostic build admitted");
    };
    assert!(errors.iter().any(|e| e.contains("Cargo target directory")));
    assert!(errors.iter().any(|e| e.contains("Cargo build directory")));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_clippy_launch_checks_the_guard_selected_by_its_prepared_environment() {
        use std::os::unix::fs::PermissionsExt as _;

        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("disk_gate", "clippy_guard");
        let guard = root.join("brokkr-rustc-guard");
        std::fs::write(
            &guard,
            "#!/bin/sh\ntest \"$1\" = --brokkr-guard-info && printf '%s' \"$LANE_GUARD_TEST\" > handshake\n",
        )
        .unwrap();
        std::fs::set_permissions(&guard, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = FullEnv::from([
            (
                "CARGO_HOME".into(),
                root.join("cargo-home").into_os_string(),
            ),
            ("RUSTC_WRAPPER".into(), guard.into_os_string()),
            ("LANE_GUARD_TEST".into(), "clippy".into()),
        ]);

        check_cargo(
            console,
            &root,
            &["clippy", "--target", "x86_64-unknown-linux-gnu"],
            &env,
        )
        .unwrap();

        assert_eq!(std::fs::read(root.join("handshake")).unwrap(), b"clippy");
    }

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
    fn a_shown_share_falls_on_the_same_side_of_a_floor_as_the_decision() {
        let space = |available, total| Space {
            available,
            total: std::num::NonZeroU64::new(total).unwrap(),
        };
        for (available, total, shown, low) in [
            (496, 10_000, "4.9%", true),
            (500, 10_000, "5.0%", false),
            (504, 10_000, "5.0%", false),
            (0, 10_000, "0.0%", true),
            (u64::MAX, u64::MAX, "100.0%", false),
        ] {
            let space = space(available, total);
            assert_eq!(percent(space), shown);
            assert_eq!(below(space, MIN_FREE_PERCENT), low);
        }
        let under_pressure = space(996, 10_000);
        assert_eq!(percent(under_pressure), "9.9%");
        assert!(below(under_pressure, PRESSURE_FREE_PERCENT));
    }

    #[test]
    fn only_literal_matching_pins_without_placement_flags_skip_metadata() {
        use std::os::unix::fs::symlink;

        let root = crate::test_scratch::SCRATCH.dir("disk_gate", "pins");
        let cargo = root.join("cargo");
        symlink("/bin/true", &cargo).unwrap();
        let output = |target: &str, build: &str, args: &[&str]| {
            let mut env = FullEnv::from([
                ("PATH".into(), root.as_os_str().to_owned()),
                ("CARGO_TARGET_DIR".into(), target.into()),
            ]);
            if !build.is_empty() {
                env.insert("CARGO_BUILD_BUILD_DIR".into(), build.into());
            }
            let mut forwarded = Vec::new();
            let placement = forward_placement_args(args, &mut forwarded);
            pinned_output(&root, &env, &placement, &forwarded).map(Path::to_owned)
        };
        let check = &["check"];
        assert_eq!(output("/out", "/out", check), None);
        symlink("/bin/true", root.join("rustup")).unwrap();
        assert_eq!(output("/out", "/out", check), Some(PathBuf::from("/out")));
        assert_eq!(output("/out", "", check), None);
        assert_eq!(output("/out", "/other", check), None);
        assert_eq!(output("out", "out", check), None);
        assert_eq!(
            output("/{workspace-root}", "/{workspace-root}", check),
            None
        );
        for arg in ["--target-dir=x", "--config=x", "--manifest-path=x", "-Zfoo"] {
            assert_eq!(output("/out", "/out", &["check", arg]), None);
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
            PlacementArgs {
                target_dir: Some("isolated"),
                install_path: None,
            }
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

    #[test]
    fn install_metadata_requires_the_same_discovery_and_launch_directory() {
        let cwd = crate::test_scratch::SCRATCH.dir("disk_gate", "install");
        let alias = cwd.join("alias");
        std::os::unix::fs::symlink(&cwd, &alias).unwrap();
        let mut metadata = vec!["metadata"];
        let same = forward_placement_args(&["install", "--path=."], &mut metadata);
        let alias = forward_placement_args(&["install", "--path", "alias"], &mut metadata);
        assert!(metadata_matches_install(&cwd, same.install_path.unwrap()));
        assert!(!metadata_matches_install(&cwd, alias.install_path.unwrap()));
        assert_eq!(metadata, ["metadata"]);
    }

    #[test]
    fn install_target_override_keeps_native_bytes_and_uses_the_launch_directory() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let cwd = Path::new("/checkout");
        let path = OsString::from_vec(b"target-\xff".to_vec());
        let mut env = FullEnv::new();
        assert_eq!(env_target_dir(cwd, &env), None);
        env.insert("CARGO_TARGET_DIR".into(), OsString::new());
        assert_eq!(env_target_dir(cwd, &env), None);
        env.insert("CARGO_TARGET_DIR".into(), path.clone());
        assert_eq!(env_target_dir(cwd, &env), Some(cwd.join(path)));
    }
}
