//! A lane's target and environment: the sweep's target resolved against the
//! toolchain cargo uses, the env and `--config` flags every cargo run of the
//! lane takes, the cargo config chain they are read under, and the refusals
//! a target sweep's runner and arguments get. Shared by preparation, the test
//! driver and `brokkr test`.

use std::path::Path;

use super::super::selection::{ForwardedArgs, LaneEntry};
use super::LaneInputs;
use crate::build_purpose::environment::merged_env;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::PlannedSweep;
use crate::rustflags;

/// The env a lane builds and runs under, and the `--config` flags its cargo
/// invocations carry. One observation serves each build boundary. Listing
/// and execution share the observation after the authoritative build.
#[derive(Debug, Clone, Default)]
pub(crate) struct LaneEnv {
    /// `--config` flags carrying `[lints] allow` when the rustflags config
    /// layer is the live one ([`rustflags::plumbing`]), and the sweep's cfg
    /// rustflags when the rustdocflags config layer is
    /// ([`crate::build_purpose::environment::place_sweep_rustdocflags`]).
    pub(crate) config_args: Vec<String>,
    /// What cargo sees: the sweep's env over brokkr's own pairs
    /// ([`crate::build_purpose::environment::sweep_runtime_env`], [`merged_env`]), with a composed rustdocflags
    /// pair replacing its key. Every cargo run of the lane takes this one
    /// value rather than re-merging, so a sweep's own `RUSTDOCFLAGS` cannot
    /// undo the composition.
    pub(crate) env: Vec<(String, String)>,
    /// The cargo config chain as cargo will see it under `env`, discovered
    /// once per lane: the runner refusal, the serial shim decision and every
    /// direct runtime of the lane read this one snapshot, and a malformed or
    /// unreadable config fails the lane here instead of at each consumer.
    pub(crate) launch_config: rustflags::CargoLaunchConfig,
    /// The read `launch_config` came from, for the direct runtime's host
    /// loader path, so it names the compiler the same read selects.
    pub(crate) chain: std::sync::Arc<rustflags::ConfigChain>,
    /// The sweep's `target`, resolved against the toolchain cargo uses.
    pub(crate) target: Option<crate::target_platform::SweepTarget>,
    /// The lint placement for this environment, from the build's own decision.
    pub(crate) allow_placement: Option<TestAllowPlacement>,
    /// What an engine lane's engine runs host binaries under, set once that
    /// lane is assembled (`PreparedLane::from_nextest`). brokkr's own listing
    /// of the lane's policy universe goes through it too.
    pub(crate) host_wrapper: Option<super::super::direct_runtime::HostWrapper>,
}

