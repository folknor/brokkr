//! The launch envelope for executing prebuilt test binaries directly.
//!
//! The parallel and process-isolated lanes do not re-enter cargo (see
//! parallel.rs's module header for why cargo re-entry is unsound): after
//! the prebuild, each test binary is executed directly. Cargo does more
//! than exec a test binary, though - it launches it with a contract of cwd and
//! environment that real tests depend on. `cargo test --no-run` reports the
//! artifacts and build-script outputs but omits the per-test launch record.
//! A second cargo invocation can rebuild the artifacts, or resolve another
//! root unit set. Keep the reconstruction tied to the prebuild that supplied
//! the executables:
//!
//! - cwd = the owning package's root (a fixture test opening
//!   `tests/fixtures/x.json` passes under cargo, fails from the workspace root)
//! - the dynamic-loader path, in cargo's own order (`Compilation::fill_env`):
//!   the build-script link-search dirs that lie inside the output dir, sorted;
//!   the output dir (`target/<profile>`); the deps dirs; the toolchain libdir;
//!   then the inherited value. Ordering decides which same-named .so loads, and
//!   a link-search dir outside the output tree is left out, as cargo leaves it
//!   out, because it is likely to shadow a system library (cargo issue 3366)
//! - `[env]` from the cargo config chain, with cargo's `force` and `relative`
//!   semantics
//! - `CARGO_PKG_*` / `CARGO_MANIFEST_DIR` / `CARGO_MANIFEST_PATH` from cargo
//!   metadata (unset manifest fields are EMPTY strings, not absent vars -
//!   cargo's documented behaviour)
//! - `cargo::rustc-env` values from the prebuild's `build-script-executed`
//!   messages, keyed by full package id
//! - runtime `CARGO_BIN_EXE_<name>` for the package's own bins (cargo 1.94+
//!   exposes these to the test process at runtime, not only via `env!`)
//! - `CARGO` = the cargo executable itself, resolved through rustup when rustup
//!   is the `cargo` on PATH: cargo exports its own resolved path, not the proxy
//!
//! The order is caller and sweep environment, Cargo config `[env]`, package
//! and Cargo variables, build-script values, bin paths, then the loader path.
//! A build script can replace a package variable. Changing that order would
//! change the values tests already see on a collision. The envelope returns
//! the effective result, one entry per key and sorted, so artifact-stream
//! order (bins finishing in either order) never reaches a comparison.
//!
//! What is deliberately NOT reproduced:
//! - Generated `OUT_DIR` and `CARGO_TARGET_TMPDIR` are compile-time inputs
//!   for a test. Values from the caller, config or build-script assignments
//!   still reach the test.
//! - Target runners (`[target.<triple>].runner`): a configured runner means
//!   direct execution would silently bypass a wrapper (qemu, wine, valgrind),
//!   so the direct-execution lanes REFUSE at resolution time instead - see
//!   [`refuse_configured_runner_with_config`]. The one listing taken beside a
//!   lane that does honour a runner, an engine lane's policy universe, goes
//!   through the wrapper that lane's engine resolved
//!   ([`DirectRuntime::with_host_wrapper`]).

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use super::report::failing_command;
use super::{BuildRuntimeIndex, TestBinary, current_phase};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::rustflags;
use crate::test_runner;
use crate::test_runner::ceilings::LISTING_WALL_TIMEOUT;

/// One workspace package's manifest facts, the source for the `CARGO_PKG_*`
/// family. Parsed from `cargo metadata --no-deps`.
#[derive(Debug, Clone, Default)]
struct PkgRuntimeMeta {
    name: String,
    version: String,
    authors: Vec<String>,
    description: String,
    homepage: String,
    license: String,
    license_file: String,
    repository: String,
    rust_version: String,
    manifest_path: String,
}

impl PkgRuntimeMeta {
    /// The `CARGO_PKG_*` set exactly as cargo exports it to a test process.
    /// Absent optional fields are exported as EMPTY variables, never omitted.
    fn pkg_env(&self) -> Vec<(String, String)> {
        let (major, minor, patch, pre) = split_semver(&self.version);
        vec![
            ("CARGO_PKG_NAME".into(), self.name.clone()),
            ("CARGO_PKG_VERSION".into(), self.version.clone()),
            ("CARGO_PKG_VERSION_MAJOR".into(), major),
            ("CARGO_PKG_VERSION_MINOR".into(), minor),
            ("CARGO_PKG_VERSION_PATCH".into(), patch),
            ("CARGO_PKG_VERSION_PRE".into(), pre),
            ("CARGO_PKG_AUTHORS".into(), self.authors.join(":")),
            ("CARGO_PKG_DESCRIPTION".into(), self.description.clone()),
            ("CARGO_PKG_HOMEPAGE".into(), self.homepage.clone()),
            ("CARGO_PKG_LICENSE".into(), self.license.clone()),
            ("CARGO_PKG_LICENSE_FILE".into(), self.license_file.clone()),
            ("CARGO_PKG_REPOSITORY".into(), self.repository.clone()),
            ("CARGO_PKG_RUST_VERSION".into(), self.rust_version.clone()),
        ]
    }
}

/// `"1.2.3-beta.1"` -> `("1", "2", "3", "beta.1")`. Missing components come
/// back empty rather than erroring: the value is re-exported, not interpreted.
fn split_semver(version: &str) -> (String, String, String, String) {
    // A dash in build metadata cannot start the prerelease suffix.
    let without_build = version.split_once('+').map_or(version, |(core, _)| core);
    let (core, pre) = without_build.split_once('-').unwrap_or((without_build, ""));
    let mut parts = core.split('.');
    let mut next = || parts.next().unwrap_or("").to_owned();
    (next(), next(), next(), pre.to_owned())
}

/// The program and leading arguments an engine lane runs host binaries
/// under, as the engine resolved them.
pub(crate) type HostWrapper = std::sync::Arc<[String]>;

