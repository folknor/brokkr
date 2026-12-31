//! Sweep preparation, execution order, and run accounting.

use crate::output::ConsoleSession;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::build;
use crate::check_cmd::{self, LaneEntry};
use crate::config::DevConfig;
use crate::error::DevError;
use crate::output;
use crate::profile::PlannedSweep;
use crate::project::Project;
use crate::test_runner;

use super::display::{RepeatState, lone_test_tag, show_failed_invocation, show_reproduction};
use super::plan::{
    BuildShape, FocusedPlan, NoMatchNote, ReadySweep, Searched, SweepContext, SweepInputs,
    SweepOutcome, build_doctests, direct_libtest_args, exclusion_describe, focused_runtime,
    lint_allow_flags, prebuild_targets, prepare_sweep, project_targets, resolve_eligible,
    resolve_package, resolve_sweeps, run_pre_build, single_run, sweep_env, sweep_plan_line,
};
use super::verdict::{
    OneRun, Outcome, RunReport, SweepReport, aggregate_exit, ceilings_for, format_repeat_summary,
    run_one, stop_for_budget,
};

/// Run `<NAME>` in every applicable sweep.
///
/// Two things bound the command beyond the per-test cap, both shared with
/// `check`: the phase watchdog (`check`'s 15-minute `test` ceiling, restarted
/// for every sweep and every `-N` iteration - there is no whole-run ceiling,
/// since a repeat run is bounded per iteration) and a `SigtermGuard`, so a
/// graceful `brokkr kill` ends the command as `Interrupted` (exit 130). A fired
/// watchdog exits 124 whatever the kill surfaced as.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    console: &ConsoleSession,
    dev_config: &DevConfig,
    project: Project,
    project_root: &Path,
    state_root: &Path,
    name: &str,
    package: Option<&str>,
    repeat: NonZeroU32,
    jobs: Option<u32>,
    profile_override: Option<bool>,
    timeout: Option<u64>,
    sweep_filter: Option<&str>,
    timings: bool,
) -> Result<(), DevError> {
    // The caller's run log outlives the watchdog's shutdown and join.
    let mut ceiling = check_cmd::CheckWatchdog::arm_for(console, "brokkr test", None)?;
    let collected = std::cell::RefCell::new(Vec::new());
    let mut label_timings = false;
    let result = run_sweeps(
        console,
        dev_config,
        project,
        project_root,
        state_root,
        name,
        package,
        repeat,
        jobs,
        profile_override,
        timeout,
        sweep_filter,
        timings.then_some(&collected),
        &mut label_timings,
    );
    // What the plan's content hashes cost, per site, however the run ended.
    for line in crate::test_runner::hash_report("test") {
        console.detail(&line);
    }
    // Printed however the run ended: a failing, stopped or capped run's
    // timings are exactly the ones a slow-test hunt is after.
    if timings {
        let collected = collected.into_inner();
        check_cmd::emit_timings(console, &collected, label_timings);
    }
    ceiling.settle()?;
    result
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn run_sweeps(
    console: &ConsoleSession,
    dev_config: &DevConfig,
    project: Project,
    project_root: &Path,
    state_root: &Path,
    name: &str,
    package: Option<&str>,
    repeat: NonZeroU32,
    jobs: Option<u32>,
    profile_override: Option<bool>,
    timeout: Option<u64>,
    sweep_filter: Option<&str>,
    timings: Option<&std::cell::RefCell<Vec<check_cmd::TestTiming>>>,
    label_timings: &mut bool,
) -> Result<(), DevError> {
    let repeat = repeat.get();
    // The CLI parser bounds `--timeout` before dispatch. Keep the option
    // here because an explicit timeout also selects process-per-test runs.
    let ceiling = timeout.map_or(test_runner::TEST_TIMEOUT, Duration::from_secs);
    if timeout.is_some() {
        console.detail(&format!(
            "per-test ceiling from --timeout: {}s",
            ceiling.as_secs()
        ));
    }
    // Selection reads metadata and can run Cargo, so it runs under the
    // prepare phase's ceiling. Each sweep's preparation resets the clock.
    check_cmd::enter_phase(check_cmd::Phase::Prepare);
    let test_cfg = dev_config.test.as_ref();
    let sweeps = resolve_sweeps(
        console,
        test_cfg,
        &dev_config.check,
        sweep_filter,
        project_root,
    )?;

    let (pkg, source) = resolve_package(package, dev_config, &project)?;
    let PackageSweeps { sweeps, selection } = select_for_package(
        console,
        sweeps,
        &pkg,
        source,
        dev_config,
        profile_override,
        project_root,
    )?;
    check_cmd::announce_feature_drops(console, &[(&sweeps[..], &selection)]);
    // A deduped sweep is not a sweep this run goes through.
    let multi = selection
        .entries()
        .iter()
        .filter(|e| !matches!(e, LaneEntry::Deduped(_)))
        .count()
        > 1;
    *label_timings = multi || repeat > 1;

    // `brokkr test` defaults to `cargo test --release` (debug=false ->
    // <target>/release); the dev profile flips both the cargo invocation
    // and BROKKR_TEST_BIN_DIR over to <target>/debug. Tests that spawn the
    // just-rebuilt binary read this var to skip the
    // `cfg!(debug_assertions)` profile guess (which silently lies when
    // a workspace pins `[profile.test]` overrides).
    // Per sweep, because a `[[check]]` entry may pin its own profile: the
    // project-wide default is what a sweep that doesn't care inherits, not
    // a decision imposed on one that does.
    let allow_flags = lint_allow_flags(dev_config);
    let target_dir = build::project_info(console, project_root)?.target_dir;
    let cx = SweepContext {
        console,
        project,
        project_root,
        state_root,
        test_cfg,
        target_dir: &target_dir,
        allow_flags: &allow_flags,
        name,
        jobs,
        multi,
        profile_override,
        timeout,
        timings,
    };

    let mut reports: Vec<SweepReport<'_>> = Vec::new();

    if multi {
        console.test_msg(&sweep_plan_line(&sweeps, &selection, &pkg));
    }
    // No per-sweep header lines: every line that belongs to one sweep says
    // which (the build line, the PASS/FAIL tags), when several run.

    // Every sweep is built and discovered before the first test runs: the
    // inventory of what this invocation will execute is what a stop in one
    // sweep is reported against, so the tests of the sweeps after it can be
    // named. (A sweep's discovery used to wait for the sweeps before it to
    // finish running.)
    // Refuse `--timeout` in a doc-only sweep before any sweep builds.
    if timeout.is_some()
        && let Some(sweep) = sweeps
            .iter()
            .zip(selection.entries().iter())
            .find(|(sweep, entry)| {
                matches!(entry, LaneEntry::Attempt(_)) && sweep.lane_exec.is_doc_only()
            })
            .map(|(sweep, _)| sweep)
    {
        return Err(super::plan::doc_only_timeout_refusal(sweep));
    }
    let mut pending = Vec::new();
    // `ordinal` is the sweep's position among the planned ones, assigned
    // before the ready partition: it tags the sweep's reports for the summary.
    for (ordinal, (sweep, entry)) in sweeps.iter().zip(selection.entries().iter()).enumerate() {
        let attempt = match entry {
            LaneEntry::Attempt(a) => a,
            // A sweep whose rules leave the package out doesn't carry this
            // sweep's features - forcing the build would fail on a foreign
            // feature (e.g. `-p nautilus-hyperliquid` under an ffi sweep it
            // isn't a member of). SKIP it like the zero-tests-matched case;
            // other sweeps still get their chance to run the test. A sweep
            // whose required profile the flag contradicts is the same: its
            // build is not this run's to make. Under several sweeps the plan
            // line already named it and why; a lone sweep has no plan line,
            // so it says so here.
            LaneEntry::Excluded(e) => {
                if !multi {
                    let why = exclusion_describe(e);
                    console.test_msg(&format!("SKIP {pkg}::{name} - {why}"));
                }
                reports.push(sweep_report(
                    ordinal,
                    sweep,
                    multi,
                    RunReport::bare(Outcome::NoMatch),
                ));
                continue;
            }
            // Runs what an earlier sweep runs: named on the plan line, not run.
            LaneEntry::Deduped(_) | LaneEntry::Disabled(_) | LaneEntry::NotApplicable(_) => {
                continue;
            }
        };
        pending.push((ordinal, sweep, attempt, SweepInputs::new(&cx, sweep)?));
    }
    crate::front::active(
        project_root,
        pending
            .iter()
            .map(|(_, sweep, _, inputs)| inputs.build_sweep(sweep)),
    );
    if pending.len() > 1 || pending.iter().any(|(_, _, a, _)| !a.support().is_empty()) {
        for (_, sweep, attempt, inputs) in &pending {
            inputs.validate(&cx, sweep, attempt)?;
        }
    }
    let mut ready: Vec<ReadySweep<'_>> = Vec::new();
    for (ordinal, sweep, attempt, inputs) in pending {
        match prepare_sweep(console, sweep, ordinal, attempt, &cx, inputs)? {
            SweepOutcome::Ready(r) => ready.push(*r),
            SweepOutcome::Done(report) => {
                reports.push(sweep_report(ordinal, sweep, multi, report));
            }
        }
    }

    let inventory = TestInventory::open(console, &ready, &cx, repeat);
    let mut notes: Vec<NoMatchNote> = Vec::new();
    let ran = run_ready(
        &ready,
        &cx,
        repeat,
        ceiling,
        inventory.as_ref(),
        &mut reports,
        &mut notes,
    );

    // The journal says the run is over, however it ended; then what it left
    // unresolved is read back from disk.
    let continuation = inventory
        .map(|inventory| inventory.close(console))
        .and_then(|i| i.continuation());
    if let Some(c) = &continuation {
        console.error(&check_cmd::render_continuation(c).join("\n"));
    }
    let searched = ran?;

    // A sweep that found no match is news only beside a sweep that did: then
    // "feature-gated out of this sweep" is real information. When none matched,
    // the closing error says it once.
    if reports
        .iter()
        .any(|r| matches!(r.report.outcome, Outcome::Pass | Outcome::Fail))
    {
        for note in &notes {
            console.test_msg(&format!(
                "SKIP {pkg}::{name} [{}] - {}",
                note.label, note.detail
            ));
        }
    }

    if repeat > 1 {
        for line in format_repeat_summary(&reports) {
            console.test_msg(&line);
        }
    }

    let outcomes: Vec<Outcome> = reports.iter().map(|r| r.report.outcome).collect();
    aggregate_exit(&outcomes, &pkg, name, &searched.describe())
}

/// The run's sweeps as [`select_for_package`] leaves them, index for index.
struct PackageSweeps {
    sweeps: Vec<PlannedSweep>,
    selection: check_cmd::PhaseSelection,
}

/// Which sweeps the run is eligible to attempt for `pkg`, and how.
///
/// Each sweep's target selection is first narrowed to the package; a sweep
/// left selecting nothing there, a doc-only sweep over a package without a
/// library included, is excluded rather than widened. Then the
/// resolved package always overrides each sweep's own selection, sweeps whose
/// rules leave it out are excluded, so is a sweep whose required profile
/// (`profile_required`) the `--debug`/`--release` flag contradicts, and sweeps
/// that would execute exactly what an earlier one does are deduped. After `--sweep`, so a lane-qualified label
/// reaches a sweep the dedupe would otherwise fold away. Each sweep's features
/// are projected onto the one package: a token only another of the sweep's
/// packages routes is dropped, and said so. A sweep the selection attempts
/// whose target differs from the compiler host is said so here, as `check`
/// says it at planning.
fn select_for_package(
    console: &ConsoleSession,
    sweeps: Vec<PlannedSweep>,
    pkg: &str,
    source: check_cmd::TestPackageSource,
    dev_config: &DevConfig,
    profile_override: Option<bool>,
    project_root: &Path,
) -> Result<PackageSweeps, DevError> {
    let (sweeps, untargeted) = project_targets(console, sweeps, pkg, project_root)?;
    let test_cfg = dev_config.test.as_ref();
    let profile_of = |s: &PlannedSweep| resolve_eligible(profile_override, test_cfg, s);
    let oracle = check_cmd::FeatureOracle::at(project_root);
    let selection = check_cmd::PhaseSelection::for_brokkr_test(
        console,
        &sweeps,
        pkg,
        source,
        &untargeted,
        &profile_of,
        &oracle,
    )?;
    check_cmd::announce_target_hosts(
        console,
        project_root,
        &sweeps,
        selection.entries().iter(),
        |message| console.run_msg(message),
    );
    Ok(PackageSweeps { sweeps, selection })
}

/// `report` tagged with its sweep: `ordinal` among the planned sweeps, and the
/// label when several run.
fn sweep_report(
    ordinal: usize,
    sweep: &PlannedSweep,
    multi: bool,
    report: RunReport,
) -> SweepReport<'_> {
    SweepReport {
        sweep: ordinal,
        label: multi.then_some(sweep.label.as_str()),
        report,
    }
}

