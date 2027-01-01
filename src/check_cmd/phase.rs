//! `brokkr check` orchestration over the plan `plan_check` builds.
//!
//! `cmd_check` runs the setup around the plan, sequences the convention
//! phases and the build phases, hands off to `prepare` and the test driver,
//! and does the accounting and the coverage audit. Each phase runs inside the
//! run context's `in_phase`, and a failure is attributed to its phase here.
//! The sweep list it runs comes from `activation::decide_active_sweeps`.

use std::path::{Path, PathBuf};

use crate::build;
use crate::config::{
    Certifies, CheckEntry, DependencyRule, GremlinsConfig, HeaderConfig, LintSweep, LintsConfig,
    ManifestConfig, QuarantineEntry, RustdocConfig, ScriptCheck, Stage, TestConfig, TextlintRule,
};
use crate::diagnostic::OwnerIndex;
use crate::error::DevError;
use crate::output;
use crate::profile::PlannedSweep;
use crate::project::Project;

use super::accounting::{
    AccountingBlocks, AccountingPaths, AccountingPlan, ContinuationReport, DoctestAccounting,
    ExecutionAccounting, JournalRecord, Outcome, Reconciliation, TerminationSummary,
    build_continuation, reconcile_run,
};
use super::advice;
use super::check_plan::{
    CheckPlan, Invocation, Narrator, PhaseSchedule, PhaseSkip, PlanInputs, plan_check,
};
use super::fixture_lint::run_fixture_lint_phase;
use super::lanes::{LaneIdx, Lanes};
use super::phase_type::{Phase, PhaseFailure};
use super::prepare::UniverseSelectors;
use super::report::{RunScope, conventions_close, conventions_open};
use super::reporter::Reporter;
use super::script_ledger::{ScriptGaps, ScriptLedger};
use super::selection::{ForwardedArgs, GatedPhases, ReachLedger};
use super::verdict::{INCOMPLETE_CHECK_EXIT_CODE, RunReport};
use super::watchdog::{CheckRun, WATCHDOG_EXIT_CODE, active_check_run, phase_elapsed};
use super::{
    BackgroundScripts, Benches, CargoPreparer, FinishInput, LaneInputs, LazyTree, ProfilePrep,
    TestPhaseArgs, TestPhaseFailure, TestTiming, build_profile, emit_timings, finish_check,
    fmt_wall, prepare_profile, repair_gremlins, report_dead_filters, report_policy, required_tests,
    run_bench, run_clippy_phase, run_dependency_rules, run_gremlins, run_header, run_manifest,
    run_member_check_phase, run_publish_cycle, run_rustdoc_phase, run_script_checks, run_stop,
    run_test_phase, run_textlint, runtime_budget, universe_selectors, workspace_doc_metadata,
};
use crate::output::ConsoleSession;

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn cmd_check(
    console: &ConsoleSession,
    project: Option<Project>,
    project_root: &Path,
    state_root: &Path,
    runtime_policy: Option<crate::config::CheckRuntimeConfig>,
    check_entries: &[CheckEntry],
    lint_sweeps: &[LintSweep],
    dependency_rules: &[DependencyRule],
    quarantine: &[QuarantineEntry],
    test_cfg: Option<&TestConfig>,
    gated: GatedPhases<'_>,
    gremlins_cfg: Option<&GremlinsConfig>,
    header_cfg: Option<&HeaderConfig>,
    textlint_rules: &[TextlintRule],
    script_checks: &[ScriptCheck],
    manifest_cfg: Option<&ManifestConfig>,
    benches: Benches<'_>,
    rustdoc_cfg: Option<&RustdocConfig>,
    lints: &LintsConfig,
    features: &[String],
    no_default_features: bool,
    packages: &[String],
    resolve: Option<crate::config::Resolve>,
    profile_name: Option<&str>,
    gate: bool,
    force_rust: bool,
    json: bool,
    timings: bool,
    commands: bool,
    extra_args: &[String],
    tests_only: bool,
) -> Result<(), DevError> {
    let scope = RunScope::begin(console, commands)?;
    let run = scope.run();
    let recording = runtime_budget::Recording::begin(console, state_root, project_root);
    let started = std::time::Instant::now();
    let inputs = PlanInputs {
        project_root,
        check_entries,
        lint_sweeps,
        quarantine,
        test_cfg,
        gated,
        script_checks,
        rustdoc_configured: rustdoc_cfg.is_some(),
        features,
        no_default_features,
        packages,
        resolve,
        profile_name,
        gate,
        force_rust,
        extra_args,
        tests_only,
    };
    let what = if tests_only { "tests" } else { "check" };
    // The summary/trailer scope label: the CLI `-p` set, comma-joined so the
    // `--json` `package` field stays a string.
    let package_label = (!packages.is_empty()).then(|| packages.join(","));
    // What the run reports beyond its verdict: how it stopped, and - under a
    // complete claim - the policy and execution-accounting blocks.
    let mut run_report = RunReport::default();
    let refused = |recording: runtime_budget::Recording, error| {
        recording.finish(
            console,
            runtime_budget::Outcome {
                profile: profile_name,
                scope: runtime_budget::Scope::Planning,
                passed: false,
                whole: true,
                elapsed: started.elapsed(),
                policy: runtime_policy,
            },
        );
        Err(error)
    };
    // What the command line and the config refuse on their own is refused
    // before anything is rewritten.
    let invocation = match Invocation::resolve(&inputs) {
        Ok(invocation) => invocation,
        Err(error) => return refused(recording, error),
    };
    // Repair first and plan second. The plan, the metadata behind it and the
    // markdown-only answer then all describe the tree the phases judge.
    if !invocation.skips(Phase::Gremlins) {
        let repaired = in_phase(run, console, Phase::Gremlins, || {
            let (files, result) = repair_gremlins(console, project_root, gremlins_cfg);
            run_report.note_repaired(files);
            result.map_err(Into::into)
        });
        if let Err(failure) = repaired {
            // A phase ran and failed, so this is a verdict, with its trailer,
            // although no plan exists yet.
            let outcome = Err(failure.error.into_dev_error());
            crate::health::warn_pressure(console, state_root);
            console.disable_status_line();
            let deadline = run.seal_check_verdict(console, std::time::Instant::now());
            let stop = run_stop(&outcome, deadline, crate::shutdown::should_unwind());
            let elapsed = started.elapsed();
            recording.finish(
                console,
                runtime_budget::Outcome {
                    profile: invocation.profile_label.as_deref(),
                    scope: runtime_budget::Scope::Partial,
                    passed: false,
                    whole: true,
                    elapsed,
                    policy: runtime_policy,
                },
            );
            return finish_check(
                console,
                FinishInput {
                    what,
                    outcome: &outcome,
                    stop,
                    certifies: invocation.certifies,
                    profile_label: &invocation.profile_label,
                    sweep_labels: &[],
                    lints,
                    skip_phases: invocation.skip_phases,
                    prose_only: false,
                    package: package_label.as_deref(),
                    failing_phase: failure.phase,
                    report: run_report,
                    runtime_budget_failed: false,
                    json,
                    elapsed,
                },
            );
        }
    }
    let tree = LazyTree::new(project_root);
    let mut plan = match plan_check(console, &inputs, &tree, &Narrator::live()) {
        Ok(plan) => plan,
        Err(error) => {
            run_report.disclose_repairs(console);
            return refused(recording, error);
        }
    };
    let (certifies, skip_phases) = (plan.run.certifies, plan.run.skip_phases);

    let mut collected_timings: Vec<TestTiming> = Vec::new();
    // Which sweeps any phase actually started work on, for the trailer's
    // `sweeps` list. Policy coverage never reads this - it reads the plan.
    let mut ledger = ReachLedger::default();
    let scripts = ScriptLedger::default();

    let sweep_plans = std::cell::OnceCell::new();
    let (background, conventions) = run_convention_phases(
        console,
        &ConventionPhaseArgs {
            project_root,
            tree: &tree,
            gremlins_cfg,
            header_cfg,
            textlint_rules,
            manifest_cfg,
            benches,
            script_checks: &plan.owed_scripts,
            scripts: &scripts,
            dependency_rules,
            check_entries,
            lint_sweeps,
            test_cfg,
            sweep_plans: &sweep_plans,
            commands,
        },
        &plan.schedule,
        run,
    );
    let build_args = BuildPhaseArgs {
        project,
        project_root,
        state_root,
        inputs: &inputs,
        lints,
        rustdoc_cfg,
        commands,
        background: &background,
        scripts: &scripts,
    };
    // Funnel every phase failure through the same join and verdict.
    let run_phases = || -> Result<(), CheckFailure> {
        conventions?;
        if unscoped(&inputs)
            && let Some(entries) = sweep_plans.get()
        {
            let sweeps: Vec<_> = entries
                .iter()
                .map(|entry| advice::Planned {
                    check: entry.section == "[[check]]",
                    entry: &entry.entry,
                    plans: &entry.plans,
                    ruled: dependency_rules
                        .iter()
                        .any(|rule| rule.sweep.as_deref() == Some(entry.entry.name.as_str())),
                })
                .collect();
            for line in advice::unexplained(&sweeps) {
                console.warn(&line);
            }
        }

        // The pre-clippy scripts are the only writers brokkr has started
        // since it planned. Nothing has been built, so the run takes the
        // lanes the workspace asks for now.
        if runs_scripts_at(&plan, Stage::PreClippy) && !plan.schedule.prose_only {
            plan.replan(console, &inputs, &tree)?;
        }
        // Raised here, after the conventions and before anything is built.
        plan.tests.doc_refusal()?;
        crate::front::active(project_root, active_builds(&plan));
        if !plan.schedule.skips(Phase::FixtureLint) {
            super::fixture_lint::protect_variants(project_root, &plan.selections.fixtures);
        }
        run_build_phases(
            console,
            &build_args,
            &mut plan,
            run,
            &mut ledger,
            timings.then_some(&mut collected_timings),
            &mut run_report,
        )
    };
    let outcome = run_phases();
    // Join on every path before the verdict and teardown. Resolve the error
    // and its phase together.
    let (outcome, failing_phase) = resolve_phase_outcome(
        console,
        outcome,
        background.join(console, &scripts),
        crate::cargo_env::failure().map(|record| {
            let phase = record.phase;
            (DevError::CargoEnv(record), phase)
        }),
    );

    let outcome = outcome.and_then(|()| {
        if plan.schedule.prose_only {
            tree.get(console)?.verify_prose(console)?;
        }
        Ok(())
    });

    if timings {
        emit_timings(console, &collected_timings, plan.tests.sweeps.len() > 1);
    }
    // Free space under brokkr's own state, a warning that never fails the
    // run: statvfs per store root, no walk.
    crate::health::warn_pressure(console, state_root);

    let ran_labels = ledger.reached_labels(plan.tests.sweeps.iter().chain(plan.linted.lint()));

    // Finish the status-line write while the whole-run clock can still fire.
    console.disable_status_line();
    let deadline = run.seal_check_verdict(console, std::time::Instant::now());
    let shutdown = crate::shutdown::should_unwind();
    let stop = run_stop(&outcome, deadline, shutdown);
    let elapsed = started.elapsed();
    let runtime_scope = if plan.schedule.prose_only {
        runtime_budget::Scope::Prose
    } else if certifies == Some(Certifies::Partial) || !skip_phases.is_empty() {
        runtime_budget::Scope::Partial
    } else if !unscoped(&inputs) {
        runtime_budget::Scope::Scoped
    } else {
        runtime_budget::Scope::Full
    };
    let gaps = scripts.take_gaps();
    let complete_claim = certifies == Some(Certifies::Complete);
    let budget_failed = recording.finish(
        console,
        runtime_budget::Outcome {
            profile: plan.run.profile_label.as_deref(),
            scope: runtime_scope,
            passed: outcome.is_ok() && stop.is_none(),
            whole: !gaps.leave_incomplete(complete_claim),
            elapsed,
            policy: runtime_policy,
        },
    );
    let outcome = if budget_failed {
        Err(DevError::ExitCode(crate::error::EXIT_FAILURE))
    } else {
        outcome
    };
    run_report.record_scripts(gaps);
    finish_check(
        console,
        FinishInput {
            what,
            outcome: &outcome,
            stop,
            certifies,
            profile_label: &plan.run.profile_label,
            sweep_labels: &ran_labels,
            lints,
            skip_phases,
            prose_only: plan.schedule.prose_only,
            package: package_label.as_deref(),
            failing_phase,
            report: run_report,
            runtime_budget_failed: budget_failed,
            json,
            elapsed,
        },
    )
}

