//! The `prepare` phase: the whole invocation planned before any test runs.
//!
//! Two products come out of it, and they are kept apart in code because they are
//! different claims.
//!
//! - The EXECUTION INVENTORY: every enumerable lane (serial, parallel,
//!   isolated, nextest - doctests are not enumerable) is prepared up front, its
//!   shape built (the same `cargo test --no-run` the lane itself uses), every
//!   binary listed under the launch envelope execution will use, its selection
//!   and the executions it implies recorded, a content hash of every test
//!   executable taken. Prepared for EVERY run, not only certifying ones: the
//!   whole invocation up front is what lets a kill in one binary name the
//!   tests of the binaries and lanes after it. A lane that cannot be
//!   attributed to binaries (cargo-mediated parallelism, a serial lane with no
//!   harness shim) is the one thing a non-certifying run keeps that a
//!   certifying one refuses; its inventory is reported unavailable, with the
//!   reason, and nothing is made up for it.
//! - The POLICY UNIVERSE: every test of each required shape, exclusions, filter
//!   liveness. Only under `certifies = "complete"`, whose claim it is.
//!
//! The certifying restrictions (`LaneInputs::certifying`) are therefore a
//! separate switch from preparing at all: refusing the unattributable lanes,
//! enumerating universes, holding each lane to its plan before it runs.
//!
//! Preparing up front is also what separates the two claims the audit used to
//! mix. Policy coverage is a property of what the profile SELECTS, so it must
//! not depend on how far the test phase got: a lane a fail-fast never reached
//! still selects its pairs, and its executions surface as unobserved rather
//! than its pairs as orphaned. And it is what makes the audit possible after a
//! watchdog kill at all - the old audit enumerated after the test phase, which
//! the raised shutdown flag forbids.
//!
//! The lanes then CONSUME the prepared selection rather than re-enumerating.
//! Where an up-front preparation failed, the lanes that need a selection to
//! execute (parallel, isolated, nextest) prepare their own just before they
//! run, through the same code.
//!
//! This module is the sequencing owner. A lane's authoritative build completes
//! every resolution first; the snapshot taken straight after it supplies the
//! digests the lane is hashed with, before any binary is listed; the drift
//! recheck follows the listing and decides whether the lane is accepted. It
//! also constructs every lane record, the engine lane's included
//! (`PreparedLane::from_nextest`). Its children own the steps it orders, each
//! step's own internal order included, but never the order between steps: a
//! lane's target and environment (`lane_env`), the doctest facts the planner
//! also reads (`doc_facts`), a shape's policy universe and its enumeration
//! (`universe`), listing a lane's built binaries (`listing`), and the
//! snapshot and the drift comparison a lane is accepted and rechecked by
//! (`verify`).

mod doc_facts;
#[cfg(test)]
mod fixtures;
mod lane_env;
mod listing;
mod universe;
mod verify;

