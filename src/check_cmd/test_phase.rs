//! The test-phase driver: runs each prepared lane, keeps the fail-fast
//! accounting and writes each lane's stop record. A red lane stops the phase;
//! within a serial lane, a red package resolution does not stop the rest.

use std::collections::VecDeque;
use std::path::Path;

use super::doctests::{DoctestLane, run_doctests};
use super::failures::{FailedHow, Failure};
use super::isolate::run_isolated_sweep;
use super::nextest_lane::run_nextest_sweep;
use super::parallel::{self, Batch, Fan, Verdict, run_parallel_sweep};
use super::prepare::{
    LaneEnv, LaneInputs, NO_UNIVERSE_SELECTORS, PreparedLane, TestAllowPlacement, drift_error,
    lane_drift_of, lane_env, prepare_lane, refuse_target_sweep_args, snapshot_drift,
};
use super::report::{describes_briefly, flush_warnings, note_failure, print_test_line};
use super::reporter::{describe_sweep, describe_sweep_briefly};
use super::selection::{
    Attempt, ForwardedArgs, LaneEntry, PhaseSelection, ReachLedger, lane_kind,
    lane_runs_doctests_with_args, lane_selects_only_doctests,
};
use super::support::{SupportArtifact, run_sweep_pre_build};
use super::watchdog::phase_elapsed;
use super::{
    JournalRecord, LaneIdx, LaneKind, LaneTap, Lanes, Phase, Termination, TerminationCause,
    TerminationScope, TerminationSummary, TestTiming, journal_append, record_run_stop,
    runtime_budget,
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
    let mut failure_stop = None;
    let mut ready = VecDeque::new();
    let mut last_reached = 0;
    let mut first_refusal = None;
    let attempted = |l| {
        selection
            .entry(LaneIdx::new(l))
            .is_some_and(|entry| entry.attempt().is_some())
    };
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
        // Queued lanes only reach this point if they won a reservation.
        ledger.reach(sweep);

        last_reached = i;
        if ready.is_empty() && sweep.overlap {
            let batch = overlap(console, t, prepared, i);
            ready = batch.ready;
            if let Some(first) = batch.fail_fast {
                // Admission closed before a later timeout or interrupt. Record
                // that suffix independently of the error that ends the phase.
                first_refusal = record_fail_fast(first, sweeps.len(), attempted, journal_append);
            }
        }
        let mut wall = None;
        let (tap, lane, timed_out) = if let Some(done) = ready.pop_front() {
            debug_assert_eq!(done.tap.lane(), i);
            let tap = done.tap.clone();
            let timed_out = done.timed_out();
            if let Some(p) = prepared
                .and_then(|p| p.get(lane_idx))
                .and_then(Option::as_ref)
            {
                allow_notes.report(console, sweep, p.env.allow_placement.as_ref());
            }
            let lane = done.report(
                console,
                project_root,
                state_root,
                sweep,
                timings.as_deref_mut(),
            );
            (tap, lane, timed_out)
        } else {
            let tap = LaneTap::for_check(i, &sweep.label);
            tap.record(JournalRecord::LaneStarted { lane: i });
            wall = Some(runtime_budget::measure(
                runtime_budget::Work::Lane,
                Phase::Test,
                &sweep.label,
            ));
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
            (
                tap,
                lane.map(|passed| {
                    if passed {
                        Verdict::Passed
                    } else {
                        Verdict::Failed
                    }
                }),
                false,
            )
        };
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
        // A failed finish vetoes accounting even if the observation stream
        // happened to contain passing terminals for all planned tests.
        tap.finish(matches!(lane, Ok(Verdict::Passed)));
        drop(wall);
        tap.collect_runtime();
        // A green run never printed this sweep's shape, so a failure leaving
        // the lane - a red test, or any error: a pre-build, a lane refusal, a
        // spawn failure - names it here, once, whatever path it took.
        let failed = match lane {
            Ok(Verdict::Passed | Verdict::Cancelled) => None,
            Ok(Verdict::Failed) => Some(TestPhaseFailure::TestsFailed),
            Err(e) => Some(TestPhaseFailure::Error(e)),
        };
        if let Some(e) = failed {
            if !matches!(e, TestPhaseFailure::Error(DevError::Interrupted)) {
                note_failure(console, failure(None, None, FailedHow::Failed));
            }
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
            retain_failure(
                console,
                &mut failure_stop,
                (e, tap, sweep.label.as_str()),
                timed_out,
            );
        }
        if failure_stop.is_some() && ready.is_empty() {
            break;
        }
    }

    // Held warnings print either way: a warning from a sweep that passed
    // before a later one failed is still a warning.
    flush_warnings(console, sweeps_run);
    if let Some((e, tap, _)) = failure_stop {
        let own = tap.decisive_termination();
        let decisive = match &e {
            TestPhaseFailure::TestsFailed => {
                let first = first_refusal.or_else(|| {
                    record_fail_fast(last_reached + 1, sweeps.len(), attempted, journal_append)
                });
                own.or(first)
            }
            TestPhaseFailure::Error(other) => record_run_stop(other, own),
        };
        let label = |l: usize| sweeps.get(l).map(|s| s.label.clone());
        *stop = decisive.as_ref().map(|d| TerminationSummary::of(d, label));
        return Err(e);
    }

    print_test_line(console, sweeps_run, phase_elapsed());
    Ok(())
}

