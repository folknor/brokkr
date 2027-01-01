//! Every build brokkr makes goes through here: it turns a cargo command line
//! into a request ([`request`]), starts `brokkr-cargo`, and reads back what
//! that planned and made. `reference/cargo-front.md` has the front end's side.
//!
//! Builds are kept in `TARGET/.brokkr-build` (`brokkr_build_store`). Each one
//! is an attempt that holds what it made until [`release`], which dispatch
//! calls once the command has run what it built. The config's part, which says
//! what is kept beyond that, comes from [`configure`].

mod configured;
#[cfg(not(test))]
mod inspect;
#[cfg(not(test))]
pub(crate) use inspect::Inspection;
mod request;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use brokkr_build_plan::{Action, Operation, Outcome, Plan, Request, TargetKind, Targets, Unit};
use brokkr_build_store::{Attempt, Budget, Census, CensusTarget, Store, Sweep, Work};

use crate::build_store::{self, When};

use crate::cargo::metadata::{self, CargoMetadata, Query};
use crate::cargo::packages::WorkspaceMembers;
use crate::cargo_env::Phase;
use crate::error::DevError;
use crate::lockfile::{self, LockGuard};
use crate::output::{self, CapturedOutput, ConsoleSession};
use crate::process::spawn::FullEnv;
use crate::project::Detection;
use crate::shutdown::SigtermGuard;
use configured::ConfiguredBuilds;

pub(crate) use request::{GROUP, RESOLVE_GROUP, RESOLVE_WORKSPACE};

/// Whose build this is, for the records that say how long it is kept.
#[derive(Debug, Clone)]
pub(crate) struct Owner {
    pub(crate) sweep: Sweep,
    pub(crate) reason: Option<String>,
    /// The member under alone resolution and any lane-specific build settings.
    pub(crate) part: Option<String>,
}

/// The sweep of a project whose config has none.
const NO_SWEEPS: &str = "[default]";

fn entry_name(name: &str) -> &str {
    if name.is_empty() { NO_SWEEPS } else { name }
}

impl Owner {
    fn work(&self, checkout: &Path) -> Work {
        Work {
            checkout: checkout.to_owned(),
            config: config_directory().to_owned(),
            sweep: self.sweep.clone(),
            part: match (&self.sweep, CONFIGURED.get()) {
                (Sweep::AdHoc { .. }, Some(cfg)) => {
                    cfg.inherited_part(self.part.as_deref(), crate::startup::environment())
                }
                _ => self.part.clone(),
            },
        }
    }

    /// A combination nothing in the config names. Each part and package
    /// keeps its latest build for this command and sweep until it expires.
    pub(crate) fn command(command: &str, name: &str) -> Self {
        Self {
            sweep: Sweep::AdHoc {
                command: command.to_owned(),
                name: name.to_owned(),
            },
            reason: None,
            part: None,
        }
    }

    /// The `[[check]]` or `[[lint_sweep]]` entry `name`, or the sweep of a
    /// config without any.
    pub(crate) fn entry(name: &str) -> Self {
        Self {
            sweep: Sweep::Configured(entry_name(name).to_owned()),
            reason: None,
            part: None,
        }
    }

    /// The program a build of cargo's `args` makes. Each program and profile
    /// keeps its latest build, so starting another doesn't discard it, and
    /// other features replace it.
    pub(crate) fn program(args: &[&str]) -> Self {
        const NAMING: [&str; 6] = [
            "-p",
            "--bin",
            "--example",
            "--profile",
            "--target",
            "--manifest-path",
        ];
        let mut name = vec!["program"];
        let mut args = args.iter().copied().take_while(|arg| *arg != "--");
        while let Some(arg) = args.next() {
            if NAMING.contains(&arg) {
                name.push(arg);
                name.extend(args.next());
            } else if arg == "--release" {
                name.push(arg);
            }
        }
        Self::command(&name.join(" "), "")
    }
}

/// One build, described in cargo's flags.
pub(crate) struct Call<'a> {
    pub(crate) args: &'a [&'a str],
    pub(crate) cwd: &'a Path,
    /// On top of brokkr's own environment.
    pub(crate) env: &'a [(&'a str, &'a str)],
    pub(crate) unset: &'a [&'a str],
    /// The whole environment, for a caller that has evaluated `[cargo_env]`
    /// itself. `env` is then what brokkr changed in it.
    pub(crate) prepared: Option<&'a FullEnv>,
    /// The hold to register the child with, where a caller has one.
    pub(crate) hold: Option<&'a LockGuard>,
    pub(crate) phase: Option<Phase>,
    /// Stop the build when it has printed nothing for this long. It then runs
    /// in a process group of its own, which needs the guard. Not together with
    /// `prepared`.
    pub(crate) idle: Option<(Duration, &'a SigtermGuard)>,
    pub(crate) owner: Owner,
}

