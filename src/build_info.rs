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

use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::cargo::metadata::CargoPackage;
use crate::elf_section::{BuildStamp, SECTION, read_stamp_section};
use crate::error::{DevError, ProcessEnding};
use crate::git::{ReadDeadline, TreeState};
use crate::rustflags::{self, EffectiveEnv};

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
pub(crate) fn sample(package_dir: &Path) -> Result<Option<Stamp>, DevError> {
    let Some(toplevel) = git_line(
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
    let Some(sha) = install_head(&toplevel)? else {
        return Ok(None);
    };
    let state = TreeState::read_for_install(&toplevel)?;
    let dirty = state.for_install();
    // Install can take action on an inconsistent observation before it
    // publishes a bin. Guard both the status read and the checks of HEAD blobs.
    if install_head(&toplevel)?.as_deref() != Some(sha.as_slice()) {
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

fn install_head(toplevel: &Path) -> Result<Option<Vec<u8>>, DevError> {
    git_line(
        toplevel,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        // Git's quiet exit 1 covers both unborn and other unresolvable HEADs.
        // Leave the install unstamped because Git supplies no commit to name.
        |ending, stderr| ending == ProcessEnding::Code(1) && stderr.is_empty(),
    )
}

/// Read Git's line as bytes so checkout paths retain their original names.
fn git_line(
    dir: &Path,
    args: &[&str],
    absent: impl Fn(ProcessEnding, &str) -> bool,
) -> Result<Option<Vec<u8>>, DevError> {
    let operation = args.join(" ");
    // The outside-checkout case matches Git's C-locale diagnostic. These
    // required install reads previously waited for Git however long it took.
    let mut line = match crate::git::run_read(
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
    /// `CARGO_INSTALL_ROOT` or an `install.root` in a config cargo reads:
    /// install leaves cargo to choose and stamps nothing.
    Overridden(String),
}

/// Resolve the install root for one package from the environment cargo will
/// get (`env`) and every cargo config it can read: the chain from the package
/// directory, where `install --path` reloads config, and from the build root,
/// cargo's cwd. Reading both is conservative: an override in either keeps
/// brokkr out of the choice.
///
/// Cargo's `--root` beats both, so the override answer is brokkr's policy of
/// leaving a user's chosen root alone, not a Cargo necessity. brokkr does not
/// resolve that root itself to stamp there: Cargo offers no stable query for
/// it, and its precedence and relative-path anchoring would be modelled
/// again. Cargo's own install ledger (`.crates2.json`) is no substitute: its
/// format is internal and it keeps bins from earlier installs of the package.
pub(crate) fn install_root(
    build_root: &Path,
    package_dir: &Path,
    env: EffectiveEnv<'_>,
) -> Result<InstallRoot, DevError> {
    if env
        .get_os("CARGO_INSTALL_ROOT")
        .is_some_and(|value| !value.is_empty())
    {
        return Ok(InstallRoot::Overridden("CARGO_INSTALL_ROOT is set".into()));
    }
    // Cargo keeps its cwd and home when `install --path` reloads config
    // from the spelled package path.
    let cwd = rustflags::physical_cwd(build_root)?;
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
    let path = std::env::var_os("PATH");
    crate::process::spawn::lookup_executable("objcopy", &cwd, path.as_deref()).map_err(|why| {
        DevError::Build(format!(
            "the build stamp needs objcopy (binutils) on PATH: {why}"
        ))
    })
}

/// Write `stamp` into the installed file at `path` as [`SECTION`]: through a
/// copy beside it that `objcopy` writes, checked to hold exactly the stamp,
/// given the file's permissions and renamed over it, so the path always
/// names either cargo's file or the stamped one.
pub(crate) fn stamp_file(objcopy: &Path, path: &Path, stamp: &Stamp) -> Result<(), DevError> {
    let dir = path
        .parent()
        .ok_or_else(|| DevError::Build(format!("{} has no parent", crate::output::path(path))))?;
    let name = path
        .file_name()
        .ok_or_else(|| DevError::Build(format!("{} has no file name", crate::output::path(path))))?
        .to_string_lossy()
        .into_owned();
    let scratch = Scratch::new(dir, &name);
    // A successful cargo install --path replaces the bin even on a rerun.
    // An existing section is unexpected input, not evidence of a no-op.
    if read_stamp_section(path).map_err(DevError::Build)?.is_some() {
        return Err(DevError::Build(format!(
            "{} already carries {SECTION}; cargo installed a file brokkr did not expect",
            crate::output::path(path)
        )));
    }
    let content = stamp.content.as_bytes();
    std::fs::write(&scratch.content, content)?;
    let mut section = std::ffi::OsString::from(format!("{SECTION}="));
    section.push(scratch.content.as_os_str());
    let out = crate::output::child::command_output(
        crate::process::spawn::ChildPolicy::plain_command(objcopy)
            .arg("--add-section")
            .arg(&section)
            .arg(path)
            .arg(&scratch.stamped),
    )
    .map_err(|e| {
        DevError::Build(format!(
            "cannot run objcopy to stamp {}: {e}",
            crate::output::path(path)
        ))
    })?;
    if !out.status.success() {
        return Err(DevError::Build(format!(
            "objcopy could not stamp {}: {}",
            crate::output::path(path),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let read_back = read_stamp_section(&scratch.stamped).map_err(DevError::Build)?;
    if read_back.as_deref() != Some(content) {
        return Err(DevError::Build(format!(
            "the stamped copy of {} does not read back its {SECTION}",
            crate::output::path(path)
        )));
    }
    let permissions = std::fs::metadata(path)?.permissions();
    std::fs::set_permissions(&scratch.stamped, permissions)?;
    std::fs::rename(&scratch.stamped, path)?;
    Ok(())
}

/// The scratch files one stamp uses beside the installed file, removed
/// however the stamp ends.
struct Scratch {
    content: PathBuf,
    stamped: PathBuf,
}

impl Scratch {
    fn new(dir: &Path, name: &str) -> Self {
        let base = format!(".brokkr-stamp-{}-{name}", std::process::id());
        Self {
            content: dir.join(format!("{base}.info")),
            stamped: dir.join(&base),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for path in [&self.content, &self.stamped] {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => crate::output::warn(&format!(
                    "could not remove stamp scratch {}: {e}",
                    crate::output::path(path)
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use super::{default_closure, git_line, installable_bins, sample};

    #[test]
    fn an_unborn_checkout_has_no_stamp_but_a_failed_probe_is_an_error() {
        let checkout = crate::scope::test_git_tree("build-info", "unborn");
        assert_eq!(sample(&checkout).unwrap(), None);
        let err = sample(&checkout.join("missing-directory")).unwrap_err();
        assert!(err.to_string().contains("cannot run git"));
    }

    #[test]
    fn git_top_level_preserves_non_utf8_and_trailing_space() {
        use std::os::unix::ffi::OsStrExt;

        let original = crate::scope::test_git_tree("build-info", "native-path");
        let moved = original.join(std::ffi::OsStr::from_bytes(b"checkout-\xff "));
        std::fs::create_dir(&moved).unwrap();
        std::fs::rename(original.join(".git"), moved.join(".git")).unwrap();
        let expected = moved.canonicalize().unwrap();
        let top = git_line(&moved, &["rev-parse", "--show-toplevel"], |_, _| false)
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
