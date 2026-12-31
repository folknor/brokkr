//! Every build brokkr makes goes through here: it turns a cargo command line
//! into a request ([`request`]), starts `brokkr-cargo`, and reads back what
//! that planned and made. `reference/cargo-front.md` has the front end's side.
//!
//! Builds are kept in `TARGET/.brokkr-build` (`brokkr_build_store`). Each one
//! is an attempt that holds what it made until [`release`], which dispatch
//! calls once the command has run what it built. The config's part, which says
//! what is kept beyond that, comes from [`configure`].

mod configured;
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
use crate::config::DevConfig;
use crate::error::DevError;
use crate::lockfile::{self, LockGuard};
use crate::output::{self, CapturedOutput, ConsoleSession};
use crate::process::spawn::FullEnv;
use crate::shutdown::SigtermGuard;
use configured::ConfiguredBuilds;

pub(crate) use request::{GROUP, RESOLVE_GROUP, RESOLVE_WORKSPACE};

/// Whose build this is, for the records that say how long it is kept.
#[derive(Debug, Clone)]
pub(crate) struct Owner {
    pub(crate) sweep: Sweep,
    /// The package, for a sweep that resolves each one alone.
    pub(crate) part: Option<String>,
}

/// The sweep of a project whose config has none.
const NO_SWEEPS: &str = "[default]";

fn entry_name(name: &str) -> &str {
    if name.is_empty() { NO_SWEEPS } else { name }
}

impl Owner {
    /// A combination nothing in the config names. It is kept until the next one
    /// of the same command.
    pub(crate) fn command(command: &str, name: &str) -> Self {
        Self {
            sweep: Sweep::AdHoc {
                command: command.to_owned(),
                name: name.to_owned(),
            },
            part: None,
        }
    }

