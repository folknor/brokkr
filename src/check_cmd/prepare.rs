// The `prepare` phase: the whole invocation planned before any test runs.
//
// Two products come out of it, and they are kept apart in code because they are
// different claims.
//
// - The EXECUTION INVENTORY: every enumerable lane (serial, parallel,
//   isolated, nextest - doctests are not enumerable) is prepared up front, its
//   shape built (the same `cargo test --no-run` the lane itself uses), every
//   binary listed under the launch envelope execution will use, its selection
//   and the executions it implies recorded, a content hash of every test
//   executable taken. Prepared for EVERY run, not only certifying ones: the
//   whole invocation up front is what lets a kill in one binary name the
//   tests of the binaries and lanes after it. A lane that cannot be
//   attributed to binaries (cargo-mediated parallelism, a serial lane with no
//   harness shim) is the one thing a non-certifying run keeps that a
//   certifying one refuses; its inventory is reported unavailable, with the
//   reason, and nothing is made up for it.
// - The POLICY UNIVERSE: every test of each required shape, exclusions, filter
//   liveness. Only under `certifies = "complete"`, whose claim it is.
//
// The certifying restrictions (`LaneInputs::certifying`) are therefore a
// separate switch from preparing at all: refusing the unattributable lanes,
// enumerating universes, holding each lane to its plan before it runs.
//
// Preparing up front is also what separates the two claims the audit used to
// mix. Policy coverage is a property of what the profile SELECTS, so it must
// not depend on how far the test phase got: a lane a fail-fast never reached
// still selects its pairs, and its executions surface as unobserved rather
// than its pairs as orphaned. And it is what makes the audit possible after a
// watchdog kill at all - the old audit enumerated after the test phase, which
// the raised shutdown flag forbids.
//
// The lanes then CONSUME the prepared selection rather than re-enumerating.
// Where an up-front preparation failed, the lanes that need a selection to
// execute (parallel, isolated, nextest) prepare their own just before they
// run, through the same code.

// Spliced into check_cmd.rs, so `coverage` and `nextest_lane` read this
// import too.
use std::collections::BTreeMap;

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
    /// ([`sweep_runtime_env`], [`merged_env`]), with a composed rustdocflags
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
    allow_placement: Option<TestAllowPlacement>,
}

impl LaneEnv {
    pub(crate) fn refs(&self) -> Vec<(&str, &str)> {
        self.env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    fn same_resolved_inputs(&self, other: &Self) -> bool {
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
#[derive(Debug, Clone)]
struct TestAllowPlacement {
    destination: String,
    may_be_inert: bool,
}

/// The run-wide inputs a lane needs to be prepared or executed.
pub(crate) struct LaneInputs<'a> {
    pub(crate) project: Option<Project>,
    pub(crate) project_root: &'a Path,
    pub(crate) state_root: &'a Path,
    pub(crate) target_dir: &'a Path,
    pub(crate) allow_flags: &'a [String],
    /// Who owns a diagnostic site, for the warnings a pre-build prints.
    pub(crate) owners: &'a crate::diagnostic::OwnerIndex,
    pub(crate) commands: bool,
    /// Under a complete profile: refuse what cannot be attributed, enumerate
    /// the policy universe, hold each lane to its plan before it runs. Not
    /// what makes a lane prepared - every run prepares its lanes.
    pub(crate) certifying: bool,
    /// The run's `doctests` answer: whether a serial lane's `cargo test`
    /// leaves `--tests` off ([`serial_target_args`]), which its preparation
    /// must build exactly as.
    pub(crate) doctests: bool,
    /// Every explicit target selector a lane of each build shape declares
    /// ([`universe_selectors`]): what that shape's universe enumerates beside
    /// `--tests`.
    pub(crate) universe_selectors: &'a UniverseSelectors,
}

/// The explicit target selectors of each build shape's lanes, unioned.
pub(crate) type UniverseSelectors = BTreeMap<ShapeId, Vec<crate::profile::TargetSelector>>;

/// The union for inputs that enumerate no universe (a lane's run, fixtures).
pub(crate) static NO_UNIVERSE_SELECTORS: UniverseSelectors = UniverseSelectors::new();

/// Union the target selectors every lane of a shape declares. A shape's
/// universe is enumerated once, with `--tests`, which leaves out a target
/// whose manifest sets `test = false` - one an explicit `--lib` / `--test`
/// still selects. Enumerating the union beside `--tests` puts every target any
/// of the shape's lanes runs into the universe, and nothing more: a
/// `test = false` target no lane names stays out, as it always was.
pub(crate) fn universe_selectors(sweeps: &[PlannedSweep]) -> UniverseSelectors {
    let mut out = UniverseSelectors::new();
    for sweep in sweeps.iter().filter(|s| lane_kind(s) != LaneKind::DocOnly) {
        let union = out.entry(shape_id(sweep)).or_default();
        for selector in &sweep.lane_filters().targets {
            if !union.contains(selector) {
                union.push(selector.clone());
            }
        }
    }
    out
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
fn sweep_error(label: &str, error: DevError) -> DevError {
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
fn with_sweep_toolchain<T>(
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
fn target_host_note(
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

/// How a sweep's tests execute.
pub(crate) fn lane_kind(sweep: &PlannedSweep) -> LaneKind {
    match sweep.lane_exec() {
        crate::profile::LaneExec::Serial { .. } => LaneKind::Serial,
        crate::profile::LaneExec::Parallel { .. } => LaneKind::Parallel,
        crate::profile::LaneExec::Isolated => LaneKind::Isolated,
        crate::profile::LaneExec::Nextest { .. } => LaneKind::Nextest,
        crate::profile::LaneExec::DocOnly { .. } => LaneKind::DocOnly,
    }
}

/// One test binary as a lane will run it.
#[derive(Debug, Clone)]
pub(crate) struct PreparedBinary {
    pub(crate) binary: TestBinary,
    pub(crate) unit: BinaryUnit,
    /// Content hash (xxh3-64, hex): the artifact's identity in the plan.
    pub(crate) hash: String,
    /// Why this binary could not be listed, when it could not: it answers no
    /// libtest `--list` (a `harness = false` target, a custom harness), so
    /// the tests it holds cannot be named. Only a lane that is not
    /// certifying keeps such a binary - a serial lane runs it through cargo
    /// regardless - and its tests are outside the inventory, as doctests are.
    pub(crate) unlisted: Option<String>,
    /// The names the lane's filters select in this binary, package-qualified
    /// skips removed, in listing order.
    pub(crate) selected: Vec<String>,
    /// The `#[ignore]`d names among them.
    pub(crate) ignored: BTreeSet<String>,
    /// The `#[bench]` functions the filters admit: outside the claim, but run
    /// once in test mode, so their records are expected.
    pub(crate) benchmarks: Vec<String>,
    /// Every test the binary holds, unfiltered, for a non-certifying run's
    /// filter-liveness judgement ([`existence_listing`]). `None` means no
    /// listing was attempted. A failed listing retains its reason. Either
    /// leaves the lane's filter liveness unknown.
    pub(crate) existence: Option<Result<Existence, ExistenceFailure>>,
}

/// Why one of the two auxiliary listings could not supply liveness evidence.
#[derive(Debug, Clone)]
pub(crate) struct ExistenceFailure {
    pub(crate) flag: &'static str,
    pub(crate) detail: String,
}

/// One binary's unfiltered listing: every test name, and the `#[ignore]`d
/// ones among them - the per-binary slice of what a certifying run's universe
/// holds.
#[derive(Debug, Clone, Default)]
pub(crate) struct Existence {
    pub(crate) all: Vec<String>,
    pub(crate) ignored: BTreeSet<String>,
}

impl PreparedBinary {
    /// The names this lane executes: its selection, less the ignored names
    /// unless the lane lifts `#[ignore]`.
    pub(crate) fn executed(&self, include_ignored: bool) -> impl Iterator<Item = &String> {
        self.selected
            .iter()
            .filter(move |n| include_ignored || !self.ignored.contains(*n))
    }
}

/// One cargo resolution of a lane.
#[derive(Debug, Clone)]
pub(crate) struct PreparedResolution {
    pub(crate) resolution: Option<String>,
    /// The selection the lane's prebuild ran with, built again to verify the
    /// artifacts before the lane executes.
    pub(crate) selection: Vec<String>,
    pub(crate) binaries: Vec<PreparedBinary>,
}

/// Everything a lane needs to execute without enumerating anything.
pub(crate) struct PreparedLane {
    pub(crate) env: LaneEnv,
    /// Whether the lane executes the ignored tests it selects, resolved from
    /// the lane's complete launch argv (`LaneFilters::runs_ignored_with`).
    pub(crate) include_ignored: bool,
    /// Names a package-qualified skip removed, for the lane's report.
    pub(crate) pkg_skipped: usize,
    pub(crate) resolutions: Vec<PreparedResolution>,
    /// Target selectors the binaries were narrowed with after the prebuild.
    pub(crate) target_filters: Vec<CargoTargetSelector>,
    /// The sweep's `exclude_tests`, removed after `target_filters` narrowed:
    /// the re-verification must hold the same binaries out.
    pub(crate) target_exclusions: Vec<crate::profile::TargetName>,
    /// The direct-execution lanes' launch envelope.
    pub(crate) runtime: Option<DirectRuntime>,
    pub(crate) nextest: Option<NextestPrepared>,
    /// Forwarded cargo options for repro lines. Target selectors are replaced
    /// by the binary's selector, and TESTNAME is in the harness argv.
    pub(crate) cargo_extra: Vec<String>,
    /// Forwarded harness arguments, including Cargo's positional test name.
    /// Direct libtest lanes use them for execution as well as listing.
    pub(crate) libtest_extra: Vec<String>,
    /// Test binaries the prebuild produced before any narrowing.
    pub(crate) enumerated: usize,
    /// Prepared in the `prepare` phase: verify the artifacts again before
    /// running, since other lanes have built since.
    pub(crate) verify: bool,
    /// The runtime index's fingerprint ([`BuildRuntimeIndex::fingerprint`])
    /// the launch envelope was built from, on the lanes that execute binaries
    /// directly or through the shim. The lane's re-verification compares a
    /// fresh one, so a launch envelope built from facts that no longer hold
    /// is caught, not used.
    pub(crate) runtime_fingerprint: Option<Vec<String>>,
    /// The executables the lane's `build_packages` pre-builds produced, by
    /// package, target, path and content ([`support_fingerprint`]), hashed
    /// after the lane's own build. A support package outside the test
    /// selection reaches the tests through `BROKKR_TEST_BIN_DIR`, which no test
    /// build's artifact stream names - so [`Self::runtime_fingerprint`] cannot
    /// see it, and without this a support binary another lane rebuilt since
    /// the plan ran unverified.
    pub(crate) support_fingerprint: Vec<String>,
    /// The support executables behind [`Self::support_fingerprint`], as
    /// descriptors: a serial lane hashes them again when its own `cargo test`
    /// build finishes, rather than reusing the plan's strings as evidence.
    pub(crate) support: Vec<SupportArtifact>,
    /// Per cargo resolution, the fingerprint of that resolution's own runtime
    /// index (a serial lane's): each resolution is its own `cargo test`, whose
    /// build stream carries only its own facts.
    pub(crate) resolution_fingerprints: HashMap<Option<String>, Vec<String>>,
    /// The cargo resolutions that must each present a rustdoc stream for this
    /// lane - where it carries doctests - to have completed: a configured
    /// `doc_only` lane's every resolution (cargo refuses `--doc` with no
    /// library), otherwise each resolution whose selection reaches a member
    /// with a doctested target ([`DocFacts::obliges`]).
    pub(crate) doc_required: Vec<Resolution>,
    /// A derived carrier's per-library rustdoc admission, from the same
    /// metadata as [`Self::doc_required`].
    pub(crate) rustdoc_admission: Option<BTreeMap<PathBuf, crate::test_runner::LibraryDoctest>>,
    /// Why this lane has no inventory, when it has none: its streams cannot be
    /// attributed to binaries. See [`Inventory::Unavailable`].
    pub(crate) unavailable: Option<UnavailableReason>,
    /// The executables the lane runs or hands its tests, as the plan saw them
    /// (link-search dylibs are not among them - no artifact stream names one):
    /// test executables, runtime `CARGO_BIN_EXE_*` bins, support bins. Set on
    /// a lane listed from its authoritative build ([`CargoPreparer`]); a direct lane whose
    /// files all still match runs without a cargo invocation.
    pub(crate) snapshot: Option<Snapshot>,
    /// Set when preparing this lane failed outside a certifying claim: what
    /// the attempt printed (held back) and the original error. The lane's
    /// run reports this instead of preparing again - a second preparation
    /// would execute every binary's `--list` a second time.
    pub(crate) prepare_failed: Option<PrepareFailure>,
}

/// A held-back preparation failure, kept so it is reported once, later.
#[derive(Debug, Clone)]
pub(crate) struct PrepareFailure {
    held: Vec<String>,
    error: std::sync::Arc<DevError>,
}

impl PrepareFailure {
    fn report(&self, console: &ConsoleSession) -> DevError {
        if !self.held.is_empty() && matches!(self.error.original(), DevError::ReportedDiagnostic(_))
        {
            // Capture contains the report itself and any earlier diagnostics.
            return DevError::ReportedDiagnostic(console.report_errors(self.held.iter().cloned()));
        }
        for line in &self.held {
            console.error(line);
        }
        DevError::from_shared(&self.error)
    }
}

impl PreparedLane {
    /// The record of a lane whose preparation failed (see
    /// [`Self::prepare_failed`]).
    fn failed(failure: PrepareFailure) -> Self {
        Self {
            prepare_failed: Some(failure),
            ..Self::bare(LaneEnv::default())
        }
    }

    pub(crate) fn bare(env: LaneEnv) -> Self {
        Self {
            env,
            include_ignored: false,
            pkg_skipped: 0,
            resolutions: Vec::new(),
            target_filters: Vec::new(),
            target_exclusions: Vec::new(),
            runtime: None,
            nextest: None,
            cargo_extra: Vec::new(),
            libtest_extra: Vec::new(),
            enumerated: 0,
            verify: false,
            runtime_fingerprint: None,
            support_fingerprint: Vec::new(),
            support: Vec::new(),
            resolution_fingerprints: HashMap::new(),
            doc_required: Vec::new(),
            rustdoc_admission: None,
            unavailable: None,
            snapshot: None,
            prepare_failed: None,
        }
    }

    /// A lane with no inventory, and why.
    fn without_inventory(env: LaneEnv, reason: UnavailableReason) -> Self {
        Self {
            unavailable: Some(reason),
            ..Self::bare(env)
        }
    }

    /// The executable path -> unit index of one resolution: how a harness's
    /// handshake is attributed. A path from another lane or resolution does
    /// not resolve here, which is the point.
    pub(crate) fn units_by_path(&self, resolution: &Option<String>) -> HashMap<String, BinaryUnit> {
        self.resolutions
            .iter()
            .filter(|r| &r.resolution == resolution)
            .flat_map(|r| r.binaries.iter())
            .map(|b| (b.binary.executable.clone(), b.unit.clone()))
            .collect()
    }

    /// The executable path -> planned content hash of one resolution, which
    /// the strict shim checks a harness against at its handshake.
    pub(crate) fn hashes_by_path(&self, resolution: &Option<String>) -> HashMap<String, String> {
        self.resolutions
            .iter()
            .filter(|r| &r.resolution == resolution)
            .flat_map(|r| r.binaries.iter())
            .map(|b| (b.binary.executable.clone(), b.hash.clone()))
            .collect()
    }

    pub(crate) fn artifacts(&self) -> Vec<PlannedArtifact> {
        self.resolutions
            .iter()
            .flat_map(|r| {
                r.binaries.iter().map(|b| {
                    PlannedArtifact::new(
                        r.resolution.as_deref(),
                        b.unit.clone(),
                        b.binary.executable.clone(),
                        b.hash.clone(),
                    )
                })
            })
            .collect()
    }
}

/// A resolution's selection, as the direct-execution lanes spell it: the
/// lane's whole selection for the combined resolution, else the one package
/// REPLACING the sweep's own `-p` list (cargo unions selection flags) - with
/// the profile, the unification pin and the features, which the parallel
/// lane's per-package prebuild used to drop. The features are the request's
/// projection onto that one package. A per-package prebuild carries the
/// sweep's target selectors projected onto its package: cargo refuses a
/// selector naming a target the package lacks, and leaving them all off would
/// build cargo's default set, which omits a target its manifest marks
/// `test = false` - one an explicit `--lib` / `--test` selects. A package with
/// none of the selected targets builds its default set, which the selectors
/// then narrow to nothing. `packages` is the workspace metadata, loaded when
/// a package-mode lane selects targets. The boolean says whether the
/// returned argv carries a target selector, so the caller knows whether
/// `--tests` is needed to build the test harnesses.
fn resolution_selection(
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    packages: Option<&crate::cargo::metadata::CargoMetadata>,
) -> (Vec<String>, bool) {
    let Some(package) = run.resolution.as_deref() else {
        let args = cargo_selection_args(
            sweep,
            run,
            sweep.cargo_profile(),
            CargoSelectionPurpose::TestLane,
        );
        return (args, !sweep.lane_filters().cargo_args().is_empty());
    };
    let mut args = cargo_selection_args(
        sweep,
        run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::Shape,
    );
    let mut selects = false;
    if let Some(pkg) = packages.and_then(|m| m.packages.iter().find(|p| p.name == package)) {
        let selectors = package_selectors(sweep, pkg);
        selects = !selectors.is_empty();
        args.extend(selectors);
    }
    (args, selects)
}

/// The sweep's target selectors one package has, as cargo argv.
fn package_selectors(
    sweep: &PlannedSweep,
    package: &crate::cargo::metadata::CargoPackage,
) -> Vec<String> {
    sweep
        .lane_filters()
        .targets
        .iter()
        .filter(|selector| selector.selects_in(package))
        .flat_map(crate::profile::TargetSelector::cargo_args)
        .collect()
}

/// The libtest argv that selects what a lane runs: its positional filters,
/// its `skip`/`include_ignored` args, and any forwarded ones.
fn lane_filter_args(sweep: &PlannedSweep, libtest_extra: &[String]) -> Vec<String> {
    let filters = sweep.lane_filters();
    let mut args = filters.name_filters();
    args.extend(filters.libtest_args());
    args.extend(libtest_extra.iter().cloned());
    args
}

/// Cargo passes its positional TESTNAME ahead of the arguments after `--`.
fn forwarded_harness_args(forwarded: &ForwardedArgs) -> Vec<String> {
    forwarded
        .positional_test_name()
        .map(str::to_owned)
        .into_iter()
        .chain(forwarded.libtest().iter().cloned())
        .collect()
}

/// Whether a libtest argv executes `#[ignore]`d tests: `--include-ignored`
/// runs every test, `--ignored` runs only the ignored ones. The value of
/// `--skip` is never read as a flag.
/// Whether a lane executes the ignored tests it selects, from its complete
/// launch argv: the sweep's positional filters and libtest args and whatever
/// was forwarded after `--` ([`lane_filter_args`]). Resolved from all of it,
/// because a forwarded `--ignored` changes which tests the lane executes
/// exactly as a profile's `include_ignored` does.
fn lane_runs_ignored(sweep: &PlannedSweep, libtest_extra: &[String]) -> bool {
    sweep
        .lane_filters()
        .runs_ignored_with(libtest_extra.iter().map(String::as_str))
}

/// The argv of a lane's ignored-only listing: its filter args with
/// `--ignored` added and `--include-ignored` taken out. libtest's `--list`
/// includes `#[ignore]`d names whatever the flags, so the ignored subset
/// comes from `--ignored`, which lists only them - and libtest refuses
/// `--ignored` beside `--include-ignored` outright, so a lane that lifts
/// `#[ignore]` would fail this listing, and with it its preparation. An
/// `--ignored` the lane already carries is replaced, not doubled: getopts
/// refuses a repeated flag. A flag-shaped operand such as `--skip --ignored`
/// stays with its option.
fn ignored_listing_args<'a>(filter_args: &[&'a str]) -> Vec<&'a str> {
    test_runner::LibtestArgs::ignored_listing_args(filter_args)
}

/// Whether a lane's binaries get the auxiliary unfiltered listing
/// ([`existence_listing`]) a non-certifying run judges filter liveness on.
///
/// Only where the judgement can be sound: a certifying run judges against its
/// policy universe instead; a sweep with no `skip`/`only` has nothing to judge;
/// and a run with a positional TESTNAME or forwarded libtest args is left
/// unjudged. The verdict is about the configured filters under libtest's
/// default substring rule.
fn wants_existence(certifying: bool, sweep: &PlannedSweep, libtest_extra: &[String]) -> bool {
    !certifying && !sweep.lane_filters().filters.is_empty() && libtest_extra.is_empty()
}

/// One binary's unfiltered listing, the same two listings a certifying
/// universe takes (`--include-ignored --list`, `--ignored --list`). Auxiliary:
/// a failure is held back as evidence for the lane's unknown liveness. The
/// execution inventory stays usable. An interrupt still propagates.
fn existence_listing(
    console: &ConsoleSession,
    binary: &TestBinary,
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
) -> Result<Result<Existence, ExistenceFailure>, DevError> {
    let list = |flag: &'static str| {
        let (listed, mut held) =
            console.capture_errors(|| binary_list(console, binary, &[flag], env_refs, runtime));
        match listed {
            Ok(listing) => return Ok(Ok(listing)),
            Err(DevError::Interrupted) => return Err(DevError::Interrupted),
            _ if crate::shutdown::should_unwind() => return Err(DevError::Interrupted),
            Err(DevError::ReportedDiagnostic(_)) if !held.is_empty() => {}
            Err(error) => held.push(error.to_string()),
        }
        if held.is_empty() {
            held.push("no complete listing returned".into());
        }
        Ok(Err(ExistenceFailure {
            flag,
            detail: held.join("\n"),
        }))
    };
    let all = match list("--include-ignored")? {
        Ok(listing) => listing,
        Err(failure) => return Ok(Err(failure)),
    };
    Ok(list("--ignored")?.map(|ignored| Existence {
        all: all.tests,
        ignored: ignored.tests.into_iter().collect(),
    }))
}

/// List one binary under a lane's filters: its selected names (qualified skips
/// out) and its ignored ones, plus its unfiltered listing when `existence`.
#[allow(clippy::too_many_arguments)]
fn list_binary(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    binary: &TestBinary,
    filter_args: &[String],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
    pkg_skipped: &mut usize,
    existence: bool,
    digests: Digests<'_>,
) -> Result<PreparedBinary, DevError> {
    let args: Vec<&str> = filter_args.iter().map(String::as_str).collect();
    let listed = binary_list(console, binary, &args, env_refs, runtime)?;
    let ignored_args = ignored_listing_args(&args);
    let ignored = binary_list(console, binary, &ignored_args, env_refs, runtime)?;
    let mut selected = Vec::new();
    let filters = sweep.lane_filters();
    for t in listed.tests {
        if filters
            .skips()
            .filter(|skip| skip.package.is_some())
            .any(|skip| skip.matches(&binary.package, &t))
        {
            *pkg_skipped += 1;
            continue;
        }
        selected.push(t);
    }
    let hash = digests.of(&binary.executable, HashSite::Listing)?;
    let existence = if existence {
        Some(existence_listing(console, binary, env_refs, runtime)?)
    } else {
        None
    };
    Ok(PreparedBinary {
        unit: BinaryUnit::of(binary),
        binary: binary.clone(),
        hash,
        unlisted: None,
        selected,
        ignored: ignored.tests.into_iter().collect(),
        benchmarks: listed.benchmarks,
        existence,
    })
}

/// [`list_binary`] for a lane that is not certifying: a binary that cannot be
/// listed is kept, with no tests and the reason, rather than costing the lane
/// its whole inventory. The error `list_binary` would print is held back and
/// becomes the reason; the lane itself runs the binary through cargo as ever.
#[allow(clippy::too_many_arguments)]
fn list_binary_or_unlisted(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    binary: &TestBinary,
    filter_args: &[String],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
    pkg_skipped: &mut usize,
    existence: bool,
    digests: Digests<'_>,
) -> Result<PreparedBinary, DevError> {
    if inputs.certifying {
        // A certifying lane cannot keep an unenumerable binary (its tests
        // would be outside the claim): it lists every binary, a custom harness
        // included, and a listing that is not a libtest one fails the lane.
        return list_binary(
            console,
            sweep,
            binary,
            filter_args,
            env_refs,
            runtime,
            pkg_skipped,
            false,
            digests,
        );
    }
    // The one place preparation executes binaries where nothing listed them
    // before: a serial lane under a partial profile ran them through cargo
    // only. A target whose manifest says `harness = false` is arbitrary code
    // that may ignore `--list` and run its real workload, so here it is never
    // executed to ask - the manifest already answers the question. (Every
    // lane that listed binaries before preparation existed still does.)
    if let Some(why) = custom_harness_reason(binary) {
        return unlisted_binary(binary, why, digests);
    }
    let (listed, held) = console.capture_errors(|| {
        list_binary(
            console,
            sweep,
            binary,
            filter_args,
            env_refs,
            runtime,
            pkg_skipped,
            existence,
            digests,
        )
    });
    match listed {
        Err(DevError::ReportedDiagnostic(report)) => {
            unlisted_binary(binary, report.message().trim_end().to_owned(), digests)
        }
        Err(error) => {
            for line in &held {
                console.error(line);
            }
            Err(error)
        }
        Ok(binary) => Ok(binary),
    }
}

/// Why `binary` is known not to be a libtest harness from its manifest alone,
/// without running it: `harness = false` (src/test_cmd/focused.rs
/// classification), or a manifest that cannot be read to tell - an unknown is
/// not run on the chance that it lists.
fn custom_harness_reason(binary: &TestBinary) -> Option<String> {
    match crate::test_cmd::focused::eligibility(std::slice::from_ref(binary)) {
        Ok(e) if e.excluded.is_empty() => None,
        Ok(_) => Some(
            "its manifest declares `harness = false`, so it is arbitrary code with no libtest listing; \
             it was not run to ask"
                .to_owned(),
        ),
        Err(e) => Some(format!("{e}; it was not run to ask")),
    }
}

/// A binary kept in the inventory with no tests and the reason: its identity
/// (content hash) is still recorded.
fn unlisted_binary(
    binary: &TestBinary,
    why: String,
    digests: Digests<'_>,
) -> Result<PreparedBinary, DevError> {
    let hash = digests.of(&binary.executable, HashSite::Listing)?;
    Ok(PreparedBinary {
        unit: BinaryUnit::of(binary),
        binary: binary.clone(),
        hash,
        unlisted: Some(why),
        selected: Vec::new(),
        ignored: BTreeSet::new(),
        benchmarks: Vec::new(),
        existence: None,
    })
}

/// Prepare one attempted lane: build its shape and list what it selects.
/// `attempt` is the test selection's (the CLI `-p` intersection already
/// applied), `extra_args` the forwarded `-- ...` (empty under a complete
/// profile, which refuses it).
pub(crate) fn prepare_lane(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
) -> Result<PreparedLane, DevError> {
    prepare_lane_from(
        console,
        inputs,
        sweep,
        attempt,
        extra_args,
        None,
        None,
        Digests::READ,
    )
}

/// [`prepare_lane`], listing `prebuilt` when the lane's shape was already
/// built (its authoritative build, [`CargoPreparer`]) instead of building it here, its
/// digests taken from `digests`.
#[allow(
    clippy::too_many_arguments,
    reason = "Prebuilt artifacts and digests come from distinct preparation steps."
)]
fn prepare_lane_from(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    build_env: Option<&LaneEnv>,
    prebuilt: Option<ShapeBuild>,
    digests: Digests<'_>,
) -> Result<PreparedLane, DevError> {
    let forwarded = ForwardedArgs::parse(extra_args);
    let refreshed;
    let env = match build_env {
        Some(env) if prebuilt.is_none() && attempt.support().is_empty() => env,
        prior => {
            refuse_target_sweep_args(sweep, &forwarded)?;
            // A Cargo build can run scripts and wrappers that write config.
            // Keep the post-build read in that case, and when preparing anew
            // after the caller may have rebuilt support binaries.
            refreshed = lane_env(console, inputs, sweep, &forwarded)?;
            if prior.is_some_and(|env| !env.same_resolved_inputs(&refreshed)) {
                console.detail(&format!(
                    "prepare: sweep '{}': resolved Cargo inputs changed after the build. Using refreshed launch inputs.",
                    sweep.label
                ));
            }
            &refreshed
        }
    };
    let kind = if lane_selects_only_doctests(sweep, &forwarded) {
        LaneKind::DocOnly
    } else {
        lane_kind(sweep)
    };
    let mut prepared = match (kind, prebuilt) {
        (LaneKind::Nextest, Some(ShapeBuild::Nextest(built))) => assemble_nextest_lane(
            console,
            inputs,
            sweep,
            built.selection.clone(),
            env,
            &built.as_build(),
            digests,
        )
        .inspect_err(|e| report_certifying_failure(console, inputs, sweep, attempt, e))?,
        (LaneKind::Nextest, _) => {
            prepare_nextest(console, inputs, sweep, attempt, extra_args, env)?
        }
        (LaneKind::DocOnly, _) => {
            if inputs.certifying {
                refuse_unattributable_serial(sweep, env, extra_args)?;
            }
            let mut prepared = PreparedLane::bare(env.clone());
            if sweep.origin.is_derived_carrier() {
                // Derived only where some resolution owes doctests; it owes
                // them exactly there, and declines what a manifest opts out.
                let facts = sweep_doc_facts(console, inputs.project_root, sweep)?;
                prepared.doc_required = facts.obliged_resolutions(attempt);
                prepared.rustdoc_admission = Some(facts.rustdoc_dispositions());
            } else {
                // Cargo refuses `--doc` over a selection with no library, so
                // an explicit doctest-only invocation owes a stream on
                // every resolution.
                prepared.doc_required = attempt
                    .runs()
                    .iter()
                    .map(|run| Resolution::from_option(run.resolution.as_deref()))
                    .collect();
            }
            prepared
        }
        (LaneKind::Parallel | LaneKind::Isolated, prebuilt) => prepare_direct(
            console,
            inputs,
            sweep,
            attempt,
            extra_args,
            env,
            prebuilt.and_then(ShapeBuild::cargo),
            digests,
        )?,
        (LaneKind::Serial, prebuilt) => prepare_serial(
            console,
            inputs,
            sweep,
            attempt,
            extra_args,
            env,
            prebuilt.and_then(ShapeBuild::cargo),
            digests,
        )?,
    };
    prepared.verify = true;
    Ok(prepared)
}