/// The assembled per-sweep runtime: everything [`Self::envelope`] needs that
/// does not vary per binary.
#[derive(Debug, Clone)]
pub(crate) struct DirectRuntime {
    /// The fallback manifest/cwd for an artifact whose metadata omitted its
    /// package directory. This is part of the envelope so listing and running
    /// cannot apply different fallback rules.
    project_root: PathBuf,
    /// Full package id -> manifest facts, for `CARGO_PKG_*`.
    packages: std::sync::Arc<HashMap<String, PkgRuntimeMeta>>,
    index: BuildRuntimeIndex,
    /// Union of every build script's link-search dirs, sorted. Filtered per
    /// binary against its output dir, the way cargo filters them.
    linked_paths: Vec<String>,
    /// The host toolchain's libdir.
    libdir: PathBuf,
    /// A target sweep's own platform, for binaries built for it.
    target: Option<TargetRoots>,
    /// What `CARGO` is set to: the cargo executable this brokkr runs.
    cargo: OsString,
    /// Validated launch settings from the cargo config chain. Retaining the
    /// snapshot keeps the reconstructed `[env]` values tied to one discovery.
    launch_config: rustflags::CargoLaunchConfig,
    /// What listings run host binaries under. `None` on every lane that
    /// executes binaries itself, since those refuse a runner.
    host_wrapper: Option<HostWrapper>,
}

/// Where a target sweep's units land, to tell them from the host units cargo
/// builds alongside (build scripts, a proc-macro's test harness).
#[derive(Debug, Clone)]
struct TargetRoots {
    triple: String,
    /// The triple's runtime library dir.
    libdir: PathBuf,
    /// The artifact bases cargo uses under the lane's env: the target dir,
    /// and the build dir when it reports a separate one. A host unit's output
    /// root is `<base>/<profile>`, a target unit's `<base>/<triple>/<profile>`.
    bases: Vec<PathBuf>,
}

impl TargetRoots {
    /// The libdir for an executable whose output root is `root`: the one
    /// platform whose roots contain it, or a refusal when none does or both
    /// do with different libdirs. Never a guess.
    fn libdir_for<'a>(&'a self, root: &Path, host: &'a Path) -> Result<&'a Path, DevError> {
        match self.platforms_of(root) {
            (true, false) => Ok(&self.libdir),
            (false, true) => Ok(host),
            (true, true) if self.libdir.as_os_str() == host.as_os_str() => Ok(host),
            _ => Err(self.unknown(root)),
        }
    }

    /// Whether an executable whose output root is `root` was built for the
    /// host, refused when its place does not say.
    fn is_host(&self, root: &Path) -> Result<bool, DevError> {
        match self.platforms_of(root) {
            (true, false) => Ok(false),
            (false, true) => Ok(true),
            _ => Err(self.unknown(root)),
        }
    }

    /// Whether `root` is one of the target's roots, and one of the host's.
    fn platforms_of(&self, root: &Path) -> (bool, bool) {
        let Some(profile) = root.file_name() else {
            return (false, false);
        };
        // A store build may also have an explicit --target-dir. Its
        // executable identifies the cargo directory even in that case.
        let bases = self
            .bases
            .iter()
            .map(PathBuf::as_path)
            .chain(brokkr_build_store::artifact_target(root));
        let is_target = bases
            .clone()
            .any(|base| root == base.join(&self.triple).join(profile));
        let is_host = bases.into_iter().any(|base| root == base.join(profile));
        (is_target, is_host)
    }

    fn unknown(&self, root: &Path) -> DevError {
        DevError::Config(format!(
            "cannot tell whether the test binaries under {} were built for `{}` or for the host: \
             the directory is not exactly one of the artifact roots cargo reports, so brokkr will \
             not run them with a guessed loader path or runner",
            output::path(root),
            self.triple
        ))
    }
}

impl DirectRuntime {
    /// Assemble the runtime for one sweep: cargo metadata for the package
    /// facts, the prebuild's artifact index, and the launch config snapshot
    /// already validated during lane setup, so config values are not
    /// rediscovered before each direct lane action. `target` is the sweep's
    /// resolved `target`, if it has one. `files` is the Cargo config read
    /// `launch_config` came from: the host loader path is asked of the
    /// compiler that read selects, so one child's `[env]` and loader
    /// directory never come from two observations of the config.
    pub(crate) fn load_with_config(
        console: &ConsoleSession,
        project_root: &Path,
        env_refs: &[(&str, &str)],
        index: BuildRuntimeIndex,
        launch_config: rustflags::CargoLaunchConfig,
        target: Option<crate::target_platform::SweepTarget>,
        files: &[(std::path::PathBuf, toml::Table)],
    ) -> Result<Self, DevError> {
        let linked_paths = index.all_linked_paths();
        let effective_env = rustflags::EffectiveEnv::new(env_refs);
        let target = target
            .map(|t| target_roots(console, project_root, env_refs, &t))
            .transpose()?;
        Ok(Self {
            project_root: project_root.to_path_buf(),
            packages: workspace_pkg_meta(console, project_root)?.into(),
            linked_paths,
            index,
            libdir: toolchain_libdir(console, project_root, env_refs, files)?,
            target,
            cargo: crate::target_platform::cargo_program(console, project_root, effective_env),
            launch_config,
            host_wrapper: None,
        })
    }

    /// List host binaries under `wrapper`, the way the lane's engine lists
    /// and runs them.
    pub(super) fn with_host_wrapper(self, wrapper: Option<HostWrapper>) -> Self {
        Self {
            host_wrapper: wrapper,
            ..self
        }
    }

    /// The target runner cargo would start `executable` with: the words ahead
    /// of the program in its launch command.
    pub(super) fn runner_of(&self, executable: &str) -> &[String] {
        self.index
            .launch_of(executable)
            .and_then(|launch| launch.argv.split_last())
            .map_or(&[], |(_, runner)| runner)
    }