impl<'a> Call<'a> {
    pub(crate) fn new(
        args: &'a [&'a str],
        cwd: &'a Path,
        env: &'a [(&'a str, &'a str)],
        owner: Owner,
    ) -> Self {
        Self {
            args,
            cwd,
            env,
            unset: &[],
            prepared: None,
            hold: None,
            phase: None,
            idle: None,
            owner,
        }
    }
}

/// What a build printed, planned and made.
pub(crate) struct Built {
    pub(crate) checksums: bool,
    pub(crate) cargo_dir: PathBuf,
    pub(crate) captured: CapturedOutput,
    /// `None` if cargo refused the request.
    pub(crate) plan: Option<Plan>,
    pub(crate) outcome: Option<Outcome>,
}

/// What the project's config asks for.
struct Configuration {
    directory: String,
    builds: Option<ConfiguredBuilds>,
    root: Option<PathBuf>,
    inherited: Vec<String>,
}

fn config_directory() -> &'static str {
    CONFIGURED.get().map_or("", |cfg| &cfg.directory)
}

static CONFIGURED: OnceLock<Configuration> = OnceLock::new();
/// The host's limits, read on the first compilation.
static BUDGET: OnceLock<Budget> = OnceLock::new();
struct OpenStore {
    store: &'static Store,
    fitted: bool,
    reconciled: BTreeSet<PathBuf>,
}
static ACTIVE: Mutex<Vec<Work>> = Mutex::new(Vec::new());

/// Register the builds before the first compilation. The budget covers all
/// stores, so a peer or fixture in another checkout needs its own path.
pub(crate) fn active(checkout: &Path, sweeps: impl IntoIterator<Item = Sweep>) {
    let mut active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
    active.extend(sweeps.into_iter().map(|sweep| Work {
        checkout: checkout.to_owned(),
        config: config_directory().to_owned(),
        sweep,
        part: None,
    }));
}

static STORES: Mutex<BTreeMap<PathBuf, OpenStore>> = Mutex::new(BTreeMap::new());
static ATTEMPTS: Mutex<Vec<Attempt<'static>>> = Mutex::new(Vec::new());

/// Use the existing connection for advice. Opening and closing a second
/// file descriptor for a raw copy could drop this process's SQLite locks.
pub(crate) fn test_spending(
    target: &Path,
    checkout: &Path,
) -> Result<Option<brokkr_build_store::TestSpending>, DevError> {
    build_store::check_target(target)?;
    if let Ok(path) = target.canonicalize()
        && let Some(opened) = STORES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&path)
    {
        return Ok(Some(opened.store.test_spending(checkout)?));
    }
    Ok(build_store::listing(target)?
        .map(|s| s.test_spending(checkout))
        .transpose()?)
}

/// Take what `config` says about builds, before the command makes any.
pub(crate) fn configure(detection: Option<&Detection>) -> Result<(), DevError> {
    let inherited = crate::startup::environment()
        .keys()
        .filter_map(|key| key.to_str());
    CONFIGURED
        .set(Configuration::new(detection, inherited)?)
        .ok();
    Ok(())
}

impl Configuration {
    fn new<'a>(
        detection: Option<&Detection>,
        keys: impl Iterator<Item = &'a str>,
    ) -> Result<Self, DevError> {
        let directory = detection
            .map(|d| crate::utf8_path::path_str(d.project_root.as_path()))
            .transpose()?
            .unwrap_or_default();
        let inherited = keys
            .filter(|key| {
                build_variable(key)
                    && !detection.is_some_and(|d| {
                        d.config.cargo_env.contains_key(*key)
                            || d.config_sources
                                .user_layer()
                                .is_some_and(|u| u.build_env.contains(*key))
                    })
            })
            .map(str::to_owned)
            .collect();
        Ok(Self {
            directory: directory.to_owned(),
            builds: detection
                .map(|d| ConfiguredBuilds::of(&d.config))
                .transpose()?,
            root: detection.map(|d| d.build_root.as_path().to_owned()),
            inherited,
        })
    }

    fn census(&self, metadata: &CargoMetadata) -> Option<Census> {
        if !governs(self.root.as_deref()?, metadata) {
            return None;
        }
        // A stale install selector belongs to its own phase. With no reliable
        // census, leave this checkout alone.
        Some(Census {
            config: self.directory.clone(),
            builds: self.builds.as_ref()?.census(metadata).ok()?,
            targets: Some(census(metadata)),
        })
    }

    fn inherited_part(
        &self,
        part: Option<&str>,
        env: &BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    ) -> Option<String> {
        let mut hash = xxhash_rust::xxh3::Xxh3::new();
        if self.inherited.is_empty() {
            return part.map(str::to_owned);
        }
        for key in &self.inherited {
            hash.update(key.as_bytes());
            hash.update(&[0]);
            if let Some(value) = env.get(std::ffi::OsStr::new(key)) {
                hash.update(value.as_encoded_bytes());
            }
            hash.update(&[0]);
        }
        Some(format!(
            "{}@env-{:032x}",
            part.unwrap_or_default(),
            hash.digest128()
        ))
    }

    fn inherited_override(&self, lane: &BTreeMap<String, String>) -> Option<String> {
        let key = self.inherited.iter().find(|key| !lane.contains_key(*key))?;
        Some(format!("inherited {key}"))
    }
}

