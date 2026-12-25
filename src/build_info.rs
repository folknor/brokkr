//! The build stamp `brokkr install` writes into every binary it installs, and
//! the bin names `brokkr install --names` prints, brokkr#205.
//!
//! A host ran a days-old brokkr for days and nothing noticed. The stamp makes
//! the installed file say which commit it came from, so a fleet tool can read
//! it and compare with the checkout's HEAD without running the binary. It is
//! one line, `sha <full commit id> clean <y|n>`, in an ELF section of its own
//! that nothing loads: brokkr adds it after cargo installs the file, so no
//! build input or fingerprint changes and no project carries any code for it.
//!
//! What it claims: the checkout at the package's git top level was at that
//! commit, clean or not by [`TreeState::for_install`], when install sampled it
//! under the lock. It does not see edits made while brokkr runs, changes git
//! is told to hide (assume-unchanged, skip-worktree), ignored build inputs,
//! path dependencies outside the checkout, or cargo's freshness judgment.

use crate::output::ConsoleSession;
use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::cargo::metadata::CargoPackage;
use crate::error::{DevError, ProcessEnding};
use crate::git::{ReadDeadline, TreeState};
use crate::rustflags::{self, EffectiveEnv};
use brokkr_build_stamp::BuildStamp;

/// The serialized stamp the installer verifies and logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) content: String,
}

/// The companion names and locations that the brokkr CLI uses.
pub(crate) mod companions {
    use std::path::PathBuf;

    use crate::error::DevError;

    // The build script looks up these shipped names by source path in Cargo.toml.
    pub(crate) const GUARD: &str = env!("BROKKR_BIN_GUARD");
    pub(crate) const RESULTS_SERVER: &str = env!("BROKKR_BIN_RESULTS_SERVER");
    pub(crate) const FSTRIM: &str = env!("BROKKR_BIN_FSTRIM");
    // The root-owned deployment path is an operator contract independent of
    // the name of the copy shipped by Cargo.
    pub(crate) const FSTRIM_PATH: &str = "/usr/local/libexec/brokkr-fstrim";

    /// The directory containing the running brokkr and its shipped companions.
    pub(crate) fn sibling_bin_dir() -> Result<PathBuf, DevError> {
        let exe = std::env::current_exe().map_err(|e| {
            DevError::Config(format!("cannot resolve the running brokkr executable: {e}"))
        })?;
        let dir = exe.parent().ok_or_else(|| {
            DevError::Config(format!(
                "{} has no parent directory",
                crate::output::path(&exe)
            ))
        })?;
        Ok(dir.to_path_buf())
    }
}

/// Sample the checkout holding `package_dir`: its HEAD and whether it is
/// clean. `None` outside a git checkout or when Git has no commit to name.
pub(crate) fn sample(
    console: &ConsoleSession,
    package_dir: &Path,
    build_root: &Path,
) -> Result<Option<Stamp>, DevError> {
    let Some(toplevel) = git_line(
        console,
        package_dir,
        &["rev-parse", "--show-toplevel"],
        |ending, stderr| {
            ending == ProcessEnding::Code(128)
                && stderr.starts_with("fatal: not a git repository (")
        },
    )?
    else {
        return Ok(None);
    };
    let toplevel = PathBuf::from(std::ffi::OsStr::from_bytes(&toplevel));
    let Some(sha) = install_head(console, &toplevel)? else {
        return Ok(None);
    };
    let state = TreeState::read_for_install(console, &toplevel, build_root)?;
    let dirty = state.for_install(console);
    // Install can take action on an inconsistent observation before it
    // publishes a bin. Guard both the status read and the checks of HEAD blobs.
    if install_head(console, &toplevel)?.as_deref() != Some(sha.as_slice()) {
        return Err(DevError::Build(format!(
            "checkout moved while sampling the build stamp in {}; retry install",
            crate::output::path(&toplevel)
        )));
    }
    let stamp = BuildStamp::from_commit(&sha, !dirty).ok_or_else(|| {
        DevError::Build(format!(
            "git returned an invalid commit id for HEAD of {}: {:?}",
            crate::output::path(&toplevel),
            String::from_utf8_lossy(&sha)
        ))
    })?;
    Ok(Some(Stamp {
        content: format!("{stamp}\n"),
    }))
}