    /// The wrapper `binary` is listed under, empty when it is launched
    /// itself. A target sweep's own binaries never take the host's, and a
    /// runner of their own was refused before anything built.
    fn wrapper_for(&self, binary: &TestBinary) -> Result<&[String], DevError> {
        let Some(wrapper) = &self.host_wrapper else {
            return Ok(self.runner_of(&binary.executable));
        };
        let host = match &self.target {
            Some(roots) => roots.is_host(&root_output(Path::new(&binary.executable)))?,
            None => true,
        };
        Ok(if host { &wrapper[..] } else { &[] })
    }

    /// Reuse the lane's metadata and config with one Cargo invocation's facts.
    pub(super) fn with_index(&self, index: BuildRuntimeIndex) -> Self {
        Self {
            linked_paths: index.all_linked_paths(),
            index,
            ..self.clone()
        }
    }

    /// A host runtime over `index` with no package metadata, a fixed
    /// toolchain libdir and an empty cargo config: fixture input for the
    /// lanes' own tests.
    #[cfg(test)]
    pub(super) fn for_tests(project_root: &Path, index: BuildRuntimeIndex) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            packages: Default::default(),
            linked_paths: index.all_linked_paths(),
            index,
            libdir: "/toolchain/lib".into(),
            target: None,
            cargo: "cargo".into(),
            launch_config: rustflags::CargoLaunchConfig::default(),
            host_wrapper: None,
        }
    }

    /// The cwd and explicit environment overlay for one test binary,
    /// including `env_refs` (the sweep/project env). The child still inherits
    /// brokkr's process environment.
    ///
    /// Fails when the package's build script ran more than once in this build
    /// with different `rustc-env` output: the stream does not say which run the
    /// executable linked against, and guessing would hand the test another
    /// build's environment.
    pub(crate) fn envelope(
        &self,
        binary: &TestBinary,
        env_refs: &[(&str, &str)],
    ) -> Result<(PathBuf, Vec<(String, OsString)>), DevError> {
        if let Some(launch) = self.index.launch_of(&binary.executable) {
            return Ok((launch.cwd.clone(), launch_env(launch, env_refs)));
        }
        let cwd = if binary.manifest_dir.as_os_str().is_empty()
            || binary.manifest_dir == Path::new(".")
        {
            self.project_root.clone()
        } else {
            binary.manifest_dir.clone()
        };

        let effective_env = rustflags::EffectiveEnv::new(env_refs);
        let mut env =
            crate::target_platform::cargo_config_env(effective_env, &self.launch_config.env);

        // Package variables win over the caller and config. Build-script
        // assignments follow them, preserving the direct lane's precedence.
        env.push(("CARGO".into(), self.cargo.clone()));
        env.push(("CARGO_MANIFEST_DIR".into(), cwd.as_os_str().to_owned()));
        if let Some(meta) = self.packages.get(binary.package_id()) {
            env.push((
                "CARGO_MANIFEST_PATH".into(),
                meta.manifest_path.as_str().into(),
            ));
            env.extend(meta.pkg_env().into_iter().map(|(k, v)| (k, v.into())));
        }
        let runs = self.index.build_script_envs(binary.package_id());
        if let Some(first) = runs.first() {
            if runs.iter().any(|env| env != first) {
                return Err(DevError::Config(format!(
                    "package `{}` ran its build script {} times in this build with different \
                     `rustc-env` output, and cargo's artifact stream does not say which run `{}` \
                     links against - brokkr will not run it directly with a guessed environment",
                    binary.package,
                    runs.len(),
                    binary.label()
                )));
            }
            for (k, v) in *first {
                env.push((k.clone(), v.as_str().into()));
            }
        }
        // Artifact order does not identify which path Cargo would use for a
        // target emitted more than once in this package.
        let mut bin_paths = HashMap::new();
        for (name, exe) in self.index.bin_exes_of(binary.package_id()) {
            match bin_paths.insert(name, exe) {
                Some(first) if first != exe => {
                    return Err(DevError::Build(format!(
                        "package `{}` has two paths for CARGO_BIN_EXE_{name}: {first} and {exe}",
                        binary.package
                    )));
                }
                Some(_) => {}
                None => env.push((format!("CARGO_BIN_EXE_{name}"), exe.as_str().into())),
            }
        }

        let existing = env
            .iter()
            .rev()
            .find(|(k, _)| k == "LD_LIBRARY_PATH")
            .map(|(_, v)| v.as_os_str())
            .or_else(|| crate::startup::value("LD_LIBRARY_PATH"));
        let libdir = match &self.target {
            Some(roots) => {
                roots.libdir_for(&root_output(Path::new(&binary.executable)), &self.libdir)?
            }
            None => &self.libdir,
        };
        let search = cargo_search_path(binary, &self.linked_paths, libdir);
        let loader_path = join_dylib_path(&search, existing);
        env.push(("LD_LIBRARY_PATH".into(), loader_path));

        // The child applies the layers in order, so the last write of a key
        // wins. Return that effective overlay, one entry per key, sorted: the
        // layers carry artifact-stream order (two bins finishing in either
        // order), and a plan's envelope is held to a recheck's by equality.
        let effective: std::collections::BTreeMap<String, OsString> = env.into_iter().collect();
        Ok((cwd, effective.into_iter().collect()))
    }
}

/// The environment of a program the build described, on top of brokkr's own:
/// the lane's variables, then what cargo sets.
pub(crate) fn launch_env(
    launch: &brokkr_build_plan::Launch,
    env_refs: &[(&str, &str)],
) -> Vec<(String, OsString)> {
    let mut env: std::collections::BTreeMap<String, OsString> = env_refs
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.into()))
        .collect();
    for (key, value) in &launch.env {
        match value {
            Some(value) => {
                env.insert(key.clone(), value.into());
            }
            None => {
                env.remove(key);
            }
        }
    }
    env.into_iter().collect()
}