pub(crate) fn one_off(forwarded: bool, lane: &BTreeMap<String, String>) -> Option<String> {
    if forwarded {
        return Some("forwarded cargo build options".into());
    }
    CONFIGURED.get()?.inherited_override(lane)
}

pub(crate) fn member_owner() -> Owner {
    let name = crate::check_cmd::MEMBER_BUILDS;
    if let Some(reason) = one_off(false, &BTreeMap::new()) {
        Owner {
            reason: Some(reason),
            ..Owner::command("check", name)
        }
    } else {
        Owner::entry(name)
    }
}

/// Whether `args` are a build, which has to go through [`run`].
pub(crate) fn is_build(args: &[&str]) -> bool {
    request::is_build(args)
}

/// Compile what `call` describes. A failed build is an answer, not an error.
pub(crate) fn run(console: &ConsoleSession, call: &Call<'_>) -> Result<Built, DevError> {
    start(console, call, Action::Compile)
}

/// Resolve and plan what `call` describes, compiling nothing.
pub(crate) fn plan(console: &ConsoleSession, call: &Call<'_>) -> Result<Built, DevError> {
    start(console, call, Action::Plan)
}

fn announce_one_off(call: &Call<'_>, action: Action, console: &ConsoleSession) {
    if action == Action::Compile
        && let Some(reason) = &call.owner.reason
    {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            console.run_msg(&format!(
                "one-off build due to {reason}, keeping configured builds"
            ));
        });
    }
}

fn start(console: &ConsoleSession, call: &Call<'_>, action: Action) -> Result<Built, DevError> {
    let metadata = metadata::load(console, call.cwd, Query::workspace(), call.env, call.phase)?;
    let members = WorkspaceMembers::of(&metadata);
    let mut request = request::parse(call.args, call.cwd, &members)?;
    request.action = action;
    let target = if request.target_dir.as_os_str().is_empty() {
        PathBuf::from(&metadata.target_directory)
    } else {
        call.cwd.join(&request.target_dir)
    };
    // A forwarded manifest can select another checkout from the same
    // working directory. Keep the caller's target and config scope.
    let manifest = call.cwd.join(&request.manifest_path);
    let dir = manifest
        .parent()
        .filter(|parent| {
            *parent != Path::new(&metadata.workspace_root)
                && !metadata
                    .packages
                    .iter()
                    .any(|p| Path::new(&p.manifest_path) == manifest)
        })
        .unwrap_or(call.cwd);
    let workspace = metadata::load(
        console,
        dir,
        Query {
            locked: request.locked,
            offline: request.offline,
            ..path_query()
        },
        call.env,
        call.phase,
    )?;
    let checkout = Path::new(&workspace.workspace_root);
    let packages = path_packages(&workspace);
    announce_one_off(call, action, console);
    let prepared = output::child::prepare_front_end(console, call)?;
    let checksums = action == Action::Compile && nightly(console, call, prepared.as_deref())?;
    if checksums {
        request.use_checksums();
    }
    let work = call.owner.work(checkout);
    let opening = crate::recording::span("store");
    let store = store(
        console,
        call.hold,
        &target,
        &packages,
        &workspace,
        (action == Action::Compile).then_some(&work),
    )?;
    let mut attempt = store
        .begin(&work, &packages, &mut request)
        .map_err(refused)?;
    drop(opening);
    let timing = crate::recording::Front::start(&attempt.request());
    let captured = output::child::run_front_end(
        console,
        &program()?,
        &attempt.request(),
        call,
        prepared,
        (action == Action::Compile).then_some((store.root(), &request.target_dir)),
    );
    // Also when it was stopped: what it finished is then kept.
    let collect = timing.stop();
    let settled = {
        let _timer = crate::recording::span("store");
        attempt.finish()
    };
    collect(settled.as_ref().ok().and_then(|built| built.plan.as_ref()));
    let captured = captured?;
    let built = settled.map_err(refused)?;
    if captured.ending.exit_code() == Some(2)
        && String::from_utf8_lossy(&captured.stderr).contains("and this program reads")
    {
        return Err(DevError::Refused(format!(
            "{}. Run `brokkr install` in brokkr's checkout, then retry",
            String::from_utf8_lossy(&captured.stderr).trim()
        )));
    }
    if action == Action::Compile {
        hold(attempt);
    } else {
        attempt.release_deferred()?;
    }
    let mut built = Built {
        checksums,
        cargo_dir: request.target_dir.clone(),
        captured,
        plan: built.plan,
        outcome: built.outcome,
    };
    keep_selected(&mut built, &request);
    refuse_empty_selection(call, &request.targets, &built)?;
    Ok(built)
}