/// Each planned iteration of sweep `si` was blocked by its rebuild failing.
fn record_rebuild_blocked(inv: &TestInventory, si: usize, repeat: u32) -> Result<(), DevError> {
    for n in 1..=repeat {
        let tap = inv.tap(si, n).inspect_err(|e| {
            check_cmd::record_run_stop(e, None);
        })?;
        tap.record(check_cmd::JournalRecord::LaneBuildFailed {
            lane: tap.lane(),
            resolutions: None,
        });
    }
    Ok(())
}

/// Run every ready sweep's iterations, recording each in its lane's journal.
/// A blown time budget, or any error, ends the run; the stop is journaled
/// run-wide, so everything after it reads as unobserved for that reason.
pub(super) fn run_ready<'s>(
    ready: &[ReadySweep<'s>],
    cx: &SweepContext<'_>,
    repeat: u32,
    ceiling: Duration,
    inventory: Option<&TestInventory>,
    reports: &mut Vec<SweepReport<'s>>,
    notes: &mut Vec<NoMatchNote>,
) -> Result<Searched, DevError> {
    let mut searched = Searched::default();
    let console = cx.console;
    for (si, prepared) in ready.iter().enumerate() {
        // A rebuilt sweep is re-prepared from this same planned sweep, so its
        // reports carry the prepared one's tag.
        let tagged = |report| sweep_report(prepared.ordinal, prepared.sweep, cx.multi, report);
        // Repeat suppression is per sweep: another sweep failing the same way
        // is news, so each starts with nothing seen.
        let repeat_state = RepeatState::default();
        // Sweeps can share build outputs (two feature sweeps with one
        // `build_packages` binary), so the build the up-front preparation did
        // for this sweep may have been overwritten by a later sweep's since.
        // And with one sweep, discovery itself ran each harness's code (`--list`)
        // after the build it lists, code that can touch the build's inputs. So
        // the sweep is built again immediately before it runs - a no-op that
        // re-uplifts its support binaries - and held to its prepared record,
        // always. It says nothing unless it fails or finds drift: a routine
        // re-verification narrated as a second build reads like one.
        // Rechecking and iteration one historically get separate windows.
        // Combining them with preparation would newly time out slow sweeps.
        check_cmd::enter_phase(check_cmd::Phase::Test);
        let settled =
            settle_sweep(console, prepared, cx, inventory, si, repeat).inspect_err(|e| {
                check_cmd::record_run_stop(e, None);
            })?;
        let replacement = match settled.for_search(prepared, &mut searched) {
            Ok(replacement) => replacement,
            Err(report) => {
                if report.outcome == Outcome::BuildFailed
                    && let Some(inv) = inventory
                {
                    record_rebuild_blocked(inv, si, repeat)?;
                }
                reports.push(tagged(report));
                continue;
            }
        };
        let r = replacement.as_deref().unwrap_or(prepared);
        let env_refs: Vec<(&str, &str)> = r
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let plan = SweepPlan {
            shape: BuildShape {
                sweep: r.sweep,
                config_args: &r.config_args,
                run: single_run(r.sweep, &r.attempt).inspect_err(|e| {
                    check_cmd::record_run_stop(e, None);
                })?,
                jobs: cx.jobs,
                profile: r.profile,
            },
            name: cx.name,
            focused: r.focused.as_ref(),
            doctests: &r.doctests,
            env: &env_refs,
            timings: cx.timings,
            state_root: cx.state_root,
            ceiling,
            sweep_label: cx.multi.then_some(r.sweep.label.as_str()),
            repeat,
            repeat_state: &repeat_state,
        };
        for n in 1..=repeat {
            // Each iteration is its own bounded unit, with its own phase clock.
            check_cmd::enter_phase(check_cmd::Phase::Test);
            let tap = inventory
                .map(|i| i.tap(si, n))
                .transpose()
                .inspect_err(|e| {
                    check_cmd::record_run_stop(e, None);
                })?;
            if let Some(tap) = &tap {
                tap.record(check_cmd::JournalRecord::LaneStarted { lane: tap.lane() });
            }
            let result = run_iteration(console, &plan, n, tap.as_ref());
            if let Some(tap) = &tap {
                match &result {
                    Ok(report) if report.outcome == Outcome::BuildFailed => {
                        tap.record(check_cmd::JournalRecord::LaneBuildFailed {
                            lane: tap.lane(),
                            resolutions: None,
                        });
                    }
                    _ => tap.finish(result.as_ref().is_ok_and(|r| {
                        matches!(r.outcome, Outcome::Pass | Outcome::NoMatch) && !r.timed_out
                    })),
                }
            }
            let stop = |e: DevError| {
                if let Some(tap) = &tap {
                    check_cmd::record_run_stop(&e, tap.decisive_termination());
                }
                e
            };
            let report = result.map_err(stop)?;
            let timed_out = report.timed_out;
            // Discovery is the same every iteration: one note per sweep.
            if n == 1 && report.outcome == Outcome::NoMatch {
                notes.push(NoMatchNote::of(r));
            }
            reports.push(tagged(report));
            // A blown time budget stops brokkr. Unlike a failing test - where a
            // `-N` run's whole purpose is to keep going and count the flakes -
            // a timeout means the run is already outside the contract, and
            // whatever wedged it is still there for the next iteration and the
            // next sweep to inherit.
            if timed_out {
                return Err(stop(stop_for_budget(console, reports, repeat)));
            }
        }
    }
    Ok(searched)
}

