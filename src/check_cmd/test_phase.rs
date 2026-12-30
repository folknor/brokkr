//! The test-phase driver: runs each prepared lane, keeps the fail-fast
//! accounting and writes each lane's stop record. A red lane stops the phase;
//! within a serial lane, a red package resolution does not stop the rest.

use std::path::Path;

use super::failures::{FailedHow, Failure};
use super::isolate::run_isolated_sweep;
use super::nextest_lane::run_nextest_sweep;
use super::parallel::run_parallel_sweep;
use super::prepare::{
    LaneEnv, LaneInputs, NO_UNIVERSE_SELECTORS, PreparedLane, TestAllowPlacement, drift_error,
    lane_drift_of, lane_env, prepare_lane, refuse_target_sweep_args, snapshot_drift,
};
use super::report::{describes_briefly, flush_warnings, note_failure, print_test_line};
use super::reporter::{describe_sweep, describe_sweep_briefly};
use super::selection::{
    Attempt, ForwardedArgs, LaneEntry, PhaseSelection, ReachLedger, Resolution, lane_kind,
};
use super::serial_lane::{
    GateCheck, SerialObserve, SerialPlan, SerialShim, run_one_test_sweep,
    serial_shim_fallback_with_config,
};
use super::support::{SupportArtifact, run_sweep_pre_build};
use super::watchdog::phase_elapsed;
use super::{
    JournalRecord, LaneIdx, LaneKind, LaneTap, Lanes, Phase, Termination, TerminationCause,
    TerminationScope, TerminationSummary, TestTiming, journal_append, lane_runs_doctests,
    record_run_stop, runtime_budget,
};
use crate::build;
use crate::config::{LintsConfig, SitedAllow};
use crate::diagnostic::OwnerIndex;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::{LaneExec, PlannedSweep};
use crate::project::Project;

/// The run-wide inputs of the test phase.
pub(super) struct TestPhaseArgs<'a> {
    pub(super) project: Option<Project>,
    pub(super) project_root: &'a Path,
    pub(super) state_root: &'a Path,
    pub(super) sweeps: &'a [PlannedSweep],
    /// The test phase's selection, aligned with `sweeps`.
    pub(super) selection: &'a PhaseSelection,
    pub(super) doctests: bool,
    pub(super) commands: bool,
    pub(super) extra_args: &'a [String],
    pub(super) lints: &'a LintsConfig,
    /// The run is held to a `certifies = "complete"` claim.
    pub(super) certifying: bool,
}

/// Preserve the distinction between a lane whose tests failed and an
/// operational error. The phase uses that distinction for fail-fast journal
/// records and the final verdict; matching a `DevError` message would make
/// either behavior depend on user-visible text.
pub(super) enum TestPhaseFailure {
    TestsFailed,
    Error(DevError),
}

impl From<DevError> for TestPhaseFailure {
    fn from(error: DevError) -> Self {
        Self::Error(error)
    }
}

/// Report the placements of lanes the test phase reaches. The actual
/// placement decides the notice, including for a serial fallback that had
/// no prepared inventory. Each destination is logged once and the inert
/// fallback gets at most one console warning.
pub(super) struct TestAllowNotes<'a> {
    flags: &'a [String],
    widened: &'static str,
    destinations: Vec<String>,
    warned: bool,
}

impl<'a> TestAllowNotes<'a> {
    pub(super) fn new(flags: &'a [String], allow_exact: &[SitedAllow]) -> Self {
        let widened = if allow_exact
            .iter()
            .any(|s| crate::config::lints::reaches_test_build(&s.lint))
        {
            "; allow_exact applies build-wide here"
        } else {
            ""
        };
        Self {
            flags,
            widened,
            destinations: Vec::new(),
            warned: false,
        }
    }