/// Only unchanged, fully listed snapshots can share the read-only interval
/// between builds. End the group at the first barrier. Its normal entry
/// path rechecks it after the join and owns all rebuilds and diagnostics.
pub(super) fn overlap(
    console: &ConsoleSession,
    t: &TestPhaseArgs<'_>,
    prepared: Option<&Lanes<Option<PreparedLane>>>,
    start: usize,
) -> Batch {
    let Some(prepared) = prepared else {
        return Batch::default();
    };
    if !t.extra_args.is_empty() {
        return Batch::default();
    }
    let forwarded = ForwardedArgs::parse(t.extra_args);
    let mut plans = Vec::new();
    let mut shared = None;
    for (i, sweep) in t.sweeps.iter().enumerate().skip(start) {
        let idx = LaneIdx::new(i);
        let (LaneExec::Parallel { budget }, Some(LaneEntry::Attempt(attempt)), Some(Some(p))) =
            (sweep.lane_exec(), t.selection.entry(idx), prepared.get(idx))
        else {
            break;
        };
        let slots = budget.resolve().0;
        if !sweep.overlap
            || shared.is_some_and(|n| n != slots)
            || p.prepare_failed.is_some()
            || !p.verify
            || p.unavailable.is_some()
            || p.resolutions.iter().flat_map(|r| &r.binaries).any(|b| {
                b.unlisted.is_some()
                    || !b.benchmarks.is_empty()
                    || b.binary.selector_kind() == "bench"
            })
            || refuse_target_sweep_args(sweep, &forwarded).is_err()
            || !p
                .snapshot
                .as_ref()
                .is_some_and(|s| snapshot_drift(console, s).is_ok_and(|d| d.is_empty()))
        {
            break;
        }
        let tap = LaneTap::for_check(i, &sweep.label);
        let Ok(Some(plan)) =
            parallel::plan_lane(console, sweep, attempt, Fan::Budget(budget), p, tap)
        else {
            break;
        };
        shared = Some(slots);
        plans.push(plan);
    }
    parallel::execute(
        console,
        t.project_root,
        t.state_root,
        plans,
        t.commands,
        true,
    )
}