/// Leave what was not selected out of the answer. A profile with link-time
/// optimization has the whole domain built, and whoever asked for a part of it
/// would otherwise run every member's tests.
fn keep_selected(built: &mut Built, request: &Request) {
    let Some(plan) = built.plan.as_mut().filter(|plan| plan.widened) else {
        return;
    };
    if request.select.is_empty() {
        return;
    }
    let units: BTreeMap<u64, &Unit> = plan.units.iter().map(|unit| (unit.index, unit)).collect();
    // `select` names packages here, never targets (`request::packages`).
    let selected: BTreeSet<u64> = plan
        .roots
        .iter()
        .filter(|root| {
            units.get(root).is_some_and(|unit| {
                let mut wanted = request.select.iter();
                wanted.any(|select| select.package == unit.package)
            })
        })
        .copied()
        .collect();
    let packages: BTreeSet<&str> = selected
        .iter()
        .filter_map(|root| units.get(root))
        .map(|unit| unit.package_id.as_str())
        .collect();
    if let Some(outcome) = &mut built.outcome {
        for launches in [&mut outcome.programs, &mut outcome.doctests] {
            launches.retain(|launch| selected.contains(&launch.unit));
        }
    }
    // A test needs its package's programs, which are no roots. Asked for by a
    // build, a program is one.
    let tests_only = request.operation != Operation::Build;
    let stdout = String::from_utf8_lossy(&built.captured.stdout);
    let kept: String = stdout
        .split_inclusive('\n')
        .filter(|line| !is_unselected_program(line, &packages, tests_only))
        .collect();
    built.captured.stdout = kept.into_bytes();
    plan.roots.retain(|root| selected.contains(root));
}

/// Whether `line` is cargo's message of an executable outside `packages`: a
/// test, or any program unless `tests_only`.
fn is_unselected_program(line: &str, packages: &BTreeSet<&str>, tests_only: bool) -> bool {
    #[derive(serde::Deserialize)]
    struct Artifact {
        reason: String,
        package_id: String,
        executable: Option<String>,
        profile: Profile,
    }
    #[derive(serde::Deserialize)]
    struct Profile {
        test: bool,
    }
    serde_json::from_str::<Artifact>(line).is_ok_and(|artifact| {
        artifact.reason == "compiler-artifact"
            && artifact.executable.is_some()
            && (artifact.profile.test || !tests_only)
            && !packages.contains(artifact.package_id.as_str())
    })
}

/// Cargo refuses a target name nothing has. The front end judges names against
/// the whole domain, so a selection without the target has to be refused here.
fn refuse_empty_selection(
    call: &Call<'_>,
    targets: &Targets,
    built: &Built,
) -> Result<(), DevError> {
    let nothing = built
        .plan
        .as_ref()
        .is_some_and(|plan| plan.roots.is_empty() && plan.domain_roots > 0);
    if nothing && matches!(targets, Targets::Only { .. }) {
        return Err(DevError::Config(format!(
            "none of the selected packages has the targets in `cargo {}`",
            call.args.join(" ")
        )));
    }
    Ok(())
}