/// A lane shape built and not yet listed: what the prepare phase's build step
/// hands its listing step.
pub(crate) enum ShapeBuild {
    /// The libtest lanes: every resolution's test binaries and the runtime
    /// index their stream carried.
    Cargo(CargoBuilt),
    /// The engine lane: the metadata document and the artifact stream.
    Nextest(Box<NextestBuilt>),
}

impl ShapeBuild {
    fn cargo(self) -> Option<CargoBuilt> {
        match self {
            Self::Cargo(b) => Some(b),
            Self::Nextest(_) => None,
        }
    }

    /// The executables the lane will run or hand its tests, by path: test
    /// executables and the runtime `CARGO_BIN_EXE_*` bins.
    fn tracked_paths(&self) -> Vec<String> {
        match self {
            Self::Cargo(b) => b.tracked_paths(),
            Self::Nextest(b) => {
                let (binaries, index, _) = parse_test_binaries(&b.stdout);
                let mut out: Vec<String> = binaries.into_iter().map(|t| t.executable).collect();
                out.extend(index.bin_exe_paths());
                out
            }
        }
    }
}

/// `(resolution, selection, binaries)` per cargo resolution of a lane.
type BuiltResolutions = Vec<(Option<String>, Vec<String>, Vec<TestBinary>)>;

/// The libtest lanes' build: every resolution, and the merged runtime index.
pub(crate) struct CargoBuilt {
    built: BuiltResolutions,
    index: BuildRuntimeIndex,
    /// Each resolution's own runtime index, before the merge.
    by_resolution: Vec<(Option<String>, BuildRuntimeIndex)>,
}

impl CargoBuilt {
    fn tracked_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .built
            .iter()
            .flat_map(|(_, _, bins)| bins.iter().map(|b| b.executable.clone()))
            .collect();
        out.extend(self.index.bin_exe_paths());
        out
    }
}

/// Build every resolution of a libtest lane. `selection_of` spells one
/// resolution's complete cargo selection, target args included, and the
/// build runs exactly it, so the saved selection is the argv every rebuild
/// uses.
fn build_resolutions(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    attempt: &Attempt,
    env_refs: &[(&str, &str)],
    selection_of: &dyn Fn(&ResolutionRun) -> Vec<String>,
) -> Result<CargoBuilt, DevError> {
    let mut built: BuiltResolutions = Vec::new();
    let mut index = BuildRuntimeIndex::default();
    let mut by_resolution = Vec::new();
    // Under package mode one prebuild PER PACKAGE, never a batched multi-`-p`:
    // the batched graph is observably not the N independent resolutions the
    // mode exists for, so it would enumerate binaries no run uses.
    for run in attempt.runs() {
        let selection = selection_of(run);
        let (binaries, idx) = test_binaries_as_selected(
            console,
            inputs.project_root,
            &selection,
            env_refs,
            inputs.commands,
        )?;
        by_resolution.push((run.resolution.clone(), idx.clone()));
        index.merge(idx);
        built.push((run.resolution.clone(), selection, binaries));
    }
    Ok(CargoBuilt {
        built,
        index,
        by_resolution,
    })
}

/// Why a serial lane's harnesses cannot be attributed, as the short reason
/// the inventory reports and the longer refusal a certifying claim fails with.
struct Unattributable {
    reason: UnavailableReason,
    refusal: String,
}

/// The two shapes of serial lane whose harnesses cannot be told apart:
/// certification needs every harness on its own stream, and neither gives it.
///
/// - Cargo-mediated parallelism (`test_threads` 0 or above 1) runs many tests
///   on one stream with no per-harness isolation; the parallel-binaries lane
///   (`parallel = { budget = N }`) runs them concurrently AND attributably.
/// - A shape where the shim cannot be installed (a configured runner, a cross
///   target, a configured rustdoc - `serial_shim_fallback_with_config`) leaves every
///   harness on cargo's one stream.
fn serial_unattributable(
    sweep: &PlannedSweep,
    env: &LaneEnv,
    extra_args: &[String],
) -> Option<Unattributable> {
    if matches!(
        sweep.lane_exec(),
        crate::profile::LaneExec::Serial { threads } if threads.is_cargo_mediated()
    ) {
        return Some(Unattributable {
            reason: UnavailableReason::CargoThreaded,
            refusal: format!(
                "sweep '{}' runs its tests in parallel through cargo (`test_threads` other than 1), \
                 which shares one output stream across tests and harnesses, so its executions cannot \
                 be attributed under a \"complete\" claim. Use `parallel = {{ budget = N }}` on the \
                 [[check]] entry instead - the parallel-binaries lane runs the binaries concurrently \
                 with each one on its own stream, and the claim still runs the lane's doctests, in \
                 the doctest carrier it derives for any tested build no `doc_only` entry carries.",
                sweep.label
            ),
        });
    }
    let forwarded = ForwardedArgs::parse(extra_args);
    serial_shim_fallback_with_config(&forwarded, &env.launch_config).map(
        |reason| Unattributable {
            reason: UnavailableReason::NoShim(reason.clone()),
            refusal: format!(
                "sweep '{}' cannot isolate its test harnesses ({reason}), so its executions cannot be \
                 attributed and a \"complete\" claim cannot be certified. Remove the override, or run \
                 this lane under a profile that certifies nothing.",
                sweep.label
            ),
        },
    )
}