/// A target sweep's roots under the lane's env: the target and build dirs
/// cargo reports when the lane's own `CARGO_TARGET_DIR` and config apply.
fn target_roots(
    console: &ConsoleSession,
    project_root: &Path,
    env_refs: &[(&str, &str)],
    target: &crate::target_platform::SweepTarget,
) -> Result<TargetRoots, DevError> {
    let metadata = crate::cargo::metadata::load(
        console,
        project_root,
        crate::cargo::metadata::Query::workspace(),
        env_refs,
        current_phase(),
    )?;
    let mut bases = vec![PathBuf::from(&metadata.target_directory)];
    if let Some(build) = metadata
        .build_directory
        .as_deref()
        .filter(|b| !b.is_empty())
    {
        bases.push(PathBuf::from(build));
    }
    Ok(TargetRoots {
        triple: target.triple().to_owned(),
        libdir: target.libdir().to_owned(),
        bases,
    })
}

/// The output dir a test executable was built into (`target/<profile>`):
/// cargo's `root_output`, which anchors both the loader path and the filter on
/// build-script link-search dirs. Read from where the executable sits - under
/// `<root>/deps/`, or under `<root>/build/<pkg>/<hash>/...` in the newer
/// build-dir layout - rather than assumed to be its grandparent.
fn root_output(executable: &Path) -> PathBuf {
    for dir in executable.ancestors().skip(1) {
        if let (Some(name), Some(parent)) = (dir.file_name(), dir.parent())
            && (name == "deps" || name == "build")
        {
            return parent.to_path_buf();
        }
    }
    executable
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf)
}

/// The loader path before the inherited value. Cargo filters link-search
/// paths by their directory components. Canonicalizing here would change
/// which paths tests receive, and a build script can report a directory
/// that does not exist yet.
fn cargo_search_path(binary: &TestBinary, linked_paths: &[String], libdir: &Path) -> Vec<OsString> {
    let exe = Path::new(&binary.executable);
    let root = root_output(exe);
    let mut search: Vec<OsString> = linked_paths
        .iter()
        .filter(|p| Path::new(p.as_str()).starts_with(&root))
        .map(|p| OsString::from(p.as_str()))
        .collect();
    search.push(root.as_os_str().to_owned());
    let mut deps = std::collections::BTreeSet::new();
    deps.insert(root.join("deps").into_os_string());
    if let Some(dir) = exe.parent() {
        deps.insert(dir.as_os_str().to_owned());
    }
    search.extend(
        deps.into_iter()
            .filter(|d| !search.contains(d))
            .collect::<Vec<_>>(),
    );
    search.push(libdir.as_os_str().to_owned());
    search
}

/// Append the loader path tail. Like cargo, keep a value that already starts
/// with the computed prefix as is, so nested runs preserve their search path.
fn join_dylib_path(search: &[OsString], existing: Option<&OsStr>) -> OsString {
    let existing = existing.filter(|value| !value.is_empty());
    if let Some(value) = existing {
        let mut parts = value.as_bytes().split(|&byte| byte == b':');
        if search
            .iter()
            .all(|path| parts.next() == Some(path.as_os_str().as_bytes()))
        {
            return value.to_owned();
        }
    }

    // Keep the existing colon-delimited spelling, including empty tail
    // components. join_paths would newly reject a colon in a reported path.
    let mut bytes = search
        .iter()
        .map(|path| path.as_os_str().as_bytes())
        .collect::<Vec<_>>()
        .join(&b':');
    if let Some(value) = existing {
        bytes.push(b':');
        bytes.extend_from_slice(value.as_bytes());
    }
    OsString::from_vec(bytes)
}