    fn report(
        &mut self,
        console: &ConsoleSession,
        sweep: &PlannedSweep,
        placement: Option<&TestAllowPlacement>,
    ) {
        let Some(placement) = placement else { return };
        if !self.destinations.contains(&placement.destination) {
            let lints = self
                .flags
                .iter()
                .filter(|f| *f != "-A")
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            console.detail(&format!(
                "test: allowing {lints} via {} ([lints]{})",
                placement.destination, self.widened
            ));
            self.destinations.push(placement.destination.clone());
        }
        if placement.may_be_inert && !self.warned {
            self.warned = true;
            console.warn(&format!(
                "[lints] allows ride `{}` for sweep '{}', but Cargo may use a matching \
                 `target.*.rustflags` table instead. If it does, those allows have no effect.",
                placement.destination, sweep.label
            ));
        }
    }
}

/// Iterate the lanes the test selection attempts, pre-building each sweep's
/// `build_packages` and then running `cargo test` for it. Fails fast on the
/// first sweep that fails (build or test), mirroring how the clippy phase
/// short-circuits on a non-zero status. A "nothing reached" refusal was
/// reported before preparation, so this phase never meets one.
///
/// `prepared` is the plan's per-lane preparation under a complete claim. Every
/// lane journals what it observes; a lane the fail-fast never reaches has
/// that recorded as a termination too, so its planned executions read as
/// unobserved for a stated reason. `stop` receives the termination that
/// decided the phase, when one did.
#[allow(clippy::too_many_lines)]
pub(super) fn run_test_phase(
    console: &ConsoleSession,
    t: &TestPhaseArgs<'_>,
    prepared: Option<&Lanes<Option<PreparedLane>>>,
    mut timings: Option<&mut Vec<TestTiming>>,
    ledger: &mut ReachLedger,
    stop: &mut Option<TerminationSummary>,
) -> Result<(), TestPhaseFailure> {
    let TestPhaseArgs {
        project: _,
        project_root,
        state_root,
        sweeps,
        selection,
        doctests,
        commands,
        extra_args,
        lints,
        certifying,
    } = *t;
    let project = t.project.clone();
    let multi = sweeps.len() > 1;
    let allow_flags = crate::config::lints::test_phase_allow_flags(lints);
    let mut allow_notes = TestAllowNotes::new(&allow_flags, &lints.allow_exact);
    // `brokkr check`'s test phase runs `cargo test` in the dev profile
    // unless the sweep's `[[check]] profile` says otherwise, so each
    // sweep's `build_packages` artefacts land in that profile's
    // `<target>/` subdirectory. Tests that spawn the just-rebuilt binary
    // read BROKKR_TEST_BIN_DIR to skip the `cfg!(debug_assertions)`
    // profile guess (which silently lies when a workspace pins
    // `[profile.test]` overrides, and now also when a sweep opts into
    // release).
    let info = build::project_info(console, project_root)?;
    let owners = OwnerIndex::from_metadata_at(
        &info.workspace_root,
        project_root,
        &info.workspace_members,
        &info.member_manifests,
    );
    let target_dir = info.target_dir;

    let mut sweeps_run = 0usize;
    let mut outcome: Result<(), TestPhaseFailure> = Ok(());
    // Lanes run strictly one after another, deliberately. Overlapping them
    // under one budget was weighed and declined: by default it changes what a
    // multi-entry config means (a non-parallel entry is the serial lane, the
    // fail-fast order, an existing budget's in-flight count); even opt-in,
    // lanes sharing a target dir overwrite each other's uplifted executables,
    // a drifted lane would rebuild beside running tests, and two lanes over
    // one package would run the same test beside itself. Disjoint
    // package-scoped feature sweeps fold into one `feature_unification =
    // "package"` entry instead; docs/brokkr.toml.sweeps.md says how.
    for (i, sweep) in sweeps.iter().enumerate() {
        // The CLI `-p` set intersected with the sweep's selection when the
        // selection was built: ruled-out packages are dropped with a note, and
        // the lane is excluded only when nothing survives. Logged only: `-p`
        // is this invocation's doing, so `check` announced it once, up front
        // (`announce_package_rules`), rather than once per phase.
        let lane_idx = LaneIdx::new(i);
        let attempt = match selection.entry(lane_idx) {
            Some(LaneEntry::Attempt(a)) => a,
            other => {
                let reason = other.and_then(LaneEntry::skip_reason).unwrap_or_default();
                console.detail(&format!("test {}: skipped ({reason})", sweep.label));
                continue;
            }
        };
        for note in attempt.notes() {
            console.detail(&format!("test {}: {note} (dropped)", sweep.label));
        }
        sweeps_run += 1;
        // Record before the run: the sweep is reached, pass or fail. A sweep
        // the loop never reaches (an earlier one failed fast) stays unreached.
        ledger.reach(sweep);

        let tap = LaneTap::for_check(i, &sweep.label);
        tap.record(JournalRecord::LaneStarted { lane: i });
        let wall = runtime_budget::measure(runtime_budget::Work::Lane, Phase::Test, &sweep.label);
        let lane = run_test_lane(
            console,
            &LaneArgs {
                project: project.clone(),
                project_root,
                state_root,
                target_dir: &target_dir,
                sweep,
                attempt,
                extra_args,
                allow_flags: &allow_flags,
                doctests,
                multi,
                commands,
                certifying,
            },
            prepared
                .and_then(|p| p.get(lane_idx))
                .and_then(Option::as_ref),
            &owners,
            &tap,
            timings.as_deref_mut(),
            &mut allow_notes,
        );
        // The parallel lane's failures, and any whose own report an error cut
        // short.
        tap.report_failures(console);
        let failure = |resolution, test, how| Failure {
            phase: Phase::Test,
            sweep: sweep.label.clone(),
            resolution,
            test,
            how,
        };
        for failed in tap.failed_tests() {
            let failed = failure(failed.resolution, Some(failed.test), failed.how);
            note_failure(console, failed);
        }
        // A stop that ended the lane is no failure of its sweep.
        if !matches!(lane, Ok(true) | Err(DevError::Interrupted)) {
            note_failure(console, failure(None, None, FailedHow::Failed));
        }
        // A failed finish vetoes accounting even if the observation stream
        // happened to contain passing terminals for all planned tests.
        tap.finish(matches!(lane, Ok(true)));
        drop(wall);
        tap.collect_runtime();
        // A green run never printed this sweep's shape, so a failure leaving
        // the lane - a red test, or any error: a pre-build, a lane refusal, a
        // spawn failure - names it here, once, whatever path it took.
        let failed = match lane {
            Ok(true) => None,
            Ok(false) => Some(TestPhaseFailure::TestsFailed),
            Err(e) => Some(TestPhaseFailure::Error(e)),
        };
        // Every failed lane ends this loop; even an ordinary nextest `Ok(false)`
        // does not advance to another sweep. Timeouts return `Err` so their
        // per-test stop reason survives instead of becoming a generic red run.
        if let Some(e) = failed {
            let describe = if describes_briefly(console) {
                describe_sweep_briefly
            } else {
                describe_sweep
            };
            console.error(&format!(
                "test {}: {}",
                sweep.label,
                describe(
                    sweep,
                    true,
                    attempt.selection(),
                    attempt.described_features()
                )
            ));
            let attempted = |l: usize| {
                selection
                    .entry(LaneIdx::new(l))
                    .is_some_and(|entry| entry.attempt().is_some())
            };
            let decisive = record_phase_stop(i, sweeps.len(), &e, &tap, attempted);
            let label = |l: usize| sweeps.get(l).map(|s| s.label.clone());
            *stop = decisive.as_ref().map(|d| TerminationSummary::of(d, label));
            outcome = Err(e);
            break;
        }
    }

    // Held warnings print either way: a warning from a sweep that passed
    // before a later one failed is still a warning.
    flush_warnings(console, sweeps_run);
    outcome?;

    print_test_line(console, sweeps_run, phase_elapsed());
    Ok(())
}