/// Whether the run has a script check at `stage` that it does run.
fn runs_scripts_at(plan: &CheckPlan<'_>, stage: Stage) -> bool {
    !plan.schedule.skips(Phase::ScriptCheck) && plan.owed_scripts.iter().any(|c| c.stage == stage)
}

/// Background findings take precedence over ordinary foreground errors.
/// Cargo env already reported its failure and supplies the verdict only
/// when both phase paths succeeded.
fn resolve_phase_outcome(
    console: &ConsoleSession,
    foreground: Result<(), CheckFailure>,
    background: Result<(), DevError>,
    cargo_env: Option<(DevError, Option<Phase>)>,
) -> (Result<(), DevError>, Option<Phase>) {
    let phase = foreground.as_ref().err().and_then(|failure| failure.phase);
    let foreground = foreground.map_err(|failure| failure.error.into_dev_error());
    match (foreground, background) {
        (Err(DevError::Interrupted), _) | (_, Err(DevError::Interrupted)) => {
            (Err(DevError::Interrupted), phase)
        }
        (foreground, Err(background)) => {
            // The join already printed the background findings. Keep any
            // foreground diagnostic that would have printed at the verdict.
            if let Err(error) = foreground
                && error.has_pending_diagnostic()
            {
                console.error(&error.to_string());
            }
            (Err(background), Some(Phase::ScriptCheck))
        }
        (Err(error), Ok(())) => (Err(error), phase),
        (Ok(()), Ok(())) => match cargo_env {
            Some((error, phase)) => (Err(error), phase),
            None => (Ok(()), None),
        },
    }
}

/// `check --textlint NAME` / `--script NAME`: run the named `[[textlint]]` rules
/// and `[[script_check]]` entries and nothing else, for a human iterating on one
/// failing gate. Every other phase is skipped, script checks run regardless of
/// their stage, and the run announces itself as a selection - it certifies
/// nothing, which is why clap refuses it beside `--gate`, a profile, `-p`, and
/// `--json` (a trailer a machine could read as a verdict).
///
/// A name matching no entry is an error listing the known names: a typo that
/// selected nothing would otherwise print a green run.
pub(crate) fn cmd_check_selected(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    textlint_rules: &[TextlintRule],
    script_checks: &[ScriptCheck],
    textlint_names: &[String],
    script_names: &[String],
) -> Result<(), DevError> {
    let recording = runtime_budget::Recording::begin(console, state_root, project_root);
    let started = std::time::Instant::now();
    let result = run_selected_entries(
        console,
        project_root,
        textlint_rules,
        script_checks,
        textlint_names,
        script_names,
    );
    recording.finish(
        console,
        runtime_budget::Outcome {
            profile: None,
            scope: runtime_budget::Scope::Selection,
            passed: result.is_ok(),
            whole: true,
            elapsed: started.elapsed(),
            policy: None,
        },
    );
    result
}

fn run_selected_entries(
    console: &ConsoleSession,
    project_root: &Path,
    textlint_rules: &[TextlintRule],
    script_checks: &[ScriptCheck],
    textlint_names: &[String],
    script_names: &[String],
) -> Result<(), DevError> {
    let (rules, checks) =
        select_entries(textlint_rules, script_checks, textlint_names, script_names)?;
    announce_selection(console);
    let started = std::time::Instant::now();
    let ledger = ScriptLedger::default();
    let tree = LazyTree::new(project_root);
    let textlint = {
        let _timer = runtime_budget::measure(runtime_budget::Work::Phase, Phase::Textlint, "");
        run_textlint(console, &tree, &rules)
    };
    // Every stage in one pass: the selection names entries, and an entry's stage
    // only orders it around phases this run does not execute.
    let scripts = if checks.is_empty() {
        Ok(())
    } else {
        let _timer = runtime_budget::measure(runtime_budget::Work::Phase, Phase::ScriptCheck, "");
        let mut checks = checks;
        for c in &mut checks {
            c.stage = Stage::PreClippy;
        }
        // Scripts need no Git inventory. Refuse only a known partial repair.
        let inputs = match tree.get(console) {
            Ok(tree) => tree.check_script_inputs(false),
            Err(DevError::Interrupted) => Err(DevError::Interrupted),
            Err(_) => Ok(()),
        };
        inputs.and_then(|()| {
            run_script_checks(console, project_root, &checks, Stage::PreClippy, &ledger)
        })
    };
    let elapsed = started.elapsed();
    if active_check_run()
        .and_then(|run| run.seal_verdict(std::time::Instant::now()))
        .is_some()
    {
        return Err(DevError::ExitCode(WATCHDOG_EXIT_CODE));
    }
    if crate::shutdown::should_unwind()
        || matches!(scripts, Err(DevError::Interrupted))
        || matches!(textlint, Err(DevError::Interrupted))
    {
        return Err(DevError::Interrupted);
    }
    // Both halves always run, so every failure is accounted for - not whichever
    // came first, which would hide a script failure behind textlint's.
    let failed: Vec<DevError> = [textlint, scripts]
        .into_iter()
        .filter_map(Result::err)
        .collect();
    let gaps = ledger.take_gaps();
    if let Some(line) = gaps.fallback_line() {
        console.run_msg(&line);
    }
    finish_selection(console, &failed, &gaps, elapsed)
}