/// Runtime settings such as RUST_LOG never change a unit's identity.
fn build_variable(key: &str) -> bool {
    matches!(
        key,
        "RUSTFLAGS"
            | "RUSTDOCFLAGS"
            | "RUSTC"
            | brokkr_child_env::RUSTDOC_ENV
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "CARGO_ENCODED_RUSTFLAGS"
            | "CARGO_ENCODED_RUSTDOCFLAGS"
            | "CARGO_INCREMENTAL"
    ) || [
        "CARGO_PROFILE_",
        "CARGO_TARGET_",
        "CARGO_BUILD_",
        "CARGO_UNSTABLE_",
        "CARGO_RESOLVER_",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
        && !matches!(
            key,
            "CARGO_TARGET_DIR"
                | "CARGO_BUILD_TARGET_DIR"
                | "CARGO_BUILD_BUILD_DIR"
                | "CARGO_TARGET_TMPDIR"
                | "CARGO_BUILD_JOBS"
        )
        && !(key.starts_with("CARGO_TARGET_") && key.ends_with("_RUNNER"))
}

/// A named test has a second configured build when its default profile
/// differs from check's. Append the profile after the member and lane, in
/// the census and in the build alike.
pub(crate) fn named_test_part(
    part: Option<&str>,
    pin: Option<crate::config::SweepProfile>,
    test: Option<&crate::config::TestConfig>,
) -> Option<String> {
    use crate::build_purpose::{SweepProfiles, SweepPurpose, profile_for_sweep};

    let inputs = SweepProfiles {
        sweep: pin,
        ..Default::default()
    };
    let check = profile_for_sweep(SweepPurpose::Check, inputs);
    let named = profile_for_sweep(
        SweepPurpose::Test,
        SweepProfiles {
            configured: test.map(|t| t.debug),
            ..inputs
        },
    );
    (named != check).then(|| format!("{}@test-{}", part.unwrap_or_default(), named.name()))
}

/// A profile can supply a second build of the same member. The census
/// enumerates the same parts so removing the profile retires its variant.
pub(crate) fn lane_part(part: Option<&str>, env: &BTreeMap<String, String>) -> Option<String> {
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    let mut any = false;
    for (key, value) in env.iter().filter(|(key, _)| build_variable(key)) {
        any = true;
        for field in [key, value] {
            hash.update(field.as_bytes());
            hash.update(&[0]);
        }
    }
    if any {
        Some(format!(
            "{}@{:032x}",
            part.unwrap_or_default(),
            hash.digest128()
        ))
    } else {
        part.map(str::to_owned)
    }
}

/// Include optional and transitive path dependencies, even those excluded
/// from workspace membership. Keep target discovery on the workspace probe,
/// which also applies the worktree pins.
fn path_query() -> Query {
    Query {
        all_features: true,
        ..Query::resolving()
    }
}

fn path_packages(metadata: &CargoMetadata) -> brokkr_build_store::Members {
    let mut packages = brokkr_build_store::Members::new();
    for package in &metadata.packages {
        if package.source.is_none()
            && let Some(parent) = Path::new(&package.manifest_path).parent()
        {
            packages.add(
                &package.name,
                &package.version,
                parent,
                metadata.is_member(&package.id),
            );
        }
    }
    packages
}

/// Reserve the build directory before constructing the sweep environment.
pub(crate) fn cargo_target(
    console: &ConsoleSession,
    checkout: &Path,
    target: &Path,
) -> Result<PathBuf, DevError> {
    let metadata = metadata::load(console, checkout, path_query(), &[], None)?;
    let packages = path_packages(&metadata);
    let root = Path::new(&metadata.workspace_root);
    let store = store(console, None, target, &packages, &metadata, None)?;
    Ok(store.cargo_target(root, &packages)?)
}

/// Ask the compiler chain in the same environment as the front end.
fn nightly(
    console: &ConsoleSession,
    call: &Call<'_>,
    prepared: Option<&std::process::Command>,
) -> Result<bool, DevError> {
    let snapshot;
    let env = if let Some(env) = call.prepared {
        env
    } else {
        let command =
            prepared.ok_or_else(|| DevError::Internal("missing cargo environment".into()))?;
        snapshot = FullEnv::from_snapshot_command(command);
        &snapshot
    };
    let env = crate::rustflags::EffectiveEnv::full(env);
    let files = crate::rustflags::read_config_files_under(call.cwd, env)?;
    let probe = crate::target_platform::CargoProbe::for_files(console, call.cwd, env, &files)?;
    Ok(probe.version(console)?.release.ends_with("-nightly"))
}

/// Plain cargo must use the same fingerprint method as the front end.
pub(crate) fn pin_freshness(args: &mut Vec<String>, checksums: bool) {
    if checksums {
        args.extend([
            format!("-Z{}", brokkr_build_plan::CHECKSUM_FRESHNESS),
            "--config".into(),
            brokkr_build_plan::CONTENT_FINGERPRINT.into(),
        ]);
    }
}

/// The variables that make the toolchain's cargo build where `artifact`, which
/// the front end built, already is. For the steps cargo still does itself,
/// `run` and `install`: they then find everything fresh.
pub(crate) fn pins_beside(artifact: &Path) -> Result<Vec<(String, String)>, DevError> {
    let dir = brokkr_build_store::artifact_target(artifact).ok_or_else(|| {
        DevError::Internal(format!(
            "{} is not in the build store",
            output::path(artifact)
        ))
    })?;
    pins(dir)
}

/// Plain Cargo has no checkout reservations. Give each bootstrap a fresh
/// directory for both final and intermediate output, including on retry.
pub(crate) struct Bootstrap<'a> {
    dir: PathBuf,
    console: &'a ConsoleSession,
}