/// Record why the test phase stopped at lane `failed`, and return the
/// termination that decided it.
///
/// - A lane whose tests failed stops the phase by fail-fast: every later lane
///   the phase would have attempted is recorded as stopped by it, so its
///   planned executions are unobserved for that stated reason, not for none.
///   A lane the selection excluded expects nothing and was stopped by
///   nothing; recording it would name it as the stop's scope. With no later
///   attempted lane, nothing was cut short and there is no termination.
/// - A stop (interrupt, phase watchdog) is the run's.
/// - Anything else that ends the phase - a blown budget, a refusal - is the
///   run's too, carrying the lane's own decisive termination when it recorded
///   one: a per-test timeout stops brokkr, and everything after it is
///   unobserved because of that timeout.
fn record_phase_stop(
    failed: usize,
    lanes: usize,
    e: &TestPhaseFailure,
    tap: &LaneTap,
    attempted: impl Fn(usize) -> bool,
) -> Option<Termination> {
    let own = tap.decisive_termination();
    match e {
        TestPhaseFailure::TestsFailed => {
            let mut first = None;
            for lane in fail_fast_casualties(failed, lanes, attempted) {
                let t = Termination {
                    scope: TerminationScope::Lane,
                    lane: Some(lane),
                    stream: None,
                    cause: TerminationCause::FailFast,
                    test: None,
                    charged: None,
                };
                journal_append(&JournalRecord::Terminated(t.clone()));
                first.get_or_insert(t);
            }
            own.or(first)
        }
        TestPhaseFailure::Error(other) => record_run_stop(other, own),
    }
}