/// What building a sweep again, just before it runs, came to.
pub(super) enum Settled<'s> {
    /// The build is what the preparation recorded: run the prepared plan.
    Unchanged,
    /// Another sweep's build had replaced something the plan holds. The sweep
    /// was prepared again and runs what is built now.
    Rebuilt(Box<ReadySweep<'s>>),
    /// The sweep no longer builds (already reported).
    Failed(RunReport),
}

impl<'s> Settled<'s> {
    /// Count the plan we will actually search, once before the repeat loop.
    pub(super) fn for_search(
        self,
        prepared: &ReadySweep<'s>,
        searched: &mut Searched,
    ) -> Result<Option<Box<ReadySweep<'s>>>, RunReport> {
        let replacement = match self {
            Self::Unchanged => None,
            Self::Rebuilt(fresh) => Some(fresh),
            Self::Failed(report) => return Err(report),
        };
        searched.record(replacement.as_deref().unwrap_or(prepared));
        Ok(replacement)
    }
}

/// Build `prepared` again and prove the build is the one its plan was taken
/// from; if it is not, supersede the plan, as a partial `check` lane does: the
/// sweep is prepared anew and runs what is built now, its lanes are journaled
/// as superseded (their inventory no longer describes what ran, so
/// reconciliation does not read their observations against it), and it says so.
/// Nothing builds between this verification and the sweep's first launch.
pub(super) fn settle_sweep<'s>(
    console: &ConsoleSession,
    prepared: &ReadySweep<'s>,
    cx: &SweepContext<'_>,
    inventory: Option<&TestInventory>,
    sweep_index: usize,
    repeat: u32,
) -> Result<Settled<'s>, DevError> {
    // The re-verification runs quiet, so an error out of it (cargo could not
    // start, went idle, a hash failed) would otherwise arrive with nothing
    // saying which sweep it was.
    let rechecked = recheck_sweep(console, prepared, cx).inspect_err(|_| {
        console.error(&format!(
            "test {}: re-verifying the sweep's build before it runs failed",
            prepared.sweep.label
        ));
    });
    let Some(drift) = rechecked? else {
        return Ok(Settled::Failed(RunReport::bare(Outcome::BuildFailed)));
    };
    if drift.is_empty() {
        return Ok(Settled::Unchanged);
    }
    let reason = format!("sweep inputs changed since the plan - {}", drift.join("; "));
    if let Some(inv) = inventory {
        for n in 1..=repeat {
            let tap = inv.tap(sweep_index, n)?;
            tap.record(check_cmd::JournalRecord::LaneSuperseded {
                lane: tap.lane(),
                reason: reason.clone(),
            });
        }
    }
    // On the console: it explains the second build narration that follows and
    // why this sweep has no inventory.
    console.run_msg(&format!(
        "test {}: {reason}; the sweep runs what it builds now, and its inventory is unavailable",
        prepared.sweep.label
    ));
    Ok(
        match prepare_sweep(
            console,
            prepared.sweep,
            prepared.ordinal,
            &prepared.attempt,
            cx,
            SweepInputs::new(cx, prepared.sweep)?,
        )? {
            SweepOutcome::Ready(f) => Settled::Rebuilt(f),
            SweepOutcome::Done(report) => Settled::Failed(report),
        },
    )
}

