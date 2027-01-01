//! Build entry points and the profile types every config table shares.
//!
//! `cargo_build` returns the executable and the profile cargo resolved, the
//! executable picked by [`crate::executable_artifact`] from the build's own
//! selection. `cargo_build_probed` applies a script bench's
//! `rustflags`: [`RustflagsInjection::place`] puts them through
//! [`crate::rustflags::place`], refuses an uncertain placement, and builds
//! with target and build dir both in a per-recipe
//! `.brokkr-targets/.rustflags-v1-bench-HASH-OWNER` under the checkout's target
//! base, claimed through `crate::isolated_target`. `project_info` reads the shared metadata
//! snapshot ([`crate::cargo::metadata`]). Build and launch probe entry
//! points borrow the command hold for admission and child registration.
//!
//! The profile types:
//!
//! - [`RustProfile`]: dev, release or a validated custom [`ProfileName`]
//! - [`configured_profile`]: the one `profile`-over-`debug` merge every
//!   config table uses

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::cargo::metadata::{self, PackageId, Query};
use crate::cargo::packages::WorkspaceMembers;
use crate::error::DevError;
use crate::executable_artifact::{Packages, Selector, Target};
use crate::lockfile::LockGuard;
use crate::output;

// ---------------------------------------------------------------------------
// Profiles
// ---------------------------------------------------------------------------

/// A custom Cargo profile name (`[profile.<name>]`), syntax-checked by
/// [`Self::select`], which also refuses the names brokkr or Cargo own at the
/// target root ([`crate::target_namespace`]). Whether the profile exists is
/// Cargo's to answer, at build time.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProfileName(String);

impl ProfileName {
    /// A name a build may select.
    pub fn select(name: &str) -> Result<Self, String> {
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid {
            return Err(format!(
                "`{name}` is not a cargo profile name (ASCII letters, digits, `-` and `_` only)"
            ));
        }
        match crate::target_namespace::reserved_reason(name) {
            Some(why) => Err(format!("cargo profile `{name}` cannot be used: {why}")),
            None => Ok(Self(name.to_owned())),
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
    console: &ConsoleSession,
    table: &str,
    profile: Option<&RustProfile>,
    debug: Option<bool>,
) -> Option<RustProfile> {
    if let (Some(profile), Some(debug)) = (profile, debug) {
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
            console.warn(&message);
        }
    }
    profile_choice(profile, debug)
}

/// The precedence [`configured_profile`] applies, without its conflict
/// warning: `profile`, else `debug`. A stack plan resolves through this so
/// resolving it needs no console; the warning stays with `run` and `serve`.
pub fn profile_choice(profile: Option<&RustProfile>, debug: Option<bool>) -> Option<RustProfile> {
    match (profile, debug) {
        (Some(profile), _) => Some(profile.clone()),
        (None, debug) => debug.map(RustProfile::for_debug),
    }
}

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
    /// Cargo's `fresh` for the unit: reused without compiling. `None` when
    /// its record did not say.
    pub fresh: Option<bool>,
    probe_recipe: Option<ProbedRecipe>,
    /// Observed before cargo ran, settled when the executable is snapshotted
    /// ([`Self::snapshot`]).
    ledger: Option<crate::build_ledger::Ledger>,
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