pub(super) fn announce_selection(console: &ConsoleSession) {
    console.run_msg("selected entries only - not a gate; run `brokkr check` before committing");
}

/// Close a `--textlint`/`--script` selection. A failed one shows every pending
/// diagnostic, and exit 1 leaves the reports as the last output.
pub(super) fn finish_selection(
    console: &ConsoleSession,
    failed: &[DevError],
    gaps: &ScriptGaps,
    elapsed: std::time::Duration,
) -> Result<(), DevError> {
    if failed.is_empty() && gaps.leave_incomplete(false) {
        console.error(&format!(
            "selection incomplete ({})",
            output::format_duration(elapsed)
        ));
        console.error(&gaps.explain(false).join("\n"));
        return Err(DevError::ExitCode(INCOMPLETE_CHECK_EXIT_CODE));
    }
    if failed.is_empty() {
        console.run_msg(&format!(
            "selection passed ({})",
            output::format_duration(elapsed)
        ));
        return Ok(());
    }
    for e in failed {
        if e.has_pending_diagnostic() {
            console.error(&e.to_string());
        }
    }
    Err(DevError::ExitCode(1))
}

/// The rules and script checks a selection names. Reads the config alone, so
/// dispatch asks it before the lock and a typo never waits.
pub(crate) fn select_entries(
    textlint_rules: &[TextlintRule],
    script_checks: &[ScriptCheck],
    textlint_names: &[String],
    script_names: &[String],
) -> Result<(Vec<TextlintRule>, Vec<ScriptCheck>), DevError> {
    Ok((
        select_named(textlint_rules, textlint_names, |r| &r.name, "[[textlint]]")?,
        select_named(script_checks, script_names, |c| &c.name, "[[script_check]]")?,
    ))
}

/// The entries whose name is in `names`, in config order. Each requested name
/// must match at least one entry.
fn select_named<T: Clone>(
    entries: &[T],
    names: &[String],
    name_of: impl Fn(&T) -> &String,
    section: &str,
) -> Result<Vec<T>, DevError> {
    if let Some(missing) = names
        .iter()
        .find(|n| !entries.iter().any(|e| name_of(e) == *n))
    {
        let known: Vec<&str> = entries.iter().map(|e| name_of(e).as_str()).collect();
        let known = if known.is_empty() {
            "none defined".to_owned()
        } else {
            known.join(", ")
        };
        return Err(DevError::Config(format!(
            "no {section} entry named {missing:?} (known: {known})"
        )));
    }
    Ok(entries
        .iter()
        .filter(|e| names.contains(name_of(e)))
        .cloned()
        .collect())
}

/// A foreground error keeps its own phase after the live clock closes.
struct CheckFailure {
    phase: Option<Phase>,
    error: PhaseFailure,
}

impl CheckFailure {
    fn at(phase: Phase, error: PhaseFailure) -> Self {
        Self {
            phase: Some(phase),
            error,
        }
    }
}

impl From<DevError> for CheckFailure {
    fn from(error: DevError) -> Self {
        Self {
            phase: None,
            error: error.into(),
        }
    }
}

/// Run `work` as `phase` of `run`, its failure attributed to that phase.
fn in_phase<T>(
    run: &CheckRun,
    console: &ConsoleSession,
    phase: Phase,
    work: impl FnOnce() -> Result<T, PhaseFailure>,
) -> Result<T, CheckFailure> {
    run.in_phase(console, phase, work)
        .map_err(|error| CheckFailure::at(phase, error))
}

/// [`in_phase`] for a convention phase, whose work fails with a plain error.
fn convention(
    run: &CheckRun,
    console: &ConsoleSession,
    phase: Phase,
    work: impl FnOnce() -> Result<(), DevError>,
) -> Result<(), CheckFailure> {
    in_phase(run, console, phase, || work().map_err(Into::into))
}

/// Everything the convention phases (gremlins through publish cycle) need,
/// bundled so `cmd_check` stays readable.
struct ConventionPhaseArgs<'a> {
    project_root: &'a Path,
    tree: &'a LazyTree<'a>,
    gremlins_cfg: Option<&'a GremlinsConfig>,
    header_cfg: Option<&'a HeaderConfig>,
    textlint_rules: &'a [TextlintRule],
    manifest_cfg: Option<&'a ManifestConfig>,
    benches: Benches<'a>,
    script_checks: &'a [ScriptCheck],
    scripts: &'a ScriptLedger,
    dependency_rules: &'a [DependencyRule],
    /// The sweep catalogue a resolved dependency rule names its sweep from,
    /// whichever sweeps this run selected.
    check_entries: &'a [CheckEntry],
    lint_sweeps: &'a [LintSweep],
    test_cfg: Option<&'a TestConfig>,
    /// The plans the dependency rules phase makes of every configured sweep.
    /// Empty when the run skips that phase.
    sweep_plans: &'a std::cell::OnceCell<Vec<super::sweep_plans::EntryPlans>>,
    commands: bool,
}

/// Run the convention phases in order, honouring `skip_phases`.
fn run_convention_phases(
    console: &ConsoleSession,
    a: &ConventionPhaseArgs<'_>,
    schedule: &PhaseSchedule,
    run: &CheckRun,
) -> (BackgroundScripts, Result<(), CheckFailure>) {
    // The convention phases share one green line: each is seconds at most
    // and "ok" plus its counts is all a pass has to say.
    let started = std::time::Instant::now();
    conventions_open(console);
    let background = BackgroundScripts::start(
        console,
        a.project_root,
        a.script_checks,
        schedule.skips(Phase::ScriptCheck),
    );
    let result = run_convention_phases_inner(console, a, schedule, run);
    conventions_close(console, result.is_ok(), started.elapsed());
    (background, result)
}

fn run_convention_phases_inner(
    console: &ConsoleSession,
    a: &ConventionPhaseArgs<'_>,
    schedule: &PhaseSchedule,
    run: &CheckRun,
) -> Result<(), CheckFailure> {
    if !schedule.skips(Phase::Gremlins) {
        convention(run, console, Phase::Gremlins, || {
            run_gremlins(console, a.tree, a.gremlins_cfg)
        })?;
    }
    if !schedule.skips(Phase::Header) {
        convention(run, console, Phase::Header, || {
            run_header(console, a.tree, a.header_cfg)
        })?;
    }
    if !schedule.skips(Phase::Textlint) {
        convention(run, console, Phase::Textlint, || {
            run_textlint(console, a.tree, a.textlint_rules)
        })?;
    }
    if !schedule.skips(Phase::Manifest) {
        convention(run, console, Phase::Manifest, || {
            run_manifest(console, a.tree, a.manifest_cfg)
        })?;
    }
    if !schedule.skips(Phase::Bench) {
        convention(run, console, Phase::Bench, || run_bench(console, a.benches))?;
    }
    if !schedule.skips(Phase::ScriptCheck) {
        // Pre-clippy, pre-test and post-test each get their own advertised
        // five minutes under the same public phase name.
        convention(run, console, Phase::ScriptCheck, || {
            run_script_checks(
                console,
                a.project_root,
                a.script_checks,
                Stage::PreClippy,
                a.scripts,
            )
        })?;
    }
    if !schedule.skips(Phase::DependencyRules) {
        convention(run, console, Phase::DependencyRules, || {
            run_dependency_rules(
                console,
                a.project_root,
                a.dependency_rules,
                (a.check_entries, a.lint_sweeps),
                a.test_cfg,
                a.commands,
                Some(a.sweep_plans),
            )
        })?;
    }
    if !schedule.skips(Phase::PublishCycle) {
        convention(run, console, Phase::PublishCycle, || {
            run_publish_cycle(console, a.project_root, a.commands)
        })?;
    }
    Ok(())
}