/// The lanes a fail-fast at `failed` stops: every later one the phase would
/// have attempted.
fn fail_fast_casualties(
    failed: usize,
    lanes: usize,
    attempted: impl Fn(usize) -> bool,
) -> Vec<usize> {
    (failed + 1..lanes).filter(|&l| attempted(l)).collect()
}

/// The ordinary (non-parallel, non-isolated) test lane: one `cargo test` per
/// cargo RESOLUTION.
///
/// A package-mode sweep tests each of its packages alone, because a batched
/// multi-`-p` run resolves a graph none of them install under. Every other mode
/// yields a single unscoped resolution, so this is one iteration and the argv
/// is what it always was.
///
/// `prepared` is the lane's plan: each resolution's harnesses attribute to it,
/// and under a complete profile are held to it through the strict shim.
/// `gated` is set when the lane's builds are verified at their gate rather
/// than by a rebuild before the lane: the support executables each
/// resolution's build is held to beside its own artifacts ([`GateCheck`]).
#[allow(clippy::too_many_arguments)]
fn run_sequential_resolutions(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    env: &LaneEnv,
    owners: &OwnerIndex,
    // (doctests, multi, commands, certifying)
    flags: (bool, bool, bool, bool),
    mut timings: Option<&mut Vec<TestTiming>>,
    prepared: Option<&PreparedLane>,
    gated: Option<&[SupportArtifact]>,
    shim: &SerialShim,
    tap: &LaneTap,
) -> Result<bool, DevError> {
    let mut all_passed = true;
    // Doc-only and unattributed runs have no binary inventory to replay.
    let selections = if let Some(lane) = prepared
        && lane.unavailable.is_none()
        && !lane.resolutions.is_empty()
    {
        attempt
            .runs()
            .iter()
            .map(|run| {
                lane.resolutions
                    .iter()
                    .find(|r| r.resolution == run.resolution)
                    .map(|r| r.selection.clone())
            })
            .collect()
    } else {
        let forwarded = ForwardedArgs::parse(extra_args);
        let defaults = super::selection::serial_target_args(sweep, flags.0, &forwarded);
        super::prepare::lane_selections(
            console,
            project_root,
            sweep,
            attempt,
            &forwarded,
            env,
            &defaults,
            super::prepare::Untargeted::Skip,
        )?
    };
    for (run, selection) in attempt.runs().iter().zip(selections) {
        let Some(selection) = selection else {
            continue;
        };
        let resolution = run.resolution.clone();
        // A derived carrier runs exactly the resolutions that owe doctests: a
        // package-mode lane's bin-only package has no library for `--doc`,
        // and cargo refuses one before any rustdoc could be declined.
        if sweep.origin.is_derived_carrier()
            && prepared.is_some_and(|p| {
                !p.doc_required
                    .contains(&Resolution::from_option(resolution.as_deref()))
            })
        {
            continue;
        }
        let plan = prepared.map(|p| SerialPlan {
            resolution: resolution.clone(),
            units: p.units_by_path(&resolution),
            hashes: p.hashes_by_path(&resolution),
            rustdoc: lane_runs_doctests(sweep, flags.0),
            rustdoc_admission: p.rustdoc_admission.clone(),
            strict: flags.3,
            expected: p
                .resolutions
                .iter()
                .filter(|r| r.resolution == resolution)
                .flat_map(|r| r.binaries.iter())
                .filter(|b| b.executed(p.include_ignored).next().is_some())
                .map(|b| (b.binary.executable.clone(), b.unit.clone()))
                .collect(),
            gate: gated.map(|support| GateCheck {
                artifacts: p
                    .artifacts()
                    .into_iter()
                    .filter(|a| a.resolution == Resolution::from_option(resolution.as_deref()))
                    .collect(),
                target_filters: p.target_filters.clone(),
                runtime_fingerprint: p.resolution_fingerprints.get(&resolution).cloned(),
                support_fingerprint: p.support_fingerprint.clone(),
                support: support.to_vec(),
            }),
        });
        let passed = run_one_test_sweep(
            console,
            project_root,
            state_root,
            sweep,
            run,
            extra_args,
            &env.env,
            owners,
            &selection,
            flags.1,
            flags.2,
            timings.as_deref_mut(),
            &SerialObserve { tap, plan },
            shim,
        )?;
        // Keep going rather than returning on the first red package: the phase
        // reports every failure it can reach in one run, and stopping here
        // would hide a second package's failures behind the first, exactly as
        // `--no-fail-fast` exists to prevent one binary hiding another.
        all_passed &= passed;
    }
    Ok(all_passed)
}