impl Drop for Bootstrap<'_> {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.dir) {
            self.console.warn(&format!(
                "cannot remove {}: {error}",
                output::path(&self.dir)
            ));
        }
    }
}

pub(crate) fn bootstrap<'a>(
    console: &'a ConsoleSession,
    cwd: &Path,
    env: &mut Vec<(String, String)>,
) -> Result<Bootstrap<'a>, DevError> {
    let state = crate::clean::layout::ProjectState::new(cwd);
    build_store::check_path(state.root())?;
    state.ensure_self_ignored()?;
    let token = brokkr_lock::RunToken::try_mint()?;
    let dir = state.root().join(format!("bootstrap-{}", token.as_str()));
    // Cargo expands braces in build-dir. Only give it the relative suffix.
    let relative = dir
        .strip_prefix(cwd)
        .map_err(|e| DevError::Internal(e.to_string()))?;
    let path = crate::utf8_path::path_string(relative)?;
    std::fs::create_dir(&dir)?;
    env.extend([
        ("CARGO_TARGET_DIR".into(), path.clone()),
        ("CARGO_BUILD_BUILD_DIR".into(), path),
    ]);
    Ok(Bootstrap { dir, console })
}

pub(crate) fn pins(dir: &Path) -> Result<Vec<(String, String)>, DevError> {
    let dir = crate::utf8_path::path_str(dir)?;
    Ok(
        crate::build_purpose::environment::isolated_dir_env(dir, crate::startup::var_os)
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
    )
}

/// Match the front end's program resolution when cargo launches the binary.
/// A command-line override stays out of the program's own environment. Cargo
/// warns about even the default value if the unstable setting is disabled.
pub(crate) fn pin_program_resolver(
    args: &mut Vec<String>,
    cwd: &Path,
    env: &FullEnv,
) -> Result<(), DevError> {
    if env.contains_key(std::ffi::OsStr::new("CARGO_RESOLVER_FEATURE_UNIFICATION"))
        || crate::rustflags::read_config_files_under(
            cwd,
            crate::rustflags::EffectiveEnv::full(env),
        )?
        .iter()
        .any(|(_, table)| {
            table
                .get("resolver")
                .and_then(|r| r.get("feature-unification"))
                .is_some()
        })
    {
        args.extend([
            "--config".into(),
            r#"resolver.feature-unification="selected""#.into(),
        ]);
    }
    Ok(())
}

/// The store in `target`, opened once per command: that settles what killed
/// commands left, drops what the config and workspace no longer have, and
/// makes room for the active sweeps at the first compilation.
fn store(
    console: &ConsoleSession,
    hold: Option<&LockGuard>,
    target: &Path,
    packages: &brokkr_build_store::Members,
    metadata: &CargoMetadata,
    compile: Option<&Work>,
) -> Result<&'static Store, DevError> {
    let checkout = Path::new(&metadata.workspace_root);
    let mut stores = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    let own;
    let hold = match hold {
        Some(hold) => Some(hold),
        None => {
            own = lockfile::live_hold();
            own.as_ref()
        }
    };
    build_store::check_target(target)?;
    build_store::check_path(checkout)?;
    std::fs::create_dir_all(target)?;
    let opened = match stores.entry(target.canonicalize()?) {
        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::btree_map::Entry::Vacant(entry) => {
            let store = match hold {
                // Unit tests build in stores of their own, which stay off the host's
                // list.
                _ if cfg!(test) => {
                    Store::open(target, &std::fs::metadata(env!("CARGO_MANIFEST_DIR"))?)?
                }
                Some(hold) => build_store::open(hold, target)?,
                None => {
                    return Err(DevError::Internal(
                        "a build started without the brokkr lock".into(),
                    ));
                }
            };
            entry.insert(OpenStore {
                store: Box::leak(Box::new(store)),
                fitted: false,
                reconciled: BTreeSet::new(),
            })
        }
    };
    if let Some(cfg) = CONFIGURED.get()
        && !opened.reconciled.contains(checkout)
        && let Some(census) = cfg.census(metadata)
    {
        // Fold any old member owners before applying this config's census
        // or protecting its builds from eviction.
        opened.store.cargo_target(checkout, packages)?;
        opened.store.reconcile(checkout, &census)?;
        opened.reconciled.insert(checkout.to_owned());
    }
    if let Some(work) = compile
        && !opened.fitted
        && CONFIGURED.get().is_some()
        && let Some(hold) = hold.filter(|_| !cfg!(test))
    {
        let budget = match BUDGET.get() {
            Some(budget) => *budget,
            None => *BUDGET.get_or_init({
                let budget = build_store::budget(console)?;
                move || budget
            }),
        };
        let mut protected = ACTIVE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for pending in &mut protected {
            // A fixture may not yet pass preflight. Its phase owns the diagnostic.
            if let Ok(metadata) =
                metadata::load(console, &pending.checkout, Query::workspace(), &[], None)
            {
                pending.checkout = PathBuf::from(&metadata.workspace_root);
            }
        }
        protected.push(work.clone());
        build_store::fit(
            console,
            hold,
            opened.store,
            budget,
            &When::Before(&protected),
        )?;
        opened.fitted = true;
    }
    Ok(opened.store)
}