/// The sweep's support builds and test build, again, held to the prepared
/// record. `Ok(None)` is a build that failed (already reported).
pub(super) fn recheck_sweep(
    console: &ConsoleSession,
    prepared: &ReadySweep<'_>,
    cx: &SweepContext<'_>,
) -> Result<Option<Vec<String>>, DevError> {
    let (env, config_args) = sweep_env(
        console,
        prepared.sweep,
        &cx.project,
        cx.project_root,
        cx.target_dir,
        prepared.profile.target_subdir(),
        cx.allow_flags,
    )?;
    if env != prepared.env || config_args != prepared.config_args {
        return Ok(Some(vec![
            "the Cargo build environment or arguments changed".into(),
        ]));
    }
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut support: Vec<check_cmd::SupportArtifact> = Vec::new();
    for req in prepared.attempt.support() {
        match run_pre_build(
            cx,
            prepared.sweep,
            req,
            &env_refs,
            &prepared.config_args,
            prepared.profile,
        )? {
            Some(artifacts) => support.extend(artifacts),
            None => return Ok(None),
        }
    }
    let shape = BuildShape {
        sweep: prepared.sweep,
        config_args: &prepared.config_args,
        run: single_run(prepared.sweep, &prepared.attempt)?,
        jobs: cx.jobs,
        profile: prepared.profile,
    };
    let check = sweep_drift_check(prepared);
    let Some(plan) = &prepared.focused else {
        if build_doctests(console, &shape, &env_refs, cx.project_root)?.is_none() {
            return Ok(None);
        }
        return check
            .compare_built(&[], &check_cmd::BuildRuntimeIndex::default(), &support)
            .map(Some);
    };
    let Some((binaries, index)) =
        prebuild_targets(console, &shape, &env_refs, cx.project_root, true, None)?
    else {
        return Ok(None);
    };
    let rebuilt = [(None, binaries)];
    let mut drift = check.compare_built(&rebuilt, &index, &support)?;
    if drift.is_empty() && !plan.runs.is_empty() {
        let runtime = focused_runtime(console, prepared.sweep, cx.project_root, &env_refs, index)?;
        let mut checked = std::collections::HashSet::new();
        for run in &plan.runs {
            if !checked.insert((&run.program, &run.unit)) {
                continue;
            }
            let Some(binary) = rebuilt[0].1.iter().find(|binary| {
                binary.executable == run.program && check_cmd::BinaryUnit::of(binary) == run.unit
            }) else {
                drift.push(format!(
                    "the rechecked build did not identify the planned harness {}",
                    run.label
                ));
                break;
            };
            let (cwd, envelope) = runtime.envelope(binary, &env_refs)?;
            if let Some(what) = launch_drift(&run.cwd, &run.env, &cwd, &envelope) {
                drift.push(format!("{what} changed for {}", run.label));
                break;
            }
        }
    }
    // The caller can reuse the discovered launch inputs after these comparisons.
    // The paths still name Cargo's installed outputs: loader search paths can
    // reference arbitrary shared libraries, and tests can require original
    // executable identities and relative paths. Copying just the artifacts
    // Cargo lists would change those semantics without pinning that closure.
    Ok(Some(drift))
}