/// Every workspace member's manifest facts, keyed by full package id.
fn workspace_pkg_meta(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<HashMap<String, PkgRuntimeMeta>, DevError> {
    // Keep the workspace metadata query under the invocation's environment.
    // Switching it to the lane's PATH, CARGO_HOME or rustup settings can
    // select another metadata provider and change the generated package
    // values, or require a toolchain that the existing query never used.
    let metadata = crate::cargo::metadata::load(
        console,
        project_root,
        crate::cargo::metadata::Query::workspace(),
        &[],
        current_phase(),
    )?;
    Ok(metadata
        .packages
        .iter()
        .filter(|pkg| metadata.is_member(&pkg.id))
        .map(|pkg| {
            (
                pkg.id.to_string(),
                PkgRuntimeMeta {
                    name: pkg.name.clone(),
                    version: pkg.version.clone(),
                    authors: pkg.authors.clone(),
                    description: pkg.description.clone().unwrap_or_default(),
                    homepage: pkg.homepage.clone().unwrap_or_default(),
                    license: pkg.license.clone().unwrap_or_default(),
                    license_file: pkg.license_file.clone().unwrap_or_default(),
                    repository: pkg.repository.clone().unwrap_or_default(),
                    rust_version: pkg.rust_version.clone().unwrap_or_default(),
                    manifest_path: pkg.manifest_path.clone(),
                },
            )
        })
        .collect())
}

/// Refuse the direct-execution lane when a target runner is configured.
///
/// Cargo may run test binaries through a wrapper (`[target.<triple>].runner`
/// or `CARGO_TARGET_<TRIPLE>_RUNNER`) - qemu, wine, valgrind, a privilege
/// wrapper. Executing the binary directly would silently bypass it, which is
/// wrong in a way no output would reveal. Resolution-time rather than
/// config-load-time, because an effective runner depends on the discovered
/// config chain, not on `brokkr.toml`.
///
/// A `[target.'cfg(...)']` selector this evaluator cannot decide counts as
/// configured: the destructive direction is bypassing a real runner, so
/// unknown fails closed (unlike the rustflags evaluator, whose inert
/// direction is the opposite).
///
/// A configured build target (`build.target` or `CARGO_BUILD_TARGET`) refuses
/// too. The runner check above is keyed on the host triple and the envelope's
/// loader path on the host toolchain, and both are wrong for an artifact
/// cargo built for another target - a cross build is exactly where a runner
/// would be configured, under a triple this check would never look at. Any
/// configured target refuses, the host's included: the setting changes where
/// cargo puts the artifacts, which the envelope does not model. A
/// `[[check]] target` sweep is different: its explicit `--target` overrides
/// the ambient one (discovery leaves `build_target` unset), the envelope
/// models its artifact roots, and its own runner is refused separately
/// (`refuse_target_runner`).
///
/// The environment checked is the one cargo builds under: `env` (the sweep's,
/// which reaches cargo as its process environment) over brokkr's own. A sweep
/// `env` setting a runner or a target is as configured as a shell export.
///
/// Cargo reads these env-backed settings even when empty: an empty target
/// remains a configured target, and an empty runner is an invalid empty
/// command. Direct execution must not bypass either Cargo behavior. Takes the
/// snapshot the lane already resolved so every direct consumer applies the
/// same runner and target rules.
pub(crate) fn refuse_configured_runner_with_config(
    launch: &rustflags::CargoLaunchConfig,
) -> Result<(), DevError> {
    if let Some(target) = &launch.build_target {
        let detail = match &target.origin {
            rustflags::SourceOrigin::Environment(value) => {
                format!("CARGO_BUILD_TARGET={} is set", value.to_string_lossy())
            }
            rustflags::SourceOrigin::Config(path) => {
                format!("{} sets `build.target`", output::path(path))
            }
        };
        return Err(DevError::Config(format!(
            "{detail}: cargo builds the tests for that target, and \
             brokkr executes prebuilt test binaries only for the host. Unset it for this run."
        )));
    }
    if let Some(runner) = &launch.runner {
        let detail = match &runner.origin {
            rustflags::SourceOrigin::Environment(_) => format!("{} is set", runner.key),
            rustflags::SourceOrigin::Config(path) => {
                let selector = runner
                    .key
                    .strip_prefix("target.")
                    .and_then(|key| key.strip_suffix(".runner"))
                    .unwrap_or("host");
                return Err(DevError::Config(format!(
                    "{} configures a runner for target `{selector}`: cargo would run test binaries \
                     through it, and direct execution would bypass it. Remove the runner for \
                     this host, or drop `parallel` or `isolation = \"process\"` from the \
                     [[check]] entry.",
                    output::path(path)
                )));
            }
        };
        return Err(DevError::Config(format!(
            "{detail}: cargo would run test binaries through that runner, and direct \
             execution would bypass it. Unset it, or drop `parallel` or \
             `isolation = \"process\"` from the [[check]] entry."
        )));
    }
    Ok(())
}

/// Run one built test binary with `--list` plus the given libtest args.
///
/// Listed under the SAME launch envelope its execution gets
/// ([`DirectRuntime::envelope`]: cwd, loader path, `[env]`, `CARGO_PKG_*`,
/// build-script env), not a smaller listing-only one. The listing is the
/// binary's own code - static constructors run before `main`, and a custom
/// harness may compute its test set from the environment - so a list taken
/// under a different env is a list of a different run. The envelope also
/// carries the loader path a `proc-macro = true` crate's test binary needs
/// (it links libstd dynamically, and `--list` dies on a missing `libstd-*.so`
/// without it).
///
/// The listing gets its own wall limit, [`LISTING_WALL_TIMEOUT`], measured
/// from process launch. Failed listings return a report with that command
/// and the evidence available from the run.
pub(super) fn binary_list(
    console: &ConsoleSession,
    binary: &TestBinary,
    libtest_args: &[&str],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
) -> Result<Listing, DevError> {
    use test_runner::discovery::{Format, Kind};

    let (cwd, env_owned) = runtime.envelope(binary, env_refs)?;
    let env: Vec<_> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_os_str()))
        .collect();
    // Under a wrapper the binary is the wrapper's first operand, as cargo and
    // the engine pass it.
    let executable = binary.executable.as_str();
    let (program, leading) = match runtime.wrapper_for(binary)?.split_first() {
        Some((wrapper, rest)) => (
            wrapper.as_str(),
            rest.iter()
                .map(String::as_str)
                .chain([executable])
                .collect::<Vec<_>>(),
        ),
        None => (executable, Vec::new()),
    };
    let command = |args: &[&str]| {
        let args = leading
            .iter()
            .chain(args)
            .map(|arg| (*arg).to_owned())
            .collect::<Vec<_>>();
        output::CommandLine {
            program: OsStr::new(program),
            args: &args,
            cwd: &cwd,
        }
        .with_environment(env.iter().map(|&(key, _)| key), &[])
    };
    let launch = |args: &[&str]| {
        let argv: Vec<&str> = leading.iter().chain(args).copied().collect();
        test_runner::run_listing(
            console,
            program,
            &argv,
            &cwd,
            &env,
            LISTING_WALL_TIMEOUT,
            &test_runner::RunContext::process(),
        )
        .inspect_err(|error| {
            if !matches!(error, DevError::Interrupted) {
                console.error(&failing_command(
                    console,
                    &format!("failing command: {}", command(args)),
                    &format!(
                        "listing the tests of {} failed",
                        output::path(Path::new(&binary.executable))
                    ),
                ));
            }
        })
    };
    let mut args = test_runner::LibtestArgs::listing_args(libtest_args, true);
    let mut run = launch(&args)?;
    if run.refused_json() {
        args = test_runner::LibtestArgs::listing_args(libtest_args, false);
        run = launch(&args)?;
    }
    let entries = run.decode(Format::JsonOrText).map_err(|reason| {
        DevError::ReportedDiagnostic(console.report_errors([
            failing_command(console, &format!("failing command: {}", command(&args)), ""),
            format!(
                "{} did not produce a complete libtest listing: {reason}",
                output::path(Path::new(&binary.executable))
            ),
            String::from_utf8_lossy(&run.stderr).into_owned(),
        ]))
    })?;
    let mut listing = Listing::default();
    for entry in entries {
        match entry.kind {
            Kind::Test => listing.tests.push(entry.name),
            Kind::Benchmark => listing.benchmarks.push(entry.name),
        }
    }
    for names in [&mut listing.tests, &mut listing.benchmarks] {
        names.sort();
        names.dedup();
    }
    Ok(listing)
}