/// What the build phases need beside the plan, which they take apart: the test
/// lanes in it can be planned again between two of them.
struct BuildPhaseArgs<'a> {
    project: Option<Project>,
    project_root: &'a Path,
    /// Config-dir root where brokkr's own `.brokkr` state lives. Equals
    /// `project_root` except under the one-level-up foreign-checkout layout,
    /// where cargo runs in `project_root` (the code tree) but hung-test
    /// snapshots must stay out of the foreign repo.
    state_root: &'a Path,
    /// What the run was planned from, to plan the test lanes again.
    inputs: &'a PlanInputs<'a>,
    /// `[lints]`: `allow`, suppressed via `-A` on every sweep, and the sited
    /// `allow_exact` list, filtered at JSON ingestion.
    lints: &'a LintsConfig,
    /// `[rustdoc]`; `None` leaves the rustdoc phase inert.
    rustdoc_cfg: Option<&'a RustdocConfig>,
    /// Print each cargo command (`--commands`).
    commands: bool,
    /// Joined before the prepare phase lists anything.
    background: &'a BackgroundScripts,
    scripts: &'a ScriptLedger,
}

/// The prepared profile and where its record lives on disk.
pub(super) struct Prepared {
    prep: ProfilePrep,
    /// `None` when the plan could not be persisted; the audit then reports a
    /// record that does not exist rather than one it never read.
    paths: Option<AccountingPaths>,
    /// The test phase started. A run that stopped in preparation executed
    /// nothing, so its plan's executions are unobserved because nothing ran,
    /// not because a stop interrupted them - there is nothing to continue.
    test_phase_ran: bool,
    journal_marker_unconfirmed: bool,
    /// The `required_tests` this run owes, settled before anything was listed.
    required: Vec<required_tests::Obligation>,
}

/// Run clippy, the test phase and - under a `complete` claim - the `prepare`
/// phase before the tests and the coverage audit after them. Threads the
/// reach ledger (which sweeps each phase group started work on) and the run
/// report the summary carries even on a failing run.
fn run_build_phases<'a>(
    console: &ConsoleSession,
    a: &BuildPhaseArgs<'a>,
    plan: &mut CheckPlan<'a>,
    run: &CheckRun,
    ledger: &mut ReachLedger,
    collected_timings: Option<&mut Vec<TestTiming>>,
    run_report: &mut RunReport,
) -> Result<(), CheckFailure> {
    run_diagnostic_phases(console, a, plan, run, ledger)?;

    if !plan.schedule.skips(Phase::ScriptCheck) {
        in_phase(run, console, Phase::ScriptCheck, || {
            run_script_checks(
                console,
                a.project_root,
                &plan.owed_scripts,
                Stage::PreTest,
                a.scripts,
            )
            .map_err(Into::into)
        })?;
    }
    // The diagnostics judged the tree as it stood. The tests run the lanes the
    // tree they build asks for.
    if runs_scripts_at(plan, Stage::PreTest) && !plan.schedule.skips(Phase::Prepare) {
        plan.replan_tests(console, a.inputs)?;
        plan.tests.doc_refusal()?;
    }
    run_test_phases(console, a, plan, run, ledger, collected_timings, run_report)
}

/// Planning visits even the sweeps this invocation excludes. Spare only
/// the entries with an actual build in at least one phase.
pub(super) fn active_builds(plan: &CheckPlan<'_>) -> Vec<brokkr_build_store::Sweep> {
    let mut sweeps = Vec::new();
    for (phase, lanes, selection) in [
        (Phase::Clippy, plan.linted.all(), &plan.selections.clippy),
        (Phase::Rustdoc, plan.linted.all(), &plan.selections.rustdoc),
        (
            Phase::Test,
            plan.tests.sweeps.as_slice(),
            &plan.tests.selection,
        ),
    ] {
        if !plan.schedule.skips(phase) {
            // The test phase builds as check. Diagnostics use their phase names.
            let command = if phase == Phase::Test {
                "check"
            } else {
                phase.as_str()
            };
            for (_, sweep, entry) in selection.entries().iter_with(lanes) {
                if entry.attempt().is_some() {
                    sweeps.push(sweep.owner(command, None).sweep);
                }
            }
        }
    }
    if matches!(
        plan.selections.members,
        super::selection::MemberSelection::Eligible { .. }
    ) {
        sweeps.push(crate::front::member_owner().sweep);
    }
    sweeps
}

fn unscoped(inputs: &PlanInputs<'_>) -> bool {
    inputs.features.is_empty()
        && !inputs.no_default_features
        && inputs.packages.is_empty()
        && inputs.extra_args.is_empty()
}

/// The build phases from preparation on, over a plan that no longer changes.
fn run_test_phases(
    console: &ConsoleSession,
    a: &BuildPhaseArgs<'_>,
    plan: &CheckPlan<'_>,
    run: &CheckRun,
    ledger: &mut ReachLedger,
    collected_timings: Option<&mut Vec<TestTiming>>,
    run_report: &mut RunReport,
) -> Result<(), CheckFailure> {
    let schedule = &plan.schedule;
    let tests = &plan.tests;
    let certifying = plan.run.claim.requires_attribution();
    let mut test_failure = None;
    let mut prepared = None;
    // A package selection refusal takes the test phase's name and runs
    // before preparation.
    if matches!(
        schedule.skip_reason(Phase::Prepare),
        Some(PhaseSkip::TestRefused)
    ) {
        in_phase(run, console, Phase::Test, || {
            tests.selection.check_refusal().map_err(Into::into)
        })?;
    }
    if !schedule.skips(Phase::Prepare) {
        let preparation = in_phase(run, console, Phase::Prepare, || {
            run_prepare_phase(console, a, plan, run, certifying).map_err(Into::into)
        });
        let mut p = match preparation {
            Ok(p) => p,
            Err(error) => {
                // Metadata and the background join can fail before listing.
                // Keep the operational error for the final phase resolver.
                let p = unavailable_preparation(&tests.sweeps, certifying);
                runtime_budget::inventory(&p.prep.plan, false);
                test_failure = Some(error);
                p
            }
        };
        let proceed = if certifying {
            p.prep.error.is_none() && p.prep.plan.complete && p.paths.is_some()
        } else {
            // A lane without an inventory still runs. Only a stop ends the
            // run here.
            !crate::shutdown::should_unwind()
        };
        if proceed && test_failure.is_none() {
            p.test_phase_ran = true;
            let mut termination = None;
            let outcome = in_phase(run, console, Phase::Test, || {
                let outcome = run_test_phase(
                    console,
                    &TestPhaseArgs {
                        project: a.project.clone(),
                        project_root: a.project_root,
                        state_root: a.state_root,
                        sweeps: &tests.sweeps,
                        selection: &tests.selection,
                        doctests: tests.doctests,
                        commands: a.commands,
                        extra_args: a.inputs.extra_args,
                        lints: a.lints,
                        certifying,
                    },
                    Some(&p.prep.lanes),
                    collected_timings,
                    ledger,
                    &mut termination,
                );
                // Lane-entry rechecks and rebuild comparisons.
                for line in crate::test_runner::hash_report("test") {
                    console.detail(&line);
                }
                outcome.map_err(|error| match error {
                    TestPhaseFailure::TestsFailed => PhaseFailure::Findings(Phase::Test),
                    TestPhaseFailure::Error(other) => other.into(),
                })
            });
            run_report.note_termination(termination);
            test_failure = outcome.err();
            if unscoped(a.inputs)
                && (certifying || a.inputs.test_cfg.is_none_or(|cfg| cfg.profiles.is_empty()))
                && let Err(error) = advice::warn_of_sizes(
                    console,
                    a.project_root,
                    a.state_root,
                    &p.prep.plan,
                    &tests.sweeps,
                )
            {
                console.warn(&format!("cannot report test build sizes: {error}"));
            }
        } else if test_failure.is_none() {
            test_failure = Some(CheckFailure::at(
                Phase::Prepare,
                PhaseFailure::Findings(Phase::Prepare),
            ));
        }
        // Finish the observation frame so reconciliation can verify it.
        // The watchdog marker stays armed until the verdict is sealed.
        if p.paths.is_some() {
            p.journal_marker_unconfirmed = run.close_journal(console);
        }
        prepared = Some(p);
    }
    finish_build_phases(console, a, plan, run, prepared, run_report, test_failure)
}