/// What one test lane needs from the phase, bundled so the lane body can be
/// its own function - which is what lets the phase attach the sweep's shape
/// to every way out of it.
pub(super) struct LaneArgs<'a> {
    pub(super) project: Option<Project>,
    pub(super) project_root: &'a Path,
    pub(super) state_root: &'a Path,
    pub(super) target_dir: &'a Path,
    pub(super) sweep: &'a PlannedSweep,
    /// The lane's selection and resolutions: what it builds and runs.
    pub(super) attempt: &'a Attempt,
    pub(super) extra_args: &'a [String],
    pub(super) allow_flags: &'a [String],
    pub(super) doctests: bool,
    pub(super) multi: bool,
    pub(super) commands: bool,
    pub(super) certifying: bool,
}

/// A lane's `build_packages` pre-builds, run again before a lane that builds.
fn build_lane_support(
    console: &ConsoleSession,
    a: &LaneArgs<'_>,
    sweep: &PlannedSweep,
    env: &LaneEnv,
    owners: &OwnerIndex,
) -> Result<Vec<SupportArtifact>, DevError> {
    let support_args =
        ForwardedArgs::parse(a.extra_args).support_config_args(sweep, &env.config_args);
    let mut support: Vec<SupportArtifact> = Vec::new();
    for req in a.attempt.support() {
        support.extend(run_sweep_pre_build(
            console,
            a.project_root,
            sweep,
            req,
            &env.env,
            &support_args,
            owners,
            a.commands,
        )?);
    }
    Ok(support)
}