/// What differs between a planned launch and a rechecked one, named without
/// values: the working directory, and the environment keys added, removed or
/// changed. Both overlays are `DirectRuntime::envelope`'s effective form, one
/// entry per key, so order is not a difference. `None` when they are the same.
pub(super) fn launch_drift(
    planned_cwd: &Path,
    planned: &[(String, std::ffi::OsString)],
    cwd: &Path,
    now: &[(String, std::ffi::OsString)],
) -> Option<String> {
    let planned: std::collections::BTreeMap<_, _> = planned.iter().map(|(k, v)| (k, v)).collect();
    let now: std::collections::BTreeMap<_, _> = now.iter().map(|(k, v)| (k, v)).collect();
    let mut parts = Vec::new();
    if planned_cwd != cwd {
        parts.push("the working directory".to_owned());
    }
    let keys = |pick: &dyn Fn(&String) -> bool| -> Vec<&str> {
        planned
            .keys()
            .chain(now.keys())
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter(|k| pick(k))
            .map(String::as_str)
            .collect()
    };
    let added = keys(&|k| !planned.contains_key(k) && now.contains_key(k));
    let removed = keys(&|k| planned.contains_key(k) && !now.contains_key(k));
    let changed = keys(&|k| {
        planned
            .get(k)
            .is_some_and(|v| now.get(k).is_some_and(|w| v != w))
    });
    let env: Vec<String> = [("added", added), ("removed", removed), ("changed", changed)]
        .into_iter()
        .filter(|(_, list)| !list.is_empty())
        .map(|(kind, list)| format!("{kind} {}", list.join(", ")))
        .collect();
    if !env.is_empty() {
        parts.push(format!("the launch environment ({})", env.join("; ")));
    }
    (!parts.is_empty()).then(|| parts.join(" and "))
}