/// Only the invocation workspace may use the invocation config.
fn governs(root: &Path, metadata: &CargoMetadata) -> bool {
    root == Path::new(&metadata.workspace_root)
        || metadata.packages.iter().any(|p| {
            metadata.is_member(&p.id) && Path::new(&p.manifest_path).parent() == Some(root)
        })
}

/// Every cargo target of the workspace's members.
fn census(metadata: &CargoMetadata) -> BTreeSet<CensusTarget> {
    metadata
        .packages
        .iter()
        .filter(|package| metadata.is_member(&package.id))
        .flat_map(|package| {
            package.targets.iter().map(|target| {
                let kind = match target.kind.first().map(String::as_str) {
                    Some("bin") => TargetKind::Bin,
                    Some("example") => TargetKind::Example,
                    Some("test") => TargetKind::Test,
                    Some("bench") => TargetKind::Bench,
                    Some("custom-build") => TargetKind::BuildScript,
                    // Every crate type a library can have is a kind to cargo.
                    _ => TargetKind::Lib,
                };
                CensusTarget::new(&package.name, kind, &target.name)
            })
        })
        .collect()
}

fn hold(attempt: Attempt<'static>) {
    ATTEMPTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(attempt);
}

/// Let go of everything this command built, move aside what nothing needs any
/// more, and bring the host within its budget. Only once nothing it built
/// runs, and under the lock.
pub(crate) fn release(console: &ConsoleSession) {
    let _timer = crate::recording::span("store");
    let attempts = std::mem::take(&mut *ATTEMPTS.lock().unwrap_or_else(PoisonError::into_inner));
    for attempt in attempts {
        if let Err(error) = attempt.release_deferred() {
            console.warn(&format!("could not tidy the build store: {error}"));
        }
    }
    let stores = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    for opened in stores.values() {
        if let Err(error) = opened.store.collect_if_stale() {
            console.warn(&format!("could not tidy the build store: {error}"));
        }
    }
    let Some((budget, hold)) = BUDGET.get().zip(lockfile::live_hold()) else {
        return;
    };
    // The budget covers every store of the host, whichever one is given.
    if let Some(store) = stores.values().next()
        && let Err(error) = build_store::fit(console, &hold, store.store, *budget, &When::After)
    {
        console.warn(&error.to_string());
    }
}

#[allow(clippy::needless_pass_by_value, reason = "It is passed to map_err.")]
fn refused(error: brokkr_build_store::Error) -> DevError {
    DevError::Build(error.to_string())
}

/// Try both locations for our own generation before accepting a plain
/// front end. The file format check still applies to either.
#[cfg(not(test))]
pub(crate) fn program() -> Result<PathBuf, DevError> {
    let beside = crate::build_info::companions::sibling_bin_dir()?;
    let path = crate::startup::var_os("PATH");
    for name in [brokkr_build_plan::COMPATIBLE, brokkr_build_plan::FRONT_END] {
        let sibling = beside.join(name);
        if sibling.is_file() {
            return Ok(sibling);
        }
        if build_store::test_root().is_none()
            && let Ok(found) =
                crate::process::spawn::lookup_executable(name, Path::new("/"), path.as_deref())
        {
            return Ok(found);
        }
    }
    Err(DevError::Refused(
        "brokkr-cargo is missing beside brokkr and on PATH. Run `brokkr install` in brokkr's checkout".into(),
    ))
}