pub(crate) use doc_facts::{
    DocFacts, sweep_doc_facts, workspace_doc_facts, workspace_doc_metadata,
};
pub(crate) use lane_env::{
    LaneEnv, TestAllowPlacement, announce_target_hosts, lane_env, refuse_target_runner,
    refuse_target_sweep_args, resolve_sweep_target, sweep_target_facts,
};
pub(super) use listing::lane_filter_args;
use listing::{ListingPolicy, ListingRequest, list_resolutions, wants_existence};
pub(super) use universe::{LaneUniverse, UniverseEnumeration};
pub(crate) use universe::{NO_UNIVERSE_SELECTORS, Universe, UniverseSelectors, universe_selectors};
use universe::{build_universe, enumerate_universes, list_universe};
pub(super) use verify::drift_error;
use verify::take_snapshot;
#[cfg(test)]
pub(super) use verify::verify_lane_with;
pub(crate) use verify::{Digests, DriftCheck, Snapshot, lane_drift_of, snapshot_drift};

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::artifacts::{BuildRuntimeIndex, TestBinary, parse_test_binaries};
use super::cargo_call::test_binaries_as_selected;
use super::concurrency::{run_grouped, target_dir_key, target_dir_key_with_env};
use super::direct_runtime::{DirectRuntime, refuse_configured_runner_with_config};
use super::phase_type::Phase;
use super::runtime_budget;
use super::selection::{
    Attempt, CargoSelectionPurpose, CargoTargetSelector, ForwardedArgs, LaneEntry, PhaseSelection,
    Resolution, ResolutionRun, ShapeId, cargo_selection_args, lane_kind,
    lane_selects_only_doctests, reject_direct_execution_args, reject_forwarded_package_selectors,
    serial_target_args,
};
use super::serial_lane::serial_shim_fallback_with_config;
use super::support::{
    SupportArtifact, run_sweep_pre_build, support_fingerprint_with, verify_support_paths,
};
use super::targets::{configured_domain, package_selectors, require_targets, resolution_packages};
use super::{
    AccountingPlan, BinaryId, BinaryUnit, DeadFilterRecord, Inventory, LaneIdx, LaneKind,
    LaneRecord, Lanes, NextestAssembly, NextestBuilt, NextestPrepared, PairId, PlannedArtifact,
    UnavailableReason, advisory_dead_filters, assemble_nextest_lane, build_nextest,
    judge_policy_universes, lane_runs_doctests_with_args, new_run_id, prepare_nextest,
    report_certifying_failure, shape_id,
};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::PlannedSweep;
use crate::project::Project;
use crate::test_runner::{self, HashSite};