/// Every way a rebuild differs from the prepared sweep: a harness gone or
/// rebuilt with other content, the runtime index (build-script facts, support
/// bins behind `CARGO_BIN_EXE_*`), and the `build_packages` executables the
/// tests spawn. A failed build returns its diagnostic. A doc-only sweep has
/// no harnesses to rebuild and still compares its support binaries.
#[cfg(test)]
pub(super) fn sweep_drift(
    prepared: &ReadySweep<'_>,
    mut build: impl FnMut(
        usize,
    ) -> Result<
        (Vec<check_cmd::TestBinary>, check_cmd::BuildRuntimeIndex),
        DevError,
    >,
    support: &[check_cmd::SupportArtifact],
) -> Result<Vec<String>, DevError> {
    let (rebuilt, index) = if prepared.focused.is_some() {
        let (binaries, index) = build(0)?;
        (vec![(None, binaries)], index)
    } else {
        (Vec::new(), check_cmd::BuildRuntimeIndex::default())
    };
    sweep_drift_check(prepared).compare_built(&rebuilt, &index, support)
}

fn sweep_drift_check<'a>(prepared: &'a ReadySweep<'_>) -> check_cmd::DriftCheck<'a> {
    check_cmd::DriftCheck {
        artifacts: prepared
            .focused
            .as_ref()
            .map_or_else(Vec::new, |plan| plan.artifacts.clone()),
        target_filters: &[],
        target_exclusions: &[],
        runtime_fingerprint: prepared
            .focused
            .as_ref()
            .map(|_| &prepared.runtime_fingerprint),
        support_fingerprint: &prepared.support_fingerprint,
    }
}

/// The run's inventory and journal: one lane per (sweep, iteration), each
/// expecting the harnesses' matched tests.
pub(super) struct TestInventory {
    pub(super) plan: check_cmd::AccountingPlan,
    pub(super) journal: PathBuf,
    /// Lane index of sweep `s`'s first iteration, per ready sweep.
    pub(super) first_lane: Vec<usize>,
}

