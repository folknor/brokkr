// `brokkr check` orchestration over the plan `plan_check` builds.
//
// `cmd_check` runs the setup around the plan, sequences the convention
// phases and the build phases, hands off to `prepare`, and does the
// accounting, the coverage audit and the sequential test resolutions. The
// sweep list it runs comes from `activation::decide_active_sweeps`.

crate::policy::declare! {
    PHASE_POLICIES in "src/check_cmd/phase.rs" {
        const MAX_ARGS: Count(usize) = 8;
        "Diagnostic argument preview count";
        const MAX_ARG_CHARS: Chars(usize) = 80;
        "Diagnostic argument preview width";
    }
}

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::build;
use crate::cargo_filter;
use crate::cargo_json;
use crate::config::{
    Cadence, Certifies, CheckEntry, Claim, DependencyRule, GremlinsConfig, HeaderConfig, LintSweep,
    LintsConfig, ManifestConfig, QuarantineEntry, RustdocConfig, ScriptCheck, SitedAllow, Stage,
    TestConfig, TextlintRule,
};
use crate::diagnostic::{Diagnostic, Owner, OwnerIndex};
use crate::error::DevError;
use crate::output;
use crate::profile::{self, DeclaredFilter, FilterKind, LaneExec, PlannedSweep, Threads};
use crate::project::Project;
use crate::rustc_text::{self, BlockKind, Level};
use crate::rustflags;
use crate::scope;
use crate::test_runner;

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn cmd_check(
    console: &ConsoleSession,
    project: Option<Project>,
    project_root: &Path,
    state_root: &Path,
    runtime_policy: crate::config::CheckRuntimeConfig,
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
    profile_name: Option<&str>,
    gate: bool,
    force_rust: bool,
    json: bool,
    fix_gremlins: bool,
    timings: bool,
    commands: bool,
    extra_args: &[String],
) -> Result<(), DevError> {
    let scope = RunScope::begin(console)?;
    let run = &scope.run;
    let recording = runtime_budget::Recording::begin(console, state_root, project_root);
    let started = std::time::Instant::now();
    let tree = LazyTree::new(project_root);
    let plan = plan_check(
        console,
        &PlanInputs {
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
            profile_name,
            gate,
            force_rust,
            extra_args,
        },
        &tree,
        &Narrator::live(),
    );
    let plan = match plan {
        Ok(plan) => plan,
        Err(error) => {
            recording.finish(
                console,
                runtime_budget::Outcome {
                    profile: profile_name,
                    scope: runtime_budget::Scope::Planning,
                    passed: false,
                    elapsed: started.elapsed(),
                    policy: runtime_policy,
                },
            );
            return Err(error);
        }
    };
    let CheckPlan {
        profile_label,
        certifies,
        claim,
        skip_phases,
        schedule,
        owed_scripts,
        sweeps,
        doc_only_rules,
        workspace_doctests,
        doctests,
        serial_builds,
        diagnostic_serial_builds,
        selections,
    } = plan;
    let script_checks = owed_scripts.as_slice();

    let mut collected_timings: Vec<TestTiming> = Vec::new();
    // What the run reports beyond its verdict: how it stopped, and - under a
    // complete claim - the policy and execution-accounting blocks.
    let mut run_report = RunReport::default();
    // Which sweeps each phase group actually started work on, for the
    // trailer's `sweeps` list: a sweep runs in clippy/rustdoc, in the
    // test phase, or both, and the trailer lists the union. Two flags rather
    // than one because clippy runs first - folding it into the test flag
    // would mark lanes an earlier test-phase fail-fast never reached. Policy coverage never reads this - it reads the
    // plan. Over every lane, so a lint lane clippy reached is listed too.
    let mut ledger = ReachLedger::new(sweeps.linted());

    // Run every phase behind one closure so a failure from *any* of them
    // (not just the test phase) still funnels through the summary line below,
    // reporting the same total wall time a passing run does.
    let background = BackgroundScripts::start(
        console,
        project_root,
        script_checks,
        schedule.skips(Phase::ScriptCheck),
    );
    let run_phases = || -> Result<(), CheckFailure> {
        run_convention_phases(
            console,
            &ConventionPhaseArgs {
                project_root,
                tree: &tree,
                gremlins_cfg,
                header_cfg,
                textlint_rules,
                manifest_cfg,
                benches,
                script_checks,
                dependency_rules,
                fix_gremlins,
                commands,
            },
            &schedule,
            run,
        )?;

        // Keep these refusals at the build-phase boundary, after conventions.
        doc_only_rules?;
        if workspace_doctests.is_some() {
            // The audit judges the planning snapshot. A pre-clippy script
            // can change workspace defaults, so ask again here through the
            // usual metadata cache and its input invalidation.
            let whole =
                build::project_info(console, project_root)?.bare_selection_is_whole_workspace;
            verify_workspace_doc_carrier(sweeps.tested(), doctests, whole)?;
        }
        run_build_phases(
            console,
            &BuildPhaseArgs {
                project,
                project_root,
                script_checks,
                state_root,
                fmt_check: gated.fmt_check,
                sweeps: &sweeps,
                selections: &selections,
                lints,
                serial_builds,
                diagnostic_serial_builds,
                quarantine,
                rustdoc_cfg,
                claim,
                doctests,
                commands,
                extra_args,
                background: &background,
            },
            &schedule,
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
        background.join(console),
        crate::cargo_env::failure().map(|record| {
            let phase = record.phase;
            (DevError::CargoEnv(record), phase)
        }),
    );

    let outcome = outcome.and_then(|()| {
        if schedule.prose_only {
            tree.get(console)?.verify_prose(console)?;
        }
        Ok(())
    });

    if timings {
        emit_timings(console, &collected_timings, sweeps.tested().len() > 1);
    }
    // Free space under brokkr's own state, a warning that never fails the
    // run: statvfs per store root, no walk.
    crate::health::warn_pressure(console, state_root);

    let ran_labels = ledger.reached_labels(sweeps.linted());

    // The summary/trailer scope label: the CLI `-p` set, comma-joined so the
    // `--json` `package` field stays a string.
    let package_label = (!packages.is_empty()).then(|| packages.join(","));

    // Finish the status-line write while the whole-run clock can still fire.
    console.disable_status_line();
    let deadline = run.seal_check_verdict(console, std::time::Instant::now());
    let shutdown = crate::shutdown::should_unwind();
    let stop = run_stop(&outcome, deadline, shutdown);
    let elapsed = started.elapsed();
    let runtime_scope = if schedule.prose_only {
        runtime_budget::Scope::Prose
    } else if certifies == Some(Certifies::Partial) || !skip_phases.is_empty() {
        runtime_budget::Scope::Partial
    } else if !features.is_empty()
        || no_default_features
        || !packages.is_empty()
        || !extra_args.is_empty()
        || fix_gremlins
    {
        runtime_budget::Scope::Scoped
    } else {
        runtime_budget::Scope::Full
    };
    let budget_failed = recording.finish(
        console,
        runtime_budget::Outcome {
            profile: profile_label.as_deref(),
            scope: runtime_scope,
            passed: outcome.is_ok() && stop.is_none(),
            elapsed,
            policy: runtime_policy,
        },
    );
    let outcome = if budget_failed {
        run_report.continuation = None;
        run_report.runtime_budget_failed = true;
        Err(DevError::ExitCode(crate::error::EXIT_FAILURE))
    } else {
        outcome
    };
    finish_check(
        console,
        FinishInput {
            outcome: &outcome,
            stop,
            certifies,
            profile_label: &profile_label,
            sweep_labels: &ran_labels,
            lints,
            skip_phases,
            prose_only: schedule.prose_only,
            package: package_label.as_deref(),
            failing_phase,
            report: run_report,
            json,
            elapsed,
        },
    )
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
            elapsed: started.elapsed(),
            policy: crate::config::CheckRuntimeConfig::default(),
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
    let rules = select_named(textlint_rules, textlint_names, |r| &r.name, "[[textlint]]")?;
    let checks = select_named(script_checks, script_names, |c| &c.name, "[[script_check]]")?;
    console.run_msg("selected entries only - not a gate; run `brokkr check` before committing");
    let started = std::time::Instant::now();
    let textlint = {
        let _timer = runtime_budget::measure(runtime_budget::Work::Phase, Phase::Textlint, "");
        run_textlint(console, &LazyTree::new(project_root), &rules)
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
        run_script_checks(console, project_root, &checks, Stage::PreClippy)
    };
    let elapsed = output::format_duration(started.elapsed());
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
    if failed.is_empty() {
        console.run_msg(&format!("selection passed ({elapsed})"));
        return Ok(());
    }
    selection_failure(console, &failed)
}

/// Finish a failed `--textlint`/`--script` selection after showing every
/// pending diagnostic. Exit 1 leaves the reports as the last output.
fn selection_failure(console: &ConsoleSession, failed: &[DevError]) -> Result<(), DevError> {
    for e in failed {
        if e.has_pending_diagnostic() {
            console.error(&e.to_string());
        }
    }
    Err(DevError::ExitCode(1))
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

/// The lanes the derived carriers came from.
fn carrier_sources(derived: &[PlannedSweep]) -> String {
    derived
        .iter()
        .filter_map(|s| match &s.origin {
            profile::SweepOrigin::DoctestCarrier { source } => Some(source.as_str()),
            profile::SweepOrigin::Configured => None,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Name the doctest carriers a complete claim added, and the lane each came
/// from: a run that tests more than its config lists must say so.
fn announce_derived_carriers(
    console: &ConsoleSession,
    derived: &[PlannedSweep],
    narrate: &Narrator,
) {
    if derived.is_empty() {
        return;
    }
    narrate.run_msg(
        console,
        &format!(
            "doctests: {} for the complete claim's tested builds no doc_only entry carries ({})",
            output::count(derived.len(), "derived carrier"),
            carrier_sources(derived)
        ),
    );
}

/// Name the tested builds whose doctests a `doctests` quarantine keeps from
/// running, or that it suppresses none.
fn announce_quarantined_carriers(
    console: &ConsoleSession,
    derived: &[PlannedSweep],
    narrate: &Narrator,
) {
    if derived.is_empty() {
        narrate.run_msg(
            console,
            "doctests: the `doctests` quarantine suppresses no carrier in this profile - \
             every tested build with doctests has a doc_only entry",
        );
        return;
    }
    narrate.run_msg(
        console,
        &format!(
            "doctests: quarantined - {} not run ({})",
            output::count(derived.len(), "derived carrier"),
            carrier_sources(derived)
        ),
    );
}

/// Log the profile and its sweep set. Run log only: the set is a function of
/// the config, identical run to run, and the verdict line carries the
/// profile and the count of sweeps that actually ran.
fn announce_profile_header(
    console: &ConsoleSession,
    active_sweeps: &[PlannedSweep],
    profile_label: &Option<String>,
    narrate: &Narrator,
) {
    let labels: Vec<&str> = active_sweeps.iter().map(|s| s.label.as_str()).collect();
    let n = output::count(active_sweeps.len(), "sweep");
    let joined = labels.join(", ");
    match profile_label {
        Some(name) => narrate.detail(console, &format!("profile {name}: {n} ({joined})")),
        None => narrate.detail(console, &format!("{n} ({joined})")),
    }
}

/// Name what this invocation changed about the configured gate, up front and
/// on stdout, so a failure that follows reads against the run that actually
/// happened: a `-p` scope, forwarded `-- ...` args (a `--lib` or a `--skip`
/// can narrow the run drastically), and rustflags inherited from the calling
/// environment, which the test builds compose into every sweep. Silent when
/// the invocation changed nothing - the configured shape is not news.
///
/// Ad-hoc `--features`, profile `skip_phases` and the markdown-only shortcut
/// announce themselves on their own lines.
fn announce_invocation_shaping(
    console: &ConsoleSession,
    project_root: &Path,
    packages: &[String],
    extra_args: &[String],
    narrate: &Narrator,
) {
    let mut parts: Vec<String> = Vec::new();
    if !packages.is_empty() {
        let scope: Vec<String> = packages.iter().map(|p| format!("-p {p}")).collect();
        parts.push(scope.join(" "));
    }
    if !extra_args.is_empty() {
        let shown: Vec<String> = extra_args
            .iter()
            .take(MAX_ARGS)
            .map(|arg| {
                let mut chars = arg.chars();
                let mut prefix: String = chars.by_ref().take(MAX_ARG_CHARS).collect();
                if chars.next().is_some() {
                    prefix.push_str("...");
                }
                format!("{prefix:?}")
            })
            .collect();
        let omitted = extra_args.len().saturating_sub(shown.len());
        let suffix = if omitted == 0 {
            String::new()
        } else {
            format!("; {} omitted", output::count(omitted, "arg"))
        };
        parts.push(format!("forwarded `-- {}`{suffix}", shown.join(" ")));
    }
    // The same resolver used by sink selection reports cargo's active source,
    // including a set-but-empty encoded value and any shadowed plain value.
    parts.extend(rustflags::RustflagsEnv::process().invocation_notes_for(console, project_root));
    if !parts.is_empty() {
        narrate.run_msg(console, &format!("invocation: {}", parts.join("; ")));
    }
}

/// Say once, up front, where the sweeps' package rules narrow a CLI `-p`
/// selection - instead of every phase printing its own `skipped` line for the
/// same sweep. Silent with no `-p`, or when every sweep admits every package.
///
/// Rendered from the run's selections, the ones every phase reads, so it
/// cannot disagree with them. Per phase it reports both what the rules
/// admitted (the dropped notes) and the lane's disposition: eligible,
/// excluded, deduped or not applicable. Eligible means planned, never "will
/// run" - an earlier failure or a stop can still end the run first. A phase
/// that does not run is left out. Sweeps group on the rendered text of every
/// phase.
fn announce_package_rules(
    console: &ConsoleSession,
    sweeps: &[PlannedSweep],
    selections: &CheckSelections,
    narrate: &Narrator,
) {
    for line in package_rules_lines(sweeps, selections) {
        narrate.run_msg(console, &line);
    }
}

/// Say once per lane which configured feature tokens a narrowed run does not
/// carry, and which members route them - a `-p` run, a package-mode
/// resolution or a support build compiles fewer features than the sweep
/// declares. Run log only: a drop is the expected consequence of narrowing,
/// so on the console it repeated on every `-p` run; the log and
/// `check --audit` keep it, and the shape line and a failing command render
/// the projected features anyway. Silent when nothing was dropped.
pub(crate) fn announce_feature_drops(
    console: &ConsoleSession,
    phases: &[(&[PlannedSweep], &PhaseSelection)],
) {
    narrate_feature_drops(console, phases, &Narrator::live());
}

/// [`announce_feature_drops`] through a planner's narrator.
fn narrate_feature_drops(
    console: &ConsoleSession,
    phases: &[(&[PlannedSweep], &PhaseSelection)],
    narrate: &Narrator,
) {
    for line in feature_drop_lines(phases) {
        narrate.detail(console, &line);
    }
}

/// The lines of [`announce_package_rules`]; empty when it is silent.
fn package_rules_lines(sweeps: &[PlannedSweep], selections: &CheckSelections) -> Vec<String> {
    let phases = [&selections.clippy, &selections.rustdoc, &selections.test];
    let narrowing = phases.iter().any(|p| !p.overrides().is_empty());
    if !narrowing {
        return Vec::new();
    }
    let label = |i: LaneIdx| sweeps.get(i.get()).map_or("?", |s| s.label.as_str());
    let render = |entry: &LaneEntry| -> String {
        let not = |notes: &[AdmissionNote]| format!("not admitted - {}", join_notes(notes));
        match entry {
            LaneEntry::Disabled(_) => String::new(),
            LaneEntry::Attempt(a) if a.notes().is_empty() => "eligible".to_owned(),
            LaneEntry::Attempt(a) => {
                let kept = a.selection().packages().unwrap_or_default();
                let flags: Vec<String> = kept.iter().map(|p| format!("-p {p}")).collect();
                format!("eligible with {} ({})", flags.join(" "), not(a.notes()))
            }
            LaneEntry::Excluded(e) => match e.cause() {
                ExclusionCause::Packages => format!("excluded ({})", not(e.package_notes())),
                ExclusionCause::Profile(conflict) => format!("excluded ({conflict})"),
            },
            LaneEntry::Deduped(d) if d.notes().is_empty() => {
                format!("deduped onto {}", label(d.onto()))
            }
            LaneEntry::Deduped(d) => {
                let kept = d.selection().packages().unwrap_or_default();
                let flags: Vec<String> = kept.iter().map(|p| format!("-p {p}")).collect();
                format!(
                    "deduped onto {} with {} ({})",
                    label(d.onto()),
                    flags.join(" "),
                    not(d.notes())
                )
            }
            LaneEntry::NotApplicable(n) => format!("not applicable ({})", n.reason()),
        }
    };
    let mut groups: Vec<(String, Vec<&str>)> = Vec::new();
    for (i, s) in sweeps.iter().enumerate() {
        let entries: Vec<(&str, &LaneEntry)> = phases
            .iter()
            .filter_map(|p| {
                if p.is_enabled() {
                    p.entry(LaneIdx::new(i)).map(|e| (p.phase().name(), e))
                } else {
                    None
                }
            })
            .collect();
        // Listed only where the rules actually narrowed something.
        if entries.iter().all(|(_, e)| e.notes().is_empty()) {
            continue;
        }
        let rendered: Vec<(&str, String)> = entries.iter().map(|&(n, e)| (n, render(e))).collect();
        let text = join_phase_clauses(rendered);
        match groups.iter_mut().find(|(k, _)| *k == text) {
            Some((_, labels)) => labels.push(&s.label),
            None => groups.push((text, vec![&s.label])),
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        "package rules narrow this selection (per phase; eligible means planned - an earlier failure can still stop the run first):"
            .to_owned(),
    ];
    for (text, labels) in &groups {
        lines.push(format!("  {}: {text}", labels.join(", ")));
    }
    lines
}

/// One sweep's per-phase renderings as one text: the bare rendering when every
/// phase says the same, else `phase: text` clauses joined by ` | `, adjacent
/// phases saying the same thing sharing one clause.
fn join_phase_clauses(rendered: Vec<(&str, String)>) -> String {
    if rendered.windows(2).all(|w| w[0].1 == w[1].1) {
        return rendered
            .into_iter()
            .next()
            .map(|(_, t)| t)
            .unwrap_or_default();
    }
    let mut clauses: Vec<(Vec<&str>, String)> = Vec::new();
    for (name, t) in rendered {
        if let Some((names, last)) = clauses.last_mut()
            && *last == t
        {
            names.push(name);
            continue;
        }
        clauses.push((vec![name], t));
    }
    clauses
        .iter()
        .map(|(n, t)| format!("{}: {t}", n.join(", ")))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Name what an ad-hoc CLI-features run inherited, and from where.
///
/// An ad-hoc run reports no profile in the header (it certifies nothing and
/// claims no `certifies`), which left the run's filters unstated: the only
/// way to tell "these tests failed" from "these tests were never meant to
/// run here" was to stash the diff and run again. One line closes that.
///
/// Silent on the non-ad-hoc path - the profile header already says it. Not
/// gated on `--commands`: that flag adds the cargo lines and takes nothing away,
/// and this line is the only statement of which test filters an ad-hoc run
/// inherited.
fn announce_adhoc_shaping(
    console: &ConsoleSession,
    features: &[String],
    no_default_features: bool,
    test_cfg: Option<&TestConfig>,
    profile_name: Option<&str>,
    narrate: &Narrator,
) -> Result<(), DevError> {
    if features.is_empty() && !no_default_features {
        return Ok(());
    }
    let shaping = match (test_cfg, effective_profile_name(test_cfg, profile_name)?) {
        (Some(cfg), Some(name)) => Some((name.clone(), profile::run_shaping(cfg, &name)?)),
        _ => None,
    };
    let detail = match &shaping {
        Some((name, s)) if !s.is_empty() => format!("run shaping from profile {name}"),
        Some((name, _)) => format!("profile {name} shapes nothing - no test filters applied"),
        None => "no profile - no test filters applied".to_owned(),
    };
    narrate.run_msg(
        console,
        &format!("ad-hoc features: sweep selection overridden, {detail}"),
    );
    Ok(())
}

/// A narrowed run must never look like a full one in the log: name the
/// skipped phases up front, not only in the trailer.
fn announce_skipped_phases(console: &ConsoleSession, skip_phases: &[String], narrate: &Narrator) {
    if !skip_phases.is_empty() {
        narrate.run_msg(
            console,
            &format!(
                "skipping phases: {} (certifies partial)",
                skip_phases.join(", ")
            ),
        );
    }
}

/// The `[[script_check]]` entries a run under `claim` owes: those whose
/// `when` the claim runs. The rest are named in the run log only - on the
/// console they would be noise on every edit-loop run. This line accounts
/// for cadence alone; an owed entry may still not run (`skip_phases`, an
/// earlier failure, a post-test entry with no test phase).
fn scripts_for_claim(
    console: &ConsoleSession,
    checks: &[ScriptCheck],
    claim: Claim,
    narrate: &Narrator,
) -> Vec<ScriptCheck> {
    let (owed, excluded): (Vec<&ScriptCheck>, Vec<&ScriptCheck>) =
        checks.iter().partition(|c| claim.runs(c.when));
    let excluded: Vec<(&str, Cadence)> =
        excluded.iter().map(|c| (c.name.as_str(), c.when)).collect();
    log_ruled_out(console, "script-check", "check", &excluded, narrate);
    owed.into_iter().cloned().collect()
}

/// The `[[lint_sweep]]` lanes a run under `claim` owes, planned. Cadence is
/// decided first, so an entry the run does not owe is never planned - and so
/// can never refuse the invocation (a forwarded package selector against a
/// package-mode entry, say). The ruled-out ones go to the run log, as script
/// checks' do. Planned through the resolution point the tested sweeps use,
/// from the test-free `[[check]]` entry of each shape; no profile reaches them.
fn lint_lanes_for_claim(
    console: &ConsoleSession,
    entries: &[LintSweep],
    claim: Claim,
    // (project root, CLI `-p` scope, forwarded args)
    invocation: (&Path, &[String], &[String]),
    narrate: &Narrator,
) -> Result<Vec<PlannedSweep>, DevError> {
    let (owed, excluded): (Vec<&LintSweep>, Vec<&LintSweep>) =
        entries.iter().partition(|e| claim.runs(e.when));
    let excluded: Vec<(&str, Cadence)> =
        excluded.iter().map(|e| (e.name.as_str(), e.when)).collect();
    log_ruled_out(console, "lint-sweep", "sweep", &excluded, narrate);
    if owed.is_empty() {
        return Ok(Vec::new());
    }
    let decls = owed
        .iter()
        .map(|e| profile::sweep_from_check_entry(&e.as_check_entry()))
        .collect::<Result<_, _>>()?;
    resolve_invocation_sweeps(
        console,
        decls,
        invocation.0,
        invocation.1,
        &ForwardedArgs::parse(invocation.2),
    )
}

/// Name, in the run log only, the entries a run's claim rules out by their
/// `when`, one line per cadence: on the console they would be noise on every
/// edit-loop run. This accounts for cadence alone; an owed entry may still
/// not run (`skip_phases`, an earlier failure, a `-p` that excludes it).
fn log_ruled_out(
    console: &ConsoleSession,
    phase: &str,
    noun: &str,
    excluded: &[(&str, Cadence)],
    narrate: &Narrator,
) {
    for cadence in [Cadence::Gate, Cadence::Off] {
        let names: Vec<&str> = excluded
            .iter()
            .filter(|(_, when)| *when == cadence)
            .map(|(name, _)| *name)
            .collect();
        if names.is_empty() {
            continue;
        }
        let (noun, why) = match cadence {
            Cadence::Gate => (format!("gate-only {noun}"), "no complete claim"),
            _ => (noun.to_owned(), "when = \"off\""),
        };
        narrate.detail(
            console,
            &format!(
                "{phase}: {} not run, {why}: {}",
                output::count(names.len(), &noun),
                names.join(", ")
            ),
        );
    }
}

/// Name the run's lint lanes, in the run log: like the profile header, a
/// function of the config, identical run to run.
fn announce_lint_lanes(console: &ConsoleSession, lint: &[PlannedSweep], narrate: &Narrator) {
    if lint.is_empty() {
        return;
    }
    let labels: Vec<&str> = lint.iter().map(|s| s.label.as_str()).collect();
    narrate.detail(
        console,
        &format!(
            "{} ({}), clippy and rustdoc only",
            output::count(lint.len(), "lint sweep"),
            labels.join(", ")
        ),
    );
}

/// Decide the phases to skip because the working tree holds documentation
/// edits and nothing else. Empty means "run everything", which is the answer
/// whenever the shortcut cannot be justified.
///
/// `build_requested` is the caller's waiver: `--force-rust`, `--gate`, a profile, or
/// any flag that shapes the build. A shortcut that could quietly skip the
/// certifying run would be worse than no shortcut at all - `--gate` has to mean
/// the same thing on every tree it is ever run on.
fn prose_only_skips(
    console: &ConsoleSession,
    project_root: &Path,
    tree: &LazyTree<'_>,
    build_requested: bool,
    narrate: &Narrator,
) -> Result<Vec<Phase>, DevError> {
    if build_requested {
        return Ok(Vec::new());
    }
    match tree.get(console) {
        Ok(tree) if tree.dirt() == scope::Dirt::ProseOnly => {}
        Ok(_) => return Ok(Vec::new()),
        Err(error) if is_stop(&error) => return Err(error),
        Err(error) => {
            console.detail(&format!(
                "cannot classify working tree for {}: {error}",
                output::path(project_root)
            ));
            return Ok(Vec::new());
        }
    }
    let skipped: Vec<Phase> = Phase::ALL
        .iter()
        .copied()
        .filter(|phase| phase.skippable() && !phase.runs_on_prose_only_tree())
        .collect();
    let kept = Phase::ALL
        .iter()
        .copied()
        .filter(|phase| phase.runs_on_prose_only_tree())
        .map(Phase::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    narrate.run_msg(
        console,
        &format!("markdown-only tree: running {kept} (--force-rust to check the build too)"),
    );
    Ok(skipped)
}

/// A captured `cargo` launched by `check`/`test`/`clippy`: the cargo spawn
/// profile, naming the phase in flight so a `[cargo_env]` failure is
/// attributed to it.
fn run_check_cargo(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
) -> Result<output::CapturedOutput, DevError> {
    let phase = current_phase();
    let captured = output::run_cargo(console, args, cwd, env, phase)?;
    runtime_budget::cargo(&captured, phase, Some(captured.elapsed), false);
    Ok(captured)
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

/// Close the live clock and holder activity on every exit from a check phase.
struct CheckPhase<'a> {
    run: &'a CheckRun,
    _activity: crate::lockfile::activity::Activity,
}

impl Drop for CheckPhase<'_> {
    fn drop(&mut self) {
        self.run.leave_phase();
    }
}

impl CheckRun {
    fn in_phase<T>(
        &self,
        console: &ConsoleSession,
        phase: Phase,
        work: impl FnOnce() -> Result<T, PhaseFailure>,
    ) -> Result<T, CheckFailure> {
        let _timer = runtime_budget::measure(runtime_budget::Work::Phase, phase, "");
        self.enter_phase(phase);
        let _phase = CheckPhase {
            run: self,
            _activity: crate::lockfile::activity::Activity::begin(format!(
                "phase {}",
                phase.as_str(),
            )),
        };
        console.detail(&format!("phase {}: started", phase.as_str()));
        console.status(phase.as_str());
        work().map_err(|error| CheckFailure::at(phase, error))
    }

    fn convention(
        &self,
        console: &ConsoleSession,
        phase: Phase,
        work: impl FnOnce() -> Result<(), DevError>,
    ) -> Result<(), CheckFailure> {
        self.in_phase(console, phase, || work().map_err(Into::into))
    }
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
    dependency_rules: &'a [DependencyRule],
    fix_gremlins: bool,
    commands: bool,
}

/// Run the convention phases in order, honouring `skip_phases`.
fn run_convention_phases(
    console: &ConsoleSession,
    a: &ConventionPhaseArgs<'_>,
    schedule: &PhaseSchedule,
    run: &CheckRun,
) -> Result<(), CheckFailure> {
    // The convention phases share one green line: each is seconds at most
    // and "ok" plus its counts is all a pass has to say.
    let started = std::time::Instant::now();
    conventions_open(console);
    let result = run_convention_phases_inner(console, a, schedule, run);
    conventions_close(console, result.is_ok(), started.elapsed());
    result
}

fn run_convention_phases_inner(
    console: &ConsoleSession,
    a: &ConventionPhaseArgs<'_>,
    schedule: &PhaseSchedule,
    run: &CheckRun,
) -> Result<(), CheckFailure> {
    if !schedule.skips(Phase::Gremlins) {
        run.convention(console, Phase::Gremlins, || {
            run_gremlins(console, a.tree, a.gremlins_cfg, a.fix_gremlins)
        })?;
    }
    if !schedule.skips(Phase::Header) {
        run.convention(console, Phase::Header, || {
            run_header(console, a.tree, a.header_cfg)
        })?;
    }
    if !schedule.skips(Phase::Textlint) {
        run.convention(console, Phase::Textlint, || {
            run_textlint(console, a.tree, a.textlint_rules)
        })?;
    }
    if !schedule.skips(Phase::Manifest) {
        run.convention(console, Phase::Manifest, || {
            run_manifest(console, a.tree, a.manifest_cfg)
        })?;
    }
    if !schedule.skips(Phase::Bench) {
        run.convention(console, Phase::Bench, || run_bench(console, a.benches))?;
    }
    if !schedule.skips(Phase::ScriptCheck) {
        // Pre-clippy, pre-test and post-test each get their own advertised
        // five minutes under the same public phase name.
        run.convention(console, Phase::ScriptCheck, || {
            run_script_checks(console, a.project_root, a.script_checks, Stage::PreClippy)
        })?;
    }
    if !schedule.skips(Phase::DependencyRules) {
        run.convention(console, Phase::DependencyRules, || {
            run_dependency_rules(console, a.project_root, a.dependency_rules, a.commands)
        })?;
    }
    if !schedule.skips(Phase::PublishCycle) {
        run.convention(console, Phase::PublishCycle, || {
            run_publish_cycle(console, a.project_root, a.commands)
        })?;
    }
    Ok(())
}

struct BuildPhaseArgs<'a> {
    project: Option<Project>,
    project_root: &'a Path,
    /// The full entry list; the build phases run the `pre-test` and
    /// `post-test` slices of it around the test phase.
    script_checks: &'a [ScriptCheck],
    /// Config-dir root where brokkr's own `.brokkr` state lives. Equals
    /// `project_root` except under the one-level-up foreign-checkout layout,
    /// where cargo runs in `project_root` (the code tree) but hung-test
    /// snapshots must stay out of the foreign repo.
    state_root: &'a Path,
    /// Top-level `fmt_check`: the `fmt` phase runs before clippy.
    fmt_check: bool,
    /// Every lane of the run: the tested ones ([`Self::tested`]) for the
    /// test machinery, all of them for clippy and rustdoc.
    sweeps: &'a RunSweeps,
    /// Which lanes each phase may attempt, with which packages - aligned with
    /// the lanes each phase covers - and whether the member-check and
    /// fixture-lint phases run.
    selections: &'a CheckSelections,
    /// `[lints]`: `allow`, suppressed via `-A` on every sweep, and the sited
    /// `allow_exact` list, filtered at JSON ingestion.
    lints: &'a LintsConfig,
    /// One cargo chain for the prepare builds (`[test] serial_builds`, or a
    /// cargo build dir a tested lane sees), resolved once for the run.
    serial_builds: bool,
    /// The same answer for clippy and rustdoc, over every lane they run.
    diagnostic_serial_builds: bool,
    quarantine: &'a [QuarantineEntry],
    /// `[rustdoc]`; `None` leaves the rustdoc phase inert.
    rustdoc_cfg: Option<&'a RustdocConfig>,
    claim: Claim,
    /// Serial lanes run doctests inline (never under a complete claim).
    doctests: bool,
    /// The complete claim owes doctests (no `doctests` quarantine) and some
    /// member has a doctested target, so a workspace-shaped carrier must run.
    commands: bool,
    extra_args: &'a [String],
    /// Joined before the prepare phase lists anything.
    background: &'a BackgroundScripts,
}

impl BuildPhaseArgs<'_> {
    /// The lanes the test machinery sees: never a lint lane.
    fn tested(&self) -> &[PlannedSweep] {
        self.sweeps.tested()
    }
}

/// What a run reports beyond its verdict, for the `--json` trailer.
#[derive(Default)]
struct RunReport {
    runtime_budget_failed: bool,
    /// How the run stopped, when something stopped it.
    termination: Option<TerminationSummary>,
    /// Under a complete claim: the policy, execution-accounting and doctest
    /// blocks, present even when the run failed.
    accounting: Option<AccountingBlocks>,
    /// What the run left unresolved. Built from the plan and journal of ANY
    /// run that has an inventory; reported when the run failed.
    continuation: Option<ContinuationReport>,
}

/// The prepared profile and where its record lives on disk.
struct Prepared {
    prep: ProfilePrep,
    /// `None` when the plan could not be persisted; the audit then reports a
    /// record that does not exist rather than one it never read.
    paths: Option<AccountingPaths>,
    /// The test phase started. A run that stopped in preparation executed
    /// nothing, so its plan's executions are unobserved because nothing ran,
    /// not because a stop interrupted them - there is nothing to continue.
    test_phase_ran: bool,
    journal_marker_unconfirmed: bool,
}

/// Run clippy, the test phase and - under a `complete` claim - the `prepare`
/// phase before the tests and the coverage audit after them. Threads the
/// reach ledger (which sweeps each phase group started work on) and the run
/// report the summary carries even on a failing run.
#[allow(clippy::too_many_arguments)]
fn run_build_phases(
    console: &ConsoleSession,
    a: &BuildPhaseArgs<'_>,
    schedule: &PhaseSchedule,
    run: &CheckRun,
    ledger: &mut ReachLedger,
    collected_timings: Option<&mut Vec<TestTiming>>,
    run_report: &mut RunReport,
) -> Result<(), CheckFailure> {
    run_diagnostic_phases(console, a, schedule, run, ledger)?;

    if !schedule.skips(Phase::ScriptCheck) {
        run.in_phase(console, Phase::ScriptCheck, || {
            run_script_checks(console, a.project_root, a.script_checks, Stage::PreTest)
                .map_err(Into::into)
        })?;
    }

    let certifying = a.claim.requires_attribution();
    let mut test_failure = None;
    let mut prepared = None;
    // A package selection refusal takes the test phase's name and runs
    // before preparation.
    if matches!(
        schedule.skip_reason(Phase::Prepare),
        Some(PhaseSkip::TestRefused)
    ) {
        run.in_phase(console, Phase::Test, || {
            a.selections.test.check_refusal().map_err(Into::into)
        })?;
    }
    if !schedule.skips(Phase::Prepare) {
        let mut p = run.in_phase(console, Phase::Prepare, || {
            run_prepare_phase(console, a, run, certifying).map_err(Into::into)
        })?;
        let proceed = if certifying {
            p.prep.error.is_none() && p.prep.plan.complete && p.paths.is_some()
        } else {
            // A lane without an inventory still runs. Only a stop ends the
            // run here.
            !crate::shutdown::should_unwind()
        };
        if proceed {
            p.test_phase_ran = true;
            let outcome = run.in_phase(console, Phase::Test, || {
                let outcome = run_test_phase(
                    console,
                    &TestPhaseArgs {
                        project: a.project.clone(),
                        project_root: a.project_root,
                        state_root: a.state_root,
                        sweeps: a.tested(),
                        selection: &a.selections.test,
                        doctests: a.doctests,
                        commands: a.commands,
                        extra_args: a.extra_args,
                        lints: a.lints,
                        certifying,
                    },
                    Some(&p.prep.lanes),
                    collected_timings,
                    ledger,
                    &mut run_report.termination,
                );
                // Lane-entry rechecks, rebuild comparisons and shim handshakes.
                for line in crate::test_runner::hash_report("test") {
                    console.detail(&line);
                }
                outcome.map_err(|error| match error {
                    TestPhaseFailure::TestsFailed => PhaseFailure::Findings(Phase::Test),
                    TestPhaseFailure::Error(other) => other.into(),
                })
            });
            test_failure = outcome.err();
        } else {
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
    finish_build_phases(
        console,
        a,
        schedule,
        run,
        prepared,
        run_report,
        test_failure,
    )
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
    run: &CheckRun,
    certifying: bool,
) -> Result<Prepared, DevError> {
    let info = build::project_info(console, a.project_root)?;
    let owners = OwnerIndex::from_metadata_at(
        &info.workspace_root,
        a.project_root,
        &info.workspace_members,
        &info.member_manifests,
    );
    let target_dir = info.target_dir;
    let allow_flags = crate::config::check::test_phase_allow_flags(a.lints);
    let universe_selectors = universe_selectors(a.tested());
    let inputs = LaneInputs {
        project: a.project.clone(),
        project_root: a.project_root,
        state_root: a.state_root,
        target_dir: &target_dir,
        allow_flags: &allow_flags,
        owners: &owners,
        commands: a.commands,
        certifying,
        doctests: a.doctests,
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
    let serial_builds =
        a.serial_builds || ForwardedArgs::parse(a.extra_args).changes_build_directories();
    let builds = build_profile(
        console,
        &inputs,
        a.tested(),
        &a.selections.test,
        a.extra_args,
        serial_builds,
    );
    a.background.join(console)?;
    let mut preparer = CargoPreparer::new(inputs, a.extra_args, builds);
    let prep = prepare_profile(
        console,
        a.tested(),
        &a.selections.test,
        a.doctests,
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
    let paths = match run.journal.open(console, a.state_root, &prep.plan) {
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
    })
}

/// The opt-in `fmt` phase, then the two per-build-shape diagnostic phases:
/// clippy, then rustdoc. `fmt` runs once, after the pre-clippy script checks
/// and outside any lane: formatting belongs to the source, not a build shape.
/// Rustdoc comes after clippy because it reuses clippy's compiled
/// dependencies, and before the tests because a doc link is cheaper to fail
/// on than a test suite. Both run over every lane, the `[[lint_sweep]]` ones
/// included.
fn run_diagnostic_phases(
    console: &ConsoleSession,
    a: &BuildPhaseArgs<'_>,
    schedule: &PhaseSchedule,
    run: &CheckRun,
    ledger: &mut ReachLedger,
) -> Result<(), CheckFailure> {
    if !schedule.skips(Phase::Fmt) {
        run.in_phase(console, Phase::Fmt, || {
            if !a.fmt_check {
                phase_inert(console, Phase::Fmt);
                return Ok(());
            }
            run_fmt(console, a.project_root, a.commands).map_err(Into::into)
        })?;
    }
    if !schedule.skips(Phase::Clippy) {
        run.in_phase(console, Phase::Clippy, || {
            run_clippy_phase(
                console,
                a.project_root,
                a.sweeps.linted(),
                &a.selections.clippy,
                a.lints,
                Reporter::Check {
                    commands: a.commands,
                },
                &mut |i| ledger.reach_diagnostics(LaneIdx::new(i)),
                false,
                a.diagnostic_serial_builds,
            )
        })?;
    }

    if !schedule.skips(Phase::Rustdoc) {
        run.in_phase(console, Phase::Rustdoc, || {
            run_rustdoc_phase(
                console,
                a.project_root,
                a.rustdoc_cfg,
                a.sweeps.linted(),
                &a.selections.rustdoc,
                a.lints,
                Reporter::Check {
                    commands: a.commands,
                },
                &mut |i| ledger.reach_diagnostics(LaneIdx::new(i)),
                a.diagnostic_serial_builds,
            )
        })?;
    }
    Ok(())
}

/// Everything after the test phase: the coverage audit under a complete
/// claim, the test verdict, the post-test script checks, member-check and
/// fixture-lint.
fn finish_build_phases(
    console: &ConsoleSession,
    a: &BuildPhaseArgs<'_>,
    schedule: &PhaseSchedule,
    run: &CheckRun,
    prepared: Option<Prepared>,
    run_report: &mut RunReport,
    test_failure: Option<CheckFailure>,
) -> Result<(), CheckFailure> {
    // The audit runs only under a complete claim - it is what the claim buys -
    // and it runs on every outcome of the test phase, a watchdog kill
    // included: it is pure reconciliation of the plan and the journal, so it
    // needs no process the shutdown flag would refuse, and the worksheet is
    // most needed exactly on the unhealthy runs.
    if let Some(prepared) = prepared {
        if !schedule.skips(Phase::Coverage) {
            let tests_green = test_failure.is_none();
            let mut audit = || {
                let audit =
                    audit_coverage(console, &prepared, a.tested(), a.quarantine, tests_green);
                // Keep the counts even when the audit supplies the verdict.
                if run_report.termination.is_none() {
                    run_report.termination = audit.termination;
                }
                run_report.accounting = Some(audit.blocks);
                run_report.continuation = audit.continuation;
                audit.result
            };
            if tests_green {
                run.in_phase(console, Phase::Coverage, audit)?;
            } else {
                // The audit after a test or preparation error adds evidence
                // without starting a new phase or changing that error.
                if let Err(error) = audit() {
                    let phase = test_failure.as_ref().and_then(|failure| failure.phase);
                    return Err(CheckFailure { phase, error });
                }
            }
        } else {
            // No claim to audit, but the inventory and the journal are as real:
            // what a stop left unresolved is read from them the same way.
            run_report.continuation = continuation_of(&prepared);
            // A dead filter is a finding on every profile: a renamed test a
            // `skip` no longer excludes resurfaces elsewhere looking like a
            // hang or an unrelated failure. Reported on any outcome, failing
            // only a green test phase, as the certifying audit does.
            let dead = &prepared.prep.dead_filters;
            report_dead_filters(console, dead);
            if test_failure.is_none() && !dead.is_empty() {
                return run.in_phase(console, Phase::Coverage, || {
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
            let held = a
                .script_checks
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
            run.in_phase(console, Phase::ScriptCheck, || {
                run_script_checks(console, a.project_root, a.script_checks, Stage::PostTest)
                    .map_err(Into::into)
            })?;
        }
    }

    // Last on purpose: per-member package-mode resolves and a fixture's own
    // dependency build are the most expensive compiles on a cold store, and
    // the repo's ordering rule is cheap-fails-first.
    if !schedule.skips(Phase::MemberCheck) {
        run.in_phase(console, Phase::MemberCheck, || {
            run_member_check_phase(
                console,
                a.project_root,
                &a.selections.members,
                &crate::config::check::test_phase_allow_flags(a.lints),
                a.commands,
            )
        })?;
    }
    if !schedule.skips(Phase::FixtureLint) {
        // Fixture preflight reads the live tree before its own Cargo work.
        // Keep it after the scripts that can prepare fixture inputs.
        run.in_phase(console, Phase::FixtureLint, || {
            run_fixture_lint_phase(console, a.project_root, &a.selections.fixtures, a.commands)
        })?;
    }

    Ok(())
}

/// The doc-only rules for resolved sweeps and CLI args. Planning decides
/// them, and the run reports them at the build-phase boundary.
///
/// - A run containing a doc-only sweep refuses forwarded cargo target
///   selectors: `--doc` is exclusive in cargo, and stripping the selector for
///   one sweep while honouring it for the rest would silently change scope.
/// - A doc-only sweep never takes the process-isolated or `test_threads`
///   paths - the first enumerates test binaries it does not have, the second
///   is untested against doctest JSON events - so profile-level run shaping
///   reaching one is refused.
/// - Under `certifies = "complete"`, a doc-only sweep may inherit no filters
///   from its profile: doctests cannot be enumerated, so an inherited
///   `skip`/`only` could never be audited for liveness and a dead one would
///   silently reshape the doctest run under a complete claim. Compose the
///   doc twin as its own filterless lane.
fn verify_doc_only_rules(
    sweeps: &[PlannedSweep],
    test: &PhaseSelection,
    extra_args: &[String],
    claim: Claim,
) -> Result<(), DevError> {
    let is_doc_only = |s: &PlannedSweep| matches!(s.lane_exec(), LaneExec::DocOnly { .. });
    // The execution-compatibility rules judge only the doc-only lanes this
    // invocation will attempt: a lane the Test selection excludes (an
    // out-of-scope `-p`) or a disabled Test phase never runs `--doc`, so it
    // cannot conflict with a forwarded selector or a run shape.
    let mut attempted = sweeps
        .iter()
        .enumerate()
        .filter(|(i, s)| is_doc_only(s) && test.attempt(LaneIdx::new(*i)).is_some())
        .map(|(_, s)| s)
        .peekable();
    if let Some(first) = attempted.peek() {
        let (selectors, _) = ForwardedArgs::parse(extra_args).partition_targets();
        if !selectors.is_empty() {
            return Err(DevError::Config(format!(
                "sweep '{}' is doc-only (`cargo test --doc`, an exclusive selector), and the \
                 forwarded args carry the target selector(s) {}. Drop them, or run a profile \
                 without the doc-only sweep.",
                first.label,
                selectors.join(" ")
            )));
        }
        for s in attempted {
            // Isolation cannot reach a doc-only lane at all (`LaneExec`
            // resolution refuses the combination); delegated threads can.
            if s.lane_exec()
                .threads()
                .is_some_and(Threads::is_cargo_mediated)
            {
                return Err(DevError::Config(format!(
                    "sweep '{}' is doc-only but its profile sets `isolation = \"process\"` or \
                     `test_threads`; a doc-only sweep runs serially through cargo's own `--doc` \
                     invocation. Put the doc twin in its own lane without run shaping.",
                    s.label
                )));
            }
        }
    }
    if !claim.enumerates_universe() {
        return Ok(());
    }
    for s in sweeps.iter().filter(|s| is_doc_only(s)) {
        let filters = s.lane_filters();
        if !filters.filters.is_empty()
            || !filters.targets.is_empty()
            || !filters.exclude.is_empty()
            || filters.include_ignored
        {
            return Err(DevError::Config(format!(
                "sweep '{}' is doc-only and inherits `skip`/`only`/`tests` filters from its \
                 profile, under a \"complete\" claim. Doctests cannot be enumerated, so those \
                 filters could never be audited for liveness. Compose the doc twin as its own \
                 lane without filters.",
                s.label
            )));
        }
    }
    Ok(())
}

/// Under `certifies = "complete"` owing doctests (no `doctests`
/// quarantine, and some member has a doctested target), some sweep -
/// configured or derived - must be a WORKSPACE-SHAPED doctest carrier:
/// `packages` empty, and either `test_exclude_packages` non-empty (which
/// forces an explicit `--workspace`, the exclusion reported like every
/// other declared narrowing) or the bare selection confirmed to be the
/// whole workspace. The derived carriers cover every tested build, but a
/// member no lane selects is in none of them: without a workspace-shaped
/// carrier its doctests would stop running unseen - the audit cannot see
/// doctests, so this structural rule is the only guard.
fn verify_workspace_doc_carrier(
    sweeps: &[PlannedSweep],
    doctests: bool,
    whole: bool,
) -> Result<(), DevError> {
    // Derived carriers count: one cloned from a workspace-shaped lane is
    // as workspace-shaped as its source.
    let carrier = sweeps.iter().any(|s| {
        let carries = lane_runs_doctests(s, doctests);
        let workspace_shaped =
            s.packages.is_empty() && (!s.test_exclude_packages.is_empty() || whole);
        carries && workspace_shaped
    });
    if !carrier {
        return Err(DevError::Config(
            "this \"complete\" profile owes doctests but no referenced sweep carries \
             workspace doctests: every lane is package-scoped or narrower than the \
             workspace, so a member no lane selects would have its doctests stop running \
             unseen. Add a workspace-shaped `doc_only = true` [[check]] entry to the \
             profile (its `packages` empty; `test_exclude_packages` is allowed and \
             reported), or justify the absence with a `[[quarantine]] category = \
             \"doctests\"` entry."
                .into(),
        ));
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

/// The continuation report of a run no claim audits. `None` when the run left
/// nothing unresolved - or left no record to continue from.
fn continuation_of(prepared: &Prepared) -> Option<ContinuationReport> {
    prepared.paths.as_ref()?;
    if !prepared.test_phase_ran {
        return None;
    }
    let (records, recon) = reconcile_prepared(prepared);
    build_continuation(&prepared.prep.plan, &recon, &records)
}

/// The coverage audit for a complete claim: pure reconciliation of the plan
/// and the journal it reads back from disk. Spawns nothing, builds nothing,
/// arms no deadline - so it runs after a watchdog kill, where the shutdown
/// flag refuses every new process.
///
/// On a green test phase the audit can fail the run two ways: policy (an
/// orphan, a stale quarantine entry, a dead filter) and accounting (an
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
    let (policy, policy_failed) = report_policy(console, plan, sweeps, quarantine);
    let accounting = ExecutionAccounting::of(&recon);
    let continuation = if prepared.test_phase_ran {
        prepared
            .paths
            .as_ref()
            .and_then(|_| build_continuation(plan, &recon, &records))
    } else {
        None
    };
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
        console.error(&format!(
            "accounting: the test phase did not run (preparation failed) - {} not attempted",
            output::count(accounting.expected_executions, "expected execution")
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

/// The resolved profile's claim and skip-phase list. `(None, [])` for
/// ad-hoc, legacy, and profile-less runs.
fn profile_claim<'a>(
    profile_label: &Option<String>,
    test_cfg: Option<&'a TestConfig>,
) -> (Option<Certifies>, &'a [String]) {
    let def = profile_label
        .as_ref()
        .and_then(|name| test_cfg.and_then(|c| c.profiles.get(name.as_str())));
    (
        def.and_then(|d| d.certifies),
        def.and_then(|d| d.skip_phases.as_deref()).unwrap_or(&[]),
    )
}

/// Resolve `--gate` through `[test].gate_profile`, which load-time
/// validation guarantees names a `certifies = "complete"` profile.
fn resolve_gate_profile(
    gate: bool,
    test_cfg: Option<&TestConfig>,
) -> Result<Option<String>, DevError> {
    if !gate {
        return Ok(None);
    }
    match test_cfg.and_then(|c| c.gate_profile.clone()) {
        Some(name) => Ok(Some(name)),
        None => Err(DevError::Config(
            "`brokkr check --gate` requires `[test] gate_profile = \"<name>\"` \
             in brokkr.toml, naming a profile with `certifies = \"complete\"`."
                .into(),
        )),
    }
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
    for run in attempt.runs() {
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
            &env.config_args,
            flags.0,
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

/// Sweep selection followed immediately by unification resolution - one step,
/// because only a `PlannedSweep` may reach a phase: a bare declaration carries
/// no unification answer, and a phase would build cargo commands, and hash a
/// build shape, without one.
fn active_sweeps_resolved(
    console: &ConsoleSession,
    check_entries: &[CheckEntry],
    test_cfg: Option<&TestConfig>,
    profile_name: Option<&str>,
    // (ad-hoc `--features`, `--no-default-features`)
    shaping: (&[String], bool),
    // (project root, CLI `-p` scope, forwarded args)
    invocation: (&Path, &[String], &[String]),
) -> Result<Vec<PlannedSweep>, DevError> {
    let sweeps = decide_active_sweeps(check_entries, test_cfg, profile_name, shaping.0, shaping.1)?;
    // The selection module is the one resolution point for promotion,
    // unification and the forwarded-selector refusals (`selection.rs`).
    resolve_invocation_sweeps(
        console,
        sweeps,
        invocation.0,
        invocation.1,
        &ForwardedArgs::parse(invocation.2),
    )
}

/// The certifies permission table governs CLI flags too: `-p` scopes the
/// build, and a scoped green is not comparable to the full green (feature
/// unification changes with the package set), so a
/// complete profile rejects it before anything compiles.
fn reject_scoped_complete(claim: Claim, packages: &[String]) -> Result<(), DevError> {
    if claim.refuses_scoping() && !packages.is_empty() {
        return Err(DevError::Config(
            "package scoping (`-p`) is rejected under `certifies = \"complete\"`: \
             a scoped build's green is not comparable to the full build's. Use a \
             partial profile (or a profile without `certifies`) for scoped runs."
                .into(),
        ));
    }
    Ok(())
}

/// Trailing `brokkr check -- …` args can change the test invocation without
/// becoming part of the declared selection. Libtest filters are reflected in
/// the lane listing, but cargo-side selectors are not, so a complete claim
/// rejects all forwarded args before its plan can disagree with execution.
/// Reject trailing args under a complete claim, exactly like
/// `-p`: this closes the hole for both `--gate` and a `complete`
/// `default_profile`, and for the ordinary-lane profiles that
/// `run_isolated_sweep`'s per-sweep guard never covers.
fn reject_extra_args_complete(claim: Claim, extra_args: &[String]) -> Result<(), DevError> {
    if claim.refuses_trailing_args() && !extra_args.is_empty() {
        return Err(DevError::Config(
            "trailing `-- …` test args are rejected under `certifies = \
             \"complete\"`: they narrow the test run (a libtest `--skip`, a \
             cargo `--lib`) but not the plan built from the sweeps' own \
             filters, so the plan would expect tests that never ran. Use a \
             partial profile for ad-hoc narrowing, or fold the selection into \
             a `[[check]]` entry."
                .into(),
        ));
    }
    Ok(())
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
        use super::{DevError, selection_failure};

        let shown = console.report_error("textlint: a violation".into());
        let (held, _) =
            console.capture_errors(|| console.report_error("script-check: failing command".into()));
        let failures = [
            DevError::ReportedDiagnostic(shown),
            DevError::ReportedDiagnostic(held),
            DevError::Config("scan failed".into()),
        ];
        let (result, diagnostics) =
            console.capture_errors(|| selection_failure(console, &failures));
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

    use super::{LaneIdx, ReachLedger};
    use crate::profile::{PlannedSweep, SweepDecl};

    fn sweep(label: &str) -> PlannedSweep {
        PlannedSweep::from(SweepDecl {
            label: label.into(),
            ..Default::default()
        })
    }

    fn ledger(sweeps: &[PlannedSweep], diagnostics: &[bool], test: &[bool]) -> ReachLedger {
        let mut l = ReachLedger::new(sweeps);
        for (i, d) in diagnostics.iter().enumerate() {
            if *d {
                l.reach_diagnostics(LaneIdx::new(i));
            }
        }
        for (i, t) in test.iter().enumerate() {
            if *t {
                l.reach_test(LaneIdx::new(i));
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
mod package_rules_tests {
    #![allow(clippy::unwrap_used)]

    use super::{CheckSelections, FeatureOracle, package_rules_lines};
    use crate::profile::{PlannedSweep, SweepDecl};

    fn sweep(label: &str, packages: &[&str], excluded: &[&str]) -> PlannedSweep {
        PlannedSweep::from(SweepDecl {
            label: label.into(),
            packages: packages.iter().map(|p| (*p).to_owned()).collect(),
            test_exclude_packages: excluded.iter().map(|p| (*p).to_owned()).collect(),
            ..Default::default()
        })
    }

    /// The announcement for a run with CLI `-p` set `cli`, every phase but
    /// rustdoc enabled (no `[rustdoc]` table).
    fn lines(
        console: &crate::output::ConsoleSession,
        sweeps: &[PlannedSweep],
        cli: &[&str],
    ) -> Vec<String> {
        let cli: Vec<String> = cli.iter().map(|p| (*p).to_owned()).collect();
        let oracle = FeatureOracle::unavailable();
        let lanes = crate::check_cmd::RunSweeps::tested_only(sweeps.to_vec());
        let selections = CheckSelections::build(
            console,
            &lanes,
            &cli,
            &|_| false,
            false,
            crate::check_cmd::GatedPhases::default(),
            None,
            &oracle,
        )
        .unwrap();
        package_rules_lines(sweeps, &selections)
    }

    #[test]
    fn silent_without_a_cli_selection_or_any_narrowing() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![sweep("default", &[], &[]), sweep("vm", &["other"], &[])];
        assert!(lines(console, &sweeps, &[]).is_empty());
        assert!(lines(console, &sweeps[..1], &["a"]).is_empty());
    }

    #[test]
    fn sweeps_with_one_outcome_share_a_line() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![
            sweep("default", &[], &[]),
            sweep("vm", &["other"], &[]),
            sweep("runner", &["other"], &[]),
        ];
        assert_eq!(
            lines(console, &sweeps, &["a"])[1..],
            ["  vm, runner: excluded (not admitted - -p a is not in this sweep's packages list)"]
        );
    }

    #[test]
    fn phases_are_named_apart_when_they_differ() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![sweep("default", &[], &["a"])];
        assert_eq!(
            lines(console, &sweeps, &["a", "b"])[1..],
            [
                "  default: clippy: eligible | test: eligible with -p b (not admitted - -p a is in \
              this sweep's test_exclude_packages)"
            ]
        );
    }

    #[test]
    fn a_deduped_lane_names_the_lane_it_folds_onto() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![
            sweep("tier1/ffi", &["a", "b"], &[]),
            sweep("tier2/ffi", &["a", "b"], &[]),
        ];
        assert_eq!(
            lines(console, &sweeps, &["a", "x"])[1..],
            [
                "  tier1/ffi: eligible with -p a (not admitted - -p x is not in this sweep's packages list)",
                "  tier2/ffi: clippy: deduped onto tier1/ffi with -p a (not admitted - -p x is not in this \
                 sweep's packages list) | test: eligible with -p a (not admitted - -p x is not in this sweep's \
                 packages list)",
            ]
        );
    }
}

#[cfg(test)]
mod complete_rejection_tests {
    #![allow(clippy::unwrap_used)]

    use super::{Claim, reject_extra_args_complete, reject_scoped_complete};
    use crate::config::Certifies;

    #[test]
    fn complete_rejects_trailing_args() {
        // `--gate -- -- --skip expensive_` (or `-- --lib`) narrows the
        // real run but not the plan, so the skipped pairs would stay expected
        // with nothing running them. Rejected before anything compiles.
        let args = vec![
            "--".to_owned(),
            "--skip".to_owned(),
            "expensive_".to_owned(),
        ];
        let err = reject_extra_args_complete(Claim::new(Some(Certifies::Complete)), &args)
            .unwrap_err()
            .to_string();
        assert!(err.contains("trailing"), "got: {err}");
        assert!(err.contains("complete"), "got: {err}");
    }

    #[test]
    fn complete_allows_no_trailing_args() {
        reject_extra_args_complete(Claim::new(Some(Certifies::Complete)), &[]).unwrap();
    }

    #[test]
    fn partial_and_legacy_allow_trailing_args() {
        let args = vec!["--lib".to_owned()];
        reject_extra_args_complete(Claim::new(Some(Certifies::Partial)), &args).unwrap();
        reject_extra_args_complete(Claim::new(None), &args).unwrap();
    }

    #[test]
    fn scoped_complete_still_rejected() {
        // Sanity: the sibling `-p` guard is unchanged.
        let pkgs = vec!["pkg".to_owned()];
        assert!(reject_scoped_complete(Claim::new(Some(Certifies::Complete)), &pkgs).is_err());
        reject_scoped_complete(Claim::new(Some(Certifies::Complete)), &[]).unwrap();
        reject_scoped_complete(Claim::new(Some(Certifies::Partial)), &pkgs).unwrap();
    }

    #[test]
    fn script_checks_owed_follow_their_cadence() {
        let console = &crate::output::ConsoleSession::new();
        use crate::config::{Cadence, Diagnostics, MatchMode, ScriptCheck, Stage, Stream};
        let entry = |name: &str, when: Cadence| ScriptCheck {
            name: name.into(),
            command: "true".into(),
            expect: "ok".into(),
            match_mode: MatchMode::LastLine,
            stream: Stream::Stdout,
            stage: Stage::PreClippy,
            diagnostics: Diagnostics::Opaque,
            when,
            note: None,
        };
        let all = [
            entry("a", Cadence::Always),
            entry("g", Cadence::Gate),
            entry("o", Cadence::Off),
        ];
        let owed = |certifies| -> Vec<String> {
            super::scripts_for_claim(
                console,
                &all,
                Claim::new(certifies),
                &super::Narrator::live(),
            )
            .into_iter()
            .map(|c| c.name)
            .collect()
        };
        assert_eq!(owed(None), ["a"]);
        assert_eq!(owed(Some(Certifies::Partial)), ["a"]);
        assert_eq!(owed(Some(Certifies::Complete)), ["a", "g"]);
    }
}

#[cfg(test)]
mod continuation_gate_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A prepared run whose lane expects two tests and whose journal holds
    /// `records`.
    fn prepared(name: &str, ran: bool, records: &[JournalRecord]) -> Prepared {
        let dir = crate::test_scratch::scratch("phase", name);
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
        }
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
        assert!(continuation_of(&prepared("gate_ran", true, &killed)).is_some());
        assert!(continuation_of(&prepared("gate_not_ran", false, &killed)).is_none());
    }

    /// A run that persisted no plan has no record to continue from.
    #[test]
    fn a_run_without_a_persisted_plan_has_no_continuation() {
        let mut p = prepared("gate_no_plan", true, &[]);
        p.paths = None;
        assert!(continuation_of(&p).is_none());
    }

    /// A sweep labelled after its phase names the phase once.
    #[test]
    fn a_sweep_labelled_after_its_phase_does_not_stutter() {
        assert_eq!(phase_sweep_tag(Phase::Clippy, "clippy"), "clippy");
        assert_eq!(phase_sweep_tag(Phase::Clippy, "default"), "clippy default");
    }
}
