//! `brokkr deps --package-list` - the files `cargo package` would put in
//! each selected member's archive.
//!
//! Cargo answers, one call per package, because its stable output names no
//! package. The call can resolve the workspace and creates the target
//! directory, so it runs under the command hold.
//!
//! The listing needs the project's own files. The tree policy's edits rename
//! a toolchain pin and leave sidecars in `.cargo`, and a manifest's `include`
//! and `exclude` match on names, so mapping the edited names back afterwards
//! could not recover a file Cargo left out. Dispatch therefore applies no edit
//! for this mode, and [`original_tree`] sees that none stands.

use std::path::Path;

use serde::Serialize;

use super::render::to_line;
use crate::cargo::metadata::{self, CargoMetadata, CargoPackage, PackageId, Query};
use crate::cargo::packages::{PackageSelection, WorkspaceMembers};
use crate::error::DevError;
use crate::lockfile::{LockGuard, TreeEdit};
use crate::output::{self, ConsoleSession};
use crate::rustflags::EffectiveEnv;
use crate::shutdown::check_stop;
use crate::tree_policy::TreePolicy;

const TOOLCHAIN_ENV: &str = "RUSTUP_TOOLCHAIN";

#[derive(Serialize)]
#[serde(tag = "type", rename = "package_list")]
struct PackageList<'a> {
    name: &'a str,
    version: &'a str,
    package_id: &'a PackageId,
    /// Manifest path in cargo metadata's spelling.
    manifest_path: &'a str,
    /// Paths in the archive. Cargo generates some of the files and moves
    /// others, so they are not paths in the checkout.
    files: Vec<String>,
}

pub(super) fn run(
    console: &ConsoleSession,
    lock: &LockGuard,
    root: &Path,
    disable_toolchain: bool,
    spec: Option<&str>,
    json: bool,
) -> Result<(), DevError> {
    let (_original, toolchain) = original_tree(console, lock, root, disable_toolchain)?;
    let toolchain = toolchain
        .as_deref()
        .map(|toolchain| (TOOLCHAIN_ENV, toolchain));
    let metadata = metadata::load(
        console,
        root,
        Query::workspace(),
        toolchain.as_slice(),
        None,
    )?;
    let packages = select(&metadata, spec)?;
    let pins = crate::build_purpose::environment::metadata_worktree_env(console, root)?;
    let env: Vec<(&str, &str)> = pins
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .chain(toolchain)
        .collect();

    // Every package is listed before the first one prints: a report that
    // stops at a failure would read as a complete, shorter one.
    let mut lists = Vec::new();
    for package in packages {
        check_stop()?;
        lists.push(PackageList {
            name: &package.name,
            version: &package.version,
            package_id: &package.id,
            manifest_path: &package.manifest_path,
            files: list(console, lock, root, package, &env)?,
        });
    }
    for list in &lists {
        check_stop()?;
        if json {
            console.try_data_stdout(&to_line(list)?)?;
            continue;
        }
        console.try_deps_msg(&format!(
            "{} {}: {}",
            list.name,
            list.version,
            output::count(list.files.len(), "file")
        ))?;
        for file in &list.files {
            console.try_deps_msg(&format!("  {file}"))?;
        }
    }
    Ok(())
}

/// Hold the checkout with none of brokkr's edits in it, and name the
/// toolchain Cargo has to be given in place of a disabled pin.
///
/// The pin is hidden only while rustup is asked which toolchain it selects
/// without it. Activating the empty policy then recovers whatever still
/// stands, left by an interrupted command or by a restore that failed just
/// before, and fails if it cannot. Its reservation keeps this process from
/// editing the checkout again while Cargo reads it.
fn original_tree<'g>(
    console: &ConsoleSession,
    lock: &'g LockGuard,
    root: &Path,
    disable_toolchain: bool,
) -> Result<(TreeEdit<'g>, Option<String>), DevError> {
    let env = EffectiveEnv::new(&[]);
    // An override in the environment already outranks the pin.
    let toolchain = if disable_toolchain && env.get_os(TOOLCHAIN_ENV).is_none() {
        let pin_only = TreePolicy {
            disable_toolchain: true,
            ..TreePolicy::default()
        };
        let edit = lock.edit_tree(console, root, &pin_only)?;
        if edit.moved_a_pin() {
            crate::target_platform::active_rustup_toolchain(console, root, env)?
        } else {
            None
        }
    } else {
        None
    };
    let original = lock.edit_tree(console, root, &TreePolicy::default())?;
    Ok((original, toolchain))
}