/// Refuse, under a complete profile, a serial lane whose harnesses cannot be
/// attributed ([`serial_unattributable`]).
fn refuse_unattributable_serial(
    sweep: &PlannedSweep,
    env: &LaneEnv,
    extra_args: &[String],
) -> Result<(), DevError> {
    match serial_unattributable(sweep, env, extra_args) {
        Some(u) => Err(DevError::Config(u.refusal)),
        None => Ok(()),
    }
}

/// The workspace facts that decide whether a serial lane's `cargo test` runs
/// doctests at all: which members a selection reaches, and which of them have
/// a target rustdoc tests. Read from `cargo metadata`, never inferred from the
/// lane's harnesses - `[lib] test = true, doctest = false` has a library
/// harness and no doctests, `[lib] test = false, doctest = true` doctests and
/// no library harness.
#[derive(Debug, Clone, Default)]
pub(crate) struct DocFacts {
    members: Vec<String>,
    default_members: Vec<String>,
    /// Member names with a target cargo doctests: `doctest = true` on a
    /// library of crate type `lib`, `rlib` or `proc-macro` (cargo's
    /// `Target::doctestable`; a `cdylib`/`staticlib`/`dylib`-only library has
    /// no rustdoc test pass).
    doctestable: BTreeSet<String>,
    /// Every member whose library rustdoc can test at all, by manifest
    /// directory, and whether its manifest leaves `doctest` on. Positive in
    /// both directions: a library absent here is unknown, never opted out.
    libraries: BTreeMap<PathBuf, crate::test_runner::LibraryDoctest>,
}

/// A target rustdoc can run doctests for, whatever its `doctest` flag says.
fn rustdoc_testable(target: &crate::cargo::metadata::CargoTarget) -> bool {
    target
        .crate_types
        .iter()
        .chain(&target.kind)
        .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "proc-macro"))
}

impl DocFacts {
    pub(crate) fn from_metadata(meta: &crate::cargo::metadata::CargoMetadata) -> Self {
        let by_id: HashMap<_, _> = meta
            .packages
            .iter()
            .map(|pkg| (pkg.id.clone(), pkg))
            .collect();
        let names_of = |ids: &[crate::cargo::metadata::PackageId]| {
            ids.iter()
                .filter_map(|id| by_id.get(id).map(|pkg| pkg.name.clone()))
                .collect::<Vec<_>>()
        };
        let members = names_of(&meta.workspace_members);
        // An older cargo omits the default set; the whole workspace is then
        // the conservative reading (it can only add an obligation).
        let default_members = names_of(
            meta.workspace_default_members
                .as_deref()
                .unwrap_or(&meta.workspace_members),
        );
        let doctestable = meta
            .packages
            .iter()
            .filter(|pkg| meta.is_member(&pkg.id))
            .filter(|pkg| {
                pkg.targets
                    .iter()
                    .any(|target| target.doctest.unwrap_or(false) && rustdoc_testable(target))
            })
            .map(|pkg| pkg.name.clone())
            .collect::<BTreeSet<_>>();
        let libraries = meta
            .packages
            .iter()
            .filter(|pkg| meta.is_member(&pkg.id))
            .filter_map(|pkg| {
                let lib = pkg.targets.iter().find(|target| rustdoc_testable(target))?;
                let dir = Path::new(&pkg.manifest_path).parent()?;
                Some((
                    crate::test_runner::canonical_package_dir(dir),
                    crate::test_runner::LibraryDoctest {
                        package: pkg.name.clone(),
                        doctested: lib.doctest.unwrap_or(false),
                    },
                ))
            })
            .collect();
        Self {
            members,
            default_members,
            doctestable,
            libraries,
        }
    }

    /// Facts for a workspace of library members, each `(name, doctested)`,
    /// all default members, each at `/ws/<name>`.
    #[cfg(test)]
    pub(crate) fn for_members(members: &[(&str, bool)]) -> Self {
        Self {
            members: members.iter().map(|(n, _)| (*n).to_owned()).collect(),
            default_members: members.iter().map(|(n, _)| (*n).to_owned()).collect(),
            doctestable: members
                .iter()
                .filter(|(_, d)| *d)
                .map(|(n, _)| (*n).to_owned())
                .collect(),
            libraries: members
                .iter()
                .map(|(n, d)| {
                    (
                        PathBuf::from(format!("/ws/{n}")),
                        crate::test_runner::LibraryDoctest {
                            package: (*n).to_owned(),
                            doctested: *d,
                        },
                    )
                })
                .collect(),
        }
    }

    /// Whether any member has a doctested target at all: a workspace with
    /// none owes no doctest carrier.
    pub(crate) fn any_doctestable(&self) -> bool {
        !self.doctestable.is_empty()
    }

    /// The rustdoc admission table a derived carrier's strict session holds:
    /// a library whose manifest opts out is declined there rather than run,
    /// since an explicit `cargo test --doc` would test it regardless.
    pub(crate) fn rustdoc_dispositions(
        &self,
    ) -> BTreeMap<PathBuf, crate::test_runner::LibraryDoctest> {
        self.libraries.clone()
    }

    /// The members one resolution of a serial lane runs `cargo test` over -
    /// the same selection `package_args` in `build_purpose/requests.rs` spells.
    fn selected<'a>(&'a self, selection: &'a Selection) -> Vec<&'a str> {
        match selection {
            Selection::Explicit(p) | Selection::Override { packages: p, .. } => {
                p.iter().map(String::as_str).collect()
            }
            Selection::WorkspaceExcluding(excluded) => self
                .members
                .iter()
                .map(String::as_str)
                .filter(|m| !excluded.iter().any(|x| x == m))
                .collect(),
            Selection::Bare => self.default_members.iter().map(String::as_str).collect(),
        }
    }

    /// Whether this resolution's `cargo test` is obliged to run a rustdoc
    /// pass: some selected member has a doctested target.
    pub(crate) fn obliges(&self, selection: &Selection) -> bool {
        self.selected(selection)
            .iter()
            .any(|p| self.doctestable.contains(*p))
    }

    /// The resolutions of a lane that are obliged to present a rustdoc stream.
    pub(crate) fn obliged_resolutions(&self, attempt: &Attempt) -> Vec<Resolution> {
        attempt
            .runs()
            .iter()
            .filter(|run| self.obliges(&run.selection))
            .map(|run| Resolution::from_option(run.resolution.as_deref()))
            .collect()
    }
}

pub(crate) fn workspace_doc_facts(
    console: &ConsoleSession,
    project_root: &Path,
    env_refs: &[(&str, &str)],
) -> Result<DocFacts, DevError> {
    let metadata = workspace_doc_metadata(console, project_root, env_refs)?;
    Ok(DocFacts::from_metadata(&metadata))
}

fn workspace_doc_metadata(
    console: &ConsoleSession,
    project_root: &Path,
    env_refs: &[(&str, &str)],
) -> Result<std::sync::Arc<crate::cargo::metadata::CargoMetadata>, DevError> {
    // The shared workspace snapshot, keyed on the lane's env, so preparing
    // several serial lanes under one env runs `cargo metadata` once.
    crate::cargo::metadata::load(
        console,
        project_root,
        crate::cargo::metadata::Query::workspace(),
        env_refs,
        current_phase(),
    )
}

/// The source and its derived carrier share the declared environment. For
/// workspace metadata, the lane adds only artifact paths and compiler flags.
pub(crate) fn sweep_doc_facts(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
) -> Result<DocFacts, DevError> {
    let env_refs: Vec<_> = sweep
        .env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    workspace_doc_facts(console, project_root, &env_refs)
}

/// The serial lane's preparation: the same build `cargo test` will do, listed.
/// A lane whose harnesses cannot be attributed is refused under a certifying
/// claim and has no inventory otherwise - it still runs, through cargo.
#[allow(clippy::too_many_arguments)]
fn prepare_serial(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    env: &LaneEnv,
    prebuilt: Option<CargoBuilt>,
    digests: Digests<'_>,
) -> Result<PreparedLane, DevError> {
    if let Some(u) = serial_unattributable(sweep, env, extra_args) {
        if inputs.certifying {
            return Err(DevError::Config(u.refusal));
        }
        return Ok(PreparedLane::without_inventory(env.clone(), u.reason));
    }
    let forwarded = ForwardedArgs::parse(extra_args);
    let libtest_extra = forwarded_harness_args(&forwarded);
    let libtest_extra = libtest_extra.as_slice();
    let env_refs = env.refs();
    let runs_doctests = lane_runs_doctests_with_args(sweep, inputs.doctests, &forwarded);
    // Inline doctests run only outside complete claims. Forwarded package
    // flags can change Cargo's selection, so this is a planned estimate.
    // Partial-run continuation uses only binary executions, and Cargo's
    // status supplies the doctest verdict.
    let doc_required = if runs_doctests {
        workspace_doc_facts(console, inputs.project_root, &env_refs)?.obliged_resolutions(attempt)
    } else {
        Vec::new()
    };
    let (built, digests) = match prebuilt {
        Some(b) => (b, digests),
        // A build made here is no snapshot's: its files are read.
        None => (
            build_serial(console, inputs, sweep, attempt, extra_args, env)?,
            Digests::READ,
        ),
    };
    let CargoBuilt {
        built,
        index,
        by_resolution,
    } = built;
    // The merged index and every resolution's are fingerprinted together,
    // after every resolution was built and before anything is listed: one
    // observation, so a bin shared between indexes is read once.
    let mut memo: HashMap<String, String> = HashMap::new();
    let mut digest = |exe: &str| -> Result<String, DevError> {
        if let Some(h) = memo.get(exe) {
            return Ok(h.clone());
        }
        let h = digests.of(exe, HashSite::RuntimeIndex)?;
        memo.insert(exe.to_owned(), h.clone());
        Ok(h)
    };
    let fingerprint = Some(index.fingerprint_with(&mut digest)?);
    let mut resolution_fingerprints = HashMap::new();
    for (resolution, index) in &by_resolution {
        resolution_fingerprints.insert(resolution.clone(), index.fingerprint_with(&mut digest)?);
    }
    let runtime = DirectRuntime::load_with_config(
        console,
        inputs.project_root,
        &env_refs,
        index,
        env.launch_config.clone(),
        env.target.clone(),
        env.chain.files()?,
    )?;
    let filter_args = lane_filter_args(sweep, libtest_extra);
    let mut prepared = PreparedLane::bare(env.clone());
    prepared.runtime_fingerprint = fingerprint;
    prepared
        .resolution_fingerprints
        .extend(resolution_fingerprints);
    prepared.doc_required = doc_required;
    prepared.include_ignored = lane_runs_ignored(sweep, libtest_extra);
    prepared.libtest_extra = libtest_extra.to_vec();
    // The sweep's selectors and the forwarded ones: `cargo test` builds and
    // runs both, so the plan lists both, and a harness it does not list is
    // one this build did not produce.
    prepared.target_filters = sweep
        .lane_filters()
        .targets
        .iter()
        .map(CargoTargetSelector::from)
        .collect();
    prepared
        .target_filters
        .extend(forwarded.target_selectors().cloned());
    // A lane that also carries doctests applies its filters to them too, and
    // doctests are not listed, so its filters can never be judged dead here.
    let existence = wants_existence(inputs.certifying, sweep, libtest_extra) && !runs_doctests;
    for (resolution, selection, binaries) in built {
        prepared.enumerated += binaries.len();
        let mut out = Vec::new();
        for b in filter_binaries(&binaries, &prepared.target_filters) {
            out.push(list_binary_or_unlisted(
                console,
                inputs,
                sweep,
                b,
                &filter_args,
                &env_refs,
                &runtime,
                &mut prepared.pkg_skipped,
                existence,
                digests,
            )?);
        }
        prepared.resolutions.push(PreparedResolution {
            resolution,
            selection,
            binaries: out,
        });
    }
    prepared.runtime = Some(runtime);
    Ok(prepared)
}

/// The serial lane's build: exactly the cargo-level argv `run_one_test_sweep`
/// hands `cargo test`, target args included ([`serial_target_args`]), so the
/// prebuild names the same units, its artifact stream is the one the run's
/// build will carry, and the run is a no-op rebuild.
fn build_serial(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    env: &LaneEnv,
) -> Result<CargoBuilt, DevError> {
    let forwarded = ForwardedArgs::parse(extra_args);
    let cargo_extra = forwarded.cargo();
    let target_args = serial_target_args(sweep, inputs.doctests, &forwarded);
    build_resolutions(console, inputs, attempt, &env.refs(), &|run| {
        let mut selection = env.config_args.clone();
        selection.extend(cargo_selection_args(
            sweep,
            run,
            sweep.cargo_profile(),
            CargoSelectionPurpose::TestLane,
        ));
        selection.extend(cargo_extra.iter().cloned());
        selection.extend(target_args.iter().cloned());
        selection
    })
}

/// What the direct lanes refuse before building anything.
fn direct_preflight(
    sweep: &PlannedSweep,
    forwarded: &ForwardedArgs,
    env: &LaneEnv,
) -> Result<(), DevError> {
    reject_forwarded_package_selectors(sweep, forwarded)?;
    reject_direct_execution_args(sweep, forwarded)?;
    test_runner::LibtestArgs::validate_passthrough(forwarded.libtest())?;
    // Direct execution would bypass a configured runner; refuse before building.
    refuse_configured_runner_with_config(&env.launch_config)
}

/// The direct lanes' build, after [`direct_preflight`].
fn build_direct(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    env: &LaneEnv,
) -> Result<CargoBuilt, DevError> {
    let forwarded = ForwardedArgs::parse(extra_args);
    direct_preflight(sweep, &forwarded, env)?;
    let per_package = attempt.runs().iter().any(|run| run.resolution.is_some());
    let metadata = if per_package && !sweep.lane_filters().targets.is_empty() {
        Some(crate::cargo::metadata::load(
            console,
            inputs.project_root,
            crate::cargo::metadata::Query::workspace(),
            &[],
            None,
        )?)
    } else {
        None
    };
    build_resolutions(console, inputs, attempt, &env.refs(), &|run| {
        let mut selection = env.config_args.clone();
        let (resolved, selects) = resolution_selection(sweep, run, metadata.as_deref());
        selection.extend(resolved);
        selection.extend(forwarded.cargo().iter().cloned());
        // `--tests` builds lib, bins and integration harnesses. A selection
        // that already names a target must not be broadened: Cargo unions
        // selection flags.
        if !selects && !forwarded.has_target_selector() {
            selection.push("--tests".into());
        }
        selection
    })
}

/// The direct-execution lanes' preparation (parallel and isolated): prebuild
/// each resolution (unless `prebuilt` holds the build), reconstruct cargo's
/// launch contract, list every binary.
#[allow(clippy::too_many_arguments)]
fn prepare_direct(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    env: &LaneEnv,
    prebuilt: Option<CargoBuilt>,
    digests: Digests<'_>,
) -> Result<PreparedLane, DevError> {
    let forwarded = ForwardedArgs::parse(extra_args);
    direct_preflight(sweep, &forwarded, env)?;
    let libtest_extra = forwarded_harness_args(&forwarded);
    let env_refs = env.refs();
    let (built, digests) = match prebuilt {
        Some(b) => (b, digests),
        // A build made here is no snapshot's: its files are read.
        None => (
            build_direct(console, inputs, sweep, attempt, extra_args, env)?,
            Digests::READ,
        ),
    };
    let CargoBuilt { built, index, .. } = built;
    let fingerprint =
        Some(index.fingerprint_with(&mut |exe| digests.of(exe, HashSite::RuntimeIndex))?);
    let runtime = DirectRuntime::load_with_config(
        console,
        inputs.project_root,
        &env_refs,
        index,
        env.launch_config.clone(),
        env.target.clone(),
        env.chain.files()?,
    )?;
    let mut prepared = PreparedLane::bare(env.clone());
    prepared.runtime_fingerprint = fingerprint;
    prepared.include_ignored = lane_runs_ignored(sweep, &libtest_extra);
    // The sweep's own target selectors UNION with any the caller supplied,
    // matching cargo's semantics for repeated selection flags. Under package
    // mode each per-package prebuild carried only the selectors its package
    // has (`resolution_selection`), so this is where the rest narrow.
    prepared.target_filters = sweep
        .lane_filters()
        .targets
        .iter()
        .map(CargoTargetSelector::from)
        .collect();
    prepared
        .target_filters
        .extend(forwarded.target_selectors().cloned());
    prepared.cargo_extra = forwarded.partition_targets().1;
    prepared.libtest_extra = libtest_extra.clone();
    let existence = wants_existence(inputs.certifying, sweep, &libtest_extra);
    list_direct_binaries(
        console,
        sweep,
        built,
        &mut prepared,
        &libtest_extra,
        &env_refs,
        &runtime,
        existence,
        digests,
    )?;
    prepared.runtime = Some(runtime);
    Ok(prepared)
}