/// One binary's `--list` answer: its tests and its benchmark functions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Listing {
    pub(super) tests: Vec<String>,
    pub(super) benchmarks: Vec<String>,
}

/// The toolchain's target-libdir, for the dynamic-loader path when
/// running test binaries directly: proc-macro test binaries link libstd
/// dynamically (rustc dlopens proc-macro crates; they have no choice),
/// and cargo supplies this path itself when it runs test binaries. Found
/// the hard way on nautilus's only `proc-macro = true` crate. Asked of the
/// compiler cargo itself runs (`RUSTC`, `CARGO_BUILD_RUSTC`, `build.rustc`,
/// then `rustc` under rustup in the project root), under the lane's env and
/// the config read the lane's launch config came from.
fn toolchain_libdir(
    console: &ConsoleSession,
    project_root: &Path,
    env_refs: &[(&str, &str)],
    files: &[(PathBuf, toml::Table)],
) -> Result<PathBuf, DevError> {
    crate::target_platform::host_libdir_for(
        console,
        project_root,
        rustflags::EffectiveEnv::new(env_refs),
        files,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// The package every fixture binary belongs to.
    const PKG_ID: &str = "path+file:///x/pkg-a#pkg-a@0.1.0";

    /// A runtime index decoded from artifact records, the way a prebuild
    /// fills one.
    fn index_from(records: &[serde_json::Value]) -> BuildRuntimeIndex {
        let stream: Vec<String> = records.iter().map(ToString::to_string).collect();
        crate::check_cmd::artifacts::parse_test_binaries(&stream.join("\n")).1
    }

    /// One `build-script-executed` record of `PKG_ID`.
    fn script_run(out_dir: &str, env: &[(&str, &str)], linked: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "reason": "build-script-executed",
            "package_id": PKG_ID,
            "out_dir": out_dir,
            "env": env,
            "linked_paths": linked,
        })
    }

    /// One non-test bin artifact of `PKG_ID`.
    fn bin_exe(name: &str, exe: &str) -> serde_json::Value {
        serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": PKG_ID,
            "manifest_path": "/x/pkg-a/Cargo.toml",
            "target": {"name": name, "kind": ["bin"]},
            "profile": {"test": false},
            "executable": exe,
        })
    }

    #[test]
    fn semver_splits_including_pre_and_build_metadata() {
        assert_eq!(
            split_semver("1.2.3"),
            ("1".into(), "2".into(), "3".into(), String::new())
        );
        assert_eq!(
            split_semver("0.10.0-beta.1"),
            ("0".into(), "10".into(), "0".into(), "beta.1".into())
        );
        assert_eq!(
            split_semver("1.2.3+linux-x86"),
            ("1".into(), "2".into(), "3".into(), String::new())
        );
        assert_eq!(
            split_semver("1.2.3-rc.1+build.5"),
            ("1".into(), "2".into(), "3".into(), "rc.1".into())
        );
    }

    // Cargo exports absent manifest fields as EMPTY variables, never omits
    // them - a runtime `std::env::var("CARGO_PKG_DESCRIPTION")` on a bare
    // manifest yields Ok("") under cargo, so it must here too.
    #[test]
    fn absent_manifest_fields_export_as_empty_not_missing() {
        let meta = PkgRuntimeMeta {
            name: "pkg".into(),
            version: "0.1.0".into(),
            ..Default::default()
        };
        let env = meta.pkg_env();
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("CARGO_PKG_DESCRIPTION"), Some(""));
        assert_eq!(get("CARGO_PKG_LICENSE_FILE"), Some(""));
        assert_eq!(get("CARGO_PKG_AUTHORS"), Some(""));
        assert_eq!(get("CARGO_PKG_NAME"), Some("pkg"));
    }

    fn runtime_with(
        index: BuildRuntimeIndex,
        packages: HashMap<String, PkgRuntimeMeta>,
    ) -> DirectRuntime {
        let linked_paths = index.all_linked_paths();
        DirectRuntime {
            project_root: PathBuf::from("/workspace"),
            packages: packages.into(),
            linked_paths,
            index,
            libdir: "/toolchain/lib".into(),
            target: None,
            cargo: "/usr/bin/cargo".into(),
            launch_config: rustflags::CargoLaunchConfig::default(),
            host_wrapper: None,
        }
    }

    #[test]
    fn target_roots_pick_one_platform_or_refuse() {
        let roots = TargetRoots {
            triple: "x86_64-unknown-linux-musl".into(),
            libdir: "/sysroot/musl/lib".into(),
            bases: vec![PathBuf::from("/cache/x86_64-unknown-linux-musl")],
        };
        let host = Path::new("/sysroot/host/lib");
        // A target dir named after the triple: its own debug dir is the
        // host's, the nested one the target's.
        assert_eq!(
            roots
                .libdir_for(Path::new("/cache/x86_64-unknown-linux-musl/debug"), host)
                .unwrap(),
            host
        );
        assert_eq!(
            roots
                .libdir_for(
                    Path::new("/cache/x86_64-unknown-linux-musl/x86_64-unknown-linux-musl/debug"),
                    host
                )
                .unwrap(),
            Path::new("/sysroot/musl/lib")
        );
        assert!(
            roots
                .libdir_for(Path::new("/elsewhere/debug"), host)
                .is_err()
        );
        // A build dir nested so one root is both a host and a target root.
        let overlapping = TargetRoots {
            bases: vec![
                PathBuf::from("/cache"),
                PathBuf::from("/cache/x86_64-unknown-linux-musl"),
            ],
            ..roots
        };
        assert!(
            overlapping
                .libdir_for(Path::new("/cache/x86_64-unknown-linux-musl/debug"), host)
                .is_err()
        );
    }

    /// The engine puts a host sweep's every binary under the host's runner,
    /// and of a target sweep's only the ones built for the host.
    #[test]
    fn a_host_wrapper_covers_host_binaries_alone() {
        let wrapper: HostWrapper = vec!["wrap".to_owned(), "--flag".to_owned()].into();
        let at = |executable: &str| {
            let mut binary = test_binary();
            binary.executable = executable.to_owned();
            binary
        };
        let host_sweep = runtime_with(BuildRuntimeIndex::default(), HashMap::new());
        let suite = at("/t/debug/deps/suite-1");
        assert!(host_sweep.wrapper_for(&suite).unwrap().is_empty());
        let host_sweep = host_sweep.with_host_wrapper(Some(wrapper));
        assert_eq!(host_sweep.wrapper_for(&suite).unwrap(), ["wrap", "--flag"]);

        let target_sweep = DirectRuntime {
            target: Some(TargetRoots {
                triple: "x86_64-unknown-linux-musl".into(),
                libdir: "/sysroot/musl/lib".into(),
                bases: vec![PathBuf::from("/t")],
            }),
            ..host_sweep
        };
        let macro_tests = target_sweep.wrapper_for(&suite).unwrap();
        assert_eq!(macro_tests, ["wrap", "--flag"]);
        let built_for_target = at("/t/x86_64-unknown-linux-musl/debug/deps/suite-1");
        assert!(
            target_sweep
                .wrapper_for(&built_for_target)
                .unwrap()
                .is_empty()
        );
        assert!(target_sweep.wrapper_for(&at("/elsewhere/suite-1")).is_err());
    }

    /// `cli_sort` of `PKG_ID`, rooted at `/x/pkg-a`.
    fn test_binary() -> TestBinary {
        let binary = crate::check_cmd::test_binary_for_tests("pkg-a", "test", "cli_sort");
        assert_eq!(binary.package_id(), PKG_ID);
        binary
    }

    fn pkg_a_meta() -> HashMap<String, PkgRuntimeMeta> {
        HashMap::from([(
            PKG_ID.to_owned(),
            PkgRuntimeMeta {
                name: "pkg-a".into(),
                version: "0.1.0".into(),
                manifest_path: "/x/pkg-a/Cargo.toml".into(),
                ..Default::default()
            },
        )])
    }

    #[test]
    fn an_envelope_refuses_conflicting_paths_for_one_bin_target() {
        let binary = test_binary();
        let index = index_from(&[
            bin_exe("server", "/t/one/server"),
            bin_exe("server", "/t/two/server"),
        ]);
        let runtime = runtime_with(index, HashMap::new());
        let error = runtime.envelope(&binary, &[]).unwrap_err().to_string();
        assert!(
            error.contains("two paths for CARGO_BIN_EXE_server"),
            "{error}"
        );
    }

    // The launch contract in one assertion set: cwd is the package root, and
    // the cargo-owned values land with the loader path ordered linked-paths
    // first and libdir before the inherited tail.
    #[test]
    fn envelope_reconstructs_cargos_launch_contract() {
        let index = index_from(&[
            script_run(
                "/t/debug/build/a/out",
                &[("GENERATED_ENDPOINT", "svc")],
                // One inside the output tree, one outside it: cargo keeps only
                // the first on the loader path.
                &["/t/debug/build/a/out", "/usr/lib/elsewhere"],
            ),
            bin_exe("serve-bin", "/t/debug/serve-bin"),
        ]);
        let rt = runtime_with(index, pkg_a_meta());

        let (cwd, env) = rt
            .envelope(&test_binary(), &[("BROKKR_TEST_BIN_DIR", "/t/debug")])
            .unwrap();
        assert_eq!(cwd, PathBuf::from("/x/pkg-a"));
        let get = |k: &str| {
            env.iter()
                .rev()
                .find(|(key, _)| key == k)
                .and_then(|(_, v)| v.to_str())
        };
        assert_eq!(get("BROKKR_TEST_BIN_DIR"), Some("/t/debug"));
        assert_eq!(get("CARGO"), Some("/usr/bin/cargo"));
        assert_eq!(get("CARGO_MANIFEST_DIR"), Some("/x/pkg-a"));
        assert_eq!(get("CARGO_MANIFEST_PATH"), Some("/x/pkg-a/Cargo.toml"));
        assert_eq!(get("CARGO_PKG_NAME"), Some("pkg-a"));
        // Cargo exports OUT_DIR to build scripts and rustdoc, never to a test.
        assert_eq!(get("OUT_DIR"), None);
        assert_eq!(get("GENERATED_ENDPOINT"), Some("svc"));
        assert_eq!(get("CARGO_BIN_EXE_serve-bin"), Some("/t/debug/serve-bin"));
        let ld = get("LD_LIBRARY_PATH").unwrap();
        let parts: Vec<&str> = ld.split(':').collect();
        // Cargo's order: in-tree link-search dirs, the output dir, the deps
        // dir, the toolchain libdir. The out-of-tree link dir is dropped.
        assert_eq!(
            &parts[..4],
            &[
                "/t/debug/build/a/out",
                "/t/debug",
                "/t/debug/deps",
                "/toolchain/lib"
            ]
        );
        assert!(!parts.contains(&"/usr/lib/elsewhere"), "{ld}");
    }

    // The newer build-dir layout puts test executables under
    // `<root>/build/<pkg>/<hash>/`, where "the grandparent" is not the output
    // dir.
    #[test]
    fn the_output_dir_is_found_in_both_executable_layouts() {
        assert_eq!(
            root_output(Path::new("/t/debug/deps/cli-1")),
            PathBuf::from("/t/debug")
        );
        assert_eq!(
            root_output(Path::new("/t/debug/build/pkg/abc123/out/cli-1")),
            PathBuf::from("/t/debug")
        );
    }

    // An inherited loader path that already begins with cargo's entries is
    // a nested run, and is not doubled.
    #[test]
    fn an_inherited_loader_path_with_cargos_prefix_is_not_doubled() {
        let search = vec![OsString::from("/t/debug"), OsString::from("/lib")];
        assert_eq!(
            join_dylib_path(&search, Some(OsStr::new("/t/debug:/lib:/usr/x"))),
            "/t/debug:/lib:/usr/x"
        );
        assert_eq!(
            join_dylib_path(&search, Some(OsStr::new("/usr/x"))),
            "/t/debug:/lib:/usr/x"
        );
        assert_eq!(join_dylib_path(&search, None), "/t/debug:/lib");
    }

    #[test]
    fn independent_builds_keep_their_own_env_and_loader_paths() {
        let base = runtime_with(BuildRuntimeIndex::default(), pkg_a_meta());
        let first = "/t/debug/build/a/out/lib=v2";
        let second = "/t/debug/build/b/out/lib=v3";
        for (own, other) in [(first, second), (second, first)] {
            let run = script_run(own, &[("MODE", own)], &[own]);
            let runtime = base.with_index(index_from(&[run]));
            let (_, env) = runtime.envelope(&test_binary(), &[]).unwrap();
            let get = |key: &str| {
                env.iter()
                    .find(|(k, _)| k == key)
                    .and_then(|(_, v)| v.to_str())
            };
            assert_eq!(get("MODE"), Some(own));
            let paths: Vec<_> = get("LD_LIBRARY_PATH").unwrap().split(':').collect();
            assert_eq!(paths.first(), Some(&own));
            assert!(!paths.contains(&other));
        }
    }

    // Two runs of one package's build script that disagree leave the
    // executable's environment unknowable, so the envelope refuses rather than
    // letting whichever run was parsed last win.
    #[test]
    fn disagreeing_build_script_runs_refuse_the_envelope() {
        let run = |v: &str| script_run(&format!("/t/debug/build/a-{v}/out"), &[("MODE", v)], &[]);
        let index = index_from(&[run("host"), run("target")]);
        let rt = runtime_with(index, HashMap::new());
        let err = rt.envelope(&test_binary(), &[]).unwrap_err().to_string();
        assert!(err.contains("ran its build script 2 times"), "{err}");
    }

    // A sweep's `[[check]] env` must not forge cargo-owned values: cargo
    // applies its per-package env over the caller's, so brokkr does too.
    #[test]
    fn sweep_env_cannot_forge_cargo_owned_values() {
        let rt = runtime_with(BuildRuntimeIndex::default(), pkg_a_meta());
        let (_, env) = rt
            .envelope(&test_binary(), &[("CARGO_PKG_NAME", "forged")])
            .unwrap();
        // The package value is the one entry for the key.
        assert_eq!(env.iter().filter(|(k, _)| k == "CARGO_PKG_NAME").count(), 1);
        let last = env
            .iter()
            .rev()
            .find(|(k, _)| k == "CARGO_PKG_NAME")
            .and_then(|(_, v)| v.to_str());
        assert_eq!(last, Some("pkg-a"));
    }

    // Config [env]: plain entries fill holes only, force overrides. The
    // sweep env here stands in for any already-present value.
    #[test]
    fn config_env_respects_force_semantics() {
        let mut rt = runtime_with(BuildRuntimeIndex::default(), HashMap::new());
        rt.launch_config.env = vec![
            rustflags::ConfigEnvEntry {
                key: "FIXTURE_ROOT".into(),
                value: "/cfg/fixtures".into(),
                force: false,
            },
            rustflags::ConfigEnvEntry {
                key: "FORCED".into(),
                value: "cfg".into(),
                force: true,
            },
        ];
        let (_, env) = rt
            .envelope(
                &test_binary(),
                &[("FIXTURE_ROOT", "/sweep/fixtures"), ("FORCED", "sweep")],
            )
            .unwrap();
        let last = |k: &str| {
            env.iter()
                .rev()
                .find(|(key, _)| key == k)
                .and_then(|(_, v)| v.to_str())
        };
        // Plain entry: the existing value stands.
        assert_eq!(last("FIXTURE_ROOT"), Some("/sweep/fixtures"));
        // Forced entry: the config value wins.
        assert_eq!(last("FORCED"), Some("cfg"));
    }

    // Bins reach the index in artifact-stream order, which is build completion
    // order. The envelope is the effective overlay, sorted, so a plan and a
    // recheck that saw two bins finish in either order compare equal.
    #[test]
    fn bin_order_in_the_artifact_stream_does_not_change_the_envelope() {
        let binary = test_binary();
        let envelope_for = |bins: &[serde_json::Value]| {
            runtime_with(index_from(bins), HashMap::new())
                .envelope(&binary, &[])
                .unwrap()
        };
        let cli = bin_exe("cli", "/t/debug/cli");
        let bench = bin_exe("cli-bench", "/t/debug/cli-bench");
        let one = envelope_for(&[cli.clone(), bench.clone()]);
        let other = envelope_for(&[bench, cli]);
        assert_eq!(one, other);
        // One entry per key, in key order.
        assert!(one.1.windows(2).all(|w| w[0].0 < w[1].0));
    }
}
