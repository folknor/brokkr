//! Build entry points and the profile types every config table and result
//! row shares.
//!
//! `cargo_build` returns the executable and the profile cargo resolved, the
//! executable picked by [`crate::executable_artifact`] from the build's own
//! selection. `cargo_build_probed` applies a script bench's
//! `rustflags`: [`RustflagsInjection::place`] puts them through
//! [`crate::rustflags::place`], refuses an uncertain placement, and builds
//! with target and build dir both in a per-recipe `rustflags-v1-bench-HASH`
//! under the checkout's target base. `project_info` reads the shared metadata
//! snapshot ([`crate::cargo::metadata`]).
//!
//! The profile types:
//!
//! - [`RustProfile`]: dev, release or a validated custom [`ProfileName`]
//! - [`BuildKind`]: a Rust profile, or the external Java or CMake build of
//!   historical rows; it is the identity a measurement row stores, a custom
//!   profile as `cargo:NAME` so no name collides with a legacy value
//! - [`configured_profile`]: the one `profile`-over-`debug` merge every
//!   config table uses

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::cargo::metadata::{self, CargoMetadata, PackageId, Query};
use crate::error::DevError;
use crate::executable_artifact::{Packages, Selector, Target};
use crate::output;

// ---------------------------------------------------------------------------
// Profiles and build kinds
// ---------------------------------------------------------------------------

/// The prefix that marks a custom profile in a stored build-kind column.
/// Unprefixed values are the legacy closed set, so a custom profile named
/// `java` can never be read back as the Java baseline.
const STORED_NAMED_PREFIX: &str = "cargo:";

/// A custom Cargo profile name (`[profile.<name>]`), syntax-checked.
///
/// Two constructors, because selecting and decoding are different questions:
/// [`Self::select`] also refuses the names brokkr or Cargo own at the target
/// root ([`crate::target_namespace`]), while [`Self::historical`] only checks
/// syntax, so a reservation added later never makes a stored row unreadable.
/// Whether the profile exists is Cargo's to answer, at build time.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProfileName(String);

impl ProfileName {
    /// A name a build may select.
    pub fn select(name: &str) -> Result<Self, String> {
        let name = Self::historical(name)?;
        match crate::target_namespace::reserved_reason(&name.0) {
            Some(why) => Err(format!("cargo profile `{}` cannot be used: {why}", name.0)),
            None => Ok(name),
        }
    }