/// The listing half of [`prepare_direct`], behind a seam so it can be driven
/// without a cargo build: list every binary the lane selects into `prepared`.
///
/// Every binary is listed by executing `--list`, a `harness = false` target
/// included, exactly as these lanes did before preparation existed: a custom
/// harness that answers with a valid libtest listing is enumerated and run, and
/// one that does not fails the lane cleanly ([`binary_list`]). These lanes
/// drive every binary through libtest's protocol and run only the names a
/// listing returned, so keeping an unlistable binary as unlisted would skip the
/// target silently.
#[allow(clippy::too_many_arguments)]
fn list_direct_binaries(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    built: BuiltResolutions,
    prepared: &mut PreparedLane,
    libtest_extra: &[String],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
    existence: bool,
    digests: Digests<'_>,
) -> Result<(), DevError> {
    let filter_args = lane_filter_args(sweep, libtest_extra);
    refuse_stale_exclusions(
        &sweep.label,
        sweep.lane_filters(),
        built.iter().flat_map(|(_, _, binaries)| binaries.iter()),
    )?;
    prepared.target_exclusions = sweep.lane_filters().exclude.clone();
    for (resolution, selection, binaries) in built {
        prepared.enumerated += binaries.len();
        let mut out = Vec::new();
        let selected = filter_binaries(&binaries, &prepared.target_filters);
        for b in drop_excluded(selected, sweep.lane_filters()) {
            out.push(list_binary(
                console,
                sweep,
                b,
                &filter_args,
                env_refs,
                runtime,
                &mut prepared.pkg_skipped,
                existence,
                digests,
            )?);
        }
        prepared.resolutions.push(PreparedResolution {
            resolution,
            selection,
            binaries: out,
        });
    }
    Ok(())
}

/// Build a lane's shape again and prove what it is about to run is what was
/// planned. A no-op build normally (and the rebuild re-uplifts the support
/// binaries a later lane's build may have replaced). Under a certifying claim
/// a difference is a hard error for the lane, never a silent re-plan - a plan
/// that follows the artifacts around certifies whatever happens to be on disk.
///
/// What is verified, precisely: every test executable by path and content,
/// and - where the lane prepared one - the runtime index's fingerprint
/// ([`BuildRuntimeIndex::fingerprint`]: build-script env, out dirs and
/// link-search dirs, support bins by path and content), which is everything
/// the launch envelope is derived from besides the lane's own env. Checked
/// once EVERY resolution of the lane has been rebuilt, since one resolution's
/// build can rewrite another's artifacts in place, and nothing builds between
/// this check and the lane's first launch. What is not verified: the contents
/// of link-search directories (dylibs a build script placed there), which no
/// artifact stream names. A serial or doc-only lane comes here only when its
/// harnesses cannot go through the shim; otherwise its own `cargo test` build
/// is held to the plan when it finishes ([`GateCheck`]), the same comparison
/// over the build that actually executes, and nothing is rebuilt first.
///
/// `support` is what the lane's `build_packages` pre-builds just produced
/// ([`run_sweep_pre_build`]); hashed here, after the lane's builds, and held
/// to [`PreparedLane::support_fingerprint`].
///
/// Returns the differences rather than failing on them: a certifying lane
/// turns any into [`drift_error`], and a lane that is not certifying is not
/// refused for a plan that went stale (see `run_test_lane`). Operational
/// failures (a build that does not build) are errors.
pub(crate) fn lane_drift_of(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    prepared: &PreparedLane,
    support: &[SupportArtifact],
) -> Result<Vec<String>, DevError> {
    let env_refs = prepared.env.refs();
    // Every lane's recorded selection is the complete argv its build used.
    lane_drift_with(
        prepared,
        |r| {
            test_binaries_as_selected(
                console,
                inputs.project_root,
                &r.selection,
                &env_refs,
                inputs.commands,
            )
        },
        support,
    )
}

/// The error a lane fails with when its artifacts are not the planned ones.
fn drift_error(label: &str, drift: &[String]) -> DevError {
    DevError::Build(format!(
        "sweep '{label}': artifacts changed since the plan - {}. The lane would run binaries the plan \
         never enumerated, so it does not run at all.",
        drift.join("; ")
    ))
}

/// A lane's drift as the error a certifying lane fails with, over a given
/// build step: how the tests drive the comparison without cargo.
#[cfg(test)]
fn verify_lane_with(
    sweep: &PlannedSweep,
    prepared: &PreparedLane,
    build: impl FnMut(&PreparedResolution) -> Result<(Vec<TestBinary>, BuildRuntimeIndex), DevError>,
    support: &[SupportArtifact],
) -> Result<(), DevError> {
    match lane_drift_with(prepared, build, support)? {
        drift if drift.is_empty() => Ok(()),
        drift => Err(drift_error(&sweep.label, &drift)),
    }
}

/// [`lane_drift_of`] over a given build step.
fn lane_drift_with(
    prepared: &PreparedLane,
    mut build: impl FnMut(&PreparedResolution) -> Result<(Vec<TestBinary>, BuildRuntimeIndex), DevError>,
    support: &[SupportArtifact],
) -> Result<Vec<String>, DevError> {
    let resolutions: Vec<Option<String>> = prepared
        .resolutions
        .iter()
        .map(|r| r.resolution.clone())
        .collect();
    let check = DriftCheck {
        artifacts: prepared.artifacts(),
        target_filters: &prepared.target_filters,
        target_exclusions: &prepared.target_exclusions,
        runtime_fingerprint: prepared.runtime_fingerprint.as_ref(),
        support_fingerprint: &prepared.support_fingerprint,
    };
    check.run(&resolutions, |i| build(&prepared.resolutions[i]), support)
}

/// What a lane was planned as, to be held against a fresh build of it: the
/// one definition of "the same artifacts" a lane's pre-run verification uses.
pub(crate) struct DriftCheck<'a> {
    pub(crate) artifacts: Vec<PlannedArtifact>,
    pub(crate) target_filters: &'a [CargoTargetSelector],
    pub(crate) target_exclusions: &'a [crate::profile::TargetName],
    pub(crate) runtime_fingerprint: Option<&'a Vec<String>>,
    pub(crate) support_fingerprint: &'a [String],
}

impl DriftCheck<'_> {
    /// Rebuild every resolution (`build(i)` is the i-th of `resolutions`), then
    /// hash, then compare. `Ok(None)` is a build that failed, already reported.
    pub(crate) fn run(
        &self,
        resolutions: &[Option<String>],
        mut build: impl FnMut(usize) -> Result<(Vec<TestBinary>, BuildRuntimeIndex), DevError>,
        support: &[SupportArtifact],
    ) -> Result<Vec<String>, DevError> {
        // Every build first, then every hash: hashing between builds would
        // certify a file the next resolution's build then rewrote.
        let mut rebuilt: Vec<(Option<String>, Vec<TestBinary>)> = Vec::new();
        let mut index = BuildRuntimeIndex::default();
        for (i, resolution) in resolutions.iter().enumerate() {
            let (binaries, idx) = build(i)?;
            index.merge(idx);
            rebuilt.push((resolution.clone(), binaries));
        }
        self.compare_built(&rebuilt, &index, support)
    }

    /// Hash what a build produced - `rebuilt`, its runtime `index` and the
    /// `support` executables - and hold it to the plan. The one comparison
    /// both a rebuild before a lane and a serial lane's own `cargo test`
    /// build (its gate) go through.
    pub(crate) fn compare_built(
        &self,
        rebuilt: &[(Option<String>, Vec<TestBinary>)],
        index: &BuildRuntimeIndex,
        support: &[SupportArtifact],
    ) -> Result<Vec<String>, DevError> {
        let mut current: Vec<ArtifactFingerprint> = Vec::new();
        let exclusions = crate::profile::LaneFilters {
            exclude: self.target_exclusions.to_vec(),
            ..Default::default()
        };
        for (resolution, binaries) in rebuilt {
            for b in drop_excluded(filter_binaries(binaries, self.target_filters), &exclusions) {
                let hash =
                    crate::test_runner::hash_file_at(HashSite::Compare, Path::new(&b.executable))
                        .map_err(|e| {
                        DevError::io_at("cannot hash test executable", Path::new(&b.executable), e)
                    })?;
                current.push(ArtifactFingerprint::new(
                    resolution.as_deref(),
                    b.executable.clone(),
                    hash,
                ));
            }
        }
        Ok(self.compare(
            &current,
            &index.fingerprint()?,
            &support_fingerprint(support)?,
        ))
    }

    /// Hold what a build produced to what was planned: `current` is every
    /// executable by (resolution, path, content hash), `runtime_now` the
    /// runtime index's fingerprint, `support_now` the support builds'.
    fn compare(
        &self,
        current: &[ArtifactFingerprint],
        runtime_now: &[String],
        support_now: &[String],
    ) -> Vec<String> {
        let mut drift = artifact_drift(&self.artifacts, current);
        if let Some(planned) = self.runtime_fingerprint {
            for line in planned.iter().filter(|l| !runtime_now.contains(l)) {
                let line = BuildRuntimeIndex::fingerprint_label(line);
                drift.push(format!("the launch envelope's `{line}` no longer holds"));
            }
            for line in runtime_now.iter().filter(|l| !planned.contains(l)) {
                let line = BuildRuntimeIndex::fingerprint_label(line);
                drift.push(format!("the launch envelope gained `{line}`"));
            }
        }
        for line in self
            .support_fingerprint
            .iter()
            .filter(|l| !support_now.contains(l))
        {
            drift.push(format!("the support build's `{line}` no longer holds"));
        }
        for line in support_now
            .iter()
            .filter(|l| !self.support_fingerprint.contains(l))
        {
            drift.push(format!("the support build gained `{line}`"));
        }
        drift
    }
}

/// One shape resolution's universe: every binary, all its names, its ignored
/// names.
#[derive(Debug, Clone, Default)]
pub(crate) struct Universe {
    pub(crate) binaries: Vec<(BinaryUnit, Vec<String>, BTreeSet<String>)>,
}

/// A shape resolution's universe build: its test binaries and runtime index.
/// A universe is the bare shape selection (no target filters - those narrow
/// lanes, and are audited through their selections), listed
/// `--include-ignored` with no filters, and `--ignored` for the ignored
/// subset: built by [`build_universe`], listed by [`list_universe`].
pub(crate) struct UniverseBuilt {
    binaries: Vec<TestBinary>,
    index: BuildRuntimeIndex,
}

impl UniverseBuilt {
    fn tracked_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = self.binaries.iter().map(|b| b.executable.clone()).collect();
        out.extend(self.index.bin_exe_paths());
        out
    }
}

/// The build half of a universe: the bare shape selection.
fn build_universe(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    env: &LaneEnv,
) -> Result<UniverseBuilt, DevError> {
    let mut bare = shape_enumeration_args(sweep, run, env.config_args.clone());
    let union = inputs
        .universe_selectors
        .get(&shape_id(sweep))
        .filter(|selectors| !selectors.is_empty());
    // Explicit `--tests` first, so the build is exactly this argv; with a
    // selector beside it, cargo unions the two.
    bare.push("--tests".into());
    if let Some(selectors) = union {
        match run.resolution.as_deref() {
            None => bare.extend(
                selectors
                    .iter()
                    .flat_map(crate::profile::TargetSelector::cargo_args),
            ),
            // A package-mode resolution takes only the selectors its package
            // has, as its lanes' own prebuilds do.
            Some(package) => {
                let metadata = crate::cargo::metadata::load(
                    console,
                    inputs.project_root,
                    crate::cargo::metadata::Query::workspace(),
                    &[],
                    None,
                )?;
                if let Some(pkg) = metadata.packages.iter().find(|p| p.name == package) {
                    bare.extend(
                        selectors
                            .iter()
                            .filter(|s| s.selects_in(pkg))
                            .flat_map(crate::profile::TargetSelector::cargo_args),
                    );
                }
            }
        }
    }
    let (binaries, index) = test_binaries_as_selected(
        console,
        inputs.project_root,
        &bare,
        &env.refs(),
        inputs.commands,
    )?;
    Ok(UniverseBuilt { binaries, index })
}

/// The listing half of a universe.
fn list_universe(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    env: &LaneEnv,
    built: UniverseBuilt,
) -> Result<Universe, DevError> {
    let env_refs = env.refs();
    let runtime = DirectRuntime::load_with_config(
        console,
        inputs.project_root,
        &env_refs,
        built.index,
        env.launch_config.clone(),
        env.target.clone(),
        env.chain.files()?,
    )?;
    universe_from_binaries(console, &built.binaries, &env_refs, &runtime)
}

/// The listing half of [`list_universe`], behind a seam so it can be
/// driven without a cargo build. A complete profile needs every test of the
/// shape named, and the only way to name a custom harness's tests is to run
/// it with `--list`, as enumeration always has: a valid listing is accepted, and
/// anything else fails the enumeration cleanly ([`binary_list`]) rather than
/// contribute an empty set.
fn universe_from_binaries(
    console: &ConsoleSession,
    binaries: &[TestBinary],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
) -> Result<Universe, DevError> {
    let mut out = Universe::default();
    for b in binaries {
        let all = binary_list(console, b, &["--include-ignored"], env_refs, runtime)?;
        let ignored = binary_list(console, b, &["--ignored"], env_refs, runtime)?;
        out.binaries.push((
            BinaryUnit::of(b),
            all.tests,
            ignored.tests.into_iter().collect(),
        ));
    }
    Ok(out)
}

/// The two operations preparation is made of, behind a seam so the plan's
/// assembly - markers, completeness, the stop on a watchdog - is testable
/// without cargo. Both are only ever asked about a lane the test selection
/// attempts: a lane it excludes builds nothing, support binaries included.
pub(crate) trait Preparer {
    /// The ignored-test policy of the complete launch argv. A real preparer
    /// folds forwarded libtest args in; test seams default to the resolved
    /// profile policy.
    fn include_ignored(&self, sweep: &PlannedSweep) -> bool {
        sweep.lane_filters().include_ignored
    }

    /// Forwarded Cargo arguments for this invocation. Test seams have none.
    fn forwarded(&self) -> ForwardedArgs {
        ForwardedArgs::parse(&[])
    }

    /// Build support before listing so the harness observes the executables
    /// this lane will use. Keep the support artifacts for its fingerprint.
    fn prepare(
        &mut self,
        console: &ConsoleSession,
        sweep: &PlannedSweep,
        attempt: &Attempt,
    ) -> Result<PreparedLane, DevError>;

    /// Enumerate one shape resolution's universe from the lane's own planned
    /// request for it - its selection and projected features.
    fn universe(
        &mut self,
        console: &ConsoleSession,
        sweep: &PlannedSweep,
        run: &ResolutionRun,
        env: &LaneEnv,
    ) -> Result<Universe, DevError>;
}

/// File identities taken at one moment: `(path, xxh3 of its content)`,
/// sorted by path.
pub(crate) type Snapshot = Vec<(String, String)>;

/// Hash every path once.
fn take_snapshot(
    console: &ConsoleSession,
    paths: impl IntoIterator<Item = String>,
) -> Result<Snapshot, DevError> {
    let set: Vec<String> = paths
        .into_iter()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let hashes = hash_all(console, &set, HashSite::Snapshot)?;
    set.into_iter()
        .zip(hashes)
        .map(|(p, h)| match h {
            Ok(h) => Ok((p, h)),
            Err(e) => Err(DevError::Build(format!("could not hash {p}: {e}"))),
        })
        .collect()
}

/// What no longer matches `snapshot`, one line per file in path order. Empty
/// when every file still has the content it was snapshotted with. A stop
/// during the reads is `Interrupted`, never drift: an empty answer would let
/// a lane run unverified and a non-empty one would send it into a rebuild.
pub(crate) fn snapshot_drift(
    console: &ConsoleSession,
    snapshot: &Snapshot,
) -> Result<Vec<String>, DevError> {
    let paths: Vec<String> = snapshot.iter().map(|(p, _)| p.clone()).collect();
    let hashes = hash_all(console, &paths, HashSite::Recheck)?;
    Ok(snapshot
        .iter()
        .zip(hashes)
        .filter_map(|((p, h), now)| match now {
            Ok(now) if &now == h => None,
            Ok(_) => Some(format!("{p} has other content")),
            Err(e) => Some(format!("{p} could not be read: {e}")),
        })
        .collect())
}

/// Hash every path, the reads spread over the process-wide reader budget,
/// each result at its path's index. Returns once every read has finished, so
/// a caller's next build still starts after its snapshot. A stop is checked
/// before each file is taken; once one is seen the batch is `Interrupted`.
fn hash_all(
    console: &ConsoleSession,
    paths: &[String],
    site: HashSite,
) -> Result<Vec<std::io::Result<String>>, DevError> {
    use crate::test_runner::{hash_file_until, hash_reader_count};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let workers = hash_reader_count() as usize;
    let next = AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<std::io::Result<String>>>> =
        paths.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(path) = paths.get(i) else { return };
            if crate::shutdown::should_unwind() {
                return;
            }
            let hash = hash_file_until(site, Path::new(path), crate::shutdown::should_unwind);
            *slots[i]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hash);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..workers.min(paths.len()) {
            if let Err(error) = std::thread::Builder::new().spawn_scoped(scope, work) {
                console.warn(&format!("snapshot hash worker could not start: {error}"));
                break;
            }
        }
        // The caller also drains the queue when no helper can start.
        work();
    });
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    Ok(slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .unwrap_or_else(|| Err(std::io::Error::other("not hashed")))
        })
        .collect())
}