fn install_head(console: &ConsoleSession, toplevel: &Path) -> Result<Option<Vec<u8>>, DevError> {
    git_line(
        console,
        toplevel,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        // Git's quiet exit 1 covers both unborn and other unresolvable HEADs.
        // Leave the install unstamped because Git supplies no commit to name.
        |ending, stderr| ending == ProcessEnding::Code(1) && stderr.is_empty(),
    )
}

/// Read Git's line as bytes so checkout paths retain their original names.
fn git_line(
    console: &ConsoleSession,
    dir: &Path,
    args: &[&str],
    absent: impl Fn(ProcessEnding, &str) -> bool,
) -> Result<Option<Vec<u8>>, DevError> {
    let operation = args.join(" ");
    // The outside-checkout case matches Git's C-locale diagnostic. These
    // required install reads previously waited for Git however long it took.
    let mut line = match crate::git::run_read(
        console,
        dir,
        &operation,
        args,
        &[("LC_ALL", "C")],
        ReadDeadline::Unbounded,
    ) {
        Ok(bytes) => bytes,
        Err(DevError::Subprocess { ending, stderr, .. }) => {
            if absent(ending, &stderr) {
                return Ok(None);
            }
            return Err(DevError::Build(format!(
                "git {operation} failed in {} for the build stamp ({ending}): {}",
                crate::output::path(dir),
                stderr.trim()
            )));
        }
        Err(DevError::Interrupted) => return Err(DevError::Interrupted),
        Err(error) => {
            return Err(DevError::Build(format!(
                "cannot run git {operation} in {} for the build stamp: {error}",
                crate::output::path(dir)
            )));
        }
    };
    if line.pop() == Some(b'\n') && !line.is_empty() {
        return Ok(Some(line));
    }
    Err(DevError::Build(format!(
        "git {} returned no line in {} for the build stamp",
        args.join(" "),
        crate::output::path(dir)
    )))
}

/// Where `cargo install --path` puts a package's bins when nothing overrides
/// the root, or why brokkr cannot be sure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallRoot {
    /// The cargo home: brokkr passes it as `--root`, so cargo and the stamp
    /// agree on the directory by construction, and cargo appends `bin`.
    Default(PathBuf),
    /// The explicit environment override, anchored to Cargo's physical cwd
    /// for capacity checks. Install leaves stamping to the default root.
    Environment(PathBuf),
    /// The config leaves the root to Cargo and install stamps nothing.
    Overridden(String),
}

/// Resolve the install root for one package from the environment cargo will
/// get (`env`) and every cargo config it can read: the chain from the package
/// directory, where `install --path` reloads config, and from the build root,
/// cargo's cwd. Reading both is conservative: an override in either keeps
/// brokkr out of the choice.
///
/// Cargo's `--root` beats both. Brokkr passes it only for the default
/// location and stamps the bins there. The environment override gives
/// brokkr a path for capacity checks. Cargo offers no stable query for the
/// config-selected root, whose precedence and anchoring Cargo applies.
pub(crate) fn install_root(
    build_root: &Path,
    package_dir: &Path,
    env: EffectiveEnv<'_>,
) -> Result<InstallRoot, DevError> {
    // Anchor path-valued environment overrides in the cwd Cargo sees. The
    // [cargo_env] parser reserves CARGO* names, including these overrides.
    let cwd = rustflags::physical_cwd(build_root)?;
    if let Some(root) = env
        .get_os("CARGO_INSTALL_ROOT")
        .filter(|value| !value.is_empty())
    {
        return Ok(InstallRoot::Environment(cwd.join(root)));
    }
    // Cargo keeps its cwd and home when `install --path` reloads config
    // from the spelled package path.
    let home = rustflags::cargo_home(&cwd, env)?;
    let package_dir = cwd.join(package_dir);
    for dir in [&package_dir, &cwd] {
        for (path, doc) in rustflags::read_config_files_from(dir, &home)? {
            let root = doc
                .get("install")
                .and_then(toml::Value::as_table)
                .is_some_and(|install| install.contains_key("root"));
            if root {
                return Ok(InstallRoot::Overridden(format!(
                    "install.root is set in {}",
                    crate::output::path(&path)
                )));
            }
        }
    }
    Ok(InstallRoot::Default(home))
}