impl TestInventory {
    /// Prepare the plan and open the journal, before the first test runs. A
    /// run whose plan cannot be persisted logs the cause and goes on without
    /// the execution record used for diagnostic continuation.
    pub(super) fn open(
        console: &ConsoleSession,
        ready: &[ReadySweep<'_>],
        cx: &SweepContext<'_>,
        repeat: u32,
    ) -> Option<Self> {
        if ready.is_empty() {
            return None;
        }
        let mut lanes: Vec<check_cmd::LaneRecord> = Vec::new();
        let mut first_lane = Vec::new();
        for r in ready {
            first_lane.push(lanes.len());
            for n in 1..=repeat {
                let label = if repeat > 1 {
                    format!("{} (run {n}/{repeat})", r.sweep.label)
                } else {
                    r.sweep.label.clone()
                };
                lanes.push(test_lane_record(r, lanes.len(), label));
            }
        }
        let plan = check_cmd::AccountingPlan {
            run_id: check_cmd::new_run_id(console),
            certifying: false,
            complete: true,
            lanes,
            ..check_cmd::AccountingPlan::default()
        };
        let record_dir = crate::clean::layout::ProjectState::new(cx.state_root)
            .accounting_dir()
            .join(&plan.run_id);
        match check_cmd::accounting_open(console, cx.state_root, &plan) {
            Ok(paths) => {
                console.detail(&format!(
                    "test: run {}, plan {}, journal {}",
                    plan.run_id,
                    output::path(&paths.plan),
                    output::path(&paths.journal)
                ));
                Some(Self {
                    plan,
                    journal: paths.journal,
                    first_lane,
                })
            }
            Err(e) => {
                console.detail(&format!(
                    "test: could not open run accounting at {}: {e}\n  continuing without an execution record",
                    output::path(&record_dir)
                ));
                None
            }
        }
    }

    /// The tap of sweep `sweep_index`'s iteration `n`.
    pub(super) fn tap(&self, sweep_index: usize, n: u32) -> Result<check_cmd::LaneTap, DevError> {
        let invalid_lane = || {
            DevError::Build(format!(
                "no test journal lane for sweep index {sweep_index}, iteration {n}"
            ))
        };
        let first = *self.first_lane.get(sweep_index).ok_or_else(invalid_lane)?;
        let end = self
            .first_lane
            .get(sweep_index + 1)
            .copied()
            .unwrap_or(self.plan.lanes.len());
        let offset = n.checked_sub(1).ok_or_else(invalid_lane)? as usize;
        let lane = first.checked_add(offset).filter(|lane| *lane < end);
        Ok(check_cmd::LaneTap::new(lane.ok_or_else(invalid_lane)?))
    }

    /// The journal's closing line: the run is over.
    pub(super) fn close(self, console: &ConsoleSession) -> ClosedInventory {
        ClosedInventory {
            plan: self.plan,
            journal: self.journal,
            journal_marker_unconfirmed: check_cmd::close_run_journal(console),
        }
    }
}

/// An inventory whose journal is closed, ready to be read back.
pub(super) struct ClosedInventory {
    pub(super) plan: check_cmd::AccountingPlan,
    pub(super) journal: PathBuf,
    journal_marker_unconfirmed: bool,
}

impl ClosedInventory {
    pub(super) fn continuation(&self) -> Option<check_cmd::ContinuationReport> {
        let (records, recon) = check_cmd::reconcile_run(
            &self.plan,
            Some(&self.journal),
            self.journal_marker_unconfirmed,
        );
        check_cmd::build_continuation(&self.plan, &recon, &records)
    }
}

/// One (sweep, iteration)'s lane in the run's plan: the executions its
/// harnesses are expected to report and the artifacts' identity.
pub(super) fn test_lane_record(
    r: &ReadySweep<'_>,
    lane: usize,
    label: String,
) -> check_cmd::LaneRecord {
    use check_cmd::{Inventory, LaneIdx, LaneKind, LaneRecord, PairId, Resolution};
    let lane = LaneIdx::new(lane);
    let shape = check_cmd::shape_id(r.sweep);
    let Some(focused) = &r.focused else {
        // Doctests are not enumerable: the lane exists, expecting nothing.
        // `LaneRecord::empty` gives a doc-only lane the doctest inventory.
        return LaneRecord::empty(lane, label, LaneKind::DocOnly, shape);
    };
    let mut rec = LaneRecord::empty(lane, label, LaneKind::Serial, shape.clone());
    rec.include_ignored = true;
    let executions = focused
        .runs
        .iter()
        .flat_map(|run| {
            run.names.iter().map(|name| PairId {
                shape: shape.clone(),
                resolution: Resolution::Combined,
                unit: run.unit.clone(),
                test: name.clone().into(),
            })
        })
        .collect();
    rec.inventory = Inventory::Prepared {
        executions,
        ignored_selected: Vec::new(),
        outside_claim: Vec::new(),
        artifacts: focused.artifacts.clone(),
        unlisted: Vec::new(),
    };
    rec
}

/// One sweep, built and ready: what every `-N` iteration of it shares.
pub(super) struct SweepPlan<'a> {
    pub(super) shape: BuildShape<'a>,
    pub(super) name: &'a str,
    /// The harnesses holding a match, run directly; `None` for a doc-only
    /// sweep.
    pub(super) focused: Option<&'a FocusedPlan>,
    /// The commands of a doc-only sweep's doctests, one for each library.
    pub(super) doctests: &'a [brokkr_build_plan::Launch],
    pub(super) env: &'a [(&'a str, &'a str)],
    /// `--timings`' collection, when asked for.
    pub(super) timings: Option<&'a std::cell::RefCell<Vec<check_cmd::TestTiming>>>,
    pub(super) state_root: &'a Path,
    pub(super) ceiling: Duration,
    /// The sweep's label when several sweeps run, so its tag says which.
    pub(super) sweep_label: Option<&'a str>,
    pub(super) repeat: u32,
    pub(super) repeat_state: &'a RepeatState,
}