/// Where a lane's preparation takes the content digests its inventory and
/// runtime fingerprint record. On the checked route ([`CargoPreparer::prepare`])
/// they come from the lane's snapshot, which was read just before listing
/// and is checked again after it before the inventory is accepted, so a
/// digest read between the two would be the same observation read twice. A
/// path outside the snapshot there is a plan whose inventory and
/// verification set disagree, and is refused. Every other route (a lane
/// prepared at lane entry) reads the file.
#[derive(Clone, Copy)]
pub(crate) struct Digests<'a> {
    known: Option<&'a Snapshot>,
}

impl<'a> Digests<'a> {
    pub(crate) const READ: Digests<'static> = Digests { known: None };

    fn from_snapshot(snapshot: &'a Snapshot) -> Self {
        Self {
            known: Some(snapshot),
        }
    }

    pub(crate) fn of(&self, path: &str, site: HashSite) -> Result<String, DevError> {
        match self.known {
            Some(snapshot) => snapshot
                .binary_search_by(|(p, _)| p.as_str().cmp(path))
                .map(|i| snapshot[i].1.clone())
                .map_err(|_| DevError::Build(format!("{path} is not in the lane's snapshot: its plan would record a file no check covers"))),
            None => hash_file_at(site, Path::new(path))
                .map_err(|e| DevError::io_at("cannot hash test-plan input", Path::new(path), e)),
        }
    }
}

/// One lane's build: the build step's warm-up, or the authoritative build the
/// listing step makes just before it lists.
pub(crate) struct LaneBuild {
    env: LaneEnv,
    support: Vec<SupportArtifact>,
    /// `None` for a lane with nothing to compile here (a doc-only lane, a
    /// serial lane whose harnesses cannot be attributed).
    shape: Option<ShapeBuild>,
    /// The executables the lane runs or hands its tests, hashed straight after
    /// the lane's authoritative build, with nothing run between that build
    /// and the read. Empty for a warm-up build, which is never listed.
    snapshot: Snapshot,
}

/// The universe keys the build step already warmed, so two lanes of one
/// shape warm it once.
type UniverseWarmed = std::collections::HashSet<(ShapeId, Resolution)>;

/// What the build step produced, consumed by the listing step's preparer.
#[derive(Default)]
pub(crate) struct ProfileBuilds {
    /// By sweep label: the warm-up verdict, with the errors its attempt held
    /// back (replayed when the lane is prepared).
    lanes: HashMap<String, (Result<(), DevError>, Vec<String>)>,
}

/// The prepare phase's build step, a warm-up: every attempted lane's
/// universe builds (under a certifying claim), support builds and shape
/// build, one chain per target directory, the chains concurrent
/// ([`run_grouped`]), so the compile work runs in parallel. Nothing is
/// hashed, listed or executed here: the listing step rebuilds each lane
/// (a no-op on what this step left) immediately before it hashes and lists
/// it, so that read is both the lane's own-build record and its pre-listing
/// observation, and the listing deadline never runs beside a compile.
///
/// A failure is kept for its lane, not raised: the listing step reports it
/// where it reports every other preparation failure, and does not build that
/// lane again. Only a stop ends a chain early.
pub(crate) fn build_profile(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    extra_args: &[String],
    serial_builds: bool,
) -> ProfileBuilds {
    let keyed: Vec<(usize, PathBuf)> = sweeps
        .iter()
        .enumerate()
        .filter(|(i, _)| selection.attempt(LaneIdx::new(*i)).is_some())
        .map(|(i, s)| {
            // One chain anyway: skip the per-lane metadata probe.
            let key = if serial_builds {
                target_dir_key(s, inputs.target_dir)
            } else {
                target_dir_key_with_env(console, inputs.project_root, s, inputs.target_dir)
            };
            (i, key)
        })
        .collect();
    let universes: std::sync::Mutex<UniverseWarmed> = std::sync::Mutex::new(UniverseWarmed::new());
    let outcomes = run_grouped(console, &keyed, serial_builds, &|i| {
        let sweep = &sweeps[i];
        let Some(attempt) = selection.attempt(LaneIdx::new(i)) else {
            return Err(DevError::Build(format!(
                "sweep '{}' is not attempted",
                sweep.label
            )));
        };
        let (built, held) = console.capture_errors(|| {
            let _timer =
                runtime_budget::measure(runtime_budget::Work::Sweep, Phase::Prepare, &sweep.label);
            build_lane(
                console,
                inputs,
                sweep,
                attempt,
                extra_args,
                Some(&universes),
            )
        });
        if matches!(built, Err(DevError::Interrupted)) || crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        Ok((built.map(drop), held))
    });
    let mut out = ProfileBuilds::default();
    for (i, outcome) in outcomes {
        if let Some(Ok(entry)) = outcome {
            out.lanes.insert(sweeps[i].label.clone(), entry);
        }
    }
    out
}

/// One lane's build: support builds, then the shape. With `warm_universes`
/// it is the build step's warm-up - the lane's universe builds first, and no
/// snapshot, since nothing lists what a warm-up left. Without, it is the
/// listing step's authoritative build, and its snapshot is read straight
/// after it.
fn build_lane(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    warm_universes: Option<&std::sync::Mutex<UniverseWarmed>>,
) -> Result<LaneBuild, DevError> {
    let universes = warm_universes;
    let forwarded = ForwardedArgs::parse(extra_args);
    refuse_target_sweep_args(sweep, &forwarded)?;
    let env = lane_env(console, inputs, sweep, &forwarded)?;
    let kind = if lane_selects_only_doctests(sweep, &forwarded) {
        LaneKind::DocOnly
    } else {
        lane_kind(sweep)
    };
    if let Some(universes) = universes
        && inputs.certifying
        && kind != LaneKind::DocOnly
    {
        let shape = shape_id(sweep);
        for run in attempt.runs() {
            let key = (
                shape.clone(),
                Resolution::from_option(run.resolution.as_deref()),
            );
            if !universes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key)
            {
                continue;
            }
            // Warm-up only: the listing step builds the universe again right
            // before it lists it, and reports a failure there.
            drop(build_universe(console, inputs, sweep, run, &env));
        }
    }
    let support_args = forwarded.support_config_args(sweep, &env.config_args);
    let mut support = Vec::new();
    for req in attempt.support() {
        support.extend(run_sweep_pre_build(
            console,
            inputs.project_root,
            sweep,
            req,
            &env.env,
            &support_args,
            inputs.owners,
            inputs.commands,
        )?);
    }
    verify_support_paths(&support)?;
    // The lane build can re-uplift the same support target. The snapshot
    // describes the files the harness will read after that build.
    let shape = match kind {
        LaneKind::DocOnly => None,
        LaneKind::Nextest => Some(ShapeBuild::Nextest(Box::new(build_nextest(
            console, inputs, sweep, attempt, extra_args, &env,
        )?))),
        LaneKind::Parallel | LaneKind::Isolated => Some(ShapeBuild::Cargo(build_direct(
            console, inputs, sweep, attempt, extra_args, &env,
        )?)),
        LaneKind::Serial if serial_unattributable(sweep, &env, extra_args).is_some() => None,
        LaneKind::Serial => Some(ShapeBuild::Cargo(build_serial(
            console, inputs, sweep, attempt, extra_args, &env,
        )?)),
    };
    let snapshot = if warm_universes.is_some() {
        Snapshot::new()
    } else {
        let mut paths: Vec<String> = support.iter().map(|a| a.executable.clone()).collect();
        if let Some(s) = &shape {
            paths.extend(s.tracked_paths());
        }
        take_snapshot(console, paths)?
    };
    Ok(LaneBuild {
        env,
        support,
        shape,
        snapshot,
    })
}

/// The real preparer: cargo, listings, hashes. Builds each lane again right
/// before listing it, over what the build step warmed ([`build_profile`]).
pub(crate) struct CargoPreparer<'a> {
    pub(crate) inputs: LaneInputs<'a>,
    /// The forwarded `-- …` args, which narrow what a lane selects and so
    /// what it is expected to execute. Empty under a certifying claim.
    pub(crate) extra_args: &'a [String],
    pub(crate) builds: ProfileBuilds,
}

impl<'a> CargoPreparer<'a> {
    pub(crate) fn new(
        inputs: LaneInputs<'a>,
        extra_args: &'a [String],
        builds: ProfileBuilds,
    ) -> Self {
        Self {
            inputs,
            extra_args,
            builds,
        }
    }
}

impl Preparer for CargoPreparer<'_> {
    fn forwarded(&self) -> ForwardedArgs {
        ForwardedArgs::parse(self.extra_args)
    }

    fn include_ignored(&self, sweep: &PlannedSweep) -> bool {
        let forwarded = ForwardedArgs::parse(self.extra_args);
        let libtest_extra = forwarded.libtest();
        sweep
            .lane_filters()
            .runs_ignored_with(libtest_extra.iter().map(String::as_str))
    }

    /// Build and snapshot the lane immediately before listing. A failed
    /// warm-up is reported here without rebuilding the lane.
    fn prepare(
        &mut self,
        console: &ConsoleSession,
        sweep: &PlannedSweep,
        attempt: &Attempt,
    ) -> Result<PreparedLane, DevError> {
        let _timer =
            runtime_budget::measure(runtime_budget::Work::Sweep, Phase::Prepare, &sweep.label);
        if let Some((warmed, held)) = self.builds.lanes.remove(&sweep.label) {
            // What the build step's attempt would have printed, printed
            // now - where this lane's preparation is reported.
            for line in &held {
                console.error(line);
            }
            warmed?;
        }
        // Resolve again at the authoritative build boundary. Warm-up may
        // overlap background scripts that write Cargo inputs. Moving this
        // observation before those scripts could reject a working lane or
        // carry a superseded environment into its authoritative build.
        let built = build_lane(console, &self.inputs, sweep, attempt, self.extra_args, None)?;
        // The inventory's digests are the snapshot's: it was read just
        // before listing and is checked again below before the inventory is
        // accepted, so reading the files in between would observe them twice.
        let mut prepared = prepare_lane_from(
            console,
            &self.inputs,
            sweep,
            attempt,
            self.extra_args,
            Some(&built.env),
            built.shape,
            Digests::from_snapshot(&built.snapshot),
        )?;
        // The listings ran the lane's own binaries: the inventory belongs to
        // the snapshot only if they left every file as it was.
        let changed = snapshot_drift(console, &built.snapshot)?;
        if !changed.is_empty() {
            return Err(DevError::Build(format!(
                "sweep '{}': files changed while the lane was listed - {}. Its inventory would describe \
                 binaries other than the ones it runs.",
                sweep.label,
                changed.join("; ")
            )));
        }
        prepared.snapshot = Some(built.snapshot);
        prepared.support = built.support;
        Ok(prepared)
    }

    fn universe(
        &mut self,
        console: &ConsoleSession,
        sweep: &PlannedSweep,
        run: &ResolutionRun,
        env: &LaneEnv,
    ) -> Result<Universe, DevError> {
        // Built now, alone, and hashed straight after: the snapshot is the
        // universe's own-build record and its pre-listing observation, as a
        // lane's is (`support`). The build step only warmed it.
        let built = build_universe(console, &self.inputs, sweep, run, env)?;
        let snapshot = take_snapshot(console, built.tracked_paths())?;
        let universe = list_universe(console, &self.inputs, env, built)?;
        let changed = snapshot_drift(console, &snapshot)?;
        if !changed.is_empty() {
            return Err(DevError::Build(format!(
                "the universe of sweep '{}' changed while it was listed - {}",
                sweep.label,
                changed.join("; ")
            )));
        }
        Ok(universe)
    }
}

/// Run-log lines naming each harness a lane listed with no tests at all: it
/// is built and spawned on every run for nothing, and `test = false` on its
/// target skips both. Judged only on a lane that narrows nothing by name - no
/// name filter, skip or forwarded libtest arg - where an empty listing means
/// an empty harness rather than a filter that matched nothing in it, and that
/// names no target explicitly, since an explicit selector builds a `test =
/// false` target regardless. Each executable is named once per process,
/// however many lanes list it.
fn empty_harness_notes(sweep: &PlannedSweep, prepared: &PreparedLane) -> Vec<String> {
    static SAID: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    let narrows = lane_filter_args(sweep, &prepared.libtest_extra)
        .iter()
        .any(|a| a != "--include-ignored");
    let selects = !prepared.target_filters.is_empty() || !sweep.lane_filters().targets.is_empty();
    if narrows || selects || prepared.pkg_skipped > 0 {
        return Vec::new();
    }
    let mut said = SAID
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prepared
        .resolutions
        .iter()
        .flat_map(|r| r.binaries.iter())
        .filter(|b| b.unlisted.is_none() && b.selected.is_empty() && b.benchmarks.is_empty())
        .filter(|b| said.insert(b.binary.executable.clone()))
        .map(|b| {
            format!(
                "prepare: {} has no tests, yet every check builds and runs it - `test = false` on that \
                 target in Cargo.toml skips both",
                b.unit.id()
            )
        })
        .collect()
}

/// The prepared profile: the plan, and each lane's executable preparation.
pub(crate) struct ProfilePrep {
    pub(crate) plan: AccountingPlan,
    pub(crate) lanes: Lanes<Option<PreparedLane>>,
    /// The first lane that failed to prepare, when one did.
    pub(crate) error: Option<DevError>,
    /// A non-certifying run's dead filters ([`advisory_dead_filters`]); a
    /// certifying run's are policy, on the plan.
    pub(crate) dead_filters: Vec<DeadFilterRecord>,
}