    /// A name read back from a store: syntax only.
    fn historical(name: &str) -> Result<Self, String> {
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if valid {
            Ok(Self(name.to_owned()))
        } else {
            Err(format!(
                "`{name}` is not a cargo profile name (ASCII letters, digits, `-` and `_` only)"
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The Cargo profile a Rust build runs under.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum RustProfile {
    /// `cargo build --release` - the standard brokkr-built binary.
    #[default]
    Release,
    /// Cargo's dev profile, which builds into `<target>/debug/`.
    Dev,
    /// A custom `[profile.<name>]` - `cargo build --profile <name>`, built
    /// into `<target>/<name>/`.
    Named(ProfileName),
}

impl RustProfile {
    /// The profile a `debug` flag selects.
    pub fn for_debug(debug: bool) -> Self {
        if debug { Self::Dev } else { Self::Release }
    }

    /// Parse a selection from config or the CLI: `dev` and `release` are the
    /// built-ins, any other name a custom profile. `debug` is refused rather
    /// than aliased - it is a directory, not a profile.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "dev" => Ok(Self::Dev),
            "release" => Ok(Self::Release),
            other => ProfileName::select(other).map(Self::Named),
        }
    }

    /// The profile's name as Cargo spells it.
    pub fn label(&self) -> &str {
        match self {
            Self::Release => "release",
            Self::Dev => "dev",
            Self::Named(name) => name.as_str(),
        }
    }

    /// Cargo's directory for this profile's artifacts under the target root.
    pub fn target_dir(&self) -> &str {
        match self {
            Self::Release => "release",
            Self::Dev => "debug",
            Self::Named(name) => name.as_str(),
        }
    }

    pub fn is_dev(&self) -> bool {
        matches!(self, Self::Dev)
    }
}

impl std::fmt::Display for RustProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl<'de> serde::Deserialize<'de> for RustProfile {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// A config table's profile default from its `profile` and legacy `debug`
/// keys. `profile` wins when both are present - composition can leave both
/// set from different layers, and `profile` is the only key that can name
/// every profile, so it is the one a higher layer can always override with.
/// Warn once per config conflict in the invocation, even when a CLI flag
/// overrides the result or two program recipes use the same config.
pub fn configured_profile(
    table: &str,
    profile: Option<&RustProfile>,
    debug: Option<bool>,
) -> Option<RustProfile> {
    match (profile, debug) {
        (Some(profile), Some(debug)) => {
            use std::collections::HashSet;
            use std::sync::{LazyLock, Mutex, PoisonError};

            static WARNED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
            let message = format!(
                "{table}: config profile = \"{profile}\" overrides config debug = {debug}; \
                 debug is ignored"
            );
            let first = WARNED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(message.clone());
            if first {
                output::warn(&message);
            }
            Some(profile.clone())
        }
        (Some(profile), None) => Some(profile.clone()),
        (None, debug) => debug.map(RustProfile::for_debug),
    }
}

/// Identifies how a measured binary was built. Stored on every result row
/// (column `cargo_profile`) so Rust-built runs stay distinguishable from
/// each other and from external baselines that go through entirely
/// different build systems.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BuildKind {
    /// A Cargo build under the given profile.
    Cargo(RustProfile),
    /// External Java/Maven build: the retired Planetiler baseline's rows.
    Java,
    /// External CMake/C++ build: the retired Tilemaker baseline's rows.
    CMake,
}

impl Default for BuildKind {
    fn default() -> Self {
        Self::Cargo(RustProfile::Release)
    }
}

impl BuildKind {
    /// The human-facing label: a custom profile renders as its bare name.
    /// Never written to a store - see `Self::to_stored`.
    pub fn as_label(&self) -> &str {
        match self {
            Self::Cargo(profile) => profile.label(),
            Self::Java => "java",
            Self::CMake => "cmake",
        }
    }

    /// The value written to a store's profile column. Built-ins keep their
    /// legacy spelling; a custom profile is `cargo:<name>`.
    #[cfg(test)]
    pub fn to_stored(&self) -> String {
        match self {
            Self::Cargo(RustProfile::Named(name)) => {
                format!("{STORED_NAMED_PREFIX}{}", name.as_str())
            }
            other => other.as_label().to_owned(),
        }
    }

    /// Parse a stored value. Unprefixed values are the closed legacy set, so
    /// a typo still surfaces as `Err`; `cargo:<name>` is syntax-checked only
    /// (today's reservations do not reach back into history), and the
    /// non-canonical `cargo:dev`/`cargo:release` are refused.
    pub fn from_db(s: &str) -> Result<Self, UnknownCargoProfile> {
        let unknown = || UnknownCargoProfile(s.to_owned());
        match s {
            "release" => Ok(Self::Cargo(RustProfile::Release)),
            "dev" => Ok(Self::Cargo(RustProfile::Dev)),
            "java" => Ok(Self::Java),
            "cmake" => Ok(Self::CMake),
            other => {
                let name = other
                    .strip_prefix(STORED_NAMED_PREFIX)
                    .ok_or_else(unknown)?;
                if matches!(name, "dev" | "release") {
                    return Err(unknown());
                }
                ProfileName::historical(name)
                    .map(|n| Self::Cargo(RustProfile::Named(n)))
                    .map_err(|_| unknown())
            }
        }
    }
}

#[derive(Debug)]
pub struct UnknownCargoProfile(pub String);

/// The executable Cargo actually produced for a build request, together with
/// what describes it on a measurement row and, for a probed build, the
/// recipe its launch probe repeats.
#[derive(Debug)]
pub struct BuiltArtifact {
    pub path: PathBuf,
    /// Cargo target name reported with the executable artifact.
    pub target: String,
    /// The features cargo resolved for the executable's unit, from its
    /// compiler-artifact record, in cargo's order.
    pub unit_features: Vec<String>,
    probe_recipe: Option<ProbedRecipe>,
}

// ---------------------------------------------------------------------------
// Build configuration
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct BuildConfig {
    pub package: Option<BuildPackage>,
    pub bin: Option<String>,
    pub example: Option<String>,
    pub features: Vec<String>,
    pub default_features: bool,
    /// `--all-features`, set from the `--all-features` of `brokkr run` and
    /// `brokkr build` (and `run --with-all-features`).
    pub all_features: bool,
    pub profile: RustProfile,
}

#[derive(Debug)]
pub struct BuildPackage {
    /// Use the package name on argv. Older Cargo IDs are opaque tokens.
    name: String,
    id: Option<PackageId>,
}

impl BuildPackage {
    pub(crate) fn discovered(name: String, id: PackageId) -> Self {
        Self { name, id: Some(id) }
    }
}

impl BuildConfig {
    pub fn release(package: Option<&str>) -> Self {
        Self {
            package: package.map(|name| BuildPackage {
                name: name.to_owned(),
                id: None,
            }),
            bin: None,
            example: None,
            features: Vec::new(),
            default_features: true,
            all_features: false,
            profile: RustProfile::Release,
        }
    }

    pub fn release_with_features(package: Option<&str>, features: &[String]) -> Self {
        Self {
            features: features.to_vec(),
            ..Self::release(package)
        }
    }

    /// The build argv and the artifact lookup share one target choice.
    fn target(&self) -> Result<Target<'_>, DevError> {
        match (self.bin.as_deref(), self.example.as_deref()) {
            (None, None) => Ok(Target::Default),
            (Some(name), None) => Ok(Target::Bin(name)),
            (None, Some(name)) => Ok(Target::Example(name)),
            (Some(_), Some(_)) => Err(DevError::Internal(
                "a build must choose between --bin and --example".into(),
            )),
        }
    }
}

/// Target directory override shared by Cargo build, metadata, binary lookup,
/// and benchmark paths for a brokkr-created worktree.
pub(crate) fn cargo_target_dir_override(build_root: &Path) -> Option<String> {
    crate::build_purpose::target_dir_override(build_root)
}

fn target_dir_env(target_dir: Option<&str>) -> Vec<(&'static str, &str)> {
    target_dir.map_or_else(Vec::new, |dir| vec![("CARGO_TARGET_DIR", dir)])
}

// ---------------------------------------------------------------------------
// Project info
// ---------------------------------------------------------------------------

pub struct ProjectInfo {
    pub target_dir: PathBuf,
    /// Whether a bare (no `-p`) cargo selection selects every workspace
    /// member: `workspace_default_members` equals `workspace_members`. False
    /// for a `[workspace] default-members` subset and for a non-virtual
    /// workspace whose root package is the default. The parallel test lane
    /// reads this to decide whether workspace-mode feature unification is a
    /// faithful description of its own prebuild - see
    /// `check_cmd/parallel.rs`.
    pub bare_selection_is_whole_workspace: bool,
    /// Every workspace member, package id -> package name. The ids are in the
    /// form cargo's JSON messages carry as `package_id`: how `check` tells a
    /// workspace diagnostic from a dependency's, and names the package a
    /// diagnostic belongs to.
    pub workspace_members: std::collections::HashMap<String, String>,
    /// Package ids a bare (no `-p`) selection builds.
    pub default_members: std::collections::HashSet<String>,
    /// The workspace root: what cargo's manifest-lint paths are relative to,
    /// whichever directory it ran in.
    pub workspace_root: PathBuf,
    /// Every member's `Cargo.toml` (absolute, as `cargo metadata` reports it)
    /// -> its package id. How a manifest lint, which names a file and no
    /// package, is attributed to one.
    pub member_manifests: std::collections::HashMap<PathBuf, String>,
}

// ---------------------------------------------------------------------------
// project_info
// ---------------------------------------------------------------------------

/// Resolve project facts from the shared typed `cargo metadata` snapshot.
///
/// Runs `cargo metadata` in the given directory (or cwd if `None`).
pub fn project_info(cwd: Option<&Path>) -> Result<ProjectInfo, DevError> {
    let project_root = match cwd {
        Some(p) => p.to_owned(),
        None => std::env::current_dir()
            .map_err(|e| DevError::Build(format!("cannot determine current directory: {e}")))?,
    };

    let metadata = metadata::load(&project_root, Query::workspace(), &[], None)?;

    Ok(ProjectInfo {
        target_dir: PathBuf::from(&metadata.target_directory),
        bare_selection_is_whole_workspace: metadata.members_are_all_default(),
        workspace_members: metadata.workspace_member_name_map(),
        default_members: metadata.default_member_ids().into_iter().collect(),
        workspace_root: PathBuf::from(&metadata.workspace_root),
        member_manifests: metadata.member_manifests(),
    })
}

// ---------------------------------------------------------------------------
// cargo build
// ---------------------------------------------------------------------------

/// Build a crate and return the compiled executable and its build identity.
///
/// Parses `--message-format=json` output to find the `"executable"` field.
///
/// Refuses unless this process holds the brokkr lock - see
/// [`cargo_build_observed`].
pub fn cargo_build(config: &BuildConfig, project_root: &Path) -> Result<BuiltArtifact, DevError> {
    cargo_build_observed(
        config,
        project_root,
        None,
        crate::shutdown::ChildIsolation::Inherit,
    )
}

/// As [`cargo_build`], but takes an extra `on_spawn` observer that fires with
/// the cargo PID, and an isolation policy. Process-group isolation borrows the
/// caller's live `SigtermGuard`, the proof that terminal signals bridge to
/// cargo's process group.
///
/// **Every build runs under the lock, and publishes its cargo PID into it.**
/// The hold is looked up here ([`crate::lockfile::require_hold`]) and a build
/// with none is refused: an unlocked build competes with a measurement, and on
/// a guarded host it fails anyway at cargo's first rustc probe, in words that
/// never mention the lock. Checking at this one choke point covers call paths
/// several layers below the command that took the lock, where threading a
/// `&LockGuard` down would not. The cargo PID goes into the lock file for the
/// build's duration, so `brokkr kill --hard` during a build reaches cargo.
pub fn cargo_build_observed(
    config: &BuildConfig,
    project_root: &Path,
    on_spawn: Option<&dyn Fn(u32)>,
    isolation: crate::shutdown::ChildIsolation<'_>,
) -> Result<BuiltArtifact, DevError> {
    with_published_cargo(on_spawn, |publish| {
        cargo_build_locked(config, project_root, publish, isolation)
    })
}

fn with_published_cargo<T>(
    on_spawn: Option<&dyn Fn(u32)>,
    run: impl FnOnce(&dyn Fn(u32)) -> Result<T, DevError>,
) -> Result<T, DevError> {
    let hold = crate::lockfile::require_hold(|| {
        DevError::Lock(
            "refusing to run cargo outside the brokkr lock - this is a brokkr bug: \
             the command that reached this Cargo spawn must take the lock first"
                .into(),
        )
    })?;
    // A build is minutes of captured cargo whose supervisor polls the shutdown
    // flag. Without a guard in scope a `brokkr kill` takes the default action,
    // killing brokkr and orphaning cargo in its process group. Guards nest, so
    // callers that already hold one are unaffected.
    let _interrupts = crate::shutdown::SigtermGuard::install();
    let _activity = crate::lockfile::activity::Activity::begin("cargo build");
    let publish = |pid: u32| {
        hold.set_child_pid(pid);
        if let Some(cb) = on_spawn {
            cb(pid);
        }
    };
    let result = run(&publish);
    hold.clear_child_pid();
    result
}

/// How a script bench's `rustflags` reach one cargo build: injected at the
/// live rustflags layer, never displacing the project's own flags, and built
/// in a target dir of the recipe's own, intermediates included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustflagsInjection {
    pub placement: Injected,
    /// `<base>/rustflags-v1-bench-<hash>`, under the worktree's isolated target
    /// for a `--commit` build, or under Cargo's target directory otherwise.
    pub target_dir: PathBuf,
}

/// What [`RustflagsInjection`] adds to the cargo invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Injected {
    /// An empty recipe: nothing added.
    None,
    /// The live env source with the additions appended: the whole value.
    Env { key: String, value: String },
    /// `--config` arguments at the live config layer.
    Config { args: Vec<String> },
}