    pub(crate) fn program_sweep(&self) -> Result<brokkr_build_store::Sweep, DevError> {
        let args = build_selection(self, self.target()?);
        let refs: Vec<_> = args.iter().map(String::as_str).collect();
        Ok(crate::front::Owner::program(&refs).sweep)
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

// ---------------------------------------------------------------------------
// Project info
// ---------------------------------------------------------------------------

pub struct ProjectInfo {
    pub target_dir: PathBuf,
    /// Every workspace member, package id -> package name. The ids are in the
    /// form cargo's JSON messages carry as `package_id`: how `check` tells a
    /// workspace diagnostic from a dependency's, and names the package a
    /// diagnostic belongs to.
    pub workspace_members: std::collections::HashMap<String, String>,
    /// The same members, for which of them a package selection builds.
    pub(crate) members: WorkspaceMembers,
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
/// Runs `cargo metadata` in `project_root`.
pub fn project_info(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<ProjectInfo, DevError> {
    let metadata = metadata::load(console, project_root, Query::workspace(), &[], None)?;

    Ok(ProjectInfo {
        target_dir: PathBuf::from(&metadata.target_directory),
        workspace_members: metadata.workspace_member_name_map(),
        members: WorkspaceMembers::of(&metadata),
        workspace_root: PathBuf::from(&metadata.workspace_root),
        member_manifests: metadata.member_manifests(),
    })
}

// ---------------------------------------------------------------------------
// cargo build
// ---------------------------------------------------------------------------

/// Build a crate and return the compiled executable and its build identity.
///
/// Requires the brokkr lock and picks the executable from Cargo's JSON output.
/// With a `ledger` directory, the build is observed for content-verified
/// reuse, settled by [`BuiltArtifact::snapshot`] (`crate::build_ledger`).
pub(crate) fn cargo_build(
    console: &ConsoleSession,
    hold: &LockGuard,
    config: &BuildConfig,
    project_root: &Path,
    ledger: Option<&Path>,
) -> Result<BuiltArtifact, DevError> {
    with_cargo_hold(console, hold, |hold| {
        let target = config.target()?;
        let recipe = BuildRecipe::new(console, config, project_root, None, target)?;
        let selector = recipe.executable_selector(console, config.package.as_ref(), target)?;
        let args = recipe.args("build");
        let ledger = ledger.map(|dir| recipe.open_ledger(dir, &args));
        let (captured, elapsed, _) = recipe.capture(console, &args, None, hold)?;
        finish_build(console, &captured, elapsed, &selector, None, ledger)
    })
}

fn with_cargo_hold<T>(
    console: &ConsoleSession,
    hold: &LockGuard,
    run: impl FnOnce(&LockGuard) -> Result<T, DevError>,
) -> Result<T, DevError> {
    hold.admit_new_work(console)?;
    // A build is minutes of captured cargo whose supervisor polls the shutdown
    // flag. Without a guard in scope a `brokkr kill` takes the default action,
    // killing brokkr and orphaning cargo in its process group. Guards nest, so
    // callers that already hold one are unaffected.
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    let _activity = crate::lockfile::activity::Activity::begin_on(hold, "cargo build");
    run(hold)
}

/// How a script bench's `rustflags` reach one cargo build: injected at the
/// live rustflags layer, never displacing the project's own flags, and built
/// in a target dir of the recipe's own, intermediates included.
#[derive(Debug)]
pub struct RustflagsInjection {
    _cache: std::fs::File,
    pub placement: Injected,
    /// `<base>/.brokkr-targets/.rustflags-v1-bench-<hash>-<owner>`, under the worktree's isolated target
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
    pub fn place(
        console: &ConsoleSession,
        hold: &LockGuard,
        build_root: &Path,
        additions: &[String],
    ) -> Result<Self, DevError> {
        let placement = if additions.is_empty() {
            Injected::None
        } else {
            let placed = crate::rustflags::place(
                console,
                crate::rustflags::FlagKind::Rustc,
                build_root,
                None,
                crate::rustflags::EffectiveEnv::new(&[]),
                additions,
                None,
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
        let base = match crate::worktree::isolated_target_dir(console, build_root)? {
            Some(dir) => dir,
            None => project_info(console, build_root)?.target_dir,
        };
        // Isolate the recipe's resolved additions, including an empty recipe.
        // Cargo fingerprints the compiler and effective flags for each unit
        // inside this cache. The placement probe identifies an injection layer
        // and can succeed with several configured compilation targets.
        let owner = build_root.canonicalize()?;
        let key = crate::target_namespace::rustflags_key(additions);
        let checkout = xxhash_rust::xxh3::xxh3_128(owner.as_os_str().as_encoded_bytes());
        let target_dir = crate::isolated_target::path(
            &base,
            &format!(
                "{}{key}-{checkout:032x}",
                crate::target_namespace::RUSTFLAGS_LEAF
            ),
        );
        // Only an executing bench places a recipe, and it builds there next.
        // Claim stages the cache in its parent before Cargo's own gate runs.
        crate::build_store::sweep_abandoned(console, &base, &hold.lock_metadata()?);
        let cache_parent = base.join(crate::isolated_target::CONTAINER);
        output::with_absolute_paths(|| {
            crate::disk_gate::check_paths(console, &[("bench build cache staging", &cache_parent)])
        })?;
        let cache = crate::isolated_target::claim(console, &target_dir, &owner)?;
        Ok(Self {
            _cache: cache,
            placement,
            target_dir,
        })
    }
}

/// Bench recipes own an isolated directory. Program overrides keep the
/// normal target layout, including any worktree pins.
pub(crate) enum ProbedFlags<'a> {
    Bench(Option<&'a RustflagsInjection>),
    Program(Option<(String, String)>),
}

/// Build a target that will be snapshotted and launched with a cargo probe.
pub(crate) fn cargo_build_probed(
    console: &ConsoleSession,
    hold: &LockGuard,
    config: &BuildConfig,
    project_root: &Path,
    flags: ProbedFlags<'_>,
    ledger: Option<&Path>,
) -> Result<BuiltArtifact, DevError> {
    with_cargo_hold(console, hold, |hold| {
        let target = config.target()?;
        let (injection, program_env) = match flags {
            ProbedFlags::Bench(injection) => (injection, None),
            ProbedFlags::Program(env) => (None, env),
        };
        let mut build = BuildRecipe::new(console, config, project_root, injection, target)?;
        if let Some((key, value)) = program_env {
            build.overrides.insert(key.into(), value.into());
        }
        let selector = build.executable_selector(console, config.package.as_ref(), target)?;
        let mut recipe = build.prepare_probe(console, hold)?;
        let args = recipe.build.args("build");
        let ledger = ledger.map(|dir| recipe.build.open_ledger(dir, &args));
        let (captured, elapsed, checksums) =
            recipe
                .build
                .capture(console, &args, Some(&recipe.env), hold)?;
        recipe.checksums = checksums;
        finish_build(console, &captured, elapsed, &selector, Some(recipe), ledger)
    })
}

impl BuiltArtifact {
    /// Snapshot the executable into `store` (see
    /// [`crate::runnables::snapshot_executable`]) and settle the build's
    /// ledger against the snapshot's digest: a reuse whose recorded inputs
    /// changed is refused before the snapshot is handed out.
    pub(crate) fn snapshot(
        &mut self,
        console: &ConsoleSession,
        hold: &LockGuard,
        build_root: &Path,
        store: &Path,
    ) -> Result<(PathBuf, String), DevError> {
        let exe = build_root.join(&self.path);
        let (path, digest, generation) =
            crate::runnables::snapshot_executable(console, hold, &exe, store)?;
        if let Some(ledger) = self.ledger.take() {
            let parsed = digest
                .parse::<crate::preflight::FileDigest>()
                .map_err(|e| {
                    DevError::Internal(format!("snapshot digest {digest} does not parse: {e}"))
                })?;
            let verification = ledger.settle(console, &exe, self.fresh, parsed, generation)?;
            console.build_msg(&verification.describe());
        }
        Ok((path, digest))
    }

    pub(crate) fn probe(
        &self,
        console: &ConsoleSession,
        hold: &LockGuard,
        snapshot: &Path,
    ) -> Result<crate::launch::probed::FrozenEnv, DevError> {
        let recipe = self.probe_recipe.as_ref().ok_or_else(|| {
            DevError::Internal("a launch probe needs the recipe of its build".into())
        })?;
        // Callers keep their worktree and stop guard across the build and
        // probe, including the other build when launching a pair.
        with_cargo_hold(console, hold, |hold| {
            let mut args = recipe.build.args("run");
            crate::front::pin_freshness(&mut args, recipe.checksums);
            crate::front::pin_program_resolver(&mut args, &recipe.build.root, &recipe.env)?;
            args.extend(recipe.probe.config_args());
            // Cargo runs the program through the probe, from the build it finds.
            let mut env = recipe.env.clone();
            env.extend(
                crate::front::pins_beside(&recipe.build.root.join(&self.path))?
                    .into_iter()
                    .map(|(key, value)| (key.into(), value.into())),
            );
            let (captured, _, _) = recipe.build.capture(console, &args, Some(&env), hold)?;
            if !captured.success() {
                return Err(build_failure(
                    console,
                    "cargo launch probe failed",
                    &captured,
                ));
            }
            let result = recipe.probe.finish(
                &captured.stdout,
                &recipe.build.root.join(&self.path),
                snapshot,
            );
            if result.is_err() {
                let warnings = prebuild_warnings(&captured.stderr);
                if !warnings.is_empty() {
                    console.warn(&warnings);
                }
            }
            result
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
    checksums: bool,
    build: BuildRecipe,
    env: crate::process::spawn::FullEnv,
    probe: crate::launch::probed::Probe,
}

impl BuildRecipe {
    fn new(
        console: &ConsoleSession,
        config: &BuildConfig,
        root: &Path,
        injection: Option<&RustflagsInjection>,
        target: Target<'_>,
    ) -> Result<Self, DevError> {
        let mut selection = build_selection(config, target);
        let mut overrides = crate::process::spawn::FullEnv::new();
        let mut inline_rustflags = false;
        let worktree_target = if injection.is_none() {
            crate::worktree::isolated_target_dir(console, root)?
        } else {
            None
        };
        let isolated_target = injection
            .map(|injection| injection.target_dir.as_path())
            .or(worktree_target.as_deref());
        if let Some(dir) = isolated_target {
            overrides.extend(
                crate::build_purpose::environment::isolated_dir_env(
                    dir.as_os_str(),
                    crate::startup::var_os,
                )
                .map(|(key, value)| (key.into(), value.to_owned())),
            );
        }
        if let Some(injection) = injection {
            console.detail_or_console(&format!(
                "bench rustflags build target dir -> {}",
                output::path(&injection.target_dir)
            ));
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
        } else if let Some(dir) = worktree_target {
            console.detail_or_console(&format!(
                "isolating worktree build target dir -> {}",
                output::path(&dir)
            ));
        }
        Ok(Self {
            root: root.to_owned(),
            selection,
            overrides,
            inline_rustflags,
        })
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
        console: &ConsoleSession,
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
            let metadata = metadata::load(
                console,
                &self.root,
                Query::workspace(),
                &self.env_pairs()?,
                None,
            )?;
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

    /// The build ledger for this recipe, keyed by its root, its cargo argv
    /// and the overrides brokkr itself sets, so a bench's injected flags get
    /// a ledger of their own. The inherited environment is left out: it
    /// carries per-invocation values, and a baseline bound to the
    /// executable's digest already makes a mismatched recipe unverified
    /// rather than refused.
    fn open_ledger(&self, dir: &Path, args: &[String]) -> crate::build_ledger::Ledger {
        let mut parts = args.to_vec();
        parts.push(format!("{:?}", self.overrides));
        crate::build_ledger::Ledger::open(dir, &self.root, &parts)
    }

    // A fresh hold sweeps probe records, so preparation belongs inside the
    // build's hold just like the Cargo invocation that will write the record.
    fn prepare_probe(
        self,
        console: &ConsoleSession,
        hold: &LockGuard,
    ) -> Result<ProbedRecipe, DevError> {
        use crate::output::SpawnProfile;
        use crate::process::spawn::{self, ChildPolicy};

        let args = self.args("build");
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut cmd = ChildPolicy::plain_command("cargo");
        cmd.args(&refs)
            .current_dir(&self.root)
            .envs(&self.overrides);
        let admission = crate::cargo_env::apply(
            console,
            &mut cmd,
            SpawnProfile::Cargo { phase: None },
            &refs,
            Some(&self.root),
            &self.env_pairs()?,
        )?;
        let env = spawn::freeze_env(cmd, admission);
        let probe = crate::launch::probed::Probe::prepare(
            console,
            hold,
            &self.root,
            &env,
            self.inline_rustflags,
        )?;
        Ok(ProbedRecipe {
            checksums: false,
            build: self,
            env,
            probe,
        })
    }

    fn capture(
        &self,
        console: &ConsoleSession,
        args: &[String],
        full_env: Option<&crate::process::spawn::FullEnv>,
        hold: &LockGuard,
    ) -> Result<(output::CapturedOutput, std::time::Duration, bool), DevError> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        console.build_msg(&format!("cargo {}", refs.join(" ")));
        let start = Instant::now();
        let env = self.env_pairs()?;
        let mut checksums = false;
        let captured = if crate::front::is_build(&refs) {
            let owner = crate::front::Owner::program(&refs);
            let built = crate::front::run(
                console,
                &crate::front::Call {
                    prepared: full_env,
                    hold: Some(hold),
                    ..crate::front::Call::new(&refs, &self.root, &env, owner)
                },
            )?;
            checksums = built.checksums;
            built.captured
        } else if let Some(env) = full_env {
            crate::disk_gate::check_cargo(console, &self.root, &refs, env)?;
            let isolation = crate::shutdown::ChildIsolation::Inherit;
            let cmd = crate::process::spawn::ChildPolicy::full_env(
                "cargo",
                &refs,
                Some(&self.root),
                env,
                isolation,
            );
            output::child::run_captured_full_env(
                console,
                cmd,
                Some(hold),
                isolation,
                output::child::ChildOptions::CARGO,
            )?
        } else {
            output::child::run_cargo_locked(console, &refs, &self.root, &env, hold)?
        };
        Ok((captured, start.elapsed(), checksums))
    }
}

fn finish_build(
    console: &ConsoleSession,
    captured: &output::CapturedOutput,
    elapsed: std::time::Duration,
    selector: &Selector<'_>,
    probe_recipe: Option<ProbedRecipe>,
    ledger: Option<crate::build_ledger::Ledger>,
) -> Result<BuiltArtifact, DevError> {
    if !captured.success() {
        return Err(build_failure(console, "cargo build failed", captured));
    }
    // Keep the generic success path quiet. Explicit warning replay for
    // install and the run prebuild belongs to cargo_captured's caller policy.
    let executable = crate::executable_artifact::find(&captured.stdout, selector)?;
    let built = BuiltArtifact {
        path: executable.path,
        target: executable.target,
        unit_features: executable.features,
        fresh: executable.fresh,
        probe_recipe,
        ledger,
    };
    console.build_msg(&format!(
        "done in {} -> {} ({})",
        output::format_duration(elapsed),
        crate::output::path(&built.path),
        match built.fresh {
            Some(true) => "cargo reused it",
            Some(false) => "compiled",
            None => "cargo did not say whether it compiled",
        },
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
    /// An evaluated environment, and what brokkr changed in it.
    Prepared(
        &'a crate::process::spawn::CargoInputs,
        &'a [(String, String)],
    ),
}

/// `cargo` with `args` (built `--color=never --message-format=json`) in
/// `project_root`, its output captured: `run`'s prebuild and `install`.
///
/// On failure the diagnostic retains Cargo's compiler errors and stderr
/// under the headline `failure`. On success build-script `cargo::warning` lines and
/// cargo's own warnings are printed, and compiler warnings as `compiler`
/// says. Returns cargo's captured JSON stdout, which `install` reads for the
/// bins Cargo built. A front end build also returns the Cargo directory
/// for the launch or install that follows.
pub(crate) fn cargo_captured(
    console: &ConsoleSession,
    hold: &LockGuard,
    args: &[String],
    env: CargoCaptureEnv<'_>,
    project_root: &Path,
    failure: &str,
    compiler: CompilerWarnings,
) -> Result<(Vec<u8>, Option<Prebuild>), DevError> {
    use crate::process::spawn::ChildPolicy;
    use crate::shutdown::ChildIsolation;

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    console.build_msg(&format!("cargo {}", arg_refs.join(" ")));
    with_cargo_hold(console, hold, |hold| {
        let start = Instant::now();
        let isolation = ChildIsolation::Inherit;
        let mut cargo_dir = None;
        let captured = match env {
            _ if crate::front::is_build(&arg_refs) => {
                let (pairs, prepared) = match env {
                    CargoCaptureEnv::Evaluate(env) => (env, None),
                    CargoCaptureEnv::Prepared(inputs, changes) => (changes, Some(inputs.env())),
                };
                let env_refs: Vec<(&str, &str)> = pairs
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let owner = crate::front::Owner::program(&arg_refs);
                let built = crate::front::run(
                    console,
                    &crate::front::Call {
                        prepared,
                        hold: Some(hold),
                        ..crate::front::Call::new(&arg_refs, project_root, &env_refs, owner)
                    },
                )?;
                cargo_dir = Some(Prebuild {
                    checksums: built.checksums,
                    dir: built.cargo_dir,
                });
                built.captured
            }
            CargoCaptureEnv::Evaluate(env) => {
                let env_refs: Vec<(&str, &str)> =
                    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                output::child::run_cargo_locked(console, &arg_refs, project_root, &env_refs, hold)?
            }
            CargoCaptureEnv::Prepared(inputs, _) => {
                crate::disk_gate::check_cargo(console, project_root, &arg_refs, inputs.env())?;
                let cmd = ChildPolicy::full_env(
                    "cargo",
                    &arg_refs,
                    Some(project_root),
                    inputs.env(),
                    isolation,
                );
                output::child::run_captured_full_env(
                    console,
                    cmd,
                    Some(hold),
                    isolation,
                    output::child::ChildOptions::CARGO,
                )?
            }
        };
        if !captured.success() {
            return Err(build_failure(console, failure, &captured));
        }
        if compiler == CompilerWarnings::Print {
            dump_compiler_messages(console, &captured.stdout);
        }
        let warnings = prebuild_warnings(&captured.stderr);
        if !warnings.is_empty() {
            console.warn(&warnings);
        }
        console.build_msg(&format!(
            "done in {}",
            output::format_duration(start.elapsed())
        ));
        Ok((captured.stdout, cargo_dir))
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

/// The candidate status verb in cargo's 12-column field. The alignment
/// keeps diagnostic prose starting with the same word in the report.
fn aligned_status(line: &str) -> Option<&str> {
    let (head, rest) = line.split_at_checked(12)?;
    rest.strip_prefix(' ')?;
    Some(head.trim_start())
}

/// Whether `line` is one of cargo's status lines: a known verb right-aligned
/// in the 12-column field, then a space.
pub(crate) fn is_progress_line(line: &str) -> bool {
    matches!(
        aligned_status(line),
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
        resolve: Vec::new(),
        targets: target.named().map_or_else(Vec::new, |(kind, name)| {
            vec![format!("--{kind}"), name.into()]
        }),
        env: Vec::new(),
    });
    shape.args
}

/// Extract compiler diagnostics from `--message-format=json` stdout and print
/// the rendered messages.  With JSON message format, cargo sends the actual
/// error details (file, line, message) as JSON to stdout - stderr only contains
/// the "Compiling..." progress lines and the final summary.
///
/// Warnings go through [`crate::output::ConsoleSession::warn`]. Keep rustc's original rendered text
/// for every other level on the error channel, which participates in held
/// failure replay. This includes top-level notes that explain an error.
fn dump_compiler_messages(console: &ConsoleSession, stdout: &[u8]) {
    for (is_warning, rendered) in rendered_diagnostics(stdout) {
        if is_warning {
            console.warn(&rendered);
        } else {
            console.error(&rendered);
        }
    }
}

/// The non-warning rendered diagnostics in Cargo's JSON stdout, followed by
/// hints about stale incremental state. Callers add these to their reports.
pub(crate) fn compiler_errors(
    console: &ConsoleSession,
    stdout: &[u8],
) -> impl Iterator<Item = String> + use<> {
    rendered_diagnostics(stdout)
        .into_iter()
        .filter_map(|(warning, rendered)| (!warning).then_some(rendered))
        .chain(
            stale_cache_hints(console, stdout)
                .into_iter()
                .map(|hint| hint.trim_start().to_owned()),
        )
}

/// The stale-incremental hints of the link failures in cargo's JSON stdout,
/// in order and once each.
pub(crate) fn stale_cache_hints(console: &ConsoleSession, stdout: &[u8]) -> Vec<String> {
    let mut hints: Vec<String> = Vec::new();
    for diagnostic in
        crate::cargo_json::parse_cargo_diagnostics(console, &String::from_utf8_lossy(stdout))
    {
        if let Some(hint) = diagnostic.stale_hint
            && !hints.contains(&hint)
        {
            hints.push(hint);
        }
    }
    hints
}

/// The rendered `compiler-message` diagnostics in cargo's JSON stdout, in
/// order, each paired with whether its level is `warning`.
fn rendered_diagnostics(stdout: &[u8]) -> Vec<(bool, String)> {
    use crate::cargo_json::{CargoEvent, CompilerMessage, cargo_lines};

    let text = String::from_utf8_lossy(stdout);
    let mut out = Vec::new();
    for line in cargo_lines(&text) {
        let record = match line.event {
            CargoEvent::CompilerMessage(record) => record,
            CargoEvent::Malformed(error) => {
                out.push((false, error));
                continue;
            }
            _ => continue,
        };
        let message = match CompilerMessage::parse(&record) {
            Ok(message) => message,
            Err(reason) => {
                out.push((
                    false,
                    format!(
                        "malformed compiler-message on cargo stdout line {}: {reason}",
                        line.number
                    ),
                ));
                continue;
            }
        };
        let rendered = message
            .rendered
            .filter(|rendered| !rendered.trim().is_empty())
            .map(|rendered| rendered.trim_end().to_owned())
            .unwrap_or_else(|| format!("{}: {}", message.level, message.text));
        out.push((message.level == "warning", rendered));
    }
    out
}

/// Submit the build report and keep the evidence with the returned error.
/// Cargo can refuse before it emits compiler records, so its filtered stderr
/// belongs in the report too.
fn build_failure(
    console: &ConsoleSession,
    headline: &str,
    captured: &output::CapturedOutput,
) -> DevError {
    let mut lines = vec![headline.to_owned()];
    for (warning, rendered) in rendered_diagnostics(&captured.stdout) {
        if warning {
            console.warn(&rendered);
        } else {
            lines.push(rendered);
        }
    }
    let stderr = filtered_build_stderr(&captured.stderr);
    if !stderr.is_empty() {
        lines.push(stderr);
    }
    DevError::ReportedDiagnostic(console.report_errors(lines))
}

/// `stderr` without aligned `Compiling`, `Fresh` and `Finished` lines.
fn filtered_build_stderr(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| {
            !matches!(
                aligned_status(line),
                Some("Compiling" | "Fresh" | "Finished")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned()
}

#[cfg(test)]
mod profile_tests {
    #![allow(clippy::unwrap_used)]

    use super::RustProfile;

    #[test]
    fn selection_parses_builtins_first_and_refuses_reserved_names() {
        assert_eq!(RustProfile::parse("dev").unwrap(), RustProfile::Dev);
        assert_eq!(RustProfile::parse("release").unwrap(), RustProfile::Release);
        let corpus = RustProfile::parse("corpus").unwrap();
        assert_eq!(corpus.label(), "corpus");
        // Isolated caches moved under `.brokkr-targets`, so their old flat
        // names are ordinary profiles now.
        assert!(RustProfile::parse("unify-package").is_ok());
        for bad in [
            "debug",
            "test",
            "tmp",
            "brokkr-worktrees",
            "",
            "a b",
            "cargo:x",
        ] {
            assert!(RustProfile::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn profile_conflicts_warn_once_per_distinct_pair() {
        let console = &crate::output::ConsoleSession::new();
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
                    profile(console, Some(&cfg), Some(RustProfile::Dev)),
                    RustProfile::Dev
                );
            }
            return;
        }

        use crate::process::spawn::ChildPolicy;
        let output = crate::output::child::command_output(
            console,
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
}

#[cfg(test)]
mod probe_recipe_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_resolved_profile_reaches_both_legs_of_the_recipe() {
        let console = &crate::output::ConsoleSession::new();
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
            let recipe =
                BuildRecipe::new(console, &config, root, None, config.target().unwrap()).unwrap();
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
            let config = BuildConfig {
                features: features.to_vec(),
                ..BuildConfig::release(package)
            };
            assert_eq!(build_selection(&config, config.target().unwrap()), args);
        }
    }

    #[test]
    fn build_and_probe_share_selection_and_rustflags_inputs() {
        let console = &crate::output::ConsoleSession::new();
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
            _cache: std::fs::File::open(".").unwrap(),
            placement: Injected::Config {
                args: vec![
                    "--config".into(),
                    "build.rustflags=['-Copt-level=1']".into(),
                ],
            },
            target_dir: "/target/rustflags-recipe".into(),
        };
        let target = config.target().unwrap();
        let recipe = BuildRecipe::new(console, &config, root, Some(&injected), target).unwrap();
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
        let recipe = BuildRecipe::new(console, &config, root, Some(&injected), target).unwrap();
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

pub(crate) struct Prebuild {
    pub(crate) dir: PathBuf,
    pub(crate) checksums: bool,
}