#[cfg(test)]
pub(crate) fn program() -> Result<PathBuf, DevError> {
    let dir = crate::startup::var_os(brokkr_child_env::TEST_BIN_DIR_ENV)
        .ok_or_else(|| DevError::Refused("missing BROKKR_TEST_BIN_DIR".into()))?;
    let path = Path::new(&dir).join(brokkr_build_plan::FRONT_END);
    if !path.is_absolute() || !path.is_file() {
        return Err(DevError::Refused(format!(
            "missing test front end {}",
            output::path(&path)
        )));
    }
    Ok(path)
}

/// Compare the check graph before planning with the census before settlement.
/// The store ignores diagnostic arguments and documentation visibility.
#[cfg(test)]
pub(crate) fn compare_graph(
    console: &ConsoleSession,
    root: &Path,
    config: &crate::config::DevConfig,
    requests: Vec<(Owner, Vec<String>)>,
    extra_docs: &[(&str, Option<&str>, &[&str])],
) -> Result<(), DevError> {
    let metadata = metadata::load(console, root, Query::workspace(), &[], None)?;
    let members = WorkspaceMembers::of(&metadata);
    let key = |name: &str,
               part: Option<&str>,
               op: &Operation,
               targets: &Targets,
               packages: BTreeSet<String>| {
        let operation = match op {
            Operation::Build => "build",
            Operation::Test => "test",
            Operation::Check => "check",
            Operation::Clippy { .. } => "clippy",
            Operation::Doc { .. } => "doc",
            Operation::Doctest => "doctest",
        };
        format!("{name} {part:?} {operation} {targets:?} {packages:?}")
    };
    let mut graph = BTreeSet::new();
    for (owner, args) in requests {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let request = request::parse(&args, root, &members)?;
        let Sweep::Configured(name) = owner.sweep else {
            return Err(DevError::Internal(format!("unexpected one-off {args:?}")));
        };
        let packages = if request.select.is_empty() {
            match request.domain.members {
                brokkr_build_plan::Members::Workspace => metadata
                    .workspace_members
                    .iter()
                    .map(|id| metadata.name(id).expect("member").to_owned())
                    .collect(),
                brokkr_build_plan::Members::Only(names) => names.into_iter().collect(),
            }
        } else {
            request.select.into_iter().map(|s| s.package).collect()
        };
        graph.insert(key(
            &name,
            owner.part.as_deref(),
            &request.operation,
            &request.targets,
            packages,
        ));
    }
    for &(name, part, packages) in extra_docs {
        assert!(graph.insert(key(
            name,
            part,
            &Operation::Doctest,
            &Targets::Default,
            packages.iter().map(|p| (*p).to_owned()).collect()
        )));
    }
    let mut kept = BTreeSet::new();
    for build in ConfiguredBuilds::of(config)?.census(&metadata)? {
        kept.insert(key(
            &build.sweep,
            build.part.as_deref(),
            &build.operation,
            &build.targets.expect("fixture has specific targets"),
            build.packages.expect("fixture selects packages"),
        ));
    }
    assert_eq!(graph, kept);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_pin_the_toolchain_resolver() -> Result<(), DevError> {
        let root = crate::test_scratch::SCRATCH.dir("front", "program");
        let mut env = FullEnv::new();
        env.insert("CARGO_HOME".into(), root.join("home").into_os_string());
        let mut args = Vec::new();
        pin_program_resolver(&mut args, &root, &env)?;
        assert!(args.is_empty());
        env.insert(
            "CARGO_RESOLVER_FEATURE_UNIFICATION".into(),
            "workspace".into(),
        );
        pin_program_resolver(&mut args, &root, &env)?;
        assert_eq!(
            args,
            ["--config", r#"resolver.feature-unification="selected""#]
        );
        env.remove(std::ffi::OsStr::new("CARGO_RESOLVER_FEATURE_UNIFICATION"));
        std::fs::create_dir_all(root.join(".cargo"))?;
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[resolver]\nfeature-unification = 'workspace'",
        )?;
        let mut from_file = Vec::new();
        pin_program_resolver(&mut from_file, &root, &env)?;
        assert_eq!(args, from_file);
        Ok(())
    }

    #[test]
    fn lane_parts_separate_build_flags_but_ignore_runtime_settings() {
        let part = |key: &str, value: &str| {
            lane_part(Some("pkg"), &[(key.to_owned(), value.to_owned())].into())
        };
        for key in ["RUST_LOG", "RUST_BACKTRACE", "RUST_MIN_STACK"] {
            assert_eq!(part(key, "1").as_deref(), Some("pkg"));
        }
        assert_ne!(
            part("CARGO_PROFILE_DEV_OPT_LEVEL", "1"),
            part("CARGO_PROFILE_DEV_OPT_LEVEL", "2")
        );
    }
}

#[cfg(test)]
mod checkout_tests;