impl RustflagsInjection {
    /// Where `additions` go for a build rooted at `build_root`. Refused when
    /// the live layer cannot be proven: the fallback could leave the flags
    /// inert, and a run labelled with flags that never reached rustc is
    /// worse than no run.
    pub fn place(build_root: &Path, additions: &[String]) -> Result<Self, DevError> {
        let placement = if additions.is_empty() {
            Injected::None
        } else {
            let placed = crate::rustflags::place(
                crate::rustflags::FlagKind::Rustc,
                build_root,
                None,
                crate::rustflags::EffectiveEnv::new(&[]),
                additions,
            )?;
            if !placed.certain {
                return Err(DevError::Refused(
                    "the bench's rustflags cannot be placed with certainty: the cargo config \
                     chain holds a target rustflags table brokkr cannot judge (an unmodelled \
                     cfg, configured triples that disagree, or an unreadable file), so the \
                     flags might never reach rustc"
                        .into(),
                ));
            }
            match placed.env {
                Some((key, value)) => Injected::Env { key, value },
                None => Injected::Config { args: placed.args },
            }
        };
        let base = match crate::worktree::isolated_target_dir(build_root) {
            Some(dir) => dir,
            None => project_info(Some(build_root))?.target_dir,
        };
        // Isolate the recipe's resolved additions, including an empty recipe.
        // Cargo fingerprints the compiler and effective flags for each unit
        // inside this cache. The placement probe identifies an injection layer
        // and can succeed with several configured compilation targets.
        let key = crate::target_namespace::RustflagsKeyDomain::Bench.key(additions);
        Ok(Self {
            placement,
            target_dir: base.join(format!(
                "{}{key}",
                crate::target_namespace::RUSTFLAGS_PREFIX
            )),
        })
    }
}

/// Build a target that will be snapshotted and launched with a cargo probe.
pub(crate) fn cargo_build_probed(
    config: &BuildConfig,
    project_root: &Path,
    injection: Option<&RustflagsInjection>,
) -> Result<BuiltArtifact, DevError> {
    with_published_cargo(None, |publish| {
        let target = config.target()?;
        let build = BuildRecipe::new(config, project_root, injection, target);
        let selector = build.executable_selector(config.package.as_ref(), target)?;
        let recipe = build.prepare_probe()?;
        let args = recipe.build.args("build");
        let (captured, elapsed) = recipe.build.capture(
            &args,
            Some(&recipe.env),
            publish,
            crate::shutdown::ChildIsolation::Inherit,
        )?;
        finish_build(&captured, elapsed, &selector, Some(recipe))
    })
}

impl BuiltArtifact {
    pub(crate) fn probe(
        &self,
        snapshot: &Path,
    ) -> Result<crate::launch::probed::FrozenEnv, DevError> {
        let recipe = self.probe_recipe.as_ref().ok_or_else(|| {
            DevError::Internal("a launch probe needs the recipe of its build".into())
        })?;
        // Callers keep their worktree and stop guard across the build and
        // probe, including the other build when launching a pair.
        with_published_cargo(None, |publish| {
            let mut args = recipe.build.args("run");
            args.extend(recipe.probe.config_args());
            let (captured, _) = recipe.build.capture(
                &args,
                Some(&recipe.env),
                publish,
                crate::shutdown::ChildIsolation::Inherit,
            )?;
            if !captured.success() {
                dump_compiler_messages(&captured.stdout);
                dump_build_stderr(&captured.stderr);
                return Err(DevError::Reported("cargo launch probe failed".into()));
            }
            recipe.probe.finish(
                &captured.stdout,
                &recipe.build.root.join(&self.path),
                snapshot,
            )
        })
    }
}