impl LaneEnv {
    pub(crate) fn refs(&self) -> Vec<(&str, &str)> {
        self.env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    pub(super) fn same_resolved_inputs(&self, other: &Self) -> bool {
        let same_target = match (&self.target, &other.target) {
            (Some(a), Some(b)) => {
                a.triple() == b.triple()
                    && a.facts().cfg() == b.facts().cfg()
                    && a.libdir().as_os_str() == b.libdir().as_os_str()
            }
            (None, None) => true,
            _ => false,
        };
        self.config_args == other.config_args
            && self.env == other.env
            && self.launch_config == other.launch_config
            && same_target
    }
}

/// The lint destination chosen while constructing a lane's Cargo inputs,
/// from the same `lint_allow_plumbing` answer the lane's cargo runs carry.
///
/// A plain record with readable fields: `lane_env` is its only producer and
/// `test_phase` reads it through a borrowed `LaneEnv`. Private fields behind a
/// constructor taking these two values would enforce nothing; the real
/// invariant, that the destination names where the flags in this `LaneEnv`
/// went, holds by building both in one function. `prepare` is a private module,
/// so `pub(crate)` here already reaches no further than `check_cmd`.
#[derive(Debug, Clone)]
pub(crate) struct TestAllowPlacement {
    pub(crate) destination: String,
    pub(crate) may_be_inert: bool,
}

pub(crate) fn lane_env(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    forwarded: &ForwardedArgs,
) -> Result<LaneEnv, DevError> {
    // A lint allow reaches this build through exactly one layer, and which
    // one is per sweep: a sweep carrying `rustflags` exports an env var, so
    // the env is live for it whatever the config chain says. The sweep's own
    // env decides the config chain and the target-table env spellings.
    let sweep_env = merged_env(&sweep.env, &[]);
    let sweep_env_refs: Vec<(&str, &str)> = sweep_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    // One read of the chain for the whole lane plan: the target, both
    // placements and the launch config. The project env added below sets
    // runtime paths and flags, never the cwd or CARGO_HOME the chain is
    // found by, so the sweep's env selects the same files.
    let chain = rustflags::ConfigChain::read(
        inputs.project_root,
        rustflags::EffectiveEnv::new(&sweep_env_refs),
    );
    let target = resolve_sweep_target(console, inputs.project_root, sweep, &chain)?;
    let facts = target
        .as_ref()
        .map(crate::target_platform::SweepTarget::facts);
    let allows = rustflags::lint_allow_plumbing(
        console,
        inputs.project_root,
        !sweep.rustflags.is_empty(),
        facts,
        rustflags::EffectiveEnv::new(&sweep_env_refs),
        inputs.allow_flags,
        Some(&chain),
    )?;
    // Dev unless the sweep pinned a profile: BROKKR_TEST_BIN_DIR must name the
    // directory this sweep's own pre-build wrote into.
    let profile_dir = sweep.cargo_profile().target_subdir();
    // The target root Cargo resolves under this lane's env, or a serial
    // lane's forwarded `--target-dir`, decides the runtime lookup directories.
    let project_env = crate::build_purpose::environment::check_runtime_env(
        console,
        inputs.project_root,
        sweep,
        inputs.project.as_ref(),
        inputs.target_dir,
        profile_dir,
        allows.env_flags,
        forwarded.support_target_dir(sweep),
        &chain,
        rustflags::EffectiveEnv::new(&sweep_env_refs),
    )?;
    let allow_destination = if !allows.env_flags.is_empty() {
        project_env
            .iter()
            .find(|(key, _)| matches!(key.as_str(), "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS"))
            .map(|(key, _)| key.clone())
    } else {
        allows.config_key.map(|key| format!("--config {key}"))
    };
    let allow_placement = allow_destination.map(|destination| TestAllowPlacement {
        destination,
        may_be_inert: !allows.certain,
    });
    let mut env = merged_env(&sweep.env, &project_env);
    let mut config_args = allows.config_args;
    // The sweep's cfg rustflags reach rustdoc too, so every doctest the lane
    // runs - inline, doc-only, a derived carrier - is collected and compiled
    // under the cfg its library was built with. Placed for every invocation
    // of the lane alike: rustdocflags enter no rustc unit's fingerprint, so a
    // pre-build or a lane running no doctests compiles exactly as before.
    crate::build_purpose::environment::place_sweep_rustdocflags(
        console,
        inputs.project_root,
        sweep,
        || Ok(facts.map(std::borrow::Cow::Borrowed)),
        &[],
        &mut env,
        &mut config_args,
        Some(&chain),
    )?;
    // Cargo sees the merged environment; a sweep CARGO_HOME changes the chain.
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let launch_config = rustflags::CargoLaunchConfig::from_files(
        console,
        inputs.project_root,
        rustflags::EffectiveEnv::new(&env_refs),
        facts,
        chain.files()?,
    )?;
    refuse_target_runner(sweep, &launch_config)?;
    Ok(LaneEnv {
        config_args,
        env,
        launch_config,
        chain: std::sync::Arc::new(chain),
        target,
        allow_placement,
        host_wrapper: None,
    })
}

/// The sweep's `target`, resolved through a tested lane's preflight against
/// the toolchain cargo picks under the sweep's own env, or `None` for a host
/// sweep, over the caller's one read of the chain. Test machinery only: the
/// rustdoc phase reads [`sweep_target_facts`]. A host sweep never consults
/// the chain, so a failed read refuses only a sweep with a target.
pub(crate) fn resolve_sweep_target(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    chain: &rustflags::ConfigChain,
) -> Result<Option<crate::target_platform::SweepTarget>, DevError> {
    let Some(triple) = sweep.target() else {
        return Ok(None);
    };
    let env = merged_env(&sweep.env, &[]);
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let effective = rustflags::EffectiveEnv::new(&env_refs);
    crate::target_platform::SweepTarget::resolve(
        console,
        project_root,
        triple,
        effective,
        chain.files()?,
    )
    .map(Some)
    .map_err(|e| sweep_error(&sweep.label, e))
}

/// A sweep probe's failure as a config error naming the sweep; an
/// interruption stays one, so a stop is not reported as a bad config.
pub(super) fn sweep_error(label: &str, error: DevError) -> DevError {
    match error {
        DevError::Interrupted => DevError::Interrupted,
        other => DevError::Config(format!("sweep '{label}': {other}")),
    }
}

/// The sweep triple's cfg facts from the toolchain cargo picks under the
/// sweep's own env, or `None` for a host sweep. Refuses nothing about the
/// toolchain, so a `[[lint_sweep]]` keeps having no target preflight: a
/// missing standard library is rustc's to report in the lane's own build.
pub(crate) fn sweep_target_facts(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
) -> Result<Option<crate::target_platform::TargetFacts>, DevError> {
    with_sweep_toolchain(project_root, sweep, |root, target, env, files| {
        crate::target_platform::TargetFacts::query(console, root, target, env, files)
    })
}

/// Run a triple query against the toolchain the sweep's env selects, its
/// error naming the sweep.
pub(super) fn with_sweep_toolchain<T>(
    project_root: &Path,
    sweep: &PlannedSweep,
    query: impl FnOnce(
        &Path,
        &str,
        rustflags::EffectiveEnv<'_>,
        &[(std::path::PathBuf, toml::Table)],
    ) -> Result<T, DevError>,
) -> Result<Option<T>, DevError> {
    let Some(triple) = sweep.target() else {
        return Ok(None);
    };
    let env = merged_env(&sweep.env, &[]);
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let effective = rustflags::EffectiveEnv::new(&env_refs);
    let files = rustflags::read_config_files_under(project_root, effective)?;
    query(project_root, triple, effective, &files)
        .map(Some)
        .map_err(|e| sweep_error(&sweep.label, e))
}

/// The planning line for a tested lane whose target differs from the compiler
/// host ([`crate::target_platform::differing_host`]), or `None` for a host
/// lane, an agreeing target, or facts that could not be read.
///
/// Said for the attempted lanes only ([`announce_target_hosts`]), and never
/// enforced. brokkr does not check before building whether this
/// machine can execute the lane's binaries: no artifact built ahead of the
/// lane's own proves it (a binfmt_misc handler or the ELF loader can accept
/// or reject individual files of one triple), and refusing on the facts alone
/// would refuse emulated hosts that run such sweeps today. Executing the
/// lane's binaries is what decides, and a failure there names the file and
/// the OS error. Advisory, so it keeps its own read of the config chain at
/// planning rather than the lane's, which is taken later.
pub(super) fn target_host_note(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
) -> Option<String> {
    let triple = sweep.target()?;
    let env = merged_env(&sweep.env, &[]);
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let effective = rustflags::EffectiveEnv::new(&env_refs);
    let files = rustflags::read_config_files_under(project_root, effective).ok()?;
    let host =
        crate::target_platform::differing_host(console, project_root, triple, effective, &files)?;
    Some(format!(
        "sweep '{}': target `{triple}` differs from compiler host `{host}`; its tests run only if \
         this machine executes the binaries built for it, which brokkr does not check before \
         building",
        sweep.label
    ))
}

/// Say [`target_host_note`] for each lane its test selection attempts: an
/// excluded lane, a disabled test phase or a lint lane owes no execution.
/// `check` says it at planning, `brokkr test` once its selection is settled.
pub(crate) fn announce_target_hosts<'a>(
    console: &ConsoleSession,
    project_root: &Path,
    sweeps: &[PlannedSweep],
    entries: impl Iterator<Item = &'a LaneEntry>,
    say: impl Fn(&str),
) {
    for (sweep, entry) in sweeps.iter().zip(entries) {
        if matches!(entry, LaneEntry::Attempt(_))
            && let Some(note) = target_host_note(console, project_root, sweep)
        {
            say(&note);
        }
    }
}