/// Run one sweep's test lane: its pre-builds (unless it runs its prepared
/// snapshot, or verifies its own `cargo test` build at the shim), then
/// whichever harness it names. `Ok(false)` is a failure already reported.
///
/// `prepared` is the lane's plan: its artifacts are verified against it before
/// anything runs, and the lane executes exactly what it lists. Where the
/// up-front preparation failed, the lane reports that failure once (the
/// lanes that need a selection) or runs without an inventory (serial); it is
/// never prepared again. Only an inventory gone stale (artifacts replaced by
/// another lane's build) re-prepares.
#[allow(clippy::too_many_lines)]
pub(super) fn run_test_lane(
    console: &ConsoleSession,
    a: &LaneArgs<'_>,
    prepared: Option<&PreparedLane>,
    owners: &OwnerIndex,
    tap: &LaneTap,
    timings: Option<&mut Vec<TestTiming>>,
    allow_notes: &mut TestAllowNotes<'_>,
) -> Result<bool, DevError> {
    let sweep = a.sweep;
    let forwarded = ForwardedArgs::parse(a.extra_args);
    refuse_target_sweep_args(sweep, &forwarded)?;
    // A lane whose up-front preparation failed has no inventory and is not
    // prepared a second time: preparing lists (executes) every binary, so a
    // retry would run each listing twice in one invocation. A lane that needs a
    // selection to execute reports the recorded failure; a serial lane runs
    // through cargo, as it does with any other lane without an inventory.
    let prepared = match prepared {
        Some(p) if p.prepare_failed.is_some() => {
            if let Some(f) = &p.prepare_failed
                && matches!(
                    lane_kind(sweep),
                    LaneKind::Parallel | LaneKind::Isolated | LaneKind::Nextest
                )
            {
                return Err(f.report(console));
            }
            None
        }
        other => other,
    };
    let inputs = LaneInputs {
        project: a.project.clone(),
        project_root: a.project_root,
        state_root: a.state_root,
        target_dir: a.target_dir,
        allow_flags: a.allow_flags,
        owners,
        commands: a.commands,
        certifying: a.certifying,
        doctests: a.doctests,
        // Running a lane enumerates no universe; that is the prepare phase's.
        universe_selectors: &NO_UNIVERSE_SELECTORS,
    };
    // Per-sweep: a sweep carrying `rustflags` runs in its own isolated
    // target dir with a matching BROKKR_TEST_BIN_DIR + RUSTFLAGS, so a
    // global cfg (e.g. `--cfg madsim`) never thrashes the plain sweeps. The
    // lint allows reach the pre-build and the test run alike - a pre-build
    // compiling the same crate under the unsuppressed lint fails before
    // `cargo test` is ever reached.
    let env = match prepared {
        Some(p) => p.env.clone(),
        None => lane_env(console, &inputs, sweep, &forwarded)?,
    };
    allow_notes.report(console, sweep, env.allow_placement.as_ref());
    let kind = lane_kind(sweep);
    let needs_selection = matches!(
        kind,
        LaneKind::Parallel | LaneKind::Isolated | LaneKind::Nextest
    );
    // Preparation used this Cargo config snapshot for its shim decision.
    // Reuse it for the route and the launch so a second discovery cannot
    // change the answer between listing and execution.
    let decide_shim = || {
        if sweep
            .lane_exec()
            .threads()
            .is_some_and(crate::profile::Threads::is_cargo_mediated)
        {
            SerialShim::CargoThreaded
        } else if let Some(reason) =
            serial_shim_fallback_with_config(&forwarded, &env.launch_config)
        {
            SerialShim::Unavailable(reason)
        } else if let Some(host) = env.launch_config.host.clone() {
            SerialShim::Attach { host }
        } else {
            SerialShim::Unavailable("host target could not be determined".into())
        }
    };
    let shim = matches!(kind, LaneKind::Serial | LaneKind::DocOnly).then(decide_shim);
    // A stop during the reads ends the lane as a stop, not as drift.
    let snapshot_holds = |p: &PreparedLane| -> Result<bool, DevError> {
        match p.snapshot.as_ref() {
            Some(s) => Ok(snapshot_drift(console, s)?.is_empty()),
            None => Ok(false),
        }
    };

    // A lane that executes its binaries directly runs its prepared snapshot:
    // when every executable it runs or hands its tests still has the content
    // the plan listed, it runs as planned, with no cargo invocation. A build
    // here would only ask whether building again changes anything - and a
    // project whose build scripts rerun on every build answers yes, which is
    // drift this lane never had. Any mismatch takes the rebuild-and-compare
    // path below.
    let unchanged = match prepared {
        Some(p) if needs_selection && p.verify && p.unavailable.is_none() => snapshot_holds(p)?,
        _ => false,
    };
    // A serial or doc-only lane runs `cargo test`, which builds before it runs
    // anything, so it is the build that executes that gets verified: its own
    // artifact stream is held to the plan when it finishes, and the shim holds
    // every harness until it has been (`GateCheck`). No build of its own
    // happens here - except its `build_packages` support builds when the
    // snapshot shows something the plan listed changed, since `cargo test`
    // never rebuilds a support package outside its selection.
    let gated = matches!(shim, Some(SerialShim::Attach { .. }))
        && prepared.is_some_and(|p| p.verify && p.unavailable.is_none() && p.snapshot.is_some());
    let mut gated_support: Option<Vec<SupportArtifact>> = None;
    let own;
    let prepared = match prepared {
        Some(p) if unchanged => Some(p),
        Some(p) if gated => {
            gated_support = Some(if snapshot_holds(p)? {
                p.support.clone()
            } else {
                build_lane_support(console, a, sweep, &env, owners)?
            });
            Some(p)
        }
        // A serial lane whose harnesses cannot be attributed: it runs through
        // cargo, as it always has, with no plan to hold it to.
        Some(p) if p.unavailable.is_some() => {
            build_lane_support(console, a, sweep, &env, owners)?;
            None
        }
        Some(p) if !p.verify => {
            build_lane_support(console, a, sweep, &env, owners)?;
            Some(p)
        }
        Some(p) => {
            // Something the plan listed changed since: build the lane again
            // (re-uplifting the support binaries first) and prove it is about
            // to run what was enumerated.
            let support = build_lane_support(console, a, sweep, &env, owners)?;
            let drift = lane_drift_of(console, &inputs, p, &support)?;
            if drift.is_empty() {
                Some(p)
            } else if a.certifying {
                // Never a silent re-plan: a plan that follows the artifacts
                // around certifies whatever happens to be on disk.
                return Err(drift_error(&sweep.label, &drift));
            } else {
                // Nothing is certified here, so the lane is not refused for a
                // plan that went stale - an earlier lane's build can replace
                // an artifact in place, and before there was an inventory
                // every lane prepared just before it ran. It runs what it
                // builds now, and the record says its inventory no longer
                // describes it: its observations are not read against a
                // selection it did not run.
                let reason = format!("artifacts changed since the plan - {}", drift.join("; "));
                tap.record(JournalRecord::LaneSuperseded {
                    lane: tap.lane(),
                    reason: reason.clone(),
                });
                console.detail(&format!(
                    "test {}: {reason}; the lane runs what it builds now, and its inventory is unavailable",
                    sweep.label
                ));
                if needs_selection {
                    own = prepare_lane(console, &inputs, sweep, a.attempt, a.extra_args)?;
                    Some(&own)
                } else {
                    None
                }
            }
        }
        None => {
            build_lane_support(console, a, sweep, &env, owners)?;
            if needs_selection {
                own = prepare_lane(console, &inputs, sweep, a.attempt, a.extra_args)?;
                Some(&own)
            } else {
                None
            }
        }
    };

    match (sweep.lane_exec(), prepared) {
        (LaneExec::Nextest { .. }, Some(p)) => {
            run_nextest_sweep(console, sweep, a.attempt, p, tap, a.commands, timings)
        }
        (LaneExec::Parallel { budget }, Some(p)) => run_parallel_sweep(
            console,
            a.project_root,
            a.state_root,
            sweep,
            a.attempt,
            budget,
            p,
            tap,
            a.commands,
            timings,
        ),
        (LaneExec::Isolated, Some(p)) => run_isolated_sweep(
            console,
            a.project_root,
            a.state_root,
            sweep,
            a.attempt,
            p,
            tap,
            a.commands,
            timings,
        ),
        _ => run_sequential_resolutions(
            console,
            a.project_root,
            a.state_root,
            sweep,
            a.attempt,
            a.extra_args,
            &env,
            owners,
            (a.doctests, a.multi, a.commands, a.certifying),
            timings,
            prepared,
            gated_support.as_deref(),
            &shim.unwrap_or_else(decide_shim),
            tap,
        ),
    }
}

#[cfg(test)]
mod fail_fast_tests {
    use super::fail_fast_casualties;

    /// An excluded lane between the failure and a later attempted one is
    /// stopped by nothing; the attempted one is the stop's first casualty.
    #[test]
    fn fail_fast_spares_lanes_the_selection_excluded() {
        assert_eq!(fail_fast_casualties(0, 4, |l| l != 1), vec![2, 3]);
        assert!(fail_fast_casualties(0, 2, |l| l != 1).is_empty());
        assert!(fail_fast_casualties(1, 2, |_| true).is_empty());
    }
}