/// Drain in plan order. The deciding timeout outranks other errors, which
/// outrank failed tests. The caller prints only the retained diagnostic.
fn retain_failure<'a>(
    console: &ConsoleSession,
    retained: &mut Option<(TestPhaseFailure, LaneTap, &'a str)>,
    next: (TestPhaseFailure, LaneTap, &'a str),
    timed_out: bool,
) {
    let discarded = if timed_out
        || retained.as_ref().is_none_or(|(e, ..)| {
            matches!(e, TestPhaseFailure::TestsFailed)
                && matches!(next.0, TestPhaseFailure::Error(_))
        }) {
        retained.replace(next)
    } else {
        Some(next)
    };
    if let Some((TestPhaseFailure::Error(error), _, label)) = discarded
        && error.has_pending_diagnostic()
    {
        console.error(&format!("sweep '{label}': {error}"));
    }
}

/// These lane stops explain unstarted tests only. Keep them out of the
/// tap's stream verdict so a later deadline can still decide the run.
fn record_fail_fast(
    first: usize,
    lanes: usize,
    attempted: impl Fn(usize) -> bool,
    mut append: impl FnMut(&JournalRecord),
) -> Option<Termination> {
    let mut earliest = None;
    for lane in (first..lanes).filter(|&l| attempted(l)) {
        let t = Termination {
            scope: TerminationScope::Lane,
            lane: Some(lane),
            stream: None,
            cause: TerminationCause::FailFast,
            test: None,
            charged: None,
        };
        append(&JournalRecord::Terminated(t.clone()));
        earliest.get_or_insert(t);
    }
    earliest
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
/// snapshot), then whichever harness it names, then the doctests it carries.
/// `Ok(false)` is a failure already reported.
///
/// `prepared` is the lane's plan: its artifacts are verified against it before
/// anything runs, and the lane executes exactly what it lists. Where the
/// up-front preparation failed, the lane reports that failure once; it is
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
    let kind = if lane_selects_only_doctests(sweep, &forwarded) {
        LaneKind::DocOnly
    } else {
        lane_kind(sweep)
    };
    // A lane whose up-front preparation failed is not prepared a second time:
    // preparing lists (executes) every binary, so a retry would run each
    // listing twice in one invocation.
    let prepared = match prepared {
        Some(p) if let Some(failure) = &p.prepare_failed => {
            if kind != LaneKind::DocOnly {
                return Err(failure.report(console));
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
    let needs_selection = kind != LaneKind::DocOnly;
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
    let own;
    let prepared = match prepared {
        Some(p) if unchanged => Some(p),
        // Doctests have no inventory. The support builds are made again, since
        // another lane may have put its own in their place.
        Some(p) if !needs_selection || !p.verify => {
            build_lane_support(console, a, sweep, &env, owners)?;
            Some(p)
        }
        Some(p) => {
            // Something the plan listed changed since: build the lane again
            // (re-uplifting the support binaries first) and prove it is about
            // to run what was enumerated.
            let support = build_lane_support(console, a, sweep, &env, owners)?;
            let drift = lane_drift_of(console, &inputs, sweep, p, &support)?;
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
                own = prepare_lane(console, &inputs, sweep, a.attempt, a.extra_args)?;
                Some(&own)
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

    let fan = match (sweep.lane_exec(), prepared) {
        _ if kind == LaneKind::DocOnly => None,
        (LaneExec::Nextest { .. }, Some(p)) => {
            return run_nextest_sweep(console, sweep, a.attempt, p, tap, a.commands, timings);
        }
        (LaneExec::Parallel { budget }, Some(p)) => Some((Fan::Budget(budget), p)),
        (LaneExec::Isolated, Some(p)) => {
            return run_isolated_sweep(
                console,
                a.project_root,
                a.state_root,
                sweep,
                a.attempt,
                p,
                tap,
                a.commands,
                timings,
            );
        }
        (LaneExec::Serial { threads }, Some(p)) => Some((Fan::OneByOne(threads), p)),
        (_, None) | (LaneExec::DocOnly { .. }, _) => {
            return Err(DevError::Internal(format!(
                "sweep '{}' reached execution without an inventory",
                sweep.label
            )));
        }
    };
    let mut timings = timings;
    let mut passed = true;
    if let Some((fan, p)) = fan {
        passed = run_parallel_sweep(
            console,
            a.project_root,
            a.state_root,
            sweep,
            a.attempt,
            fan,
            p,
            tap,
            a.commands,
            timings.as_deref_mut(),
        )?;
    }
    // After the tests, as cargo runs them, whatever the tests did.
    if lane_runs_doctests_with_args(sweep, a.doctests, &forwarded) {
        passed &= run_doctests(
            console,
            &DoctestLane {
                project_root: a.project_root,
                state_root: a.state_root,
                sweep,
                attempt: a.attempt,
                forwarded: &forwarded,
                env: &env,
                prepared,
                commands: a.commands,
                tap,
            },
            timings,
        )?;
    }
    Ok(passed)
}

#[cfg(test)]
mod fail_fast_tests {
    use super::*;

    #[test]
    fn operational_errors_survive_both_an_earlier_error_and_a_deciding_timeout() {
        let console = ConsoleSession::new();
        let mut retained = None;
        let (_, lines) = console.capture_errors(|| {
            for (i, label, detail) in [
                (0, "one", "spawn failed"),
                (1, "two", "wait failed"),
                (2, "three", "timeout"),
            ] {
                let error = TestPhaseFailure::Error(DevError::Diagnostic(detail.into()));
                retain_failure(
                    &console,
                    &mut retained,
                    (error, LaneTap::new(i), label),
                    i == 2,
                );
            }
        });
        assert_eq!(
            lines,
            ["sweep 'two': wait failed", "sweep 'one': spawn failed"]
        );
        assert!(
            matches!(retained, Some((TestPhaseFailure::Error(DevError::Diagnostic(detail)), _, "three")) if detail == "timeout")
        );
    }

    /// An excluded lane between the failure and a later attempted one is
    /// stopped by nothing; the attempted one is the stop's first casualty.
    #[test]
    fn fail_fast_spares_lanes_the_selection_excluded() {
        let mut stops = Vec::new();
        let first = record_fail_fast(
            1,
            4,
            |l| l != 1,
            |rec| {
                if let JournalRecord::Terminated(t) = rec {
                    stops.push((t.lane, t.cause));
                }
            },
        );
        assert_eq!(first.and_then(|t| t.lane), Some(2));
        assert_eq!(
            stops,
            [
                (Some(2), TerminationCause::FailFast),
                (Some(3), TerminationCause::FailFast)
            ]
        );
        assert!(record_fail_fast(1, 2, |l| l != 1, |_| unreachable!()).is_none());
        assert!(record_fail_fast(2, 2, |_| true, |_| unreachable!()).is_none());
    }
}