/// A target sweep's binaries are executed by brokkr itself in every lane, so
/// a runner cargo would put them under (qemu for a foreign architecture, say)
/// is refused rather than bypassed. A `cfg(...)` runner table brokkr cannot
/// prove false for the triple counts as applying.
pub(crate) fn refuse_target_runner(
    sweep: &PlannedSweep,
    launch: &rustflags::CargoLaunchConfig,
) -> Result<(), DevError> {
    let Some(runner) = &launch.target_runner else {
        return Ok(());
    };
    let at = match &runner.origin {
        rustflags::SourceOrigin::Environment(_) => format!("`{}` is set", runner.key),
        rustflags::SourceOrigin::Config(path) => {
            format!("{} sets `{}`", crate::output::path(path), runner.key)
        }
    };
    Err(DevError::Config(format!(
        "sweep '{}' targets `{}`, and {at}: brokkr runs a target sweep's binaries itself, so a \
         runner that may apply to them is refused rather than bypassed: emulation through a \
         runner is not supported.",
        sweep.label,
        sweep.target().unwrap_or_default()
    )))
}

/// Forwarded cargo args a target sweep refuses in every lane: each moves the
/// platform, the config, the project or the artifact location the sweep's
/// preflight resolved.
pub(crate) fn refuse_target_sweep_args(
    sweep: &PlannedSweep,
    forwarded: &ForwardedArgs,
) -> Result<(), DevError> {
    let offending = forwarded.platform_overrides();
    if sweep.target().is_none() || offending.is_empty() {
        return Ok(());
    }
    Err(DevError::Config(format!(
        "sweep '{}' has a `target`, and the forwarded {} would change the platform, config, \
         project or artifact location its preflight resolved. Drop it.",
        sweep.label,
        offending.join(" ")
    )))
}