/// A build and its probe share their selection, working directory and Cargo
/// inputs. A probed build evaluates `[cargo_env]` once and retains the exact
/// environment of the Cargo command it spawned, including unsets.
#[derive(Debug)]
struct BuildRecipe {
    root: PathBuf,
    selection: Vec<String>,
    overrides: crate::process::spawn::FullEnv,
    inline_rustflags: bool,
}

#[derive(Debug)]
struct ProbedRecipe {
    build: BuildRecipe,
    env: crate::process::spawn::FullEnv,
    probe: crate::launch::probed::Probe,
}

impl BuildRecipe {
    fn new(
        config: &BuildConfig,
        root: &Path,
        injection: Option<&RustflagsInjection>,
        target: Target<'_>,
    ) -> Self {
        let mut selection = build_selection(config, target);
        let mut overrides = crate::process::spawn::FullEnv::new();
        let mut inline_rustflags = false;
        if let Some(injection) = injection {
            let dir = &injection.target_dir;
            output::detail_or_console(&format!(
                "bench rustflags build target dir -> {}",
                output::path(dir)
            ));
            for key in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"] {
                overrides.insert(key.into(), dir.as_os_str().to_owned());
            }
            match &injection.placement {
                Injected::Config { args } => {
                    inline_rustflags = !args.is_empty();
                    selection.splice(..0, args.iter().cloned());
                }
                Injected::Env { key, value } => {
                    overrides.insert(key.into(), value.into());
                }
                Injected::None => {}
            }
        } else if let Some(dir) = crate::worktree::isolated_target_dir(root) {
            output::detail_or_console(&format!(
                "isolating worktree build target dir -> {}",
                output::path(&dir)
            ));
            overrides.insert("CARGO_TARGET_DIR".into(), dir.into_os_string());
        }
        Self {
            root: root.to_owned(),
            selection,
            overrides,
            inline_rustflags,
        }
    }

    fn args(&self, verb: &str) -> Vec<String> {
        let mut args = vec![verb.into(), "--message-format=json".into()];
        if verb == "run" {
            args.push("--color=never".into());
        }
        args.extend(self.selection.iter().cloned());
        args
    }

    fn env_pairs(&self) -> Result<Vec<(&str, &str)>, DevError> {
        self.overrides
            .iter()
            .map(|(key, value)| {
                key.to_str().zip(value.to_str()).ok_or_else(|| {
                    DevError::Config(format!(
                        "the Cargo build override {key:?} needs a UTF-8 value"
                    ))
                })
            })
            .collect()
    }

    fn executable_selector<'a>(
        &self,
        package: Option<&'a BuildPackage>,
        target: Target<'a>,
    ) -> Result<Selector<'a>, DevError> {
        let packages = if let Some(package) = package
            && let Some(id) = &package.id
        {
            Packages::Named {
                name: &package.name,
                id: Some(id.clone()),
            }
        } else {
            let metadata =
                metadata::load(&self.root, Query::workspace(), &self.env_pairs()?, None)?;
            match package {
                Some(package) => Packages::Named {
                    name: &package.name,
                    id: metadata
                        .packages
                        .iter()
                        .find(|member| member.name == package.name)
                        .map(|member| member.id.clone()),
                },
                None => Packages::Default(metadata.workspace_default_members.clone()),
            }
        };
        Ok(Selector { packages, target })
    }

    fn prepare_probe(self) -> Result<ProbedRecipe, DevError> {
        use crate::output::SpawnProfile;
        use crate::process::spawn::{self, ChildPolicy};

        let args = self.args("build");
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut cmd = ChildPolicy::plain_command("cargo");
        cmd.args(&refs)
            .current_dir(&self.root)
            .envs(&self.overrides);
        let admission = crate::cargo_env::apply(
            &mut cmd,
            SpawnProfile::Cargo { phase: None },
            &refs,
            Some(&self.root),
            &self.env_pairs()?,
        )?;
        let env = spawn::freeze_env(cmd, admission);
        let probe = crate::launch::probed::Probe::prepare(&self.root, &env, self.inline_rustflags)?;
        Ok(ProbedRecipe {
            build: self,
            env,
            probe,
        })
    }

    fn capture(
        &self,
        args: &[String],
        full_env: Option<&crate::process::spawn::FullEnv>,
        publish: &dyn Fn(u32),
        isolation: crate::shutdown::ChildIsolation<'_>,
    ) -> Result<(output::CapturedOutput, std::time::Duration), DevError> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        output::build_msg(&format!("cargo {}", refs.join(" ")));
        let start = Instant::now();
        let captured = if let Some(env) = full_env {
            let cmd = crate::process::spawn::ChildPolicy::full_env(
                "cargo",
                &refs,
                Some(&self.root),
                env,
                isolation,
            );
            output::child::run_captured_full_env(
                cmd,
                Some(publish),
                isolation,
                output::child::ChildOptions::CARGO,
            )?
        } else {
            output::run_captured_observed(
                "cargo",
                &refs,
                &self.root,
                &self.env_pairs()?,
                Some(publish),
                isolation,
                output::SpawnProfile::Cargo { phase: None },
            )?
        };
        Ok((captured, start.elapsed()))
    }
}

/// Body of [`cargo_build_observed`], run once the hold is established.
fn cargo_build_locked(
    config: &BuildConfig,
    project_root: &Path,
    on_spawn: &dyn Fn(u32),
    isolation: crate::shutdown::ChildIsolation<'_>,
) -> Result<BuiltArtifact, DevError> {
    let target = config.target()?;
    let recipe = BuildRecipe::new(config, project_root, None, target);
    let selector = recipe.executable_selector(config.package.as_ref(), target)?;
    let (captured, elapsed) = recipe.capture(&recipe.args("build"), None, on_spawn, isolation)?;
    finish_build(&captured, elapsed, &selector, None)
}

fn finish_build(
    captured: &output::CapturedOutput,
    elapsed: std::time::Duration,
    selector: &Selector<'_>,
    probe_recipe: Option<ProbedRecipe>,
) -> Result<BuiltArtifact, DevError> {
    if !captured.success() {
        dump_compiler_messages(&captured.stdout);
        dump_build_stderr(&captured.stderr);
        return Err(DevError::Reported("cargo build failed".into()));
    }
    let executable = crate::executable_artifact::find(&captured.stdout, selector)?;
    let built = BuiltArtifact {
        path: executable.path,
        target: executable.target,
        unit_features: executable.features,
        probe_recipe,
    };
    output::build_msg(&format!(
        "done in {} -> {}",
        output::format_duration(elapsed),
        crate::output::path(&built.path),
    ));
    Ok(built)
}

/// What [`cargo_captured`] does with a successful build's compiler warnings.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompilerWarnings {
    /// Print them: nothing after this build shows them (`install`).
    Print,
    /// Leave them to the quiet `cargo run` that follows, which replays a
    /// fresh local crate's warnings itself, so each prints once (`run`).
    LeaveToRun,
}