/// No lane has been listed yet. Keep the absence of an inventory distinct
/// from a complete plan that selected zero executions.
fn unavailable_preparation(sweeps: &[PlannedSweep], certifying: bool) -> Prepared {
    Prepared {
        prep: ProfilePrep {
            plan: AccountingPlan {
                certifying,
                incomplete: vec!["preparation stopped before listing".into()],
                ..AccountingPlan::default()
            },
            lanes: Lanes::from_sweeps(sweeps, |_, _| None),
            error: None,
            dead_filters: Vec::new(),
        },
        paths: None,
        test_phase_ran: false,
        journal_marker_unconfirmed: false,
        required: Vec::new(),
    }
}

/// The audit owns its clock even when an earlier failure owns the verdict.
fn record_audit(
    run: &CheckRun,
    console: &ConsoleSession,
    prepared: &Prepared,
    sweeps: &[PlannedSweep],
    quarantine: &[QuarantineEntry],
    tests_green: bool,
    report: &mut RunReport,
) -> Result<(), CheckFailure> {
    in_phase(run, console, Phase::Coverage, || {
        let audit = audit_coverage(console, prepared, sweeps, quarantine, tests_green);
        report.note_termination(audit.termination);
        report.record_accounting(audit.blocks);
        report.record_continuation(audit.continuation);
        audit.result
    })
}

/// What a lane's preparation takes from the workspace as it stands.
struct LaneWorkspace {
    target_dir: PathBuf,
    owners: OwnerIndex,
}

impl LaneWorkspace {
    fn read(console: &ConsoleSession, project_root: &Path) -> Result<Self, DevError> {
        let info = build::project_info(console, project_root)?;
        let owners = OwnerIndex::from_metadata_at(
            &info.workspace_root,
            project_root,
            &info.workspace_members,
            &info.member_manifests,
        );
        Ok(Self {
            target_dir: info.target_dir,
            owners,
        })
    }
}

/// The lane inputs the warm-up and the authoritative builds share.
struct SharedLaneInputs<'a> {
    build: &'a BuildPhaseArgs<'a>,
    allow_flags: &'a [String],
    certifying: bool,
    doctests: bool,
    universe_selectors: &'a UniverseSelectors,
}