/// The bin names `cargo install --path` is predicted to install for
/// `package`: every bin target whose `required-features` are all enabled by
/// the package's default features, since install passes no feature flags.
///
/// A prediction, used where no build runs: `install --names`, and install's
/// choice to look objcopy up before the first `cargo install`. Install stamps
/// what Cargo reports building, never this answer, and warns when the two
/// disagree. Cargo offers no stable way to ask without building
/// (`cargo install --dry-run` is unstable).
///
/// Exact where it answers, refusing where it cannot be: a requirement on a
/// dependency's feature (`dep/feat`) depends on the resolved graph, and an
/// own-feature requirement whose answer hinges on whether a `dep/feat` entry
/// also enables an optional dependency's implicit feature (which the
/// metadata cannot tell from an explicit one) names the bin and refuses.
pub(crate) fn installable_bins(package: &CargoPackage) -> Result<Vec<String>, DevError> {
    let lower = default_closure(&package.features, false);
    let upper = default_closure(&package.features, true);
    let mut out = Vec::new();
    for target in &package.targets {
        if !target.kind.iter().any(|kind| kind == "bin") {
            continue;
        }
        if let Some(req) = target.required_features.iter().find(|f| f.contains('/')) {
            return Err(DevError::Refused(format!(
                "bin '{}' of {} requires '{req}', a dependency feature: whether cargo \
                 install builds it depends on the resolved graph, so brokkr cannot name it",
                target.name, package.name
            )));
        }
        let enabled = |set: &HashSet<String>| {
            target
                .required_features
                .iter()
                .all(|feature| set.contains(feature))
        };
        match (enabled(&lower), enabled(&upper)) {
            (true, true) => out.push(target.name.clone()),
            (false, false) => {}
            _ => {
                return Err(DevError::Refused(format!(
                    "bin '{}' of {}: whether its required-features are on by default \
                     depends on how cargo reads a dep/feat entry, which the metadata \
                     cannot settle",
                    target.name, package.name
                )));
            }
        }
    }
    Ok(out)
}

/// The own features `default` enables, following only own-feature edges.
/// `dep:name` enables no own feature and `dep?/feat` none either; a plain
/// `dep/feat` enables the own feature `dep` only when `implicit` is set, the
/// reading where that name is an optional dependency's implicit feature.
fn default_closure(features: &HashMap<String, Vec<String>>, implicit: bool) -> HashSet<String> {
    let mut on = HashSet::new();
    let mut todo: Vec<&str> = Vec::new();
    if features.contains_key("default") {
        todo.push("default");
    }
    while let Some(feature) = todo.pop() {
        if !on.insert(feature.to_owned()) {
            continue;
        }
        for value in features.get(feature).into_iter().flatten() {
            if value.starts_with("dep:") {
                continue;
            }
            let own = match value.split_once('/') {
                Some((dep, _)) if dep.ends_with('?') => continue,
                Some((dep, _)) if implicit => dep,
                Some(_) => continue,
                None => value.as_str(),
            };
            if features.contains_key(own) {
                todo.push(own);
            }
        }
    }
    on
}

/// The `objcopy` stamping runs, found on brokkr's own PATH and cwd, as the
/// stamp's spawn would find it. Install looks it up before the first `cargo
/// install` when it already knows a bin will need a stamp, so a host without
/// binutils fails before anything is published. The answer is availability at
/// lookup time: it pins a pathname, not the file, so a selected package that
/// itself installs an `objcopy` into the root on PATH is the one it runs.
pub(crate) fn objcopy() -> Result<PathBuf, DevError> {
    let cwd = std::env::current_dir()
        .map_err(|e| DevError::Build(format!("cannot read the cwd to find objcopy: {e}")))?;
    let path = crate::startup::lookup_path();
    crate::process::spawn::lookup_executable("objcopy", &cwd, path).map_err(|why| {
        DevError::Build(format!(
            "the build stamp needs objcopy (binutils) on PATH: {why}"
        ))
    })
}