#[derive(Clone, Copy)]
pub(crate) enum CargoCaptureEnv<'a> {
    Evaluate(&'a [(String, String)]),
    Prepared(&'a crate::process::spawn::CargoInputs),
}

/// `cargo` with `args` (built `--color=never --message-format=json`) in
/// `project_root`, its output captured: `run`'s prebuild and `install`.
///
/// On failure everything cargo said is printed, once, and the error is the
/// bare label `failure`. On success build-script `cargo::warning` lines and
/// cargo's own warnings are printed, and compiler warnings as `compiler`
/// says.
pub(crate) fn cargo_captured(
    args: &[String],
    env: CargoCaptureEnv<'_>,
    project_root: &Path,
    failure: &str,
    compiler: CompilerWarnings,
) -> Result<(), DevError> {
    use crate::process::spawn::ChildPolicy;
    use crate::shutdown::ChildIsolation;

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    output::build_msg(&format!("cargo {}", arg_refs.join(" ")));
    with_published_cargo(None, |publish| {
        let start = Instant::now();
        let isolation = ChildIsolation::Inherit;
        let captured = match env {
            CargoCaptureEnv::Evaluate(env) => {
                let env_refs: Vec<(&str, &str)> =
                    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                output::run_captured_observed(
                    "cargo",
                    &arg_refs,
                    project_root,
                    &env_refs,
                    Some(publish),
                    isolation,
                    output::SpawnProfile::Cargo { phase: None },
                )?
            }
            CargoCaptureEnv::Prepared(inputs) => {
                let cmd = ChildPolicy::full_env(
                    "cargo",
                    &arg_refs,
                    Some(project_root),
                    inputs.env(),
                    isolation,
                );
                output::child::run_captured_full_env(
                    cmd,
                    Some(publish),
                    isolation,
                    output::child::ChildOptions::CARGO,
                )?
            }
        };
        if !captured.success() {
            dump_compiler_messages(&captured.stdout);
            dump_build_stderr(&captured.stderr);
            return Err(DevError::Reported(failure.into()));
        }
        if compiler == CompilerWarnings::Print {
            dump_compiler_messages(&captured.stdout);
        }
        let warnings = prebuild_warnings(&captured.stderr);
        if !warnings.is_empty() {
            output::warn(&warnings);
        }
        output::build_msg(&format!(
            "done in {}",
            output::format_duration(start.elapsed())
        ));
        Ok(())
    })
}

/// The warning records of a successful build's stderr (built `--color=never`):
/// each `warning:` line with the lines that continue it, up to the next status
/// line or record. cargo's per-crate compiler-warning tallies are dropped; the
/// rendered compiler warnings themselves are on stdout as JSON, not here.
/// Anything before the first record (none is expected) is dropped too.
fn prebuild_warnings(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut kept: Vec<&str> = Vec::new();
    let mut keeping = false;
    for raw in text.lines() {
        // A forced progress bar (`term.progress.when = "always"`) redraws
        // with carriage returns; only what the last one left is the line.
        let line = raw.rsplit('\r').next().unwrap_or(raw);
        if line.trim().is_empty() && raw.contains('\r') {
            continue;
        }
        if is_progress_line(line)
            || line.trim_start().starts_with("Building [")
            || line.starts_with("error:")
        {
            keeping = false;
        } else if line.starts_with("warning:") {
            keeping = !is_warning_summary(line);
            if keeping {
                kept.push(line);
            }
        } else if keeping {
            kept.push(line);
        }
    }
    kept.join("\n").trim().to_owned()
}

/// A cargo status line: a verb right-aligned to cargo's 12 columns, a space,
/// then what it acted on. The alignment is what tells it from a warning's
/// continuation line that happens to start with the same word.
fn is_progress_line(line: &str) -> bool {
    let Some((head, _)) = line.split_at_checked(12) else {
        return false;
    };
    if !line[12..].starts_with(' ') {
        return false;
    }
    matches!(
        Some(head.trim_start()),
        Some(
            "Compiling"
                | "Fresh"
                | "Finished"
                | "Checking"
                | "Building"
                | "Blocking"
                | "Downloading"
                | "Downloaded"
                | "Locking"
                | "Updating"
                | "Adding"
                | "Unpacking"
                | "Running"
                | "Documenting"
                | "Installing"
                | "Installed"
                | "Replacing"
                | "Replaced"
                | "Ignored"
                | "Summary"
        )
    )
}

/// cargo's `warning: `pkg` (bin "x") generated 3 warnings` tally, which
/// counts compiler warnings the run replays with their own tally.
fn is_warning_summary(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("warning: `") else {
        return false;
    };
    let Some((_, tally)) = rest.split_once(" generated ") else {
        return false;
    };
    let digits = tally.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    // ` warning` or ` warnings`, then the end or a parenthesised note
    // (`(run `cargo fix ...`)`, `(1 duplicate)`).
    let after = &tally[digits..];
    let Some(rest) = after
        .strip_prefix(" warnings")
        .or_else(|| after.strip_prefix(" warning"))
    else {
        return false;
    };
    rest.is_empty() || rest.starts_with(" (")
}

/// Resolve the selected profile's binary path at the conventional host layout
/// (`<target dir>/<profile dir>/<bin>`) without building. A lookup only:
/// nothing here checks that the binary found was built with the requested
/// features (a bin whose `required-features` the current selection lacks can
/// still be found from an earlier build), or under the profile's current
/// definition, and a custom profile's existence goes unchecked because
/// Cargo, which validates it, never runs.
///
/// That layout is cargo's only while no build target is configured. Any
/// `CARGO_BUILD_TARGET` (even empty) or cargo-config `build.target` is
/// refused instead of resolved: cargo merges an env value into a configured
/// array, splits it on whitespace, expands `host-tuple` to its own host and
/// names a JSON target's directory after the canonicalized file's stem, so a
/// reimplementation names a file cargo did not write. Omitting `--no-build`
/// takes the path from cargo's own report.
///
/// Which bin is chosen from declared identity before the file is looked at,
/// so a leftover file never settles a choice (see [`resolve_bin_name`]). The
/// path is cargo's layout, not provenance: another package declaring a bin
/// of the same name, or a shared target dir, can have written the file.
pub fn resolve_existing_binary(
    package: Option<&str>,
    profile: &RustProfile,
    project_root: &Path,
) -> Result<PathBuf, DevError> {
    let target_override = cargo_target_dir_override(project_root);
    let env = target_dir_env(target_override.as_deref());
    let launch = crate::rustflags::CargoLaunchConfig::discover(
        project_root,
        crate::rustflags::EffectiveEnv::new(&env),
    )?;
    if let Some(target) = &launch.build_target {
        let detail = match &target.origin {
            crate::rustflags::SourceOrigin::Environment(value) => {
                format!("CARGO_BUILD_TARGET={} is set", value.to_string_lossy())
            }
            crate::rustflags::SourceOrigin::Config(path) => {
                format!("{} sets `build.target`", crate::output::path(path))
            }
        };
        return Err(DevError::Build(format!(
            "{detail}: --no-build looks only at the host layout, and cargo writes a \
             configured target's binary elsewhere. Omit --no-build so cargo reports the path."
        )));
    }
    let metadata = metadata::load(project_root, Query::workspace(), &env, None)?;
    let bin_name = resolve_bin_name(&metadata, package)?;

    let mut path = PathBuf::from(&metadata.target_directory);
    path.push(profile.target_dir());
    path.push(bin_name);

    if !path.is_file() {
        return Err(DevError::Build(format!(
            "binary not found at {} (build first or omit --no-build)",
            crate::output::path(&path)
        )));
    }

    Ok(path)
}

/// The build selection shared by `cargo build` and its launch probe.
fn build_selection(config: &BuildConfig, target: Target<'_>) -> Vec<String> {
    let shape = crate::build_purpose::resolve(crate::build_purpose::Request {
        purpose: crate::build_purpose::Purpose::Build,
        profile: config.profile.clone().into(),
        packages: config
            .package
            .as_ref()
            .map_or_else(Vec::new, |pkg| vec!["-p".into(), pkg.name.clone()]),
        features: crate::build_purpose::Features::values(
            &config.features,
            config.all_features,
            !config.default_features,
        ),
        unification: Vec::new(),
        targets: target.named().map_or_else(Vec::new, |(kind, name)| {
            vec![format!("--{kind}"), name.into()]
        }),
        env: Vec::new(),
        build_root: None,
    });
    shape.args
}

/// The bin `--no-build` means, by the selection the build would make: with
/// `package`, that workspace package's sole bin, else the one named like it
/// ([`crate::executable_artifact::package_bin`]); with none, the one bin
/// among the workspace default members a bare `cargo build` selects. An
/// undecided choice is refused, never settled by metadata order. Choices are
/// over declared bins: a bin whose `required-features` the build would skip
/// still counts (the lookup gap [`resolve_existing_binary`] names).
fn resolve_bin_name(metadata: &CargoMetadata, package: Option<&str>) -> Result<String, DevError> {
    let bin_names = |pkg: &crate::cargo::metadata::CargoPackage| -> Vec<String> {
        let mut names: Vec<String> = pkg
            .targets
            .iter()
            .filter(|target| target.kind.iter().any(|kind| kind == "bin"))
            .map(|target| target.name.clone())
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    };

    if let Some(name) = package {
        let pkg = metadata
            .packages
            .iter()
            .find(|pkg| pkg.name == name)
            .ok_or_else(|| DevError::Build(format!("package `{name}` not found in metadata")))?;
        let names = bin_names(pkg);
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        if let Some(bin) = crate::executable_artifact::package_bin(&refs, name) {
            return Ok(bin.to_owned());
        }
        return Err(DevError::Build(if names.is_empty() {
            format!("package `{name}` declares no bin")
        } else {
            format!(
                "package `{name}` declares {} bins ({}) and none is named like it; \
                 --no-build cannot choose one",
                names.len(),
                names.join(", ")
            )
        }));
    }

    // Cargo before 1.71 reports no default members; guessing all members
    // could launch a member a bare build never selects.
    let Some(defaults) = &metadata.workspace_default_members else {
        return Err(DevError::Build(
            "cargo metadata reports no workspace default members (cargo 1.71 or newer \
             needed), so --no-build cannot tell which package a build selects"
                .into(),
        ));
    };
    let mut ids: Vec<&crate::cargo::metadata::PackageId> = defaults.iter().collect();
    ids.sort_unstable_by_key(ToString::to_string);
    ids.dedup();
    let mut candidates: Vec<(String, String)> = Vec::new();
    for id in ids {
        let pkg = metadata
            .packages
            .iter()
            .find(|pkg| pkg.id == *id)
            .ok_or_else(|| {
                DevError::Build(format!("default member {id} is not in cargo metadata"))
            })?;
        candidates.extend(
            bin_names(pkg)
                .into_iter()
                .map(|bin| (pkg.name.clone(), bin)),
        );
    }
    match candidates.as_slice() {
        [(_, bin)] => Ok(bin.clone()),
        [] => Err(DevError::Build(
            "the workspace default members declare no bin".into(),
        )),
        many => Err(DevError::Build(format!(
            "the workspace default members declare {} bins ({}); --no-build cannot choose one",
            many.len(),
            many.iter()
                .map(|(pkg, bin)| format!("{pkg}/{bin}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Extract compiler diagnostics from `--message-format=json` stdout and print
/// the rendered messages.  With JSON message format, cargo sends the actual
/// error details (file, line, message) as JSON to stdout - stderr only contains
/// the "Compiling…" progress lines and the final summary.
///
/// Warnings go through [`output::warn`] and everything else through
/// [`output::error`]: a failed build's lints are not the failure.
fn dump_compiler_messages(stdout: &[u8]) {
    for (is_warning, rendered) in rendered_diagnostics(stdout) {
        if is_warning {
            output::warn(&rendered);
        } else {
            output::error(&rendered);
        }
    }
}

/// The non-warning rendered diagnostics in cargo's JSON stdout, through
/// [`output::error`] alone, for a caller whose error output may be held back
/// (`output::capture_errors`) and replayed: warnings bypass that hold.
pub(crate) fn dump_compiler_errors(stdout: &[u8]) {
    for (_, rendered) in rendered_diagnostics(stdout).into_iter().filter(|(w, _)| !w) {
        output::error(&rendered);
    }
}

/// The rendered `compiler-message` diagnostics in cargo's JSON stdout, in
/// order, each paired with whether its level is `warning`.
fn rendered_diagnostics(stdout: &[u8]) -> Vec<(bool, String)> {
    let text = String::from_utf8_lossy(stdout);
    let mut out = Vec::new();
    for (line_index, line) in text.lines().enumerate() {
        let line_number = line_index + 1;
        let val = match crate::cargo_json::parse_cargo_json_line(line, line_number) {
            Ok(Some(val)) => val,
            Ok(None) => continue,
            Err(error) => {
                out.push((false, error));
                continue;
            }
        };
        // Not a cargo record, or one of the record kinds that carries no
        // diagnostic (cargo may add new kinds).
        if val.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(message) = val.get("message").and_then(serde_json::Value::as_object) else {
            out.push((
                false,
                format!(
                    "malformed compiler-message on cargo stdout line {line_number}: missing object `message`"
                ),
            ));
            continue;
        };
        let Some(level) = message.get("level").and_then(serde_json::Value::as_str) else {
            out.push((
                false,
                format!(
                    "malformed compiler-message on cargo stdout line {line_number}: missing string `message.level`"
                ),
            ));
            continue;
        };
        let Some(message_text) = message.get("message").and_then(serde_json::Value::as_str) else {
            out.push((
                false,
                format!(
                    "malformed compiler-message on cargo stdout line {line_number}: missing string `message.message`"
                ),
            ));
            continue;
        };
        let rendered = message
            .get("rendered")
            .and_then(serde_json::Value::as_str)
            .filter(|rendered| !rendered.trim().is_empty())
            .map(|rendered| rendered.trim_end().to_owned())
            .unwrap_or_else(|| format!("{level}: {message_text}"));
        out.push((level == "warning", rendered));
    }
    out
}

/// Print captured stderr through the error output channel, minus cargo's
/// progress chatter. This is the only place the cause appears when cargo dies
/// before it emits any JSON diagnostic (a lockfile or rustc-guard refusal, a
/// resolver error, a bad manifest), so it is printed whether or not
/// diagnostics were rendered.
fn dump_build_stderr(stderr: &[u8]) {
    let text = filtered_build_stderr(stderr);
    if !text.is_empty() {
        output::error(&text);
    }
}

/// `stderr` without the `Compiling`/`Fresh`/`Finished` progress lines.
fn filtered_build_stderr(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|l| {
            let first = l.split_whitespace().next();
            !matches!(first, Some("Compiling" | "Fresh" | "Finished"))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned()
}

#[cfg(test)]
mod bin_name_tests {
    #![allow(clippy::unwrap_used)]

    use super::resolve_bin_name;
    use crate::cargo::metadata::CargoMetadata;

    fn metadata(defaults: Option<&[&str]>) -> CargoMetadata {
        let bin = |name: &str| serde_json::json!({ "name": name, "kind": ["bin"] });
        let mut value = serde_json::json!({
            "packages": [
                { "name": "lib", "id": "id-lib", "targets": [{ "name": "lib", "kind": ["lib"] }] },
                { "name": "app", "id": "id-app", "targets": [bin("worker"), bin("app")] },
                { "name": "tools", "id": "id-tools", "targets": [bin("a"), bin("b")] },
                { "name": "one", "id": "id-one", "targets": [bin("solo")] }
            ],
            "workspace_members": ["id-lib", "id-app", "id-tools", "id-one"]
        });
        if let Some(defaults) = defaults {
            value["workspace_default_members"] = serde_json::json!(defaults);
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_package_takes_its_sole_bin_or_the_one_named_like_it_and_refuses_otherwise() {
        let meta = metadata(None);
        assert_eq!(resolve_bin_name(&meta, Some("one")).unwrap(), "solo");
        assert_eq!(resolve_bin_name(&meta, Some("app")).unwrap(), "app");
        let err = resolve_bin_name(&meta, Some("tools"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("none is named like it"), "{err}");
        assert!(resolve_bin_name(&meta, Some("lib")).is_err());
    }

    #[test]
    fn no_package_needs_exactly_one_bin_among_default_members() {
        let one = metadata(Some(&["id-lib", "id-one", "id-one"]));
        assert_eq!(resolve_bin_name(&one, None).unwrap(), "solo");
        let many = metadata(Some(&["id-one", "id-app"]));
        let err = resolve_bin_name(&many, None).unwrap_err().to_string();
        assert!(err.contains("app/worker"), "{err}");
        assert!(resolve_bin_name(&metadata(Some(&["id-lib"])), None).is_err());
        assert!(resolve_bin_name(&metadata(Some(&["id-gone"])), None).is_err());
        // Cargo before 1.71: no default members, so no guess.
        assert!(resolve_bin_name(&metadata(None), None).is_err());
    }
}

#[cfg(test)]
mod profile_tests {
    #![allow(clippy::unwrap_used)]

    use super::{BuildKind, RustProfile};

    #[test]
    fn selection_parses_builtins_first_and_refuses_reserved_names() {
        assert_eq!(RustProfile::parse("dev").unwrap(), RustProfile::Dev);
        assert_eq!(RustProfile::parse("release").unwrap(), RustProfile::Release);
        let corpus = RustProfile::parse("corpus").unwrap();
        assert_eq!((corpus.label(), corpus.target_dir()), ("corpus", "corpus"));
        assert_eq!(RustProfile::Dev.target_dir(), "debug");
        for bad in [
            "debug",
            "test",
            "tmp",
            "unify-package",
            "fixture-x",
            "",
            "a b",
            "cargo:x",
        ] {
            assert!(RustProfile::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn profile_conflicts_warn_once_per_distinct_pair() {
        const CHILD: &str = "BROKKR_PROFILE_CONFLICTS_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            use crate::build_purpose::profile;
            let mut cfg = crate::config::BinConfig {
                profile: Some(RustProfile::parse("corpus").unwrap()),
                ..Default::default()
            };
            for debug in [true, false, true, false] {
                cfg.debug = Some(debug);
                assert_eq!(
                    profile(Some(&cfg), Some(RustProfile::Dev)),
                    RustProfile::Dev
                );
            }
            return;
        }

        use crate::process::spawn::ChildPolicy;
        let output = crate::output::child::command_output(
            ChildPolicy::plain_command(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "build::profile_tests::profile_conflicts_warn_once_per_distinct_pair",
                    "--nocapture",
                ])
                .env(CHILD, "1"),
        )
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = format!(
            "{}{}",
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap()
        );
        for debug in [true, false] {
            let message =
                format!("[bin]: config profile = \"corpus\" overrides config debug = {debug}");
            assert_eq!(text.matches(&message).count(), 1, "{text}");
        }
    }

    #[test]
    fn stored_kinds_round_trip_without_colliding() {
        let java_named = BuildKind::Cargo(RustProfile::parse("java").unwrap());
        for kind in [
            BuildKind::default(),
            BuildKind::Cargo(RustProfile::Dev),
            BuildKind::Cargo(RustProfile::parse("corpus").unwrap()),
            java_named.clone(),
            BuildKind::Java,
            BuildKind::CMake,
        ] {
            assert_eq!(BuildKind::from_db(&kind.to_stored()).unwrap(), kind);
        }
        // A custom profile named `java` is never read back as the baseline.
        assert_eq!(java_named.to_stored(), "cargo:java");
        assert_ne!(BuildKind::from_db("java").unwrap(), java_named);
    }

    #[test]
    fn decoding_stays_strict_for_legacy_values_and_lenient_for_history() {
        for bad in [
            "relesae",
            "debug",
            "cargo:dev",
            "cargo:release",
            "cargo:",
            "cargo:a b",
        ] {
            assert!(BuildKind::from_db(bad).is_err(), "{bad:?}");
        }
        // A name reserved today still decodes from a row written before.
        assert!(BuildKind::from_db("cargo:tmp").is_ok());
    }
}

#[cfg(test)]
mod probe_recipe_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_resolved_profile_reaches_both_legs_of_the_recipe() {
        let root = Path::new("/build");
        for (profile, flags) in [
            (RustProfile::Dev, &[][..]),
            (RustProfile::Release, &["--release"][..]),
            (
                RustProfile::parse("corpus").unwrap(),
                &["--profile", "corpus"][..],
            ),
        ] {
            let config = BuildConfig {
                profile,
                ..BuildConfig::release(Some("app"))
            };
            let recipe = BuildRecipe::new(&config, root, None, config.target().unwrap());
            let selection: Vec<&str> = flags.iter().copied().chain(["-p", "app"]).collect();
            assert_eq!(&recipe.args("build")[2..], selection.as_slice());
            assert_eq!(&recipe.args("run")[3..], selection.as_slice());
        }
    }

    #[test]
    fn fixed_release_build_keeps_the_supplied_package_and_features() {
        let features = ["host-a".to_owned(), "pkg/cli-b,c".to_owned()];
        for (package, features, args) in [
            (None, &[][..], &["--release"][..]),
            (
                Some("app"),
                &features[..],
                &[
                    "--release",
                    "-p",
                    "app",
                    "--features",
                    "host-a",
                    "--features",
                    "pkg/cli-b,c",
                ][..],
            ),
        ] {
            let config = BuildConfig::release_with_features(package, features);
            assert_eq!(config.profile.target_dir(), "release");
            assert_eq!(build_selection(&config, config.target().unwrap()), args);
        }
    }

    #[test]
    fn build_and_probe_share_selection_and_rustflags_inputs() {
        let root = Path::new("/build");
        let config = BuildConfig {
            package: Some(BuildPackage::discovered(
                "workspace-member".into(),
                "path+file:///build/workspace-member#0.1.0".into(),
            )),
            bin: None,
            example: Some("sample".into()),
            features: vec!["extra".into()],
            all_features: false,
            default_features: false,
            profile: RustProfile::Release,
        };
        let injected = RustflagsInjection {
            placement: Injected::Config {
                args: vec![
                    "--config".into(),
                    "build.rustflags=['-Copt-level=1']".into(),
                ],
            },
            target_dir: "/target/rustflags-recipe".into(),
        };
        let target = config.target().unwrap();
        let recipe = BuildRecipe::new(&config, root, Some(&injected), target);
        let build = recipe.args("build");
        let run = recipe.args("run");
        assert_eq!(&build[..2], &["build", "--message-format=json"]);
        assert_eq!(
            &run[..3],
            &["run", "--message-format=json", "--color=never"]
        );
        assert_eq!(build[2..], run[3..]);
        assert_eq!(
            &run[3..5],
            &["--config", "build.rustflags=['-Copt-level=1']"]
        );
        assert_eq!(recipe.root, root);
        assert!(recipe.inline_rustflags);
        for key in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"] {
            assert_eq!(
                recipe
                    .overrides
                    .get(std::ffi::OsStr::new(key))
                    .map(std::ffi::OsString::as_os_str),
                Some(injected.target_dir.as_os_str()),
            );
        }

        let injected = RustflagsInjection {
            placement: Injected::Env {
                key: "RUSTFLAGS".into(),
                value: "-Copt-level=1".into(),
            },
            ..injected
        };
        let recipe = BuildRecipe::new(&config, root, Some(&injected), target);
        assert!(!recipe.inline_rustflags);
        assert!(
            recipe
                .env_pairs()
                .unwrap()
                .contains(&("RUSTFLAGS", "-Copt-level=1"))
        );
    }
}

#[cfg(test)]
mod failure_report_tests {
    use super::{filtered_build_stderr, prebuild_warnings, rendered_diagnostics};

    #[test]
    fn a_successful_prebuild_keeps_script_and_cargo_warnings_only() {
        let stderr = concat!(
            "    Updating crates.io index\n",
            "   Compiling sys v0.1.0\n",
            "warning: sys@0.1.0: system library missing, using bundled\n",
            "warning: `app` (bin \"app\") generated 2 warnings\n",
            "warning: Patch `x v1.0.0` was not used in the crate graph.\n",
            "Running `cargo update` may fix it.\n",
            "    Finished `release` profile [optimized] target(s) in 1.2s\n",
        );
        assert_eq!(
            prebuild_warnings(stderr.as_bytes()),
            "warning: sys@0.1.0: system library missing, using bundled\n\
             warning: Patch `x v1.0.0` was not used in the crate graph.\n\
             Running `cargo update` may fix it."
        );
        assert_eq!(
            prebuild_warnings(b"   Compiling a v0.1.0\n    Finished dev\n"),
            ""
        );
        assert_eq!(
            prebuild_warnings(b"warning: `foo` generated a warning file\n"),
            "warning: `foo` generated a warning file"
        );
        assert_eq!(
            prebuild_warnings(b"    Building [==>  ] 3/9: a\r                  \rwarning: w\n"),
            "warning: w"
        );
        assert_eq!(prebuild_warnings(b"    Building [==>  ] 3/9: a\r\n"), "");
        assert_eq!(
            prebuild_warnings(b"warning: keep\nerror: drop\n"),
            "warning: keep"
        );
        assert_eq!(
            prebuild_warnings(b"warning: `foo` generated 2 warning files\n"),
            "warning: `foo` generated 2 warning files"
        );
        assert_eq!(
            prebuild_warnings(
                b"warning: `a` (lib) generated 1 warning (run `cargo fix --lib -p a` to apply 1 suggestion)\n"
            ),
            ""
        );
    }

    #[test]
    fn stderr_keeps_the_cause_and_drops_progress_lines() {
        let stderr =
            b"   Compiling foo v0.1.0\nerror: failed to parse manifest\n    Finished dev\n";
        assert_eq!(
            filtered_build_stderr(stderr),
            "error: failed to parse manifest"
        );
    }

    #[test]
    fn progress_only_stderr_filters_to_nothing() {
        assert_eq!(filtered_build_stderr(b"   Compiling foo v0.1.0\n"), "");
    }

    #[test]
    fn diagnostics_are_split_by_level() {
        let stdout = concat!(
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"message\":\"w\",\"rendered\":\"warning: w\\n\"}}\n",
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"message\":\"e\",\"rendered\":\"error: e\\n\"}}\n",
            "{\"reason\":\"compiler-artifact\"}\n",
            "not json\n",
        );
        let d = rendered_diagnostics(stdout.as_bytes());
        assert_eq!(
            d,
            vec![
                (true, "warning: w".to_owned()),
                (false, "error: e".to_owned())
            ]
        );
    }
}