/// Prepare every active sweep and assemble the plan.
///
/// A lane that cannot be prepared is a marker on the plan, and preparation
/// goes on with the rest - every lane's refusal or build failure is reported
/// in one run - except on a stop: an interrupt or the phase watchdog ends it
/// at once, since every further spawn is refused anyway. Either way the plan
/// comes back, `complete = false` with its markers, so the audit still reports
/// what is known.
///
/// `certifying` is whether the run is held to a `certifies = "complete"`
/// claim: only then are policy universes enumerated and dead filters policy.
/// Any other run judges its filters from the lanes' own unfiltered listings
/// ([`advisory_dead_filters`]) and keeps them on `dead_filters`. Every run gets the execution
/// inventory. A lane that fails to
/// prepare under a claim that does not need it is a lane with no inventory
/// (its `unavailable` says why), not a refusal: it still runs.
///
/// `selection` is the test phase's, aligned with `sweeps`. A lane it does not
/// attempt is recorded as skipped, expecting nothing, and the preparer is
/// never asked about it - no support build, no lane build. An attempted lane
/// keeps the order support build, then lane build and listing, then the
/// support fingerprint.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
pub(crate) fn prepare_profile(
    console: &ConsoleSession,
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    doctests: bool,
    certifying: bool,
    preparer: &mut dyn Preparer,
) -> ProfilePrep {
    let mut plan = AccountingPlan {
        run_id: new_run_id(console),
        certifying,
        ..AccountingPlan::default()
    };
    let mut lanes = Lanes::from_sweeps(sweeps, |_, _| None);
    let mut error: Option<DevError> = None;
    let mut stopped = false;
    let forwarded = preparer.forwarded();
    let runs_doctests =
        |sweep: &PlannedSweep| lane_runs_doctests_with_args(sweep, doctests, &forwarded);

    // Pass one records each lane's executable inventory. Policy universes and
    // filter liveness are deliberately handled after every lane has an
    // inventory disposition.
    for (lane_idx, sweep) in sweeps.iter().enumerate().map(|(i, s)| (LaneIdx::new(i), s)) {
        let kind = lane_kind(sweep);
        let shape = shape_id(sweep);
        let mut record = LaneRecord {
            include_ignored: sweep.lane_filters().include_ignored,
            doc_carrier: runs_doctests(sweep),
            ..LaneRecord::empty(lane_idx, sweep.label.clone(), kind, shape.clone())
        };

        if stopped || crate::shutdown::should_unwind() {
            if !stopped {
                plan.incomplete
                    .push("preparation stopped before every lane was prepared".into());
            }
            stopped = true;
            record.include_ignored = preparer.include_ignored(sweep);
            record.inventory = Inventory::Unavailable(UnavailableReason::Stopped);
            plan.lanes.push(record);
            continue;
        }

        let Some(lane_attempt) = selection.attempt(lane_idx) else {
            record.doc_carrier = false;
            record.inventory = Inventory::Skipped(
                selection
                    .entry(lane_idx)
                    .and_then(LaneEntry::skip_reason)
                    .unwrap_or_else(|| "not in this invocation's selection".to_owned()),
            );
            plan.lanes.push(record);
            continue;
        };

        // Support executables are fingerprinted after the lane's own build,
        // the order the lane's verification repeats - from the lane's
        // snapshot where it has one, which was read after that build and
        // accepted after the listings, so the plan never records a later read.
        let attempt = |preparer: &mut dyn Preparer| {
            let mut prepared = preparer.prepare(console, sweep, lane_attempt)?;
            let digests = prepared
                .snapshot
                .as_ref()
                .map_or(Digests::READ, Digests::from_snapshot);
            prepared.support_fingerprint =
                support_fingerprint_with(&prepared.support, &mut |exe| {
                    digests.of(exe, HashSite::Support)
                })?;
            Ok::<_, DevError>(prepared)
        };
        // On a non-certifying run, hold preparation output and let the lane
        // report its failure when it runs instead of listing twice.
        let (attempted, held) = if certifying {
            (attempt(preparer), Vec::new())
        } else {
            console.capture_errors(|| attempt(preparer))
        };
        let prepared = match attempted {
            Ok(prepared) => {
                if !held.is_empty() {
                    console.detail(&format!(
                        "prepare: sweep '{}': {}",
                        sweep.label,
                        held.join("\n")
                    ));
                }
                for line in empty_harness_notes(sweep, &prepared) {
                    console.detail(&line);
                }
                prepared
            }
            Err(e) => {
                let was_stopped =
                    matches!(e, DevError::Interrupted) || crate::shutdown::should_unwind();
                // The report retains the transcript. The plan names the lane.
                let reason = match e.original() {
                    DevError::ReportedDiagnostic(_) => "lane could not be prepared".to_owned(),
                    _ => e.to_string(),
                };
                if was_stopped {
                    stopped = true;
                    plan.incomplete.push(
                        format!(
                            "preparation stopped at sweep '{}' before every lane was prepared",
                            sweep.label
                        )
                        .into(),
                    );
                } else {
                    plan.incomplete
                        .push(format!("sweep '{}': {reason}", sweep.label).into());
                }
                record.include_ignored = preparer.include_ignored(sweep);
                let why = if held.is_empty() {
                    reason
                } else {
                    held.join(" - ")
                };
                record.inventory = Inventory::Unavailable(if was_stopped {
                    UnavailableReason::Stopped
                } else {
                    UnavailableReason::PrepareFailed(why)
                });
                if !held.is_empty() {
                    console.detail(&format!(
                        "prepare: sweep '{}': {}",
                        sweep.label,
                        held.join("\n")
                    ));
                }
                plan.lanes.push(record);
                if !certifying
                    && !stopped
                    && let Some(slot) = lanes.get_mut(lane_idx)
                {
                    let saved = std::sync::Arc::new(e);
                    if error.is_none() {
                        error = Some(DevError::from_shared(&saved));
                    }
                    *slot = Some(PreparedLane::failed(PrepareFailure { held, error: saved }));
                } else if error.is_none() {
                    error = Some(e);
                }
                continue;
            }
        };

        if let Some(reason) = &prepared.unavailable {
            record.inventory = Inventory::Unavailable(reason.clone());
            plan.incomplete
                .push(format!("sweep '{}': no inventory - {reason}", sweep.label).into());
            record.include_ignored = prepared.include_ignored;
            plan.lanes.push(record);
            if let Some(slot) = lanes.get_mut(lane_idx) {
                *slot = Some(prepared);
            }
            continue;
        }

        let mut executions = Vec::new();
        let mut ignored_selected = Vec::new();
        let mut outside_claim = Vec::new();
        for resolution in &prepared.resolutions {
            let resolution_id = Resolution::from_option(resolution.resolution.as_deref());
            for binary in &resolution.binaries {
                for name in &binary.selected {
                    let pair = PairId {
                        shape: shape.clone(),
                        resolution: resolution_id.clone(),
                        unit: binary.unit.clone(),
                        test: name.clone().into(),
                    };
                    if prepared.include_ignored || !binary.ignored.contains(name) {
                        executions.push(pair);
                    } else {
                        ignored_selected.push(pair);
                    }
                }
                for name in &binary.benchmarks {
                    outside_claim.push(PairId {
                        shape: shape.clone(),
                        resolution: resolution_id.clone(),
                        unit: binary.unit.clone(),
                        test: name.clone().into(),
                    });
                }
            }
        }
        let artifacts = prepared.artifacts();
        let unlisted: Vec<(BinaryId, String)> = prepared
            .resolutions
            .iter()
            .flat_map(|resolution| resolution.binaries.iter())
            .filter_map(|binary| {
                binary
                    .unlisted
                    .as_ref()
                    .map(|why| (binary.unit.id().into(), why.clone()))
            })
            .collect();
        for (id, why) in &unlisted {
            plan.incomplete
                .push(format!("sweep '{}': {id} cannot be enumerated - {why}", sweep.label).into());
        }
        record.include_ignored = prepared.include_ignored;
        if record.doc_carrier {
            record.doc_required.clone_from(&prepared.doc_required);
        }
        record.inventory = if lane_selects_only_doctests(sweep, &forwarded) {
            Inventory::DocTests
        } else {
            Inventory::Prepared {
                executions,
                ignored_selected,
                outside_claim,
                artifacts,
                unlisted,
            }
        };
        plan.lanes.push(record);
        if let Some(slot) = lanes.get_mut(lane_idx) {
            *slot = Some(prepared);
        }
    }

    // Pass two is policy-only and runs only for a certifying profile. It reads
    // the inventories built above; it never changes a lane's selected pairs.
    // A non-certifying run has no policy universe, so its filters are judged
    // from the lanes' own unfiltered listings instead; they fail a green test
    // phase once it ends, so a rename is caught where it happens.
    let mut dead_filters = Vec::new();
    if certifying {
        prepare_policy_universes(
            console, sweeps, selection, &mut plan, &lanes, preparer, &mut error,
        );
    } else {
        dead_filters = advisory_dead_filters(console, sweeps, selection, &lanes, runs_doctests);
    }
    plan.complete =
        plan.incomplete.is_empty() && plan.lanes.iter().all(|lane| lane.inventory.is_known());
    ProfilePrep {
        plan,
        lanes,
        error,
        dead_filters,
    }
}