pub(crate) use stage::{BinDir, sweep as sweep_stages};

mod stage;

// The build script's own module; compiled here so its tests run.
#[cfg(test)]
mod helper_lint;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use super::{default_closure, git_line, installable_bins, sample};

    #[test]
    fn an_unborn_checkout_has_no_stamp_but_a_failed_probe_is_an_error() {
        let console = &crate::output::ConsoleSession::new();
        let checkout = crate::scope::test_git_tree(console, "build-info", "unborn");
        assert_eq!(sample(console, &checkout, &checkout).unwrap(), None);
        let err = sample(console, &checkout.join("missing-directory"), &checkout).unwrap_err();
        assert!(err.to_string().contains("cannot run git"));
    }

    #[test]
    fn git_top_level_preserves_non_utf8_and_trailing_space() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::ffi::OsStrExt;

        let original = crate::scope::test_git_tree(console, "build-info", "native-path");
        let moved = original.join(std::ffi::OsStr::from_bytes(b"checkout-\xff "));
        std::fs::create_dir(&moved).unwrap();
        std::fs::rename(original.join(".git"), moved.join(".git")).unwrap();
        let expected = moved.canonicalize().unwrap();
        let top = git_line(
            console,
            &moved,
            &["rev-parse", "--show-toplevel"],
            |_, _| false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(top.as_slice(), expected.as_os_str().as_bytes());
    }

    fn package(json: serde_json::Value) -> crate::cargo::metadata::CargoPackage {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn installable_bins_follow_required_features() {
        let p = package(serde_json::json!({
            "name": "app", "id": "app",
            "features": { "default": ["fast"], "fast": [], "slow": [] },
            "targets": [
                { "name": "app", "kind": ["bin"] },
                { "name": "quick", "kind": ["bin"], "required-features": ["fast"] },
                { "name": "lazy", "kind": ["bin"], "required-features": ["slow"] },
                { "name": "applib", "kind": ["lib"] }
            ]
        }));
        assert_eq!(installable_bins(&p).unwrap(), ["app", "quick"]);
    }

    #[test]
    fn a_dependency_feature_requirement_refuses() {
        let p = package(serde_json::json!({
            "name": "app", "id": "app",
            "targets": [{ "name": "x", "kind": ["bin"], "required-features": ["engine/fast"] }]
        }));
        assert!(installable_bins(&p).is_err());
    }

    #[test]
    fn an_implicit_feature_ambiguity_refuses() {
        let p = package(serde_json::json!({
            "name": "app", "id": "app",
            "features": { "default": ["x/feat"], "x": ["dep:x"] },
            "targets": [{ "name": "b", "kind": ["bin"], "required-features": ["x"] }]
        }));
        assert!(installable_bins(&p).is_err());
    }

    fn features(pairs: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.iter().map(|s| (*s).to_owned()).collect()))
            .collect()
    }

    #[test]
    fn closure_follows_own_edges_from_default() {
        let f = features(&[
            ("default", &["a"]),
            ("a", &["b", "dep:x", "y?/z"]),
            ("b", &[]),
            ("c", &[]),
        ]);
        let on = default_closure(&f, false);
        assert!(on.contains("a") && on.contains("b"));
        assert!(!on.contains("c"));
    }

    #[test]
    fn no_default_enables_nothing() {
        let f = features(&[("a", &[])]);
        assert!(default_closure(&f, false).is_empty());
    }

    #[test]
    fn a_dep_feat_entry_differs_only_in_the_implicit_reading() {
        let f = features(&[("default", &["x/feat"]), ("x", &["dep:x"])]);
        assert!(!default_closure(&f, false).contains("x"));
        assert!(default_closure(&f, true).contains("x"));
    }
}