impl<'a> SharedLaneInputs<'a> {
    fn over(&self, workspace: &'a LaneWorkspace) -> LaneInputs<'a> {
        LaneInputs {
            project: self.build.project.clone(),
            project_root: self.build.project_root,
            state_root: self.build.state_root,
            target_dir: &workspace.target_dir,
            allow_flags: self.allow_flags,
            owners: &workspace.owners,
            commands: self.build.commands,
            certifying: self.certifying,
            doctests: self.doctests,
            universe_selectors: self.universe_selectors,
        }
    }
}

/// The `prepare` phase: plan the whole invocation, persist the plan, open the
/// journal. A lane that cannot be prepared is reported here, in full, and
/// the plan comes back incomplete rather than not at all.
///
/// Under a certifying claim that is a failure (the markers print as errors and
/// the test phase does not run). Otherwise it is a lane without an inventory:
/// the markers go to the run log, since a lane that is unavailable by design
/// would otherwise warn on every run, and the lane still runs.
#[allow(clippy::too_many_lines)]
fn run_prepare_phase(
    console: &ConsoleSession,
    a: &BuildPhaseArgs<'_>,
    plan: &CheckPlan<'_>,
    run: &CheckRun,
    certifying: bool,
) -> Result<Prepared, DevError> {
    let tests = &plan.tests;
    let extra_args = a.inputs.extra_args;
    let allow_flags = crate::config::lints::test_phase_allow_flags(a.lints);
    let universe_selectors = universe_selectors(&tests.sweeps);
    let shared = SharedLaneInputs {
        build: a,
        allow_flags: &allow_flags,
        certifying,
        doctests: tests.doctests,
        universe_selectors: &universe_selectors,
    };
    // Two steps: every lane warmed (target-dir chains, concurrent, nothing
    // hashed), then every lane built again alone - usually a no-op, though it
    // relinks where a later build replaced its files or a build script reruns
    // - hashed straight after, and listed, with nothing else compiling. The
    // background script checks may compile, so they are joined in between.
    // Raw serial-lane overrides can make the shape and support builds use
    // different roots, or share an intermediate directory across sweeps.
    // Keep that warm-up in one chain. In particular the workspace metadata
    // query cannot represent forwarded `--config` or `--manifest-path`.
    let serial_builds = tests.serial_builds.serial()
        || ForwardedArgs::parse(extra_args).changes_build_directories();
    let warmed_over = LaneWorkspace::read(console, a.project_root)?;
    let builds = build_profile(
        console,
        &shared.over(&warmed_over),
        &tests.sweeps,
        &tests.selection,
        extra_args,
        serial_builds,
    );
    a.background.join(console, a.scripts)?;
    if certifying {
        plan.hold(console, a.inputs)?;
    }
    // Read again: the join and the hold drop the cached workspace, and the
    // authoritative builds must not run on a warm-up's view of it.
    let workspace = LaneWorkspace::read(console, a.project_root)?;
    // Before anything is listed, and from no listing: what the build holds
    // can't decide whether a required test is owed.
    let owed = required_tests::obligations(
        &tests.sweeps,
        &tests.selection,
        &ForwardedArgs::parse(extra_args),
        |sweep| {
            let env: Vec<(&str, &str)> = sweep
                .env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            workspace_doc_metadata(console, a.project_root, &env)
        },
    )?;
    for line in &owed.exempt {
        console.detail(line);
    }
    let mut preparer = CargoPreparer::new(shared.over(&workspace), extra_args, builds);
    let prep = prepare_profile(
        console,
        &tests.sweeps,
        &tests.selection,
        tests.doctests,
        certifying,
        &mut preparer,
    );
    // What the plan's content hashes cost, per site, whatever the outcome.
    for line in crate::test_runner::hash_report("prepare") {
        console.detail(&line);
    }
    for marker in &prep.plan.incomplete {
        if certifying {
            console.error(&format!("prepare: {marker}"));
        } else {
            console.detail(&format!("prepare: {marker}"));
        }
    }
    let paths = match run.open_journal(console, a.state_root, &prep.plan) {
        Ok(p) => {
            console.detail(&format!(
                "prepare: run {}, plan {}, journal {}",
                prep.plan.run_id,
                output::path(&p.plan),
                output::path(&p.journal)
            ));
            Some(p)
        }
        Err(e) => {
            let record_dir = crate::clean::layout::ProjectState::new(a.state_root)
                .accounting_dir()
                .join(&prep.plan.run_id);
            let line = format!(
                "prepare: could not open run accounting at {}: {e}",
                output::path(&record_dir)
            );
            if certifying {
                console.error(&line);
            } else {
                console.detail(&format!("{line}\n  continuing without an execution record"));
            }
            None
        }
    };
    runtime_budget::inventory(&prep.plan, paths.is_some());
    if prep.error.is_none() && prep.plan.complete {
        let executions: usize = prep
            .plan
            .lanes
            .iter()
            .map(|l| l.inventory.executions().len())
            .sum();
        let line = format!(
            "prepare: {}, {} in {}",
            output::count(prep.plan.lanes.len(), "lane"),
            output::count(executions, "expected execution"),
            fmt_wall(phase_elapsed())
        );
        // A certifying run states what it persisted. The in-memory inventory
        // also goes to the log if the execution record could not open.
        if certifying && paths.is_some() {
            console.run_msg(&line);
        } else {
            console.detail(&line);
        }
    }
    Ok(Prepared {
        prep,
        paths,
        test_phase_ran: false,
        journal_marker_unconfirmed: false,
        required: owed.obligations,
    })
}

/// What is judged by compiling alone: clippy, then rustdoc, then each member by
/// itself. Rustdoc comes second because it reuses clippy's compiled
/// dependencies, and before the tests because a doc link is cheaper to fail on
/// than a test suite. The first two run over every lane, the `[[lint_sweep]]`
/// ones included.
fn run_diagnostic_phases(
    console: &ConsoleSession,
    a: &BuildPhaseArgs<'_>,
    plan: &CheckPlan<'_>,
    run: &CheckRun,
    ledger: &mut ReachLedger,
) -> Result<(), CheckFailure> {
    let schedule = &plan.schedule;
    let lanes = plan.linted.all();
    let mut reach = |i: usize| {
        if let Some(sweep) = lanes.get(i) {
            ledger.reach(sweep);
        }
    };
    if !schedule.skips(Phase::Clippy) {
        in_phase(run, console, Phase::Clippy, || {
            run_clippy_phase(
                console,
                a.project_root,
                lanes,
                &plan.selections.clippy,
                a.lints,
                Reporter::Check {
                    commands: a.commands,
                },
                &mut reach,
                false,
                plan.diagnostic_serial_builds,
            )
        })?;
    }

    if !schedule.skips(Phase::Rustdoc) {
        in_phase(run, console, Phase::Rustdoc, || {
            run_rustdoc_phase(
                console,
                a.project_root,
                a.rustdoc_cfg,
                lanes,
                &plan.selections.rustdoc,
                a.lints,
                Reporter::Check {
                    commands: a.commands,
                },
                &mut reach,
                plan.diagnostic_serial_builds,
            )
        })?;
    }

    // Before the tests: most checks fail there, and a feature a package
    // forgot to ask for would stay unseen until they passed.
    if !schedule.skips(Phase::MemberCheck) {
        in_phase(run, console, Phase::MemberCheck, || {
            run_member_check_phase(
                console,
                a.project_root,
                &plan.selections.members,
                &crate::config::lints::test_phase_allow_flags(a.lints),
                a.commands,
            )
        })?;
    }
    Ok(())
}

/// Everything after the test phase: the coverage audit under a complete
/// claim, the test verdict, the post-test script checks and fixture-lint.
fn finish_build_phases(
    console: &ConsoleSession,
    a: &BuildPhaseArgs<'_>,
    plan: &CheckPlan<'_>,
    run: &CheckRun,
    prepared: Option<Prepared>,
    run_report: &mut RunReport,
    test_failure: Option<CheckFailure>,
) -> Result<(), CheckFailure> {
    let schedule = &plan.schedule;
    // The audit runs only under a complete claim - it is what the claim buys -
    // and it runs on every outcome of the test phase, a watchdog kill
    // included: it is pure reconciliation of the plan and the journal, so it
    // needs no process the shutdown flag would refuse, and the worksheet is
    // most needed exactly on the unhealthy runs.
    if let Some(prepared) = prepared {
        if !schedule.skips(Phase::Coverage) {
            record_audit(
                run,
                console,
                &prepared,
                &plan.tests.sweeps,
                a.inputs.quarantine,
                test_failure.is_none(),
                run_report,
            )?;
        } else {
            // No claim to audit, but the inventory and the journal are as real:
            // what a stop left unresolved is read from them the same way.
            let (records, recon) = reconcile_prepared(&prepared);
            run_report.record_continuation(continuation_of(&prepared, &records, &recon));
            // A dead filter is a finding on every profile: a renamed test a
            // `skip` no longer excludes resurfaces elsewhere looking like a
            // hang or an unrelated failure. So is a required test that did
            // not run. Reported on any outcome, failing only a green test
            // phase, as the certifying audit does.
            let dead = &prepared.prep.dead_filters;
            report_dead_filters(console, dead);
            let unmet = required_tests::unmet(
                &prepared.required,
                &plan.tests.sweeps,
                &prepared.prep.plan,
                &recon,
                test_failure.is_none(),
            );
            required_tests::report(console, &unmet);
            if test_failure.is_none() && !(dead.is_empty() && unmet.is_empty()) {
                return in_phase(run, console, Phase::Coverage, || {
                    Err(PhaseFailure::Findings(Phase::Coverage))
                });
            }
        }
    }

    if let Some(e) = test_failure {
        return Err(e);
    }

    // Only past a green test phase: the test phase fails fast, so a post-test
    // gate on a failing run would be judging a tree whose later lanes never
    // ran. Unlike the coverage audit above, which is deliberately best-effort
    // there, a script-check has no partial-run reading - it just lies.
    //
    // "Green" means the phase ran and passed, not merely that it left no
    // error: a skipped test phase (`skip_phases = ["test"]`, or the
    // markdown-only shortcut) also leaves `test_failure` empty, and a
    // post-test check run there judges a test phase that never happened.
    // Named, not silent - a narrowed run must never look like a full one.
    if !schedule.skips(Phase::ScriptCheck) {
        if schedule.skips(Phase::Test) {
            let held = plan
                .owed_scripts
                .iter()
                .filter(|c| c.stage == Stage::PostTest)
                .count();
            if held > 0 {
                console.run_msg(&format!(
                    "script-check: {} skipped (the test phase did not run)",
                    output::count(held, "post-test check")
                ));
            }
        } else {
            in_phase(run, console, Phase::ScriptCheck, || {
                run_script_checks(
                    console,
                    a.project_root,
                    &plan.owed_scripts,
                    Stage::PostTest,
                    a.scripts,
                )
                .map_err(Into::into)
            })?;
        }
    }

    // Last on purpose: a fixture's own dependency build is an expensive compile
    // on a cold store, and the repo's ordering rule is cheap-fails-first.
    if !schedule.skips(Phase::FixtureLint) {
        // Fixture preflight reads the live tree before its own Cargo work.
        // Keep it after the scripts that can prepare fixture inputs.
        in_phase(run, console, Phase::FixtureLint, || {
            let fixtures = &plan.selections.fixtures;
            run_fixture_lint_phase(console, a.project_root, fixtures, a.commands)
        })?;
    }

    Ok(())
}

/// What the audit produced: the summary blocks, how the run stopped as the
/// journal records it, and the audit's own verdict.
struct AuditOutcome {
    blocks: AccountingBlocks,
    termination: Option<TerminationSummary>,
    /// What the run left unresolved, when anything.
    continuation: Option<ContinuationReport>,
    result: Result<(), PhaseFailure>,
}

/// Read a prepared run's journal back and reconcile the plan against it.
/// Pure: spawns nothing, builds nothing, arms no deadline.
fn reconcile_prepared(prepared: &Prepared) -> (Vec<JournalRecord>, Reconciliation) {
    reconcile_run(
        &prepared.prep.plan,
        prepared.paths.as_ref().map(|p| p.journal.as_path()),
        prepared.journal_marker_unconfirmed,
    )
}

/// The continuation report of a run, from its reconciliation. `None` when the
/// run left nothing unresolved - or left no record to continue from.
fn continuation_of(
    prepared: &Prepared,
    records: &[JournalRecord],
    recon: &Reconciliation,
) -> Option<ContinuationReport> {
    prepared.paths.as_ref()?;
    if !prepared.test_phase_ran {
        return None;
    }
    build_continuation(&prepared.prep.plan, recon, records)
}

fn preparation_failure_message(complete: bool, expected: usize) -> String {
    let detail = if complete {
        format!(
            "{} not attempted",
            output::count(expected, "expected execution")
        )
    } else {
        "execution plan unavailable".to_owned()
    };
    format!("accounting: the test phase did not run (preparation failed) - {detail}")
}

/// The coverage audit for a complete claim: pure reconciliation of the plan
/// and the journal it reads back from disk. Spawns nothing, builds nothing,
/// arms no deadline - so it runs after a watchdog kill, where the shutdown
/// flag refuses every new process.
///
/// On a green test phase the audit can fail the run two ways: policy (an
/// orphan, a stale quarantine entry, a dead filter, a required test no lane
/// selects) and accounting (an
/// execution not passed, an anomaly, a journal cut short - the green
/// invariant). On a failed test phase the failure is the run's verdict and
/// the audit contributes its worksheet and counts.
fn audit_coverage(
    console: &ConsoleSession,
    prepared: &Prepared,
    sweeps: &[PlannedSweep],
    quarantine: &[QuarantineEntry],
    tests_green: bool,
) -> AuditOutcome {
    let plan = &prepared.prep.plan;
    let (records, recon) = reconcile_prepared(prepared);
    let unmet = required_tests::unmet(&prepared.required, sweeps, plan, &recon, tests_green);
    let (policy, policy_failed) = report_policy(console, plan, sweeps, quarantine, &unmet);
    let accounting = ExecutionAccounting::of(&recon);
    let continuation = continuation_of(prepared, &records, &recon);
    // A failed run's continuation block opens with the unresolved count and
    // the expected total; the counts line would restate them.
    let restated = !tests_green
        && recon.anomalies.is_empty()
        && continuation
            .as_ref()
            .is_some_and(|c| !c.candidates.is_empty());
    if prepared.test_phase_ran {
        report_accounting(console, plan, &recon, &accounting, tests_green, restated);
    } else {
        // Preparation refused the run: nothing was attempted, so reconciling
        // would call every planned execution "unobserved" and every doctest
        // carrier unfinished - failures the run never had. The preparation
        // markers above are the verdict; this says what was held back.
        console.error(&preparation_failure_message(
            plan.complete,
            accounting.expected_executions,
        ));
    }

    let label = |lane: usize| plan.lane(LaneIdx::new(lane)).map(|l| l.label.clone());
    let termination = recon
        .first_termination
        .as_ref()
        .map(|t| TerminationSummary::of(t, label));
    let result = if !tests_green {
        Ok(())
    } else if policy_failed || !recon.green() {
        Err(PhaseFailure::Findings(Phase::Coverage))
    } else {
        Ok(())
    };
    AuditOutcome {
        blocks: AccountingBlocks {
            policy_coverage: policy,
            execution_accounting: accounting,
            doctests: DoctestAccounting {
                inventory: "unavailable",
                accounting: "unknown",
                observed: recon.doctests.clone(),
            },
        },
        termination,
        // The same reconciliation the verdict used, so the list of what is
        // unresolved can never disagree with the counts above it.
        continuation,
        result,
    }
}

/// The accounting worksheet: one line of counts, every anomaly, and - when a
/// green test phase still fails the invariant, which is a hard failure that
/// must explain itself - every execution that did not pass.
fn report_accounting(
    console: &ConsoleSession,
    plan: &AccountingPlan,
    recon: &Reconciliation,
    counts: &ExecutionAccounting,
    tests_green: bool,
    restated: bool,
) {
    let line = format!(
        "accounting: {} - {} passed, {} failed, {} timed out, {} interrupted, {} ignored, {} \
         unobserved, {} anomalies ({})",
        output::count(counts.expected_executions, "expected execution"),
        counts.passed,
        counts.failed,
        counts.timed_out,
        counts.interrupted,
        counts.ignored,
        counts.unobserved,
        counts.anomalies,
        counts.status
    );
    if recon.green() {
        console.run_msg(&line);
        return;
    }
    // `restated`: the continuation block prints the counts that matter
    // (unresolved of expected); the full worksheet line goes to the run log.
    if restated {
        console.detail(&line);
    } else {
        console.error(&line);
    }
    for a in &recon.anomalies {
        let lane = a
            .lane
            .and_then(|l| plan.lane(l))
            .map_or_else(String::new, |l| format!(" [{}]", l.label));
        console.error(&format!("anomaly {:?}{lane}: {}", a.kind, a.detail));
    }
    if !recon.journal_closed {
        console.error(
            "accounting: the journal has no closing record - the run's record was cut short",
        );
    }
    for e in &recon.journal_errors {
        console.error(&format!("accounting: {e}"));
    }
    for s in &recon.truncated_streams {
        console.error(&format!(
            "accounting: {s} - its record may be short, so it cannot be whole"
        ));
    }
    for c in recon.doctests.carriers.iter().filter(|c| !c.completed) {
        console.error(&format!(
            "doctests: carrier {} is not known to have completed ({} rustdoc stream{} seen) - \
             a planned carrier must run its doctests to the end",
            c.lane,
            c.streams,
            if c.streams == 1 { "" } else { "s" }
        ));
    }
    if tests_green {
        for x in recon
            .accounted
            .iter()
            .filter(|x| x.outcome != Outcome::Passed)
        {
            let lane = plan.lane(x.id.lane).map_or("?", |l| l.label.as_str());
            let detail = x
                .detail
                .map_or_else(String::new, |d| format!(" ({})", d.as_str()));
            console.error(&format!(
                "{}{detail}: {lane}/{}/{}",
                x.outcome.as_str(),
                x.id.pair.unit.id(),
                x.id.pair.test
            ));
        }
    }
}

#[cfg(test)]
mod phase_outcome_tests {
    use super::{CheckFailure, DevError, Phase, PhaseFailure, resolve_phase_outcome};