/// The run-wide inputs a lane needs to be prepared or executed.
pub(crate) struct LaneInputs<'a> {
    pub(crate) project: Option<Project>,
    pub(crate) project_root: &'a Path,
    pub(crate) state_root: &'a Path,
    pub(crate) target_dir: &'a Path,
    pub(crate) allow_flags: &'a [String],
    /// Who owns a diagnostic site, for the warnings a build reports.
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
    /// filter-liveness judgement (`listing::existence_listing`). `None` means no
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
    /// Whether the lane executes `name`, one it selects: an ignored test
    /// runs only where the lane lifts `#[ignore]`.
    pub(crate) fn executes(&self, name: &str, include_ignored: bool) -> bool {
        include_ignored || !self.ignored.contains(name)
    }

    /// The names this lane executes, out of its selection.
    pub(crate) fn executed(&self, include_ignored: bool) -> impl Iterator<Item = &String> {
        self.selected
            .iter()
            .filter(move |n| self.executes(n, include_ignored))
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
    /// Each Cargo invocation supplies its own launch environment.
    runtimes: HashMap<Option<String>, DirectRuntime>,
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
    /// The fingerprint of a nextest lane's one runtime index
    /// ([`BuildRuntimeIndex::fingerprint`]), compared with a fresh build's
    /// when the lane is re-verified. Libtest lanes keep theirs per resolution
    /// in [`Self::resolution_fingerprints`].
    pub(crate) runtime_fingerprint: Option<Vec<String>>,
    /// The executables the lane's `build_packages` pre-builds produced, by
    /// package, target, path and content ([`super::support::support_fingerprint`]), hashed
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
    /// index: each resolution is its own `cargo test`, whose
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
    /// The failure itself.
    pub(super) fn error(&self) -> &DevError {
        &self.error
    }

    /// Report the failure once, with the diagnostics held back with it.
    pub(super) fn report(&self, console: &ConsoleSession) -> DevError {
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

    /// Accept an engine lane's assembly as the lane's record: its one
    /// resolution and binaries, the engine payload execution runs from, and
    /// what its re-verification holds the build to.
    pub(super) fn from_nextest(env: &LaneEnv, sweep: &PlannedSweep, lane: NextestAssembly) -> Self {
        let mut prepared = Self::bare(env.clone());
        prepared.env.host_wrapper = lane.engine.host_wrapper();
        prepared.runtime_fingerprint = lane.runtime_fingerprint;
        // The prepared set left the excluded binaries out; the re-verification
        // must too, or a rebuild reads them as artifacts the plan never held.
        prepared.target_exclusions = sweep.filters.exclude.clone();
        prepared.include_ignored = sweep.filters.include_ignored;
        prepared.libtest_extra.extend(lane.test_name);
        prepared.enumerated = lane.enumerated;
        prepared.resolutions.push(PreparedResolution {
            resolution: None,
            selection: lane.selection,
            binaries: lane.binaries,
        });
        prepared.nextest = Some(lane.engine);
        prepared
    }

    /// Record a lane's listed inventory ([`listing::list_resolutions`]).
    fn record_listing(&mut self, listed: listing::Listed) {
        let listing::Listed {
            enumerated,
            pkg_skipped,
            resolutions,
            target_exclusions,
        } = listed;
        self.enumerated = enumerated;
        self.pkg_skipped = pkg_skipped;
        self.resolutions = resolutions;
        self.target_exclusions = target_exclusions;
    }

    pub(crate) fn bare(env: LaneEnv) -> Self {
        Self {
            env,
            include_ignored: false,
            pkg_skipped: 0,
            resolutions: Vec::new(),
            target_filters: Vec::new(),
            target_exclusions: Vec::new(),
            runtimes: HashMap::new(),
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

    pub(super) fn runtime_for(
        &self,
        resolution: &Option<String>,
    ) -> Result<&DirectRuntime, DevError> {
        self.runtimes.get(resolution).ok_or_else(|| {
            DevError::Internal(format!(
                "missing launch environment for resolution {resolution:?}"
            ))
        })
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

/// What a package-mode lane does with a package that has none of the sweep's
/// configured targets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Untargeted {
    /// Build its default test set, as the parallel and isolated lanes
    /// document. Listing the package in `packages` asks for that compile, and
    /// a test of another package may spawn a binary the build leaves behind.
    /// The lane then runs none of it, because it executes only the binaries
    /// its selectors keep. A selector forwarded for one run asks for less, so
    /// it skips the package instead.
    Build,
    /// Skip it. A serial lane runs whatever the argv it hands cargo builds.
    Skip,
}

/// The complete cargo selection of each of a libtest lane's resolutions, in
/// `attempt` order. In package mode every selector is first held to the
/// packages it may name, then each resolution gets the ones its package has.
/// `None` skips a resolution: handing cargo no target flags would run its
/// default set.
#[allow(
    clippy::too_many_arguments,
    reason = "These are the lane's planned request and what its executor makes of it."
)]
pub(super) fn lane_selections(
    console: &ConsoleSession,
    root: &Path,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    forwarded: &ForwardedArgs,
    env: &LaneEnv,
    defaults: &[String],
    untargeted: Untargeted,
) -> Result<Vec<Option<Vec<String>>>, DevError> {
    let explicit = super::selection::serial_has_explicit_targets(sweep, forwarded);
    let metadata = if explicit && attempt.runs().iter().any(|r| r.resolution.is_some()) {
        Some(crate::cargo::metadata::load(
            console,
            root,
            crate::cargo::metadata::Query::workspace(),
            &env.refs(),
            None,
        )?)
    } else {
        None
    };
    project_selections(
        sweep,
        attempt,
        forwarded,
        &env.config_args,
        metadata.as_deref(),
        defaults,
        untargeted,
    )
}

/// [`lane_selections`] against the workspace metadata, given when the lane
/// projects target selectors onto its packages.
fn project_selections(
    sweep: &PlannedSweep,
    attempt: &Attempt,
    forwarded: &ForwardedArgs,
    config_args: &[String],
    metadata: Option<&crate::cargo::metadata::CargoMetadata>,
    defaults: &[String],
    untargeted: Untargeted,
) -> Result<Vec<Option<Vec<String>>>, DevError> {
    // Each run's members. When one run's operand selects no member, cargo has
    // to judge the lane: a direct one narrows the default set, and a serial one
    // leaves the selectors as they are.
    let packages = metadata.and_then(|meta| {
        attempt
            .runs()
            .iter()
            .map(|run| resolution_packages(&run.selection, meta))
            .collect::<Option<Vec<_>>>()
    });
    if let (Some(meta), Some(packages)) = (metadata, &packages) {
        let configured = sweep.lane_filters().targets.iter();
        require_targets(
            sweep,
            configured.map(CargoTargetSelector::from),
            &configured_domain(sweep, meta),
        )?;
        require_targets(
            sweep,
            forwarded.target_selectors().cloned(),
            &packages.concat(),
        )?;
    }
    let builds_untargeted = untargeted == Untargeted::Build && !forwarded.has_target_selector();
    let mut selections = Vec::with_capacity(attempt.runs().len());
    for (index, run) in attempt.runs().iter().enumerate() {
        let mut args = config_args.to_vec();
        args.extend(cargo_selection_args(
            sweep,
            run,
            sweep.cargo_profile(),
            CargoSelectionPurpose::Shape,
        ));
        let targets = match packages.as_ref().and_then(|found| found.get(index)) {
            // A glob can put a package that has the targets and one that has
            // none in a single run. Only the default set still builds the
            // second, which `Untargeted::Build` promises.
            Some(packages) if builds_untargeted && packages.len() > 1 => None,
            Some(packages) => package_selectors(sweep, forwarded, packages),
            None if metadata.is_some() && builds_untargeted => None,
            None => {
                let mut whole = sweep.lane_filters().cargo_args();
                whole.extend_from_slice(forwarded.cargo());
                Some(whole)
            }
        };
        match targets {
            Some(targets) => args.extend(targets),
            None if builds_untargeted => {
                args.extend_from_slice(forwarded.cargo());
                args.push("--tests".into());
            }
            None => {
                selections.push(None);
                continue;
            }
        }
        args.extend_from_slice(defaults);
        selections.push(Some(args));
    }
    // A `-p` can leave only packages the sweep's selectors do not reach. A
    // lane that skipped everything must not read as one that passed.
    if !selections.is_empty() && selections.iter().all(Option::is_none) {
        return Err(DevError::Config(format!(
            "sweep '{}': zero tests ran - none of the packages selected for this run has a \
             target the sweep selects",
            sweep.label
        )));
    }
    Ok(selections)
}

/// Cargo passes its positional TESTNAME ahead of the arguments after `--`.
pub(super) fn forwarded_harness_args(forwarded: &ForwardedArgs) -> Vec<String> {
    forwarded
        .positional_test_name()
        .map(str::to_owned)
        .into_iter()
        .chain(forwarded.libtest().iter().cloned())
        .collect()
}

/// Whether a lane executes the ignored tests it selects, from its complete
/// launch argv: the sweep's positional filters and libtest args and whatever
/// was forwarded after `--` ([`listing::lane_filter_args`]). Resolved from all
/// of it, because a forwarded `--ignored` changes which tests the lane
/// executes exactly as a profile's `include_ignored` does. The value of
/// `--skip` is never read as a flag.
fn lane_runs_ignored(sweep: &PlannedSweep, libtest_extra: &[String]) -> bool {
    sweep
        .lane_filters()
        .runs_ignored_with(libtest_extra.iter().map(String::as_str))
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
        (LaneKind::Nextest, Some(ShapeBuild::Nextest(built))) => PreparedLane::from_nextest(
            env,
            sweep,
            assemble_nextest_lane(
                console,
                inputs,
                sweep,
                built.selection.clone(),
                env,
                &built.as_build(),
                digests,
            )
            .inspect_err(|e| report_certifying_failure(console, inputs, sweep, attempt, e))?,
        ),
        (LaneKind::Nextest, _) => PreparedLane::from_nextest(
            env,
            sweep,
            prepare_nextest(console, inputs, sweep, attempt, extra_args, env)?,
        ),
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

/// Fingerprint after all builds and before listing. Only file contents and
/// lane settings are shared across independent Cargo invocations.
fn prepare_runtimes(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    prepared: &mut PreparedLane,
    by_resolution: Vec<(Option<String>, BuildRuntimeIndex)>,
    digests: Digests<'_>,
) -> Result<(), DevError> {
    let env = &prepared.env;
    let env_refs = env.refs();
    prepared.resolution_fingerprints =
        verify::resolution_fingerprints(&by_resolution, digests, HashSite::RuntimeIndex)?;
    let base = DirectRuntime::load_with_config(
        console,
        inputs.project_root,
        &env_refs,
        BuildRuntimeIndex::default(),
        env.launch_config.clone(),
        env.target.clone(),
        env.chain.files()?,
    )?;
    for (resolution, index) in by_resolution {
        prepared.runtimes.insert(resolution, base.with_index(index));
    }
    Ok(())
}

/// The libtest lanes' build: every resolution, with its own runtime index.
pub(crate) struct CargoBuilt {
    built: BuiltResolutions,
    by_resolution: Vec<(Option<String>, BuildRuntimeIndex)>,
}

impl CargoBuilt {
    fn tracked_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .built
            .iter()
            .flat_map(|(_, _, bins)| bins.iter().map(|b| b.executable.clone()))
            .collect();
        for (_, index) in &self.by_resolution {
            out.extend(index.bin_exe_paths());
        }
        out
    }
}

/// Build every resolution of a libtest lane. Each selection spells one
/// resolution's complete cargo selection, target args included, and the
/// build runs exactly it, so the saved selection is the argv every rebuild
/// uses. `warn` is the sweep whose build warnings are reported from here, for
/// a lane whose execution runs no cargo that would report them.
fn build_resolutions(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    attempt: &Attempt,
    env_refs: &[(&str, &str)],
    warn: Option<&str>,
    selections: Vec<Option<Vec<String>>>,
) -> Result<CargoBuilt, DevError> {
    let mut built: BuiltResolutions = Vec::new();
    let mut by_resolution = Vec::new();
    // Under package mode one prebuild PER PACKAGE, never a batched multi-`-p`:
    // the batched graph is observably not the N independent resolutions the
    // mode exists for, so it would enumerate binaries no run uses.
    for (run, selection) in attempt.runs().iter().zip(selections) {
        let Some(selection) = selection else {
            continue;
        };
        let (binaries, idx) = test_binaries_as_selected(
            console,
            inputs.project_root,
            &selection,
            env_refs,
            inputs.commands,
            warn.map(|sweep| (sweep, inputs.owners)),
        )?;
        by_resolution.push((run.resolution.clone(), idx));
        built.push((run.resolution.clone(), selection, binaries));
    }
    Ok(CargoBuilt {
        built,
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
        by_resolution,
    } = built;
    let mut prepared = PreparedLane::bare(env.clone());
    prepare_runtimes(console, inputs, &mut prepared, by_resolution, digests)?;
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
    let request = ListingRequest {
        sweep,
        libtest_extra,
        target_filters: &prepared.target_filters,
        env_refs: &env_refs,
        runtime: &|resolution| prepared.runtime_for(resolution),
        existence: wants_existence(inputs.certifying, sweep, libtest_extra) && !runs_doctests,
        digests,
    };
    let policy = if inputs.certifying {
        ListingPolicy::CertifyingSerial
    } else {
        ListingPolicy::PartialSerial
    };
    let listed = list_resolutions(console, &request, policy, built)?;
    prepared.record_listing(listed);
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
    let defaults = serial_target_args(sweep, inputs.doctests, &forwarded);
    let selections = lane_selections(
        console,
        inputs.project_root,
        sweep,
        attempt,
        &forwarded,
        env,
        &defaults,
        Untargeted::Skip,
    )?;
    // The lane's own `cargo test` says this build's warnings.
    build_resolutions(console, inputs, attempt, &env.refs(), None, selections)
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
    // `--tests` builds lib, bins and integration harnesses. A selection that
    // already names a target must not be broadened: Cargo unions selection
    // flags.
    let defaults = if super::selection::serial_has_explicit_targets(sweep, &forwarded) {
        Vec::new()
    } else {
        vec!["--tests".into()]
    };
    let selections = lane_selections(
        console,
        inputs.project_root,
        sweep,
        attempt,
        &forwarded,
        env,
        &defaults,
        Untargeted::Build,
    )?;
    let warn = Some(sweep.label.as_str());
    build_resolutions(console, inputs, attempt, &env.refs(), warn, selections)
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
    let CargoBuilt {
        built,
        by_resolution,
    } = built;
    let mut prepared = PreparedLane::bare(env.clone());
    prepare_runtimes(console, inputs, &mut prepared, by_resolution, digests)?;
    prepared.include_ignored = lane_runs_ignored(sweep, &libtest_extra);
    // The sweep's own target selectors UNION with any the caller supplied,
    // matching cargo's semantics for repeated selection flags. Under package
    // mode each per-package prebuild carried only the selectors its package
    // has (`lane_selections`), and this is what drops the default set of a
    // package that has none.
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
    let request = ListingRequest {
        sweep,
        libtest_extra: &libtest_extra,
        target_filters: &prepared.target_filters,
        env_refs: &env_refs,
        runtime: &|resolution| prepared.runtime_for(resolution),
        existence: wants_existence(inputs.certifying, sweep, &libtest_extra),
        digests,
    };
    let listed = list_resolutions(console, &request, ListingPolicy::Direct, built)?;
    prepared.record_listing(listed);
    Ok(prepared)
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
        lane_idx: LaneIdx,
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
    /// By invocation lane index: the warm-up verdict, with the errors its attempt held
    /// back (replayed when the lane is prepared).
    lanes: HashMap<LaneIdx, Warmup>,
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
    ProfileBuilds::from_outcomes(outcomes)
}

type Warmup = (Result<(), DevError>, Vec<String>);

impl ProfileBuilds {
    fn from_outcomes(outcomes: Vec<(usize, Option<Result<Warmup, DevError>>)>) -> Self {
        let mut out = Self::default();
        for (i, outcome) in outcomes {
            if let Some(Ok(entry)) = outcome {
                out.lanes.insert(LaneIdx::new(i), entry);
            }
        }
        out
    }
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
        Snapshot::default()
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
    /// The forwarded `-- ...` args, which narrow what a lane selects and so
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
        lane_idx: LaneIdx,
        sweep: &PlannedSweep,
        attempt: &Attempt,
    ) -> Result<PreparedLane, DevError> {
        let _timer =
            runtime_budget::measure(runtime_budget::Work::Sweep, Phase::Prepare, &sweep.label);
        if let Some((warmed, held)) = self.builds.lanes.remove(&lane_idx) {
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
    let narrows = listing::lane_filter_args(sweep, &prepared.libtest_extra)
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
            let mut prepared = preparer.prepare(console, lane_idx, sweep, lane_attempt)?;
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
                    if binary.executes(name, prepared.include_ignored) {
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
        let enumeration =
            enumerate_universes(console, sweeps, selection, &lanes, preparer, &mut error);
        plan.incomplete
            .extend(enumeration.incomplete.iter().cloned().map(Into::into));
        judge_policy_universes(sweeps, &mut plan, &lanes, enumeration);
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

    use super::super::*;
    use super::fixtures::{binary, planned, prepared_from, revise, selected, sweep};
    use super::*;
    use crate::check_cmd::test_phase::{LaneArgs, TestAllowNotes, run_test_lane};
    use crate::profile::{DeclaredFilter, FilterKind};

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
    fn warm_up_keeps_both_occurrences_in_either_failure_order() {
        for failed in 0..2 {
            let outcomes = (0..2)
                .map(|i| {
                    let result = if i == failed {
                        Err(DevError::Build("failed".into()))
                    } else {
                        Ok(())
                    };
                    (i, Some(Ok((result, vec![i.to_string()]))))
                })
                .collect();
            let mut builds = ProfileBuilds::from_outcomes(outcomes);
            for i in 0..2 {
                let (result, held) = builds.lanes.remove(&LaneIdx::new(i)).unwrap();
                assert_eq!(result.is_err(), i == failed);
                assert_eq!(held, vec![i.to_string()]);
            }
        }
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
            _: LaneIdx,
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
                lane_idx: LaneIdx,
                s: &PlannedSweep,
                a: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                Fake::new(None).prepare(console, lane_idx, s, a)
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
                _: LaneIdx,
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

        let dir = crate::test_scratch::SCRATCH.dir("prepare", "no_retry_after_failed_preparation");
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

    /// A `build_packages` support executable (outside the test selection,
    /// reached through `BROKKR_TEST_BIN_DIR`, named by no test build's stream)
    /// is part of the plan: the profile hashes it after the lane is built,
    /// and a lane whose support binary was rebuilt since does not run.
    #[test]
    fn support_executables_are_planned_and_verified() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("prepare", "support_verified");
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
                lane_idx: LaneIdx,
                s: &PlannedSweep,
                a: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                let mut p = self.0.prepare(console, lane_idx, s, a)?;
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
            _: LaneIdx,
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
                lane_idx: LaneIdx,
                s: &PlannedSweep,
                a: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                self.0.prepare(console, lane_idx, s, a)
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
                _: LaneIdx,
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
                lane_idx: LaneIdx,
                s: &PlannedSweep,
                a: &Attempt,
            ) -> Result<PreparedLane, DevError> {
                let mut p = Fake::new(None).prepare(console, lane_idx, s, a)?;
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

#[cfg(test)]
mod package_prebuild_tests {
    #![allow(clippy::unwrap_used)]
    use super::super::selection::SelectionPhase;
    use super::super::{FeatureOracle, LaneIdx};
    use super::*;
    use crate::profile::{LaneFilters, SweepDecl, TargetName, TargetSelector};

    /// A package with none of the configured targets is still built by a
    /// direct lane and skipped by a serial one, `-p` narrows the run without
    /// making the other package's selector stale, and a serial lane left with
    /// nothing fails.
    #[test]
    fn a_package_without_a_configured_target_builds_only_in_a_direct_lane() {
        let console = &ConsoleSession::new();
        let json = r#"{
            "packages": [
                {"name": "a", "id": "path+file:///w/a#0.1.0", "targets": [
                    {"name": "stack", "kind": ["test"], "src_path": "/w/a/tests/stack.rs"}]},
                {"name": "b", "id": "path+file:///w/b#0.1.0", "targets": [
                    {"name": "tool", "kind": ["bin"], "src_path": "/w/b/src/main.rs"}]}
            ],
            "workspace_members": ["path+file:///w/a#0.1.0", "path+file:///w/b#0.1.0"],
            "resolve": null
        }"#;
        let meta: crate::cargo::metadata::CargoMetadata = serde_json::from_str(json).unwrap();
        let sweep = PlannedSweep::from(SweepDecl {
            label: "pkg".into(),
            packages: vec!["a".into(), "b".into()],
            feature_unification: crate::config::FeatureUnification::Package,
            filters: LaneFilters {
                targets: vec![TargetSelector::Test(TargetName::new("stack"))],
                ..Default::default()
            },
            ..Default::default()
        });
        let project = |cli: &[&str], forwarded: &[&str], untargeted| {
            let strings = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
            let selection = PhaseSelection::for_check(
                console,
                SelectionPhase::Test,
                std::slice::from_ref(&sweep),
                &strings(cli),
                &FeatureOracle::unavailable(),
            )
            .unwrap();
            let attempt = selection.attempt(LaneIdx::new(0)).unwrap();
            let forwarded = ForwardedArgs::parse(&strings(forwarded));
            project_selections(
                &sweep,
                attempt,
                &forwarded,
                &[],
                Some(&meta),
                &[],
                untargeted,
            )
        };
        let ends = |args: &Option<Vec<String>>, tail: &[&str]| {
            args.as_ref().is_some_and(|args| {
                args.iter()
                    .rev()
                    .zip(tail.iter().rev())
                    .all(|(a, b)| a == b)
            })
        };

        let direct = project(&[], &[], Untargeted::Build).unwrap();
        assert!(ends(&direct[0], &["--test", "stack"]), "{direct:?}");
        assert!(ends(&direct[1], &["--tests"]), "{direct:?}");
        let serial = project(&[], &[], Untargeted::Skip).unwrap();
        assert!(ends(&serial[0], &["--test", "stack"]), "{serial:?}");
        assert_eq!(serial[1], None);
        // A forwarded selector asks for that target alone.
        let narrowed = project(&[], &["--test", "stack"], Untargeted::Build).unwrap();
        assert_eq!(narrowed[1], None);

        assert!(project(&["b"], &[], Untargeted::Build).is_ok());
        assert!(project(&["b"], &[], Untargeted::Skip).is_err());
        assert!(project(&[], &["--test", "gone"], Untargeted::Build).is_err());
    }

    /// A package-mode lane over package specs and globs projects its selectors
    /// onto the members they select, as it does for names.
    #[test]
    fn a_package_mode_operand_carries_the_selectors_its_members_have() {
        let console = &ConsoleSession::new();
        let package = |name: &str, target: &str| {
            serde_json::json!({
                "name": name, "version": "1.2.3", "id": format!("path+file:///w/{name}#1.2.3"),
                "manifest_path": format!("/w/{name}/Cargo.toml"),
                "targets": [{ "name": target, "kind": ["test"] }],
            })
        };
        let meta: crate::cargo::metadata::CargoMetadata =
            serde_json::from_value(serde_json::json!({
                "packages": [package("foo", "stack"), package("foo-srv", "other"), package("bar", "other")],
                "workspace_members": [
                    "path+file:///w/foo#1.2.3", "path+file:///w/foo-srv#1.2.3", "path+file:///w/bar#1.2.3",
                ],
            }))
            .unwrap();
        // The target arguments of each run, after its package and unification.
        let project = |packages: &[&str], untargeted| -> Vec<Option<Vec<String>>> {
            let sweep = PlannedSweep::from(SweepDecl {
                label: "pkg".into(),
                packages: packages.iter().map(|p| (*p).to_owned()).collect(),
                feature_unification: crate::config::FeatureUnification::Package,
                filters: LaneFilters {
                    targets: vec![TargetSelector::Test(TargetName::new("stack"))],
                    ..Default::default()
                },
                ..Default::default()
            });
            let selection = PhaseSelection::for_check(
                console,
                SelectionPhase::Test,
                std::slice::from_ref(&sweep),
                &[],
                &FeatureOracle::unavailable(),
            )
            .unwrap();
            let attempt = selection.attempt(LaneIdx::new(0)).unwrap();
            let none = ForwardedArgs::parse(&[]);
            project_selections(&sweep, attempt, &none, &[], Some(&meta), &[], untargeted)
                .unwrap()
                .into_iter()
                .map(|args| {
                    let args = args?;
                    let from = args.iter().position(|a| a.starts_with("--test"))?;
                    Some(args[from..].to_vec())
                })
                .collect()
        };
        let targeted = || Some(vec!["--test".to_owned(), "stack".to_owned()]);
        let default = || Some(vec!["--tests".to_owned()]);

        let lane = ["foo@1.2", "ba*"];
        assert_eq!(project(&lane, Untargeted::Build), [targeted(), default()]);
        assert_eq!(project(&lane, Untargeted::Skip), [targeted(), None]);
        // `foo-srv` has no such target, and a direct lane owes its compile.
        assert_eq!(project(&["foo*"], Untargeted::Build), [default()]);
        assert_eq!(project(&["foo*"], Untargeted::Skip), [targeted()]);
        // An operand that selects no member leaves the lane to cargo, so the
        // run beside it is not projected away.
        let unknown = ["foo", "bar@9"];
        assert_eq!(
            project(&unknown, Untargeted::Skip),
            [targeted(), targeted()]
        );
        assert_eq!(project(&unknown, Untargeted::Build), [default(), default()]);
    }
}