#[cfg(test)]
mod prepare_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A snapshot names exactly the files whose content moved.
    #[test]
    fn snapshot_drift_names_changed_and_missing_files() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("prepare", "snapshot_drift");
        let (same, changed, gone) = (dir.join("same"), dir.join("changed"), dir.join("gone"));
        for p in [&same, &changed, &gone] {
            std::fs::write(p, b"before").unwrap();
        }
        let snap = take_snapshot(
            console,
            [&same, &changed, &gone].map(|p| p.display().to_string()),
        )
        .unwrap();
        assert!(snapshot_drift(console, &snap).unwrap().is_empty());
        std::fs::write(&changed, b"after").unwrap();
        std::fs::remove_file(&gone).unwrap();
        let drift = snapshot_drift(console, &snap).unwrap();
        assert_eq!(drift.len(), 2, "{drift:?}");
        // In path order whatever order the parallel reads finished in.
        assert!(
            drift[0].contains("changed") && drift[1].contains("gone"),
            "{drift:?}"
        );
        assert!(
            drift
                .iter()
                .any(|l| l.contains("changed") && l.contains("other content"))
        );
        assert!(
            drift
                .iter()
                .any(|l| l.contains("gone") && l.contains("could not be read"))
        );
    }

    fn planned(declaration: crate::profile::SweepDecl) -> PlannedSweep {
        PlannedSweep::resolve(declaration, false)
    }

    fn revise(
        sweep: PlannedSweep,
        edit: impl FnOnce(&mut crate::profile::SweepDecl),
    ) -> PlannedSweep {
        let mut declaration = sweep.into_declaration();
        edit(&mut declaration);
        planned(declaration)
    }

    /// A preparer that answers from canned data, failing where told to.
    struct Fake {
        /// Sweep labels whose preparation is "stopped" as a watchdog stops it.
        stop_at: Option<String>,
        lanes_prepared: Vec<String>,
        support_fails: bool,
        support_artifacts: Vec<SupportArtifact>,
        extra_args: Vec<String>,
    }

    impl Fake {
        fn new(stop_at: Option<&str>) -> Self {
            Self {
                stop_at: stop_at.map(str::to_owned),
                lanes_prepared: Vec::new(),
                support_fails: false,
                support_artifacts: Vec::new(),
                extra_args: Vec::new(),
            }
        }
    }

    fn binary(target: &str) -> TestBinary {
        test_binary_for_tests("core", "test", target)
    }

    /// The test selection of a run with CLI `-p` set `cli`.
    fn selected(
        console: &crate::output::ConsoleSession,
        sweeps: &[PlannedSweep],
        cli: &[&str],
    ) -> PhaseSelection {
        let cli: Vec<String> = cli.iter().map(|p| (*p).to_owned()).collect();
        PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            sweeps,
            &cli,
            &FeatureOracle::unavailable(),
        )
        .unwrap()
    }

    /// `prepare_profile` over the selection of a run with no `-p`.
    fn prepare_all(
        console: &crate::output::ConsoleSession,
        sweeps: &[PlannedSweep],
        certifying: bool,
        preparer: &mut dyn Preparer,
    ) -> ProfilePrep {
        prepare_profile(
            console,
            sweeps,
            &selected(console, sweeps, &[]),
            false,
            certifying,
            preparer,
        )
    }

    #[test]
    fn profile_plan_records_forwarded_doctests_without_binary_inventory() {
        let console = &crate::output::ConsoleSession::new();
        let sweep = planned(crate::profile::SweepDecl::default());
        let mut fake = Fake::new(None);
        fake.extra_args.push("--doc".into());

        let prep = prepare_all(console, &[sweep], false, &mut fake);
        let lane = &prep.plan.lanes[0];
        assert!(lane.doc_carrier);
        assert!(matches!(&lane.inventory, Inventory::DocTests));
    }

    impl Preparer for Fake {
        fn forwarded(&self) -> ForwardedArgs {
            ForwardedArgs::parse(&self.extra_args)
        }

        fn prepare(
            &mut self,
            _console: &crate::output::ConsoleSession,
            sweep: &PlannedSweep,
            _: &Attempt,
        ) -> Result<PreparedLane, DevError> {
            if !sweep.build_packages.is_empty() {
                self.lanes_prepared.push(format!("support:{}", sweep.label));
            }
            if self.support_fails {
                return Err(DevError::Build(format!(
                    "support build failed for '{}'",
                    sweep.label
                )));
            }
            if self.stop_at.as_deref() == Some(sweep.label.as_str()) {
                return Err(DevError::Interrupted);
            }
            self.lanes_prepared.push(sweep.label.clone());
            let b = binary("suite");
            let mut p = PreparedLane::bare(LaneEnv::default());
            p.resolutions.push(PreparedResolution {
                resolution: None,
                selection: Vec::new(),
                binaries: vec![PreparedBinary {
                    unit: BinaryUnit::of(&b),
                    binary: b,
                    hash: "h".into(),
                    unlisted: None,
                    selected: vec!["a".into(), "slow".into()],
                    ignored: ["slow".to_owned()].into_iter().collect(),
                    benchmarks: Vec::new(),
                    existence: None,
                }],
            });
            p.support.clone_from(&self.support_artifacts);
            Ok(p)
        }

        fn universe(
            &mut self,
            _console: &crate::output::ConsoleSession,
            _: &PlannedSweep,
            _: &ResolutionRun,
            _: &LaneEnv,
        ) -> Result<Universe, DevError> {
            let b = binary("suite");
            Ok(Universe {
                binaries: vec![(
                    BinaryUnit::of(&b),
                    vec!["a".into(), "slow".into(), "b".into()],
                    ["slow".to_owned()].into_iter().collect(),
                )],
            })
        }
    }

    fn sweep(label: &str) -> PlannedSweep {
        planned(crate::profile::SweepDecl {
            label: label.into(),
            lane_exec: crate::profile::LaneExec::Parallel {
                budget: crate::profile::LaneBudget::fixed(4),
            },
            ..crate::profile::SweepDecl::default()
        })
    }

    /// A harness listed with no tests is named once, and only by a lane
    /// whose listing narrows nothing: under a filter an empty listing says
    /// nothing about the harness.
    #[test]
    fn an_empty_harness_is_named_once_and_only_when_nothing_narrows() {
        let lane = |extra: &[&str]| {
            let b = binary("empty-harness-probe");
            let mut p = PreparedLane::bare(LaneEnv::default());
            p.libtest_extra = extra.iter().map(|s| (*s).to_owned()).collect();
            p.resolutions.push(PreparedResolution {
                resolution: None,
                selection: Vec::new(),
                binaries: vec![PreparedBinary {
                    unit: BinaryUnit::of(&b),
                    binary: b,
                    hash: "h".into(),
                    unlisted: None,
                    selected: Vec::new(),
                    ignored: BTreeSet::new(),
                    benchmarks: Vec::new(),
                    existence: None,
                }],
            });
            p
        };
        let s = sweep("one");
        assert!(
            empty_harness_notes(&s, &lane(&["--skip", "x"])).is_empty(),
            "a skip narrows the listing"
        );
        let mut selected = lane(&[]);
        selected.target_filters = vec![CargoTargetSelector::Kind("lib")];
        assert!(
            empty_harness_notes(&s, &selected).is_empty(),
            "an explicit selector builds it regardless"
        );
        let notes = empty_harness_notes(&s, &lane(&[]));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("empty-harness-probe") && notes[0].contains("test = false"),
            "{notes:?}"
        );
        assert!(
            empty_harness_notes(&s, &lane(&[])).is_empty(),
            "named once per process"
        );
    }

    #[test]
    fn a_prepared_profile_plans_executions_and_its_universe() {
        let console = &crate::output::ConsoleSession::new();
        let mut fake = Fake::new(None);
        let prep = prepare_all(console, &[sweep("one")], true, &mut fake);
        assert!(prep.plan.complete, "{:?}", prep.plan.incomplete);
        let lane = &prep.plan.lanes[0];
        let tests: Vec<&str> = lane
            .inventory
            .executions()
            .iter()
            .map(|p| p.test.as_str())
            .collect();
        assert_eq!(
            tests,
            vec!["a"],
            "the ignored name is selected, not executed"
        );
        assert_eq!(lane.inventory.ignored_selected().len(), 1);
        assert_eq!(prep.plan.shapes.len(), 1);
        assert_eq!(prep.plan.shapes[0].universe.len(), 3);
        assert!(prep.plan.shapes[0].complete);
    }

    /// Validation case: a watchdog during preparation. The plan comes back -
    /// it is what the audit reads - but `complete = false`, with the stop on
    /// it, and nothing after the stop is prepared.
    #[test]
    fn a_stop_during_preparation_yields_an_incomplete_plan() {
        let console = &crate::output::ConsoleSession::new();
        let mut fake = Fake::new(Some("two"));
        let prep = prepare_all(
            console,
            &[sweep("one"), sweep("two"), sweep("three")],
            true,
            &mut fake,
        );
        assert!(!prep.plan.complete);
        assert!(
            prep.plan
                .incomplete
                .iter()
                .any(|m| m.as_str().contains("stopped")),
            "{:?}",
            prep.plan.incomplete
        );
        assert_eq!(
            fake.lanes_prepared,
            vec!["one"],
            "nothing is prepared after the stop"
        );
        assert!(matches!(
            &prep.plan.lanes[0].inventory,
            Inventory::Prepared { .. }
        ));
        assert!(matches!(
            &prep.plan.lanes[1].inventory,
            Inventory::Unavailable(_)
        ));
        assert!(matches!(
            &prep.plan.lanes[2].inventory,
            Inventory::Unavailable(_)
        ));
        assert!(matches!(prep.error, Some(DevError::Interrupted)));
    }

    /// A lane binary missing from its shape's universe is a plan that
    /// contradicts itself, and is marked rather than trusted.
    #[test]
    fn a_lane_binary_outside_the_universe_is_a_marker() {
        let console = &crate::output::ConsoleSession::new();
        struct Elsewhere;
        impl Preparer for Elsewhere {
            fn prepare(
                &mut self,
                console: &crate::output::ConsoleSession,
                s: &PlannedSweep,
                a: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                Fake::new(None).prepare(console, s, a)
            }
            fn universe(
                &mut self,
                _console: &crate::output::ConsoleSession,
                _: &PlannedSweep,
                _: &ResolutionRun,
                _: &LaneEnv,
            ) -> Result<Universe, DevError> {
                Ok(Universe::default())
            }
        }
        let prep = prepare_all(console, &[sweep("one")], true, &mut Elsewhere);
        assert!(!prep.plan.complete);
        assert!(matches!(
            &prep.plan.lanes[0].inventory,
            Inventory::Prepared { .. }
        ));
    }

    /// A lane's declared support builds run before its listings - a listing
    /// whose static constructor reads a support binary must see the one the
    /// lane runs with - and a support build that fails is the lane's marker,
    /// with nothing listed after it.
    #[test]
    fn support_builds_run_before_the_lanes_listings() {
        let console = &crate::output::ConsoleSession::new();
        let with_support = revise(sweep("one"), |decl| {
            decl.build_packages = vec!["server".into()];
        });
        let mut fake = Fake::new(None);
        let prep = prepare_all(
            console,
            std::slice::from_ref(&with_support),
            true,
            &mut fake,
        );
        assert!(prep.plan.complete, "{:?}", prep.plan.incomplete);
        assert_eq!(fake.lanes_prepared, vec!["support:one", "one"]);

        let mut failing = Fake {
            support_fails: true,
            ..Fake::new(None)
        };
        let prep = prepare_all(console, &[with_support], true, &mut failing);
        assert!(!prep.plan.complete);
        assert!(
            prep.plan
                .incomplete
                .iter()
                .any(|m| m.as_str().contains("support build failed")),
            "{:?}",
            prep.plan.incomplete
        );
        assert_eq!(
            failing.lanes_prepared,
            vec!["support:one"],
            "nothing is listed past a failed support build"
        );
    }

    /// Regression: a lane the CLI `-p` rules out of the test phase builds
    /// nothing in preparation. Its support binaries used to be compiled
    /// before the package rules were applied, so `-p x` against a sweep
    /// excluding `x` still built that sweep's `build_packages`.
    #[test]
    fn an_excluded_lane_builds_no_support_binaries() {
        let console = &crate::output::ConsoleSession::new();
        let excluded = revise(sweep("excluding"), |decl| {
            decl.build_packages = vec!["server".into()];
            decl.test_exclude_packages = vec!["x".into()];
        });
        let admitting = revise(sweep("admitting"), |decl| {
            decl.build_packages = vec!["server".into()];
        });
        let sweeps = [excluded, admitting];
        let mut fake = Fake::new(None);
        let prep = prepare_profile(
            console,
            &sweeps,
            &selected(console, &sweeps, &["x"]),
            false,
            false,
            &mut fake,
        );
        assert_eq!(
            fake.lanes_prepared,
            vec!["support:admitting", "admitting"],
            "the excluded lane's support build never ran"
        );
        let skipped = &prep.plan.lanes[0];
        assert!(
            skipped
                .inventory
                .skipped_reason()
                .unwrap()
                .contains("test_exclude_packages")
        );
        assert!(
            matches!(&skipped.inventory, Inventory::Skipped(_))
                && skipped.inventory.executions().is_empty()
        );
        assert!(
            prep.lanes.get(LaneIdx::new(0)).unwrap().is_none(),
            "nothing was prepared for it"
        );
        assert!(prep.plan.lanes[1].inventory.skipped_reason().is_none());
    }

    /// libtest refuses `--ignored` beside `--include-ignored`, so the
    /// ignored-only listing of a lane that lifts `#[ignore]` must drop the
    /// latter - or the lane cannot be prepared at all.
    #[test]
    fn the_ignored_listing_never_carries_include_ignored() {
        let args = ignored_listing_args(&["tests::", "--skip", "slow", "--include-ignored"]);
        assert_eq!(args, vec!["tests::", "--skip", "slow", "--ignored"]);
        assert_eq!(ignored_listing_args(&[]), vec!["--ignored"]);
        // A forwarded `--ignored` is replaced, not doubled: getopts refuses a
        // repeated flag, which failed the listing and so the preparation.
        assert_eq!(
            ignored_listing_args(&["--ignored", "t::"]),
            vec!["t::", "--ignored"]
        );
    }

    /// Validation case: a forwarded ignored flag counts. `brokkr check -- --
    /// --ignored` lists ignored tests only, and they must stay in the
    /// expected executions - the sweep's own typed filters alone said
    /// "exclude" and dropped every one of them.
    #[test]
    fn forwarded_ignored_flags_reach_the_lane_s_ignored_mode() {
        let plain = planned(crate::profile::SweepDecl::default());
        let forwarded = |args: &[&str]| args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(!lane_runs_ignored(&plain, &[]));
        assert!(lane_runs_ignored(&plain, &forwarded(&["--ignored"])));
        assert!(lane_runs_ignored(
            &plain,
            &forwarded(&["--include-ignored"])
        ));
        let lifting = revise(plain.clone(), |decl| {
            decl.filters = crate::profile::LaneFilters {
                include_ignored: true,
                ..Default::default()
            };
        });
        assert!(lane_runs_ignored(&lifting, &[]));
        // `--skip`'s value is never read as a flag.
        assert!(
            !plain
                .lane_filters()
                .runs_ignored_with(["--skip", "--ignored", "x"])
        );

        let mut p = PreparedLane::bare(LaneEnv::default());
        p.include_ignored = lane_runs_ignored(&plain, &forwarded(&["--ignored"]));
        assert!(
            p.include_ignored,
            "the lane executes the ignored tests it lists"
        );
        let b = PreparedBinary {
            binary: binary("suite"),
            unit: BinaryUnit::of(&binary("suite")),
            hash: "h".into(),
            unlisted: None,
            selected: vec!["slow".into()],
            ignored: ["slow".to_owned()].into_iter().collect(),
            benchmarks: Vec::new(),
            existence: None,
        };
        assert_eq!(b.executed(p.include_ignored).count(), 1);
    }

    /// Validation case: preparation runs on every partial check, so it must
    /// not execute a `harness = false` target to ask whether it lists. The
    /// executable here would leave a marker if it were run.
    #[test]
    fn a_harness_false_target_is_never_executed_to_list_it() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt as _;
        let dir = crate::test_scratch::scratch("prepare", "no_harness_listing");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[[test]]\nname = \"custom\"\nharness = false\n",
        )
        .unwrap();
        let marker = dir.join("RAN");
        let exe = dir.join("custom-1");
        std::fs::write(&exe, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let target = TestBinary {
            executable: exe.to_string_lossy().into_owned(),
            manifest_dir: dir.clone(),
            ..test_binary_for_tests("core", "test", "custom")
        };
        let runtime = DirectRuntime::for_tests(&dir, BuildRuntimeIndex::default());
        let inputs = LaneInputs {
            project: None,
            project_root: &dir,
            state_root: &dir,
            target_dir: &dir,
            allow_flags: &[],
            owners: no_owners(),
            commands: false,
            certifying: false,
            doctests: false,
            universe_selectors: &NO_UNIVERSE_SELECTORS,
        };
        let mut skipped = 0;
        let p = list_binary_or_unlisted(
            console,
            &inputs,
            &planned(crate::profile::SweepDecl::default()),
            &target,
            &[],
            &[],
            &runtime,
            &mut skipped,
            false,
            Digests::READ,
        )
        .unwrap();
        assert!(!marker.exists(), "the harness = false executable was run");
        let why = p.unlisted.expect("kept as unlisted");
        assert!(
            why.contains("harness = false") && why.contains("not run"),
            "{why}"
        );
        assert!(
            p.selected.is_empty() && !p.hash.is_empty(),
            "still in the inventory by identity"
        );
    }

    /// A `harness = false` target whose executable leaves a marker if run,
    /// with the inputs a listing needs.
    fn marker_harness(
        scratch: &str,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        TestBinary,
        DirectRuntime,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = crate::test_scratch::scratch("prepare", scratch);
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[[test]]\nname = \"custom\"\nharness = false\n",
        )
        .unwrap();
        let marker = dir.join("RAN");
        let exe = dir.join("custom-1");
        std::fs::write(&exe, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let target = TestBinary {
            executable: exe.to_string_lossy().into_owned(),
            manifest_dir: dir.clone(),
            ..test_binary_for_tests("core", "test", "custom")
        };
        let runtime = DirectRuntime::for_tests(&dir, BuildRuntimeIndex::default());
        (dir, marker, target, runtime)
    }

    /// An ownership index that knows no workspace: every site is foreign.
    fn no_owners() -> &'static crate::diagnostic::OwnerIndex {
        static OWNERS: std::sync::OnceLock<crate::diagnostic::OwnerIndex> =
            std::sync::OnceLock::new();
        OWNERS.get_or_init(|| {
            crate::diagnostic::OwnerIndex::from_metadata_at(
                Path::new("/"),
                Path::new("/"),
                &HashMap::new(),
                &HashMap::new(),
            )
        })
    }

    /// Two lanes of one build shape that select different targets: the
    /// shape's universe enumerates both lanes' selectors, so a `test = false`
    /// target either one names is in it. A doc-only lane contributes nothing.
    #[test]
    fn a_shapes_universe_enumerates_every_lanes_selectors() {
        let lane = |label: &str, targets: Vec<crate::profile::TargetSelector>| {
            planned(crate::profile::SweepDecl {
                label: label.into(),
                filters: crate::profile::LaneFilters {
                    targets,
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        let manual =
            crate::profile::TargetSelector::Test(crate::profile::TargetName::new("manual"));
        let sweeps = [
            lane("libs", vec![crate::profile::TargetSelector::Lib]),
            lane(
                "manual",
                vec![manual.clone(), crate::profile::TargetSelector::Lib],
            ),
            lane("plain", Vec::new()),
        ];
        let union = universe_selectors(&sweeps);
        assert_eq!(union.len(), 1, "one build shape");
        assert_eq!(
            union.values().next().unwrap(),
            &vec![crate::profile::TargetSelector::Lib, manual]
        );
    }

    fn inputs_in<'a>(dir: &'a Path, certifying: bool) -> LaneInputs<'a> {
        LaneInputs {
            project: None,
            project_root: dir,
            state_root: dir,
            target_dir: dir,
            allow_flags: &[],
            owners: no_owners(),
            commands: false,
            certifying,
            doctests: false,
            universe_selectors: &NO_UNIVERSE_SELECTORS,
        }
    }

    /// A `harness = false` target that answers `--list` the way libtest-mimic
    /// does (the terse listing, an empty one for `--ignored`), counting every
    /// invocation in `CALLS`.
    fn listing_harness(
        scratch: &str,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        TestBinary,
        DirectRuntime,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, _marker, mut target, runtime) = marker_harness(scratch);
        let calls = dir.join("CALLS");
        let exe = dir.join("custom-1");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho x >> {}\ncase \"$*\" in\n  *--ignored*) printf '\\n0 tests, 0 benchmarks\\n' ;;\n  \
                 *) printf 'alpha: test\\n\\n1 test, 0 benchmarks\\n' ;;\nesac\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        target.executable = exe.to_string_lossy().into_owned();
        (dir, calls, target, runtime)
    }

    /// The parallel and isolated lanes' preparation (the listing half of
    /// `prepare_direct`) lists a `harness = false` target exactly as before
    /// preparation existed - a custom harness with a valid listing is
    /// enumerated and its tests are the lane's selection. The listing does
    /// not depend on whether the lane certifies.
    #[test]
    fn direct_preparation_lists_a_harness_false_target_with_a_valid_listing() {
        let console = &crate::output::ConsoleSession::new();
        let (_dir, _calls, target, runtime) = listing_harness("direct_valid_harness_listing");
        let mut prepared = PreparedLane::bare(LaneEnv::default());
        let built = vec![(None, vec!["-p".to_owned(), "core".to_owned()], vec![target])];
        list_direct_binaries(
            console,
            &planned(crate::profile::SweepDecl {
                label: "par".into(),
                ..Default::default()
            }),
            built,
            &mut prepared,
            &[],
            &[],
            &runtime,
            false,
            Digests::READ,
        )
        .unwrap();
        let b = &prepared.resolutions[0].binaries[0];
        assert_eq!(b.selected, vec!["alpha".to_owned()]);
        assert!(b.unlisted.is_none() && b.executed(false).count() == 1);
    }

    /// On the checked route a listed binary's identity is the snapshot's
    /// digest, not a fresh read, and a binary outside the snapshot is refused:
    /// its digest would be one no check covers.
    #[test]
    fn a_checked_listing_records_the_snapshots_digest_and_refuses_an_uncovered_binary() {
        let console = &crate::output::ConsoleSession::new();
        let (_dir, _calls, target, runtime) = listing_harness("checked_listing_digest");
        let sweep = planned(crate::profile::SweepDecl {
            label: "par".into(),
            ..Default::default()
        });
        let built = || {
            vec![(
                None,
                vec!["-p".to_owned(), "core".to_owned()],
                vec![target.clone()],
            )]
        };
        let snapshot: Snapshot = vec![(target.executable.clone(), "from-the-snapshot".to_owned())];
        let mut prepared = PreparedLane::bare(LaneEnv::default());
        list_direct_binaries(
            console,
            &sweep,
            built(),
            &mut prepared,
            &[],
            &[],
            &runtime,
            false,
            Digests::from_snapshot(&snapshot),
        )
        .unwrap();
        assert_eq!(
            prepared.resolutions[0].binaries[0].hash,
            "from-the-snapshot"
        );

        let elsewhere: Snapshot = vec![("/elsewhere".to_owned(), "h".to_owned())];
        let mut prepared = PreparedLane::bare(LaneEnv::default());
        let err = list_direct_binaries(
            console,
            &sweep,
            built(),
            &mut prepared,
            &[],
            &[],
            &runtime,
            false,
            Digests::from_snapshot(&elsewhere),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not in the lane's snapshot"), "{err}");
    }

    /// A custom harness that does not answer `--list` with a libtest listing
    /// fails the direct lane's preparation cleanly, as enumeration always has.
    #[test]
    fn direct_preparation_fails_cleanly_on_a_harness_false_target_without_a_listing() {
        let console = &crate::output::ConsoleSession::new();
        let (_dir, marker, target, runtime) = marker_harness("direct_invalid_harness_listing");
        let mut prepared = PreparedLane::bare(LaneEnv::default());
        let built = vec![(None, vec!["-p".to_owned(), "core".to_owned()], vec![target])];
        let err = list_direct_binaries(
            console,
            &planned(crate::profile::SweepDecl {
                label: "par".into(),
                ..Default::default()
            }),
            built,
            &mut prepared,
            &[],
            &[],
            &runtime,
            false,
            Digests::READ,
        )
        .unwrap_err()
        .to_string();
        assert!(marker.exists(), "it was asked, as before");
        assert!(err.contains("failing command:"), "{err}");
        assert!(
            err.contains("did not produce a complete libtest listing"),
            "{err}"
        );
        assert!(prepared.resolutions.is_empty());
    }

    /// A certifying serial lane lists a custom harness like any binary.
    #[test]
    fn a_certifying_serial_lane_lists_a_harness_false_target() {
        let console = &crate::output::ConsoleSession::new();
        let (dir, _calls, target, runtime) = listing_harness("serial_certifying_harness_listing");
        let mut skipped = 0;
        let p = list_binary_or_unlisted(
            console,
            &inputs_in(&dir, true),
            &planned(crate::profile::SweepDecl {
                label: "ser".into(),
                ..Default::default()
            }),
            &target,
            &[],
            &[],
            &runtime,
            &mut skipped,
            false,
            Digests::READ,
        )
        .unwrap();
        assert_eq!(p.selected, vec!["alpha".to_owned()]);
        assert!(p.unlisted.is_none());
    }

    /// The certifying universe lists every binary of the shape, a custom
    /// harness included.
    #[test]
    fn the_universe_lists_a_harness_false_target() {
        let console = &crate::output::ConsoleSession::new();
        let (_dir, _calls, target, runtime) = listing_harness("universe_harness_listing");
        let u =
            universe_from_binaries(console, std::slice::from_ref(&target), &[], &runtime).unwrap();
        assert_eq!(u.binaries[0].1, vec!["alpha".to_owned()]);
    }

    /// A lane whose up-front preparation failed outside a claim is not
    /// prepared a second time when it runs: that would execute every binary's
    /// `--list` again. The recorded failure is reported instead, and the
    /// preparer is not consulted.
    #[test]
    fn a_failed_preparation_is_not_retried_when_the_lane_runs() {
        let console = &crate::output::ConsoleSession::new();
        struct Failing(usize);
        impl Preparer for Failing {
            fn prepare(
                &mut self,
                console: &crate::output::ConsoleSession,
                _: &PlannedSweep,
                _: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                self.0 += 1;
                Err(DevError::ReportedDiagnostic(
                    console.report_error("failing command: ./custom --list".into()),
                ))
            }
            fn universe(
                &mut self,
                _console: &crate::output::ConsoleSession,
                _: &PlannedSweep,
                _: &ResolutionRun,
                _: &LaneEnv,
            ) -> Result<Universe, DevError> {
                Ok(Universe::default())
            }
        }
        let mut failing = Failing(0);
        let sweep = sweep("one");
        let selection = selected(console, std::slice::from_ref(&sweep), &[]);
        let prep = prepare_profile(
            console,
            std::slice::from_ref(&sweep),
            &selection,
            false,
            false,
            &mut failing,
        );
        assert_eq!(failing.0, 1);
        let record = prep
            .lanes
            .get(LaneIdx::new(0))
            .unwrap()
            .as_ref()
            .expect("the failure is recorded on the lane");
        assert!(
            record
                .prepare_failed
                .as_ref()
                .unwrap()
                .held
                .iter()
                .any(|l| l.contains("./custom --list"))
        );

        let dir = crate::test_scratch::scratch("prepare", "no_retry_after_failed_preparation");
        let tap = LaneTap::new(0);
        let err = run_test_lane(
            console,
            &LaneArgs {
                project: None,
                project_root: &dir,
                state_root: &dir,
                target_dir: &dir,
                sweep: &sweep,
                attempt: selection.attempt(LaneIdx::new(0)).unwrap(),
                extra_args: &[],
                allow_flags: &[],
                doctests: false,
                multi: false,
                commands: false,
                certifying: false,
            },
            Some(record),
            no_owners(),
            &tap,
            None,
            &mut TestAllowNotes::new(&[], &[]),
        )
        .unwrap_err();
        // Preparing again would have gone to cargo in the empty scratch dir and
        // failed differently; this is the recorded error.
        assert!(matches!(err, DevError::ReportedDiagnostic(_)), "{err}");
        assert_eq!(err.to_string(), "failing command: ./custom --list");
    }

    #[test]
    fn deferred_preparation_keeps_the_original_error_without_captured_output() {
        let console = &crate::output::ConsoleSession::new();
        let error = std::sync::Arc::new(DevError::io_at(
            "read test artifact",
            Path::new("artifact"),
            std::io::Error::from_raw_os_error(libc::EACCES),
        ));
        let failure = PrepareFailure {
            held: Vec::new(),
            error: std::sync::Arc::clone(&error),
        };
        let report = failure.report(console);
        assert!(report.has_pending_diagnostic());
        assert!(std::ptr::eq(report.original(), error.as_ref()));
    }

    fn written(dir: &Path, name: &str, body: &[u8]) -> TestBinary {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        TestBinary {
            executable: path.to_string_lossy().into_owned(),
            ..test_binary_for_tests("core", "test", name)
        }
    }

    fn prepared_from(
        dir: &Path,
        binaries: &[(&str, &[u8])],
        resolutions: &[Option<&str>],
    ) -> PreparedLane {
        let mut p = PreparedLane::bare(LaneEnv::default());
        for (r, (name, body)) in resolutions.iter().zip(binaries) {
            let b = written(dir, name, body);
            p.resolutions.push(PreparedResolution {
                resolution: r.map(str::to_owned),
                selection: Vec::new(),
                binaries: vec![PreparedBinary {
                    unit: BinaryUnit::of(&b),
                    hash: hash_file(Path::new(&b.executable)).unwrap(),
                    unlisted: None,
                    binary: b,
                    selected: vec!["t".into()],
                    ignored: BTreeSet::new(),
                    benchmarks: Vec::new(),
                    existence: None,
                }],
            });
        }
        p
    }

    /// Verification hashes after EVERY resolution is rebuilt: a later
    /// resolution's build that rewrites an earlier one's binary in place is
    /// drift, where hashing each resolution right after its own build
    /// certified the file the next build then replaced.
    #[test]
    fn verification_hashes_after_every_resolution_is_built() {
        let dir = crate::test_scratch::scratch("prepare", "verify_after_all_builds");
        let p = prepared_from(
            &dir,
            &[("a", b"a planned"), ("b", b"b planned")],
            &[Some("pa"), Some("pb")],
        );
        let a_path = dir.join("a");
        let mut builds = 0;
        let s = sweep("one");
        let err = verify_lane_with(
            &s,
            &p,
            |r| {
                builds += 1;
                // The second resolution's build clobbers the first's binary.
                if r.resolution.as_deref() == Some("pb") {
                    std::fs::write(&a_path, b"another shape's a").unwrap();
                }
                let b = r.binaries[0].binary.clone();
                Ok((vec![b], BuildRuntimeIndex::default()))
            },
            &[],
        )
        .unwrap_err()
        .to_string();
        assert_eq!(builds, 2);
        assert!(err.contains("different content"), "{err}");

        // Untouched, the same plan verifies.
        let dir = crate::test_scratch::scratch("prepare", "verify_untouched");
        let p = prepared_from(&dir, &[("a", b"a planned")], &[None]);
        verify_lane_with(
            &s,
            &p,
            |r| {
                Ok((
                    vec![r.binaries[0].binary.clone()],
                    BuildRuntimeIndex::default(),
                ))
            },
            &[],
        )
        .unwrap();
    }

    /// A `build_packages` support executable (outside the test selection,
    /// reached through `BROKKR_TEST_BIN_DIR`, named by no test build's stream)
    /// is part of the plan: the profile hashes it after the lane is built,
    /// and a lane whose support binary was rebuilt since does not run.
    #[test]
    fn support_executables_are_planned_and_verified() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("prepare", "support_verified");
        let server = dir.join("server");
        std::fs::write(&server, b"planned server").unwrap();
        let support = vec![SupportArtifact {
            package: "server".into(),
            target: "server".into(),
            executable: server.to_string_lossy().into_owned(),
        }];
        let with_support = revise(sweep("one"), |decl| {
            decl.build_packages = vec!["server".into()];
        });
        let mut fake = Fake {
            support_artifacts: support.clone(),
            ..Fake::new(None)
        };
        let prep = prepare_all(
            console,
            std::slice::from_ref(&with_support),
            true,
            &mut fake,
        );
        let lane = prep.lanes.get(LaneIdx::new(0)).unwrap().as_ref().unwrap();
        assert_eq!(
            lane.support_fingerprint.len(),
            1,
            "{:?}",
            lane.support_fingerprint
        );

        let mut p = prepared_from(&dir, &[("a", b"a planned")], &[None]);
        p.support_fingerprint = lane.support_fingerprint.clone();
        let build = |r: &PreparedResolution| {
            Ok((
                vec![r.binaries[0].binary.clone()],
                BuildRuntimeIndex::default(),
            ))
        };
        verify_lane_with(&with_support, &p, build, &support).unwrap();
        std::fs::write(&server, b"another lane's server").unwrap();
        let err = verify_lane_with(&with_support, &p, build, &support)
            .unwrap_err()
            .to_string();
        assert!(err.contains("support build"), "{err}");
        // A support build that now produces nothing is drift too.
        let err = verify_lane_with(&with_support, &p, build, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("support build"), "{err}");
    }

    /// The launch envelope is verified with the executables: a support bin
    /// behind `CARGO_BIN_EXE_<name>` rebuilt with other content since the plan
    /// is drift, though every test executable is unchanged.
    #[test]
    fn verification_covers_the_runtime_index() {
        let dir = crate::test_scratch::scratch("prepare", "verify_runtime_index");
        let mut p = prepared_from(&dir, &[("a", b"a planned")], &[None]);
        let support = dir.join("server");
        std::fs::write(&support, b"planned server").unwrap();
        let index = || {
            let mut i = BuildRuntimeIndex::default();
            i.bin_exes.insert(
                "pkg-id".into(),
                vec![("server".into(), support.to_string_lossy().into_owned())],
            );
            i
        };
        p.runtime_fingerprint = Some(index().fingerprint().unwrap());
        let s = sweep("one");
        let build = |r: &PreparedResolution| Ok((vec![r.binaries[0].binary.clone()], index()));
        verify_lane_with(&s, &p, build, &[]).unwrap();
        std::fs::write(&support, b"another shape's server").unwrap();
        let err = verify_lane_with(&s, &p, build, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("launch envelope"), "{err}");
    }

    /// The doctest obligation comes from the selected targets' metadata. A
    /// library with `test = true, doctest = false` has a harness and no
    /// doctests - requiring a rustdoc stream there failed a healthy carrier;
    /// one with `test = false, doctest = true` has doctests and no harness -
    /// a carrier presenting no rustdoc stream there counted as completed.
    #[test]
    fn the_doctest_obligation_follows_cargo_metadata_not_harnesses() {
        let console = &crate::output::ConsoleSession::new();
        let lib = |name: &str, test: bool, doctest: bool| {
            serde_json::json!({
                "id": format!("path+file:///x/{name}#{name}@0.1.0"),
                "name": name,
                "targets": [{
                    "name": name, "kind": ["lib"], "crate_types": ["lib"],
                    "test": test, "doctest": doctest,
                }],
            })
        };
        let meta = serde_json::json!({
            "packages": [
                lib("harness_only", true, false),
                lib("doc_only", false, true),
                {
                    "id": "path+file:///x/cdy#cdy@0.1.0", "name": "cdy",
                    "targets": [{ "name": "cdy", "kind": ["cdylib"], "crate_types": ["cdylib"], "doctest": true }],
                },
            ],
            "workspace_members": [
                "path+file:///x/harness_only#harness_only@0.1.0",
                "path+file:///x/doc_only#doc_only@0.1.0",
                "path+file:///x/cdy#cdy@0.1.0",
            ],
            "workspace_default_members": ["path+file:///x/harness_only#harness_only@0.1.0"],
        });
        let meta: crate::cargo::metadata::CargoMetadata = serde_json::from_value(meta).unwrap();
        let facts = DocFacts::from_metadata(&meta);
        let only = |pkg: &str| Selection::Explicit(vec![pkg.into()]);
        assert!(
            !facts.obliges(&only("harness_only")),
            "a library harness without doctests obliges nothing"
        );
        assert!(
            facts.obliges(&only("doc_only")),
            "doctests without a library harness oblige a stream"
        );
        assert!(!facts.obliges(&only("cdy")), "rustdoc tests no cdylib");
        // The default selection is the default members; an exclusion list is
        // the whole workspace less it; an override replaces both.
        assert!(!facts.obliges(&Selection::Bare));
        assert!(facts.obliges(&Selection::WorkspaceExcluding(vec!["cdy".into()])));
        let narrowed = selected(
            console,
            &[planned(crate::profile::SweepDecl::default())],
            &["doc_only"],
        );
        assert!(facts.obliges(narrowed.attempt(LaneIdx::new(0)).unwrap().selection()));
    }

    /// Validation case: cargo-mediated parallelism on the serial lane is
    /// refused under a complete claim, pointing at the attributable lane.
    #[test]
    fn cargo_mediated_parallelism_is_refused_under_complete() {
        let parallel_serial = planned(crate::profile::SweepDecl {
            label: "threaded".into(),
            lane_exec: crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::CargoDefault,
            },
            ..Default::default()
        });
        let err = refuse_unattributable_serial(&parallel_serial, &LaneEnv::default(), &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("parallel = { budget = N }"), "{err}");
        let serial = planned(crate::profile::SweepDecl {
            label: "serial".into(),
            lane_exec: crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::Watchdogged,
            },
            ..Default::default()
        });
        // The serial sweep passes the parallelism check; whether the shim can
        // run on this host is the second check, decided by the environment.
        let second = refuse_unattributable_serial(&serial, &LaneEnv::default(), &[]);
        assert!(
            second.as_ref().is_ok() || second.unwrap_err().to_string().contains("cannot isolate")
        );
    }

    /// brokkr#48 end to end: a non-certifying run whose lane carries an
    /// unfiltered listing keeps a skip naming a test that no longer exists on
    /// the prepared profile, where it fails a green test phase, and not as
    /// policy - the plan's dead filters stay empty.
    #[test]
    fn a_partial_run_keeps_a_dead_skip_outside_the_plan() {
        let console = &crate::output::ConsoleSession::new();
        struct Listed(Fake);
        impl Preparer for Listed {
            fn prepare(
                &mut self,
                console: &crate::output::ConsoleSession,
                s: &PlannedSweep,
                a: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                let mut p = self.0.prepare(console, s, a)?;
                for b in p.resolutions.iter_mut().flat_map(|r| r.binaries.iter_mut()) {
                    b.existence = Some(Ok(Existence {
                        all: vec!["a".into(), "slow".into()],
                        ignored: BTreeSet::new(),
                    }));
                }
                Ok(p)
            }
            fn universe(
                &mut self,
                _console: &crate::output::ConsoleSession,
                _: &PlannedSweep,
                _: &ResolutionRun,
                _: &LaneEnv,
            ) -> Result<Universe, DevError> {
                Err(DevError::Build("asked for a universe".into()))
            }
        }
        let skip = |pattern: &str| DeclaredFilter {
            kind: FilterKind::Skip,
            pattern: pattern.into(),
            package: None,
            origin: crate::profile::FilterOrigin::Profile("full".into()),
        };
        let serial = planned(crate::profile::SweepDecl {
            label: "all".into(),
            filters: crate::profile::LaneFilters {
                filters: vec![skip("renamed_away"), skip("slow")],
                ..Default::default()
            },
            ..Default::default()
        });
        let sweeps = [serial];
        let prep = prepare_all(console, &sweeps, false, &mut Listed(Fake::new(None)));
        assert!(prep.error.is_none(), "{:?}", prep.error);
        assert!(prep.plan.dead_filters.is_empty(), "not policy");
        assert_eq!(prep.dead_filters.len(), 1, "{:?}", prep.dead_filters);
        assert!(
            prep.dead_filters[0]
                .label
                .to_string()
                .contains("renamed_away")
        );
    }

    /// A lane that cannot be attributed to binaries: inventory unavailable.
    struct Blind;
    impl Preparer for Blind {
        fn prepare(
            &mut self,
            _console: &crate::output::ConsoleSession,
            _: &PlannedSweep,
            _: &Attempt,
        ) -> Result<PreparedLane, DevError> {
            Ok(PreparedLane::without_inventory(
                LaneEnv::default(),
                UnavailableReason::CargoThreaded,
            ))
        }
        fn universe(
            &mut self,
            _console: &crate::output::ConsoleSession,
            _: &PlannedSweep,
            _: &ResolutionRun,
            _: &LaneEnv,
        ) -> Result<Universe, DevError> {
            Err(DevError::Build(
                "a non-certifying run enumerates no universe".into(),
            ))
        }
    }

    /// Validation case: every run prepares its inventory - executions,
    /// artifacts with their content hashes - without the policy universe,
    /// which only a certifying claim enumerates (the `Blind` preparer's
    /// universe would fail the test if it were asked for).
    #[test]
    fn a_partial_run_prepares_an_inventory_without_a_policy_universe() {
        let console = &crate::output::ConsoleSession::new();
        struct NoUniverse(Fake);
        impl Preparer for NoUniverse {
            fn prepare(
                &mut self,
                console: &crate::output::ConsoleSession,
                s: &PlannedSweep,
                a: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                self.0.prepare(console, s, a)
            }
            fn universe(
                &mut self,
                _console: &crate::output::ConsoleSession,
                _: &PlannedSweep,
                _: &ResolutionRun,
                _: &LaneEnv,
            ) -> Result<Universe, DevError> {
                Err(DevError::Build("asked for a universe".into()))
            }
        }
        let serial = planned(crate::profile::SweepDecl {
            label: "serial".into(),
            ..Default::default()
        });
        let prep = prepare_all(console, &[serial], false, &mut NoUniverse(Fake::new(None)));
        assert!(prep.error.is_none(), "{:?}", prep.error);
        assert!(prep.plan.complete, "{:?}", prep.plan.incomplete);
        assert!(!prep.plan.certifying);
        assert!(
            prep.plan.shapes.is_empty() && prep.plan.dead_filters.is_empty(),
            "policy is for certifying runs"
        );
        let lane = &prep.plan.lanes[0];
        assert!(matches!(&lane.inventory, Inventory::Prepared { .. }));
        assert_eq!(
            lane.inventory.executions().len(),
            1,
            "the ignored name is selected, not executed"
        );
        assert_eq!(lane.inventory.artifacts().len(), 1);
        assert_eq!(
            lane.inventory.artifacts()[0].hash.as_str(),
            "h",
            "the artifact's identity is recorded on every run"
        );
    }

    /// Validation case: a lane with no attribution reports its inventory
    /// unavailable - with the reason and no executions - instead of
    /// inventing names, and the run is not refused for it.
    #[test]
    fn an_unattributable_lane_has_no_inventory_and_is_not_refused() {
        let console = &crate::output::ConsoleSession::new();
        let threaded = planned(crate::profile::SweepDecl {
            label: "threaded".into(),
            lane_exec: crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::CargoDefault,
            },
            ..Default::default()
        });
        let prep = prepare_all(console, &[threaded], false, &mut Blind);
        assert!(
            prep.error.is_none(),
            "unavailable by design is not a failure: {:?}",
            prep.error
        );
        let lane = &prep.plan.lanes[0];
        assert!(matches!(&lane.inventory, Inventory::Unavailable(_)));
        assert!(
            lane.inventory
                .unavailable_reason()
                .unwrap()
                .to_string()
                .contains("one output stream")
        );
        assert!(lane.inventory.executions().is_empty() && lane.inventory.artifacts().is_empty());
        assert!(!prep.plan.complete, "a plan with a blind lane is not whole");
        assert!(
            prep.lanes.get(LaneIdx::new(0)).unwrap().is_some(),
            "the lane still runs, through cargo"
        );
    }

    /// Outside a certifying claim a lane that fails to prepare is a lane with
    /// no inventory, its error held back for the lane to print itself; under
    /// a claim it is the failure it always was.
    #[test]
    fn a_preparation_failure_degrades_outside_a_claim_and_fails_inside_one() {
        let console = &crate::output::ConsoleSession::new();
        struct Failing;
        impl Preparer for Failing {
            fn prepare(
                &mut self,
                console: &crate::output::ConsoleSession,
                _: &PlannedSweep,
                _: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                Err(DevError::ReportedDiagnostic(console.report_error(
                    "failing command: cargo test --no-run".into(),
                )))
            }
            fn universe(
                &mut self,
                _console: &crate::output::ConsoleSession,
                _: &PlannedSweep,
                _: &ResolutionRun,
                _: &LaneEnv,
            ) -> Result<Universe, DevError> {
                Ok(Universe::default())
            }
        }
        let partial = prepare_all(console, &[sweep("one")], false, &mut Failing);
        let lane = &partial.plan.lanes[0];
        assert!(
            lane.inventory
                .unavailable_reason()
                .unwrap()
                .to_string()
                .contains("failing command: cargo test --no-run"),
            "{:?}",
            lane.inventory
        );
        assert!(
            partial
                .lanes
                .get(LaneIdx::new(0))
                .and_then(Option::as_ref)
                .is_some_and(|l| l.prepare_failed.is_some()),
            "the failure is recorded for the lane to report, not prepared again"
        );
        assert!(!partial.plan.complete);
        let certifying = prepare_all(console, &[sweep("one")], true, &mut Failing);
        assert!(certifying.error.is_some());
    }

    /// A binary that answers no libtest listing is kept with the reason, not
    /// at the cost of the lane's whole inventory.
    #[test]
    fn an_unlisted_binary_is_recorded_on_the_lane() {
        let console = &crate::output::ConsoleSession::new();
        struct Custom;
        impl Preparer for Custom {
            fn prepare(
                &mut self,
                console: &crate::output::ConsoleSession,
                s: &PlannedSweep,
                a: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                let mut p = Fake::new(None).prepare(console, s, a)?;
                let b = test_binary_for_tests("core", "test", "custom");
                p.resolutions[0].binaries.push(PreparedBinary {
                    unit: BinaryUnit::of(&b),
                    binary: b,
                    hash: "c".into(),
                    unlisted: Some("did not produce a complete libtest listing".into()),
                    selected: Vec::new(),
                    ignored: BTreeSet::new(),
                    benchmarks: Vec::new(),
                    existence: None,
                });
                Ok(p)
            }
            fn universe(
                &mut self,
                _console: &crate::output::ConsoleSession,
                _: &PlannedSweep,
                _: &ResolutionRun,
                _: &LaneEnv,
            ) -> Result<Universe, DevError> {
                Ok(Universe::default())
            }
        }
        let prep = prepare_all(console, &[sweep("one")], false, &mut Custom);
        let lane = &prep.plan.lanes[0];
        assert_eq!(lane.inventory.unlisted().len(), 1);
        assert_eq!(lane.inventory.unlisted()[0].0.as_str(), "core::custom");
        assert_eq!(
            lane.inventory.artifacts().len(),
            2,
            "the unlisted binary's identity is still recorded"
        );
        assert!(
            lane.inventory
                .executions()
                .iter()
                .all(|p| p.unit.target != "custom")
        );
        assert!(!prep.plan.complete);
    }
}