    /// The `[[check]]` or `[[lint_sweep]]` entry `name`, or the sweep of a
    /// config without any.
    pub(crate) fn entry(name: &str) -> Self {
        Self {
            sweep: Sweep::Configured(entry_name(name).to_owned()),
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
    pub(crate) captured: CapturedOutput,
    /// `None` if cargo refused the request.
    pub(crate) plan: Option<Plan>,
    pub(crate) outcome: Option<Outcome>,
}

/// What the project's config asks for.
static CONFIGURED: OnceLock<ConfiguredBuilds> = OnceLock::new();
/// The host's limits, read when the first store is opened.
static BUDGET: OnceLock<Budget> = OnceLock::new();
static STORES: Mutex<BTreeMap<PathBuf, &'static Store>> = Mutex::new(BTreeMap::new());
static ATTEMPTS: Mutex<Vec<Attempt<'static>>> = Mutex::new(Vec::new());

/// Take what `config` says about builds, before the command makes any.
pub(crate) fn configure(config: Option<&DevConfig>) -> Result<(), DevError> {
    CONFIGURED.set(ConfiguredBuilds::of(config)?).ok();
    Ok(())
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
    let work = Work {
        checkout: call.cwd.to_owned(),
        sweep: call.owner.sweep.clone(),
        part: call.owner.part.clone(),
        environment: definition(call.env),
    };
    let store = store(console, call.hold, &target, &work, &metadata)?;
    let mut attempt = store.begin(&work, &mut request).map_err(refused)?;
    let captured = output::child::run_front_end(console, &program()?, &attempt.request(), call);
    // Also when it was stopped: what it finished is then kept.
    let settled = attempt.finish();
    let captured = captured?;
    let built = settled.map_err(refused)?;
    hold(attempt);
    let mut built = Built {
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

/// The variables that decide which units a build has: cargo's and rustc's, but
/// not those that say where it goes. Any other can only make cargo build the
/// same unit again.
fn definition(env: &[(&str, &str)]) -> Vec<(String, String)> {
    const PLACEMENT: [&str; 3] = [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_TARGET_TMPDIR",
    ];
    env.iter()
        .filter(|(key, _)| key.starts_with("CARGO_") || key.starts_with("RUST"))
        .filter(|(key, _)| !PLACEMENT.contains(key))
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// Where cargo puts builds for a workspace whose target directory is `target`.
pub(crate) fn cargo_target(target: &Path) -> PathBuf {
    let target = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_owned());
    target.join(brokkr_build_store::CONTAINER).join("target")
}

/// The variables that make the toolchain's cargo build where `artifact`, which
/// the front end built, already is. For the steps cargo still does itself,
/// `run` and `install`: they then find everything fresh.
pub(crate) fn pins_beside(artifact: &Path) -> Result<Vec<(String, String)>, DevError> {
    let dir = artifact
        .ancestors()
        .find(|dir| {
            dir.parent().and_then(Path::file_name)
                == Some(std::ffi::OsStr::new(brokkr_build_store::CONTAINER))
        })
        .ok_or_else(|| {
            DevError::Internal(format!(
                "{} is not in the build store",
                output::path(artifact)
            ))
        })?;
    pins(dir)
}

/// [`pins_beside`] for the builds of a workspace whose target directory is
/// `target`.
pub(crate) fn pins_for(target: &Path) -> Result<Vec<(String, String)>, DevError> {
    pins(&cargo_target(target))
}

fn pins(dir: &Path) -> Result<Vec<(String, String)>, DevError> {
    let dir = crate::utf8_path::path_str(dir)?;
    Ok(
        crate::build_purpose::environment::isolated_dir_env(dir, crate::startup::var_os)
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
    )
}

/// The store in `target`, opened once per command: that settles what killed
/// commands left, drops what the config and workspace no longer have, and
/// makes room for `work`.
fn store(
    console: &ConsoleSession,
    hold: Option<&LockGuard>,
    target: &Path,
    work: &Work,
    metadata: &CargoMetadata,
) -> Result<&'static Store, DevError> {
    let mut stores = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(store) = stores.get(target) {
        return Ok(store);
    }
    let own;
    let hold = match hold {
        Some(hold) => Some(hold),
        None => {
            own = lockfile::live_hold();
            own.as_ref()
        }
    };
    let store = match hold {
        // Unit tests build in stores of their own, which stay off the host's
        // list.
        _ if cfg!(test) => Store::open(target)?,
        Some(hold) => build_store::open(hold, target)?,
        None => {
            return Err(DevError::Internal(
                "a build started without the brokkr lock".into(),
            ));
        }
    };
    if let Some(configured) = CONFIGURED.get() {
        let census = Census {
            builds: configured.list(&WorkspaceMembers::of(metadata)),
            targets: Some(census(metadata)),
        };
        store.reconcile(&work.checkout, &census)?;
        if let Some(hold) = hold.filter(|_| !cfg!(test)) {
            let budget = match BUDGET.get() {
                Some(budget) => *budget,
                None => *BUDGET.get_or_init({
                    let budget = build_store::budget(console)?;
                    move || budget
                }),
            };
            build_store::fit(console, hold, &store, budget, &When::Before(work))?;
        }
    }
    let store: &'static Store = Box::leak(Box::new(store));
    stores.insert(target.to_owned(), store);
    Ok(store)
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
    let attempts = std::mem::take(&mut *ATTEMPTS.lock().unwrap_or_else(PoisonError::into_inner));
    for attempt in attempts {
        if let Err(error) = attempt.release() {
            console.warn(&format!("could not tidy the build store: {error}"));
        }
    }
    let stores = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    let Some((budget, hold)) = BUDGET.get().zip(lockfile::live_hold()) else {
        return;
    };
    // The budget covers every store of the host, whichever one is given.
    if let Some(store) = stores.values().next()
        && let Err(error) = build_store::fit(console, &hold, store, *budget, &When::After)
    {
        console.warn(&error.to_string());
    }
}

#[allow(clippy::needless_pass_by_value, reason = "It is passed to map_err.")]
fn refused(error: brokkr_build_store::Error) -> DevError {
    DevError::Build(error.to_string())
}

/// `brokkr-cargo`, next to this brokkr or on `PATH`. The two are installed
/// together, and the files they exchange say so when they don't match.
fn program() -> Result<PathBuf, DevError> {
    let name = brokkr_build_plan::FRONT_END;
    let beside = crate::build_info::companions::sibling_bin_dir()?.join(name);
    if beside.is_file() {
        return Ok(beside);
    }
    let path = crate::startup::var_os("PATH");
    crate::process::spawn::lookup_executable(name, Path::new("/"), path.as_deref()).map_err(|_| {
        DevError::Refused(format!(
            "{name} is not installed next to brokkr or on PATH, and brokkr builds with it, itself \
             included; run `cargo install --locked --path .` in the cargo-front \
             directory of brokkr's checkout"
        ))
    })
}