fn select<'a>(
    metadata: &'a CargoMetadata,
    spec: Option<&str>,
) -> Result<Vec<&'a CargoPackage>, DevError> {
    let members = WorkspaceMembers::of(metadata);
    let known = || {
        let all = PackageSelection::WorkspaceExcluding(Vec::new());
        members.selected(&all).names().join(", ")
    };
    let selection = match spec {
        Some(spec) => PackageSelection::Packages(vec![spec.to_owned()]),
        // `WorkspaceMembers` reads a missing default set as every member,
        // which is not what Cargo would list.
        None if metadata.workspace_default_members.is_none() => {
            return Err(DevError::Usage(format!(
                "this cargo does not report the workspace's default members; name one of: {}",
                known()
            )));
        }
        None => PackageSelection::Bare,
    };
    let selected = members.selected(&selection);
    if let Some(spec) = selected.unmatched.first() {
        return Err(DevError::Refused(format!(
            "no workspace member matches {spec:?}; the members are: {}",
            known()
        )));
    }
    Ok(selected.packages(metadata))
}

fn list(
    console: &ConsoleSession,
    lock: &LockGuard,
    root: &Path,
    package: &CargoPackage,
    env: &[(&str, &str)],
) -> Result<Vec<String>, DevError> {
    // With the version, so that cargo refuses a package whose version was
    // edited since the metadata was read.
    let spec = format!("{}@{}", package.name, package.version);
    // --allow-dirty: nothing is uploaded, and what an uncommitted change would
    // ship is the question. --locked: a listing must not rewrite Cargo.lock.
    let args = [
        "package",
        "--list",
        "--allow-dirty",
        "--locked",
        "-p",
        &spec,
    ];
    let invocation = format!("cargo {} in {}", args.join(" "), output::path(root));
    let captured = output::child::run_cargo_locked(console, &args, root, env, lock)?;
    captured.check_success(&invocation)?;
    let warnings = String::from_utf8_lossy(&captured.stderr);
    if !warnings.trim().is_empty() {
        console.warn(&format!("{spec}: {}", warnings.trim()));
    }
    files(&captured.stdout, &invocation)
}