    #[test]
    fn background_findings_keep_their_phase_and_foreground_diagnostic() {
        let console = &crate::output::ConsoleSession::new();
        let ((result, phase), diagnostics) = console.capture_errors(|| {
            resolve_phase_outcome(
                console,
                Err(CheckFailure::at(
                    Phase::Clippy,
                    DevError::Build("foreground build failed".into()).into(),
                )),
                Err(DevError::ReportedDiagnostic(
                    console.report_error("script-check failed".into()),
                )),
                Some((
                    DevError::Refused("saved cargo_env failure".into()),
                    Some(Phase::Prepare),
                )),
            )
        });
        assert!(
            matches!(result, Err(DevError::ReportedDiagnostic(report)) if report.message() == "script-check failed")
        );
        assert_eq!(phase, Some(Phase::ScriptCheck));
        assert_eq!(diagnostics.len(), 2);
        assert!(diagnostics[1].contains("foreground build failed"));
    }

    #[test]
    fn saved_cargo_env_failure_only_supplies_a_missing_failure() {
        let console = &crate::output::ConsoleSession::new();
        let cargo_env = || {
            Some((
                DevError::Refused("saved cargo_env failure".into()),
                Some(Phase::Prepare),
            ))
        };
        let (result, phase) = resolve_phase_outcome(
            console,
            Err(CheckFailure::at(
                Phase::Test,
                PhaseFailure::Findings(Phase::Test),
            )),
            Ok(()),
            cargo_env(),
        );
        assert!(matches!(result, Err(DevError::ExitCode(1))));
        assert_eq!(phase, Some(Phase::Test));

        let (result, phase) = resolve_phase_outcome(console, Ok(()), Ok(()), cargo_env());
        assert!(
            matches!(result, Err(DevError::Refused(message)) if message == "saved cargo_env failure")
        );
        assert_eq!(phase, Some(Phase::Prepare));
    }

    #[test]
    fn background_interrupt_keeps_the_foreground_phase() {
        let console = &crate::output::ConsoleSession::new();
        let (result, phase) = resolve_phase_outcome(
            console,
            Err(CheckFailure::at(
                Phase::Clippy,
                PhaseFailure::Findings(Phase::Clippy),
            )),
            Err(DevError::Interrupted),
            None,
        );
        assert!(matches!(result, Err(DevError::Interrupted)));
        assert_eq!(phase, Some(Phase::Clippy));
    }
}

#[cfg(test)]
mod select_named_tests {
    #![allow(clippy::unwrap_used)]
    use super::select_named;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn keeps_config_order_and_only_named_entries() {
        let entries = names(&["a", "b", "c"]);
        let got = select_named(&entries, &names(&["c", "a"]), |e| e, "[[x]]").unwrap();
        assert_eq!(got, names(&["a", "c"]));
    }

    #[test]
    fn an_unknown_name_is_an_error_listing_the_known_ones() {
        let entries = names(&["a", "b"]);
        let err = select_named(&entries, &names(&["a", "zz"]), |e| e, "[[x]]").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("\"zz\""), "{msg}");
        assert!(msg.contains("a, b"), "{msg}");
    }

    #[test]
    fn a_failed_selection_exits_one_without_an_error_echo_of_its_reports() {
        let console = &crate::output::ConsoleSession::new();
        use super::{DevError, finish_selection};

        let shown = console.report_error("textlint: a violation".into());
        let (held, _) =
            console.capture_errors(|| console.report_error("script-check: failing command".into()));
        let failures = [
            DevError::ReportedDiagnostic(shown),
            DevError::ReportedDiagnostic(held),
            DevError::Config("scan failed".into()),
        ];
        let (result, diagnostics) = console.capture_errors(|| {
            let gaps = super::ScriptGaps::default();
            finish_selection(console, &failures, &gaps, std::time::Duration::ZERO)
        });
        assert!(matches!(result, Err(DevError::ExitCode(1))));
        assert_eq!(
            diagnostics,
            ["script-check: failing command", "config: scan failed"]
        );
    }