/// Run iteration `n` of a sweep and report it, printing its footers. `tap` is
/// the iteration's lane in the run's journal.
#[allow(clippy::too_many_lines)] // linear: run, account, report, footers
pub(super) fn run_iteration(
    console: &ConsoleSession,
    plan: &SweepPlan<'_>,
    n: u32,
    tap: Option<&check_cmd::LaneTap>,
) -> Result<RunReport, DevError> {
    let (pkg, name, repeat) = (plan.shape.pkg(), plan.name, plan.repeat);
    let tag = |target: Option<&str>, name: &str| {
        let quals: Vec<&str> = plan.sweep_label.into_iter().chain(target).collect();
        let quals = if quals.is_empty() {
            String::new()
        } else {
            format!(" [{}]", quals.join(", "))
        };
        let run = if repeat > 1 {
            format!(" run {n}/{repeat}")
        } else {
            String::new()
        };
        format!("{pkg}::{name}{quals}{run}")
    };
    // Under `-N`, the invocation is identical every iteration - log it for run
    // 1 only.
    let announce = n == 1;
    // The sweep a timing is listed under, with the iteration under `-N`.
    let timing_label = if repeat > 1 {
        format!("{} run {n}/{repeat}", plan.shape.sweep.label)
    } else {
        plan.shape.sweep.label.clone()
    };
    let timings = plan.timings.map(|t| (timing_label.as_str(), t));

    let Some(focused) = plan.focused else {
        // A doc-only sweep: rustdoc over the package's library, the user's
        // substring unchanged.
        let mut parts = Vec::new();
        for library in plan.doctests {
            let report = run_library(console, plan, library, n, &tag(None, name), timings, tap)?;
            let stop = report.timed_out;
            parts.push(report);
            if stop {
                break;
            }
        }
        return Ok(RunReport::merge(parts));
    };

    if focused.runs.is_empty() {
        // Nothing prints here: whether "no match in this sweep" is news depends
        // on whether another sweep ran the name, which only the caller knows
        // (see `NoMatchNote`).
        return Ok(RunReport::bare(Outcome::NoMatch));
    }

    let mut parts = Vec::new();
    for run in &focused.runs {
        // Under `--timeout`, this run's resolved name exactly; otherwise the
        // user's substring, unchanged.
        let filter = run.exact.as_deref().unwrap_or(name);
        let args = direct_libtest_args(filter, run.exact.is_some());
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let launch = test_runner::Launch::Direct {
            program: &run.program,
        };
        let libtest = test_runner::LibtestArgs::from_argv(&arg_refs)?;
        // Show the runner's effective argv and the names of the environment
        // overrides. The reconstructed values may contain credentials.
        let command = output::CommandLine {
            program: run.program.as_ref(),
            args: &libtest.render(),
            cwd: &run.cwd,
        }
        .with_environment(run.env.iter().map(|(key, _)| key.as_str()), &[]);
        let invocation = format!(
            "{command} # sweep {:?}, harness {:?}",
            plan.shape.sweep.label, run.label
        );
        if announce {
            console.detail(&invocation);
        }
        let test_tag = |test: &str, wall: &str| lone_test_tag(plan, &run.label, n, test, wall);
        let env: Vec<_> = run
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .collect();
        // The harness's stream is this binary's, and under `--timeout` this
        // one test's: what lets a kill or a crash be charged to it.
        let observe = tap.map_or_else(test_runner::Observe::default, |tap| {
            let origin = check_cmd::StreamOrigin::Binary {
                resolution: None,
                unit: run.unit.clone(),
                one_test: run.exact.clone(),
            };
            test_runner::Observe {
                sink: Some(tap.sink(move |_| origin.clone(), false)),
            }
        });
        // Execute the original Cargo path even on repeats: verification is
        // at sweep entry, not per launch. A later rename can change what the
        // path names, by an outside writer or by a child brokkr launched (a
        // test or listing run, which may compile under the hold it inherits).
        // A held descriptor would pin only the inode, not in-place writes,
        // support binaries or libraries, and would change AT_EXECFN and the
        // filename a script interpreter receives.
        let report = run_one(
            console,
            launch,
            libtest,
            &run.cwd,
            plan.state_root,
            &env,
            &OneRun {
                // Under `--timeout` each process is one test: it names it.
                tag: &tag(Some(&run.label), filter),
                test_tag: Some(&test_tag),
                target: &run.label,
                ceilings: ceilings_for(&run.exact, plan.ceiling),
                listed: Some(&run.names),
                observe,
                timings,
            },
            plan.repeat_state,
            n > 1,
        )
        .inspect_err(|_| show_failed_invocation(console, plan.repeat_state, &invocation))?;
        show_reproduction(
            console,
            plan.repeat_state,
            matches!(report.outcome, Outcome::Fail | Outcome::BuildFailed),
            &invocation,
        );
        // A blown budget stops everything, the remaining harnesses included.
        let stop = report.timed_out;
        parts.push(report);
        if stop {
            break;
        }
    }
    Ok(RunReport::merge(parts))
}

/// Run the matching doctests of one library, with the command the build gave.
fn run_library(
    console: &ConsoleSession,
    plan: &SweepPlan<'_>,
    library: &brokkr_build_plan::Launch,
    n: u32,
    tag: &str,
    timings: Option<(&str, &std::cell::RefCell<Vec<check_cmd::TestTiming>>)>,
    tap: Option<&check_cmd::LaneTap>,
) -> Result<RunReport, DevError> {
    let launch = test_runner::Launch::Command {
        argv: &library.argv,
        doctest: true,
    };
    let args = direct_libtest_args(plan.name, false);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let libtest = test_runner::LibtestArgs::from_argv(&arg_refs)?;
    let command = output::CommandLine {
        program: library
            .argv
            .first()
            .map_or("rustdoc", String::as_str)
            .as_ref(),
        args: library.argv.get(1..).unwrap_or_default(),
        cwd: &library.cwd,
    };
    let invocation = format!(
        "{command} # doctests matching {:?}, sweep {:?}",
        plan.name, plan.shape.sweep.label
    );
    if n == 1 {
        console.detail(&invocation);
    }
    let env = check_cmd::launch_env(library, plan.env);
    let env: Vec<_> = env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_os_str()))
        .collect();
    let observe = tap.map_or_else(test_runner::Observe::default, |tap| test_runner::Observe {
        sink: Some(tap.sink(
            |_| check_cmd::StreamOrigin::Doctest { resolution: None },
            false,
        )),
    });
    let report = run_one(
        console,
        launch,
        libtest,
        &library.cwd,
        plan.state_root,
        &env,
        &OneRun {
            tag,
            test_tag: None,
            target: "",
            ceilings: ceilings_for(&None, plan.ceiling),
            listed: None,
            observe,
            timings,
        },
        plan.repeat_state,
        n > 1,
    )
    .inspect_err(|_| show_failed_invocation(console, plan.repeat_state, &invocation))?;
    show_reproduction(
        console,
        plan.repeat_state,
        matches!(report.outcome, Outcome::Fail | Outcome::BuildFailed),
        &invocation,
    );
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_sweep_cannot_write_to_lane_zero() {
        let inventory = TestInventory {
            plan: check_cmd::AccountingPlan::default(),
            journal: PathBuf::new(),
            first_lane: Vec::new(),
        };
        assert!(inventory.tap(0, 1).is_err());
    }
}