/// One path per LF, with every other byte of a name kept.
fn files(stdout: &[u8], invocation: &str) -> Result<Vec<String>, DevError> {
    let text = std::str::from_utf8(stdout).map_err(|error| {
        DevError::ContractViolation(format!("{invocation} printed a non-UTF-8 path: {error}"))
    })?;
    Ok(text.split_terminator('\n').map(str::to_owned).collect())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn hold(console: &ConsoleSession) -> LockGuard {
        let (project, build) = crate::project::detect_roots().unwrap();
        crate::lockfile::test_hold(console, &project, &build)
    }

    fn workspace(defaults: Option<&[&str]>) -> CargoMetadata {
        let package = |name: &str| {
            serde_json::json!({
                "id": name, "name": name, "version": "1.2.3",
                "manifest_path": format!("/w/{name}/Cargo.toml"),
            })
        };
        serde_json::from_value(serde_json::json!({
            "packages": [package("app"), package("app-core")],
            "workspace_members": ["app", "app-core"],
            "workspace_default_members": defaults,
        }))
        .unwrap()
    }

    #[test]
    fn a_spec_selects_what_cargo_would_and_never_a_near_match() {
        let names = |metadata: &CargoMetadata, spec| {
            select(metadata, spec).map(|packages| {
                packages
                    .iter()
                    .map(|package| package.name.clone())
                    .collect::<Vec<_>>()
            })
        };
        let metadata = workspace(Some(&["app-core"]));
        assert_eq!(names(&metadata, None).unwrap(), ["app-core"]);
        assert_eq!(names(&metadata, Some("app")).unwrap(), ["app"]);
        assert_eq!(names(&metadata, Some("app@1.2")).unwrap(), ["app"]);
        assert_eq!(names(&metadata, Some("app*")).unwrap(), ["app", "app-core"]);
        for spec in ["core", "app@2", ""] {
            let error = names(&metadata, Some(spec)).unwrap_err().to_string();
            assert!(error.contains("app, app-core"), "{error}");
        }
        // Without a default set, the whole workspace would be a guess.
        let unknown = workspace(None);
        assert!(matches!(names(&unknown, None), Err(DevError::Usage(_))));
        assert_eq!(names(&unknown, Some("app")).unwrap(), ["app"]);
    }

    #[test]
    fn only_the_line_feed_ends_a_path() {
        assert_eq!(
            files(b"Cargo.toml\n name \r\nsrc/lib.rs\n", "cargo").unwrap(),
            ["Cargo.toml", " name \r", "src/lib.rs"]
        );
        assert!(files(b"", "cargo").unwrap().is_empty());
        assert!(files(b"\xff\n", "cargo").is_err());
    }

    /// The pin and the Cargo config are listed under their own names, with
    /// no sidecar, whether the policy would edit them or an interrupted
    /// command already had.
    #[test]
    fn the_listing_sees_the_projects_own_files() {
        let console = &ConsoleSession::new();
        let _serial = crate::test_scratch::process_global_lock();
        for interrupted in [false, true] {
            let root = crate::test_scratch::cargo_fixture(if interrupted {
                "package-list-interrupted"
            } else {
                "package-list-original"
            });
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::create_dir_all(root.join(".cargo")).unwrap();
            std::fs::write(root.join("src/lib.rs"), "").unwrap();
            std::fs::write(root.join(".cargo/config.toml"), "[build]\n").unwrap();
            // Files the pattern does not name are left out, so a pin under
            // any other name would be missing.
            std::fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
                 include = [\"/src\", \"/rust-toolchain.toml\", \"/.cargo\"]\n[workspace]\n",
            )
            .unwrap();
            let pin = root.join("rust-toolchain.toml");
            // Cargo could not run under this pin.
            let channel = "[toolchain]\nchannel = \"brokkr-no-such-toolchain\"\n";
            let aside = root.join(crate::toolchain::aside_name("rust-toolchain.toml"));
            std::fs::write(if interrupted { &aside } else { &pin }, channel).unwrap();

            let lock = hold(console);
            let (original, toolchain) = original_tree(console, &lock, &root, true).unwrap();
            assert!(pin.exists() && !aside.exists());
            let env: Vec<_> = toolchain
                .as_deref()
                .map(|toolchain| (TOOLCHAIN_ENV, toolchain))
                .into_iter()
                .collect();
            let metadata =
                metadata::load_fresh(console, &root, &Query::workspace(), &env, None).unwrap();
            let target = root.join("target");
            let mut env = env;
            env.push(("CARGO_TARGET_DIR", target.to_str().unwrap()));
            let listed = list(
                console,
                &lock,
                &root,
                select(&metadata, None).unwrap()[0],
                &env,
            )
            .unwrap();
            drop(original);
            let own: Vec<_> = listed
                .iter()
                .map(String::as_str)
                .filter(|file| !matches!(*file, "Cargo.lock" | ".cargo_vcs_info.json"))
                .collect();
            assert_eq!(
                own,
                [
                    ".cargo/config.toml",
                    "Cargo.toml",
                    "Cargo.toml.orig",
                    "rust-toolchain.toml",
                    "src/lib.rs",
                ]
            );
        }
    }

    #[test]
    fn a_record_names_its_package() {
        let record = to_line(&PackageList {
            name: "app",
            version: "1.2.3",
            package_id: &PackageId::from("app-id"),
            manifest_path: "/w/app/Cargo.toml",
            files: vec!["Cargo.toml".into()],
        })
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&record).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "type": "package_list", "name": "app", "version": "1.2.3",
                "package_id": "app-id", "manifest_path": "/w/app/Cargo.toml",
                "files": ["Cargo.toml"],
            })
        );
    }
}