    #[test]
    fn no_entries_at_all_says_so() {
        let err = select_named(&Vec::<String>::new(), &names(&["a"]), |e| e, "[[x]]").unwrap_err();
        assert!(err.to_string().contains("none defined"));
    }
}

#[cfg(test)]
mod ran_labels_tests {
    #![allow(clippy::unwrap_used)]

    use super::ReachLedger;
    use crate::profile::{PlannedSweep, SweepDecl};

    fn sweep(label: &str) -> PlannedSweep {
        PlannedSweep::from(SweepDecl {
            label: label.into(),
            ..Default::default()
        })
    }

    fn ledger(sweeps: &[PlannedSweep], diagnostics: &[bool], test: &[bool]) -> ReachLedger {
        let mut l = ReachLedger::default();
        for reached in [diagnostics, test] {
            for (sweep, _) in sweeps.iter().zip(reached).filter(|(_, r)| **r) {
                l.reach(sweep);
            }
        }
        l
    }

    #[test]
    fn omits_sweeps_skipped_in_both_phases() {
        // Profile `tier1` selects [default, ffi, live]; a `-p` scope
        // rules ffi/live out of both clippy and the test phase, so only
        // `default` ran. The trailer must not list ffi/live as green.
        let sweeps = [sweep("default"), sweep("ffi"), sweep("live")];
        let l = ledger(&sweeps, &[true, false, false], &[true, false, false]);
        assert_eq!(l.reached_labels(&sweeps), vec!["default"]);
    }

    #[test]
    fn unions_clippy_only_and_test_only_lanes() {
        // A lane can run in one phase but not the other: `a` clippy-checked
        // with its tests skipped, `b` deduped in clippy but its tests still
        // ran, `c` reached by neither. The honest set is the union of the two.
        let sweeps = [sweep("a"), sweep("b"), sweep("c")];
        let l = ledger(&sweeps, &[true, false, false], &[false, true, false]);
        assert_eq!(l.reached_labels(&sweeps), vec!["a", "b"]);
    }

    #[test]
    fn all_green_reports_every_sweep_in_order() {
        let sweeps = [sweep("default"), sweep("ffi")];
        let l = ledger(&sweeps, &[true, true], &[true, true]);
        assert_eq!(l.reached_labels(&sweeps), vec!["default", "ffi"]);
    }

    #[test]
    fn nothing_ran_reports_empty() {
        // A failure in an early convention phase (e.g. gremlins) returns
        // before any sweep runs, so the trailer honestly lists none.
        let sweeps = [sweep("default"), sweep("ffi")];
        assert!(
            ledger(&sweeps, &[false, false], &[false, false])
                .reached_labels(&sweeps)
                .is_empty()
        );
    }
}

#[cfg(test)]
mod continuation_gate_tests {
    #![allow(clippy::unwrap_used)]

    use super::super::*;
    use super::*;

    /// A prepared run whose lane expects two tests and whose journal holds
    /// `records`.
    fn prepared(name: &str, ran: bool, records: &[JournalRecord]) -> Prepared {
        let dir = crate::test_scratch::SCRATCH.dir("phase", name);
        let journal = dir.join("journal.jsonl");
        let body: String = records
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect();
        std::fs::write(&journal, body).unwrap();
        let b = test_binary_for_tests("core", "test", "suite");
        let unit = BinaryUnit::of(&b);
        let pair = |t: &str| PairId {
            shape: "s".into(),
            resolution: Resolution::Combined,
            unit: unit.clone(),
            test: t.into(),
        };
        let lane = LaneRecord {
            inventory: Inventory::Prepared {
                executions: vec![pair("a"), pair("b")],
                ignored_selected: Vec::new(),
                outside_claim: Vec::new(),
                artifacts: Vec::new(),
                unlisted: Vec::new(),
            },
            ..LaneRecord::empty(
                LaneIdx::new(0),
                "default".into(),
                LaneKind::Serial,
                "s".into(),
            )
        };
        let plan = AccountingPlan {
            run_id: "1700000000000-1".into(),
            complete: true,
            lanes: vec![lane],
            ..AccountingPlan::default()
        };
        let sweeps = [PlannedSweep::from(crate::profile::SweepDecl::default())];
        Prepared {
            prep: ProfilePrep {
                plan,
                lanes: Lanes::from_sweeps(&sweeps, |_, _| None),
                error: None,
                dead_filters: Vec::new(),
            },
            paths: Some(AccountingPaths {
                plan: dir.join("plan.json"),
                journal,
            }),
            test_phase_ran: ran,
            journal_marker_unconfirmed: false,
            required: Vec::new(),
        }
    }

    fn continuation(p: &Prepared) -> Option<ContinuationReport> {
        let (records, recon) = reconcile_prepared(p);
        continuation_of(p, &records, &recon)
    }

    #[test]
    fn metadata_failure_keeps_prepare_attribution() {
        let console = ConsoleSession::new();
        let failure = CheckFailure::at(Phase::Prepare, DevError::Build("metadata".into()).into());
        let (result, phase) = resolve_phase_outcome(&console, Err(failure), Ok(()), None);
        assert_eq!(phase, Some(Phase::Prepare));
        assert!(matches!(result, Err(DevError::Build(message)) if message == "metadata"));
    }

    #[test]
    fn background_join_failure_supplies_the_script_phase() {
        let console = ConsoleSession::new();
        let failure = CheckFailure::at(Phase::Prepare, DevError::ExitCode(1).into());
        let (result, phase) =
            resolve_phase_outcome(&console, Err(failure), Err(DevError::ExitCode(1)), None);
        assert_eq!(phase, Some(Phase::ScriptCheck));
        assert!(matches!(result, Err(DevError::ExitCode(1))));
    }

    #[test]
    fn preparation_failure_counts_only_a_complete_plan() {
        for expected in [0, 3] {
            assert!(preparation_failure_message(false, expected).ends_with("plan unavailable"));
        }
        let empty = preparation_failure_message(true, 0);
        assert!(empty.ends_with("0 expected executions not attempted"));
    }

    #[test]
    fn before_listing_both_claims_are_incomplete() {
        let console = ConsoleSession::new();
        let sweeps = [PlannedSweep::from(crate::profile::SweepDecl::default())];
        let p = unavailable_preparation(&sweeps, true);
        let audit = audit_coverage(&console, &p, &sweeps, &[], false);
        assert!(audit.result.is_ok());
        assert!(!audit.blocks.policy_coverage.plan_complete);
        assert_eq!(audit.blocks.policy_coverage.status, "incomplete");
        assert_eq!(audit.blocks.execution_accounting.status, "incomplete");
        assert_eq!(audit.blocks.doctests.accounting, "unknown");
        assert!(audit.continuation.is_none());
    }

    #[test]
    fn red_test_replay_closes_coverage_without_failing_the_audit() {
        let console = ConsoleSession::new();
        let run = CheckRun::new(None);
        let p = prepared("red_replay", true, &[]);
        let sweeps = [PlannedSweep::from(crate::profile::SweepDecl::default())];
        let mut report = RunReport::default();
        assert!(record_audit(&run, &console, &p, &sweeps, &[], false, &mut report).is_ok());
        assert!(run.seal_verdict(std::time::Instant::now()).is_none());
    }

    /// A run that stopped in preparation executed nothing: its executions are
    /// unobserved because nothing ran, so it has no continuation. One whose
    /// test phase started and was killed does.
    #[test]
    fn only_a_run_whose_test_phase_started_has_a_continuation() {
        let killed = [
            JournalRecord::LaneStarted { lane: 0 },
            JournalRecord::Terminated(Termination {
                scope: TerminationScope::Run,
                lane: None,
                stream: None,
                cause: TerminationCause::PhaseDeadline,
                test: None,
                charged: None,
            }),
        ];
        assert!(continuation(&prepared("gate_ran", true, &killed)).is_some());
        assert!(continuation(&prepared("gate_not_ran", false, &killed)).is_none());
    }

    /// A run that persisted no plan has no record to continue from.
    #[test]
    fn a_run_without_a_persisted_plan_has_no_continuation() {
        let mut p = prepared("gate_no_plan", true, &[]);
        p.paths = None;
        assert!(continuation(&p).is_none());
    }
}
