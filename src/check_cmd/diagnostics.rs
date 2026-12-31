//! The clippy and rustdoc cargo runs: their arguments, diagnostic
//! attribution, merging, rendering and failure excerpts. `check` and
//! `brokkr clippy` both run through here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::concurrency::{run_grouped, target_dir_key_with_env};
use super::conventions::scope_order;
use super::failures::{FailedHow, Failure};
use super::report::{describes_briefly, failing_command, note_failure, note_warning};
use super::reporter::{Reporter, describe_sweep_briefly, phase_sweep_tag};
use super::selection::{LaneEntry, PhaseSelection, ResolutionRun};
use super::{
    CargoSelectionPurpose, LaneIdx, Phase, PhaseFailure, cargo_selection_args, describe_sweep,
    phase_elapsed, phase_inert, runtime_budget, sweep_target_facts,
};
use crate::build_purpose::environment::{merged_env, sweep_cargo_env};
use crate::cargo::packages::PackageSelection;
use crate::config::{LintsConfig, RustdocConfig, SitedAllow};
use crate::diagnostic::{Diagnostic, Owner, OwnerIndex};
use crate::error::DevError;
use crate::output::format_duration as fmt_wall;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;
use crate::rustc_text::{self, BlockKind, Level};
use crate::{build, cargo_filter, cargo_json};

/// Assemble the `cargo clippy` argv for one sweep. Always
/// `--message-format=json` so the lint code is populated on every diagnostic
/// (cargo's pretty stderr only annotates the first occurrence per crate),
/// `--keep-going` so a failing unit doesn't hide lints queued behind it, and
/// `--cap-lints=warn` so a deny-level lint still yields `.rmeta` and every
/// downstream crate is checked - brokkr recovers the intent by treating any
/// surfaced diagnostic as a hard failure at the call site. `allow` is the
/// `[lints] allow` list, emitted as `-A <lint>` so the suppressed lints
/// never reach the diagnostic stream (no carve-outs in the fail decision).
pub(super) fn clippy_args(
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    lints: &LintsConfig,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "clippy".into(),
        "--keep-going".into(),
        // `--all-targets` on every gate sweep; `--lib` only under the
        // investigative `brokkr clippy --lib`, which exists to reproduce the
        // lint surface of a plain lib build. See `PlannedSweep::lib_only`.
        if sweep.lib_only {
            "--lib".into()
        } else {
            "--all-targets".into()
        },
        "--message-format=json".into(),
    ];
    // The sweep's build shape through the one selection renderer: its
    // profile (`cfg(debug_assertions)` decides which code exists, so linting a
    // release sweep in dev checks source the release build never compiles),
    // its unification pin (package and workspace resolution enable different
    // features, so they present different lint surfaces), and the run's
    // projected `-p`/feature request (`-p` scoping is also what makes
    // `--features` valid in a virtual workspace). No lane target filters:
    // clippy lints the shape, not one test lane.
    args.extend(cargo_selection_args(
        sweep,
        run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::Shape,
    ));
    args.push("--".into());
    args.push("--cap-lints=warn".into());
    // Cargo's own lints are allowed at ingestion instead (`code_allowed`):
    // rustc knows no `cargo` lint tool.
    for lint in lints
        .allow
        .iter()
        .filter(|l| !crate::config::lints::is_cargo_lint(l))
    {
        args.push("-A".into());
        args.push(lint.as_str().to_owned());
    }
    args
}

/// One `cargo clippy` run: one sweep, one cargo resolution.
///
/// Split out because package mode makes this a loop body rather than a
/// straight line - a package-mode sweep lints once per package, for the same
/// reason it tests once per package. A batched multi-`-p` clippy resolves a
/// graph that is none of the graphs the lane builds, so its lint surface would
/// belong to no real compile.
fn run_one_clippy(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    lints: &LintsConfig,
    output_dir: Option<&Path>,
    reporter: Reporter,
) -> Result<SweepResult, DevError> {
    let args = clippy_args(sweep, run, lints);
    run_one_diagnostic_cargo(
        console,
        Phase::Clippy,
        project_root,
        sweep,
        &args,
        run,
        output_dir,
        reporter,
    )
}

/// `cargo doc` argv for one sweep resolution. The selection half is clippy's -
/// profile, unification, packages, features - because rustdoc resolves `cfg`
/// exactly as the build does, so documenting a sweep under any other shape
/// judges doc comments on code that shape never compiles.
///
/// No `--cap-lints`, unlike clippy: that flag exists there to finish the graph
/// past a denied lint, and `--keep-going` already does that for doc. No `-A`
/// either - rustdoc takes lint flags only through rustdocflags, where every
/// change re-fingerprints the doc units - so `[lints] allow` is applied at
/// ingestion instead ([`code_allowed`]). Two things do go through
/// rustdocflags, added in [`run_one_diagnostic_cargo`]: the sweep's
/// `--cfg` / `--check-cfg` rustflags, without which rustdoc would resolve `cfg`
/// unlike the build, and the lint-only `--check` flags (`crate::rustdoc_check`).
pub(super) fn doc_args(
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    cfg: &RustdocConfig,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "doc".into(),
        "--no-deps".into(),
        "--keep-going".into(),
        "--message-format=json".into(),
    ];
    if cfg.document_private_items {
        args.push("--document-private-items".into());
    }
    args.extend(cargo_selection_args(
        sweep,
        run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::Shape,
    ));
    args
}

/// Config reserves both rustflags names, so only an investigative override
/// can replace the composed source. Cargo prefers even an empty encoded value
/// over plain flags. Remove it from both the generated and inherited layers.
fn diagnostic_environment(
    sweep: &PlannedSweep,
    generated: &[(String, String)],
) -> (Vec<(String, String)>, &'static [&'static str]) {
    use brokkr_cargo_flags::{ENCODED_RUSTFLAGS, RUSTFLAGS};

    let mut env = merged_env(&sweep.env, generated);
    if sweep.env.contains_key(RUSTFLAGS) && !sweep.env.contains_key(ENCODED_RUSTFLAGS) {
        env.retain(|(key, _)| key != ENCODED_RUSTFLAGS);
        (env, &[ENCODED_RUSTFLAGS])
    } else {
        (env, &[])
    }
}

fn report_failed_command(console: &ConsoleSession, line_shape: &str, command: &str) {
    console.error(line_shape);
    let command = format!("failing command: {command}");
    console.error(&failing_command(console, &command, ""));
}

/// Render and launch from the same final arguments and environment.
#[allow(
    clippy::too_many_arguments,
    reason = "The build's inputs and how its command is reported."
)]
fn launch_diagnostic(
    console: &ConsoleSession,
    phase: Phase,
    project_root: &Path,
    args: &[String],
    (env, unset): (&[(String, String)], &[&str]),
    line_shape: &str,
    reporter: Reporter,
    owner: crate::front::Owner,
) -> Result<(output::CapturedOutput, String), DevError> {
    let command = output::CommandLine::cargo(project_root, args)
        .with_environment(env.iter().map(|(key, _)| key.as_str()), unset);
    reporter.diagnostic_invocation(console, line_shape, &command);

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let env_refs: Vec<_> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let captured = crate::front::run(
        console,
        &crate::front::Call {
            unset,
            phase: Some(phase),
            ..crate::front::Call::new(&arg_refs, project_root, &env_refs, owner)
        },
    )
    .map(|built| built.captured)
    .inspect_err(|error| {
        // Stopping `check` fails no command. The investigative runner names
        // the one it was running either way.
        if matches!(reporter, Reporter::Clippy) || !matches!(error, DevError::Interrupted) {
            report_failed_command(console, line_shape, &command);
        }
    })?;
    Ok((captured, command))
}

/// One cargo run whose stdout is a `--message-format=json` diagnostic stream:
/// the sweep's env, and its isolated target dir when it has one, so the run
/// reuses the artifacts its test phase builds rather than rebuilding beside
/// them. `phase` names the run in the log line.
#[allow(
    clippy::too_many_arguments,
    reason = "These are the selected Cargo request and its diagnostic context."
)]
fn run_one_diagnostic_cargo(
    console: &ConsoleSession,
    phase: Phase,
    project_root: &Path,
    sweep: &PlannedSweep,
    args: &[String],
    run: &ResolutionRun,
    output_dir: Option<&Path>,
    reporter: Reporter,
) -> Result<SweepResult, DevError> {
    let selection = &run.selection;
    // Apply the sweep's env to the diagnostic build too, so a build-affecting
    // var, a cfg in `rustflags` and the target dir are set consistently
    // across every phase, not just the tests.
    let brokkr_env = sweep_cargo_env(console, project_root, sweep)?;
    let (mut env_owned, unset) = diagnostic_environment(sweep, &brokkr_env);
    let mut args = args.to_vec();
    // rustdoc's flags: the sweep's cfg rustflags, which cargo never hands
    // rustdoc on its own, and the lint-only mode when the toolchain has it -
    // the phase reads the diagnostics and never the rendered site
    // (`rustdoc_check`). The command line names environment overrides.
    //
    // A target sweep's triple is read for its cfg facts alone, which placing
    // the flags needs, and never through the tested lanes' preflight: this
    // runs no doctest and links nothing, so neither the cargo 1.89 floor nor
    // the installed-std check has anything to protect, and a lint lane, which
    // has no preflight, would otherwise get one here. rustc reports a missing
    // standard library itself wherever a crate needs one, as in clippy.
    let doc_check = phase == Phase::Rustdoc
        && crate::rustdoc_check::supported(console, project_root, &env_owned);
    if phase == Phase::Rustdoc {
        let extra: &[&str] = if doc_check {
            &crate::rustdoc_check::FLAGS
        } else {
            &[]
        };
        crate::build_purpose::environment::place_sweep_rustdocflags(
            console,
            project_root,
            sweep,
            || Ok(sweep_target_facts(console, project_root, sweep)?.map(std::borrow::Cow::Owned)),
            extra,
            &mut env_owned,
            &mut args,
            None,
        )?;
    }
    let shape = describe_sweep(sweep, false, selection, run.feature_args());
    let line_shape = format!("{}: {shape}", phase_sweep_tag(phase, &sweep.label));
    let started = std::time::SystemTime::now();
    let (captured, command) = launch_diagnostic(
        console,
        phase,
        project_root,
        &args,
        (&env_owned, unset),
        &line_shape,
        reporter,
        sweep.owner(phase.as_str(), run.resolution.as_deref()),
    )?;
    runtime_budget::cargo(&captured, Some(phase), Some(captured.elapsed), false);
    let stdout = String::from_utf8_lossy(&captured.stdout).into_owned();
    if doc_check && captured.success() {
        // `output_dir` is the target directory the scheduler resolved under this
        // sweep's own env. A failed Cargo
        // invocation can leave partial documentation. Artifact messages alone
        // give no assurance about the mode or output path of each unit.
        if let Some(dir) = output_dir {
            let dir = crate::front::cargo_target(dir);
            crate::rustdoc_check::stamp_outputs(console, &stdout, &dir, sweep.target(), started);
        } else {
            console.warn(&format!(
                "sweep '{}': unknown Cargo target directory, skipping rustdoc freshness stamps",
                sweep.label
            ));
        }
    }
    let diagnostics = cargo_json::parse_cargo_diagnostics(console, &stdout);
    let stderr = String::from_utf8_lossy(&captured.stderr).into_owned();
    let suppressed_manifest_blocks =
        cargo_json::manifest_lints_by_block(&cargo_json::stderr_blocks(&stderr))
            .into_iter()
            .filter_map(|(block, diagnostic)| diagnostic.is_warning().then_some(block))
            .collect();
    let shape = if describes_briefly(console) {
        describe_sweep_briefly(sweep, false, selection, run.feature_args())
    } else {
        shape
    };
    Ok(SweepResult {
        label: sweep.label.clone(),
        resolution: run.resolution.clone(),
        shape,
        command,
        stdout,
        stderr,
        success: captured.success(),
        selection: selection.build_selection(),
        diagnostics,
        suppressed_manifest_blocks,
        listed_manifest_errors: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_clippy_phase(
    console: &ConsoleSession,
    project_root: &Path,
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    lints: &LintsConfig,
    reporter: Reporter,
    reach: &mut dyn FnMut(usize),
    // The caller's word that this run lints less than the gate's whole
    // surface, beyond what a CLI `-p` already says (`brokkr clippy`'s probe
    // shapes). Only silences the stale-allow report.
    narrowed: bool,
    serial_builds: bool,
) -> Result<(), PhaseFailure> {
    let (allow, allow_exact) = (lints.allow.as_slice(), lints.allow_exact.as_slice());
    // Inside `check` the verdict line names every suppression once, for all
    // the phases it narrows; `brokkr clippy` (and `--commands`, which asks
    // for the long form) prints them here.
    let exact_summary = (!allow_exact.is_empty()).then(|| summarize_sited(allow_exact));
    reporter.allow_notice(console, allow, exact_summary.as_deref());

    // A phase that attempts nothing says so before asking cargo anything: a
    // metadata failure must not replace a refusal already decided.
    selection.check_refusal()?;
    let info = build::project_info(console, project_root)?;
    let mut ran = run_per_build_shape(
        console,
        Phase::Clippy,
        project_root,
        reporter,
        &info,
        sweeps,
        selection,
        reach,
        serial_builds,
        |sweep, run, dir| run_one_clippy(console, project_root, sweep, run, lints, dir, reporter),
    )?;
    let active_sweep_count = ran.active_sweep_count;
    let mut results = std::mem::take(&mut ran.results);
    let owners = OwnerIndex::from_metadata_at(
        &info.workspace_root,
        project_root,
        &info.workspace_members,
        &info.member_manifests,
    );
    for r in &mut results {
        for diagnostic in &mut r.diagnostics {
            diagnostic.classify_owner(&owners);
        }
        for (block, diagnostic) in attribute_manifest_lints(r, &info, &owners) {
            if diagnostic.is_error() {
                r.listed_manifest_errors.push((block, diagnostic.clone()));
            }
            r.diagnostics.push(diagnostic);
        }
    }

    report_stale_sited_allows(
        console,
        Phase::Clippy,
        &results,
        allow_exact,
        narrowed || !selection.overrides().is_empty(),
    );

    // With `--cap-lints=warn`, a lint no longer makes cargo exit non-zero, so
    // the pass/fail decision is brokkr's own: every diagnostic is a failure,
    // whatever its (capped) level, except a dependency's warning. A failed run
    // with nothing parseable still fails.
    // Cargo's manifest lints never saw clippy's `-A` flags, so `[lints] allow`
    // reaches them here.
    let keep = |d: &Diagnostic| clippy_keeps(d, allow, allow_exact);
    ran.verdict(|failed| {
        report_diagnostic_phase(
            console,
            Phase::Clippy,
            reporter,
            &results,
            &info,
            project_root,
            &keep,
            active_sweep_count,
            failed,
        )
    })
}

/// Cargo's manifest lints from a clippy run's stderr, classified by the same
/// metadata index as compiler diagnostics. Member manifests follow the run's
/// selection; the workspace root and path dependencies remain distinct owners
/// without synthetic package ids.
fn attribute_manifest_lints(
    r: &SweepResult,
    info: &build::ProjectInfo,
    owners: &OwnerIndex,
) -> Vec<(usize, Diagnostic)> {
    let blocks = cargo_json::stderr_blocks(&r.stderr);
    cargo_json::manifest_lints_by_block(&blocks)
        .into_iter()
        .filter_map(|(block, mut diagnostic)| {
            diagnostic.classify_owner(owners);
            match &diagnostic.owner {
                Owner::Member(id) => {
                    if !r.selects(id, info) {
                        return None;
                    }
                    diagnostic.package_id = Some(id.clone());
                }
                Owner::WorkspaceRoot | Owner::NonMember(_) | Owner::Unknown => {}
            }
            Some((block, diagnostic))
        })
        .collect()
}

/// The `rustdoc` phase: `cargo doc --no-deps` per build shape, failing on any
/// diagnostic, rendered through clippy's formatter. Inert without `[rustdoc]`.
///
/// Every surviving diagnostic fails, warnings included, the same rule clippy's
/// gate applies: a rustdoc warning nobody is made to read is a doc link rotting
/// in silence, which is the defect class the phase exists for. `[lints] allow`
/// removes a lint by code, `allow_exact` by site.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_rustdoc_phase(
    console: &ConsoleSession,
    project_root: &Path,
    cfg: Option<&RustdocConfig>,
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    lints: &LintsConfig,
    reporter: Reporter,
    reach: &mut dyn FnMut(usize),
    serial_builds: bool,
) -> Result<(), PhaseFailure> {
    let Some(cfg) = cfg else {
        phase_inert(console, Phase::Rustdoc);
        return Ok(());
    };
    let (allow, allow_exact) = (lints.allow.as_slice(), lints.allow_exact.as_slice());
    // As in clippy: the decided refusal before any cargo query.
    selection.check_refusal()?;
    let info = build::project_info(console, project_root)?;
    // A doc-only sweep is a doctest carrier: it names no compile shape of its
    // own, so documenting it re-reports another sweep's diagnostics under a
    // second label - and may not dedupe, when it inherits from config what the
    // sibling passes on argv. The selection marks it not applicable.
    let mut ran = run_per_build_shape(
        console,
        Phase::Rustdoc,
        project_root,
        reporter,
        &info,
        sweeps,
        selection,
        reach,
        serial_builds,
        |sweep, run, dir| {
            let args = doc_args(sweep, run, cfg);
            run_one_diagnostic_cargo(
                console,
                Phase::Rustdoc,
                project_root,
                sweep,
                &args,
                run,
                dir,
                reporter,
            )
        },
    )?;
    let active_sweep_count = ran.active_sweep_count;
    let mut results = std::mem::take(&mut ran.results);
    // The `rustdoc::` half of the sited list is judged here, where those lints
    // can actually appear; clippy judges the rest.
    report_stale_sited_allows(
        console,
        Phase::Rustdoc,
        &results,
        allow_exact,
        !selection.overrides().is_empty(),
    );
    let owners = OwnerIndex::from_metadata_at(
        &info.workspace_root,
        project_root,
        &info.workspace_members,
        &info.member_manifests,
    );
    for result in &mut results {
        for diagnostic in &mut result.diagnostics {
            diagnostic.classify_owner(&owners);
        }
    }
    let keep = |d: &Diagnostic| {
        !d.is_dependency_warning() && !code_allowed(d, allow) && !sited_allowed(d, allow_exact)
    };
    ran.verdict(|failed| {
        report_diagnostic_phase(
            console,
            Phase::Rustdoc,
            reporter,
            &results,
            &info,
            project_root,
            &keep,
            active_sweep_count,
            failed,
        )
    })
}

/// Whether `[lints] allow` names this diagnostic's lint. Matched on the parsed
/// identity cargo reports (`rustdoc::broken_intra_doc_links`,
/// `cargo::unused_dependencies`); a lint group name matches nothing here,
/// since diagnostics carry the member lint's code. The ingestion-side allow
/// for the lints no `-A` flag can reach: rustdoc's (no `-A` without changing
/// the doc fingerprint) and cargo's own (no `-A` at all).
fn code_allowed(d: &Diagnostic, allow: &[crate::config::lints::LintName]) -> bool {
    diagnostic_lint(d).is_some_and(|code| allow.iter().any(|allow| allow.matches(code)))
}

/// A diagnostic's lint identity, parsed when cargo's event enters `Diagnostic`.
fn diagnostic_lint(d: &Diagnostic) -> Option<&crate::config::lints::LintName> {
    d.code.as_ref()
}

/// Whether an `allow_exact` entry suppresses this diagnostic.
fn sited_allowed(d: &Diagnostic, allow_exact: &[SitedAllow]) -> bool {
    allow_exact.iter().any(|s| sited_match(s, d))
}

/// The clippy phase's single diagnostic gate: dependency warnings are
/// exempt, then configured sited and cargo-manifest allows are applied. The
/// production phase and its JSON-focused parser tests both use this predicate.
fn clippy_keeps(
    diagnostic: &Diagnostic,
    allow: &[crate::config::lints::LintName],
    allow_exact: &[SitedAllow],
) -> bool {
    !diagnostic.is_dependency_warning()
        && !sited_allowed(diagnostic, allow_exact)
        && !(diagnostic_lint(diagnostic).is_some_and(crate::config::lints::is_cargo_lint)
            && code_allowed(diagnostic, allow))
}

/// Decide and report a diagnostic phase from its cargo runs: any failed run
/// or any diagnostic `keep` admits fails it. Prints the failing commands, then
/// the scoped, cross-sweep summary. `already_failed`: a run the phase could
/// not make failed it before these results were read, so a clean set prints
/// no green line.
#[allow(clippy::too_many_arguments)]
fn report_diagnostic_phase(
    console: &ConsoleSession,
    phase: Phase,
    reporter: Reporter,
    results: &[SweepResult],
    info: &build::ProjectInfo,
    project_root: &Path,
    keep: &dyn Fn(&Diagnostic) -> bool,
    active_sweep_count: usize,
    already_failed: bool,
) -> Result<(), PhaseFailure> {
    let run_failed = |r: &SweepResult| !r.success || r.diagnostics.iter().any(keep);
    // Package resolutions can have different outcomes within one sweep.
    let mut any_failed = false;
    for r in results {
        if run_failed(r) {
            any_failed = true;
            note_failed_run(console, phase, &r.label, r.resolution.as_ref());
            let line_shape = format!("{}: {}", phase_sweep_tag(phase, &r.label), r.shape);
            report_failed_command(console, &line_shape, &r.command);
        } else {
            reporter.completed_command(console, &r.command);
        }
    }
    if !any_failed {
        // The phase's one green line. Only inside `check`: `brokkr clippy`
        // closes with its own `clippy clean` verdict.
        if !already_failed {
            reporter.green_line(
                console,
                &format!(
                    "{}: ok ({}) in {}",
                    phase.as_str(),
                    output::count(active_sweep_count, "sweep"),
                    fmt_wall(phase_elapsed())
                ),
            );
        }
        return Ok(());
    }

    console.error(&format_clippy_multi(
        console,
        &format!("cargo {}", phase.cargo_verb().unwrap_or(phase.as_str())),
        results,
        Some(info),
        project_root,
        active_sweep_count,
        keep,
    ));
    Err(PhaseFailure::Findings(phase))
}

fn note_failed_run(
    console: &ConsoleSession,
    phase: Phase,
    sweep: &str,
    resolution: Option<&String>,
) {
    note_failure(
        console,
        Failure {
            phase,
            sweep: sweep.to_owned(),
            resolution: resolution.cloned(),
            test: None,
            how: FailedHow::Failed,
        },
    );
}

/// An interrupt bypasses phase rendering. Completed siblings still owe the
/// investigative runner their commands, even if their lints are lost.
fn report_completed_on_interrupt(
    console: &ConsoleSession,
    reporter: Reporter,
    outcomes: &[(usize, Option<Result<SweepResult, DevError>>)],
) {
    if outcomes
        .iter()
        .any(|(_, outcome)| matches!(outcome, None | Some(Err(DevError::Interrupted))))
    {
        for (_, outcome) in outcomes {
            if let Some(Ok(result)) = outcome {
                reporter.completed_command(console, &result.command);
            }
        }
    }
}

/// Run `run_one` once per cargo resolution of every lane the phase's selection
/// attempts - one per distinct build shape, one per package under
/// package-mode unification - calling `reach(i)` for each sweep whose run
/// returns an outcome. The dedupe, the CLI `-p` intersection and the
/// nothing-reached refusal were all decided by the selection, which every
/// phase reads. The phase runner reports its stored refusal before requesting
/// project metadata or entering this per-shape iterator.
#[allow(clippy::too_many_arguments)]
fn run_per_build_shape(
    console: &ConsoleSession,
    phase: Phase,
    project_root: &Path,
    reporter: Reporter,
    info: &build::ProjectInfo,
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    reach: &mut dyn FnMut(usize),
    serial_builds: bool,
    run_one: impl Fn(&PlannedSweep, &ResolutionRun, Option<&Path>) -> Result<SweepResult, DevError>
    + Sync,
) -> Result<PhaseRuns, DevError> {
    // Every cargo run the phase makes, in configured order: (sweep, run).
    let mut jobs: Vec<(usize, &ResolutionRun)> = Vec::new();
    // Log only inside `check`, whose run log keeps them and which announced
    // the package rules once, up front (`announce_package_rules`) - repeating
    // them per phase was noise. `brokkr clippy` keeps no run log and announces
    // nothing, so there they print. Every disposition is config plus
    // invocation, the same every run, so none of it is stdout news in `check`.
    let note = |line: &str| reporter.config_note(console, line);
    for (i, sweep) in sweeps.iter().enumerate() {
        let Some(entry) = selection.entry(LaneIdx::new(i)) else {
            continue;
        };
        // A lane keeping some packages drops the rest with a note; a lane
        // keeping none says so once, as its skip reason.
        if matches!(entry, LaneEntry::Attempt(_) | LaneEntry::Deduped(_)) {
            for dropped_note in entry.notes() {
                note(&format!(
                    "{} {}: {dropped_note} (dropped)",
                    phase.as_str(),
                    sweep.label
                ));
            }
        }
        let attempt = match entry {
            LaneEntry::Attempt(a) => a,
            // Diagnostic phases are per-build-shape while tests are per-lane:
            // two lanes compiling the same requests (a shared `[[check]]`
            // entry, or two sweeps a `-p` narrows to the same projection) are
            // linted or documented once.
            LaneEntry::Deduped(_) => {
                note(&format!(
                    "{} {}: deduped (build shape already checked)",
                    phase.as_str(),
                    sweep.label
                ));
                continue;
            }
            other => {
                if let Some(reason) = other.skip_reason() {
                    note(&format!(
                        "{} {}: skipped ({reason})",
                        phase.as_str(),
                        sweep.label
                    ));
                }
                continue;
            }
        };
        // Package mode lints one package per cargo run, for the same reason it
        // tests one per run: a batched multi-`-p` clippy resolves a graph that
        // is not any of the graphs the lane actually builds, so its lint
        // surface belongs to no real compile.
        for run in attempt.runs() {
            jobs.push((i, run));
        }
    }

    // One chain per target directory, the chains concurrent
    // (`run_grouped`): runs sharing a directory would only queue on cargo's
    // build-dir lock.
    // run_grouped canonicalizes its own keys. Keep Cargo's spelling for
    // artifact paths, even when a single chain needs no grouping.
    let keyed: Vec<(usize, PathBuf)> = jobs
        .iter()
        .enumerate()
        .map(|(j, (i, _))| {
            let dir = target_dir_key_with_env(console, project_root, &sweeps[*i], &info.target_dir);
            (j, dir)
        })
        .collect();
    let outcomes = run_grouped(console, &keyed, serial_builds, &|j| {
        let (i, run) = jobs[j];
        let _timer = runtime_budget::measure(runtime_budget::Work::Sweep, phase, &sweeps[i].label);
        let dir = keyed[j].1.as_path();
        run_one(
            &sweeps[i],
            run,
            (!dir.as_os_str().is_empty()).then_some(dir),
        )
    });
    report_completed_on_interrupt(console, reporter, &outcomes);
    let mut reached = vec![false; sweeps.len()];
    let mut ran = PhaseRuns {
        results: Vec::with_capacity(jobs.len()),
        error: None,
        active_sweep_count: 0,
    };
    // Record every completed chain before an interrupt can return early from
    // the result pass below. Other target-dir chains may already have run.
    for (j, outcome) in &outcomes {
        if outcome.is_some() {
            let sweep_index = jobs[*j].0;
            reach(sweep_index);
            reached[sweep_index] = true;
        }
    }
    ran.active_sweep_count = reached
        .into_iter()
        .filter(|was_reached| *was_reached)
        .count();
    for (j, outcome) in outcomes {
        // An empty slot means shutdown prevented invocation.
        let outcome = outcome.ok_or(DevError::Interrupted)?;
        match outcome {
            Ok(r) => ran.results.push(r),
            // A stop ends the phase at once: nothing more is reported.
            Err(DevError::Interrupted) => return Err(DevError::Interrupted),
            // A run that could not be made is the phase's failure, but not
            // a reason to lose what the other runs found: the first is
            // returned beside the results, any further one printed here.
            Err(error) => {
                let (sweep_index, run) = jobs[j];
                let label = &sweeps[sweep_index].label;
                note_failed_run(console, phase, label, run.resolution.as_ref());
                let error = diagnostic_job_error(console, phase, &sweeps[sweep_index], run, error);
                if ran.error.is_none() {
                    ran.error = Some(error);
                } else if error.rendering_policy() != crate::error::RenderingPolicy::AlreadyPrinted
                {
                    console.error(&error.to_string());
                }
            }
        }
    }
    Ok(ran)
}

/// Keep a grouped failure tied to the job that produced it, even when several
/// package resolutions share a sweep label. A silent exit keeps its code and
/// an interrupt stays an interrupt.
fn diagnostic_job_error(
    console: &ConsoleSession,
    phase: Phase,
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    error: DevError,
) -> DevError {
    if matches!(error, DevError::ExitCode(_) | DevError::Interrupted) {
        return error;
    }
    let label = phase_sweep_tag(phase, &sweep.label);
    let resolution = run.resolution.as_ref().map_or_else(
        || "combined resolution".to_owned(),
        |pkg| format!("package resolution '{pkg}'"),
    );
    if error.rendering_policy() == crate::error::RenderingPolicy::AlreadyPrinted {
        // The cause was emitted by the failing operation. Add its job context
        // here and keep the original rendering policy at the phase boundary.
        console.error(&format!("{label} ({resolution}): invocation failed"));
        error
    } else {
        DevError::Refused(format!("{label} ({resolution}): {error}"))
    }
}

/// What a per-build-shape phase's cargo runs produced: every run's result,
/// and the first run that could not be made (others already printed).
struct PhaseRuns {
    results: Vec<SweepResult>,
    error: Option<DevError>,
    /// Distinct sweeps that got at least one cargo run, independent of how
    /// many package-mode resolutions each sweep expanded into.
    active_sweep_count: usize,
}

impl PhaseRuns {
    /// The phase's verdict: a run that could not be made fails it whatever
    /// the others found. `report` reports the runs that were made, and is
    /// told whether the phase already failed - a failed phase has no green
    /// line to print, even when every run it did make was clean.
    fn verdict<E: From<DevError>>(
        self,
        report: impl FnOnce(bool) -> Result<(), E>,
    ) -> Result<(), E> {
        let reported = report(self.error.is_some());
        match self.error {
            Some(e) => Err(e.into()),
            None => reported,
        }
    }
}

/// Announce the clippy phase's suppressions in one line.
///
/// A narrowed gate must not read as a full one, so the allowed lints are named
/// on every run - but *naming the lints* is the whole requirement, and this
/// used to print one line per `allow_exact` entry. At three entries that reads
/// as a list; at seventy it is a wall that buries the rest of the run, and the
/// paths in it are already in `brokkr.toml` where they can be read at leisure.
/// So sited entries collapse to their distinct lints with a count each.
///
/// The per-entry detail that is *not* in the config - which entries matched
/// nothing - is reported separately by [`report_stale_sited_allows`], and that
/// one still prints per entry. It is the inverse: rare, actionable, and the
/// only part of this a reader has to act on.
///
/// `blanket_on_stdout` is false when the printed cargo command already shows
/// the blanket `[lints] allow` set as `-A` flags (`brokkr clippy`): the line
/// then goes to the run log only, while `allow_exact` - which never reaches the
/// command line - keeps its stdout line.
/// `lint (n files)` per distinct lint, in first-seen order - or `lint at path`
/// when a lint has just the one site, since the path is short and is the more
/// useful thing to see.
fn summarize_sited(allow_exact: &[SitedAllow]) -> String {
    let mut order: Vec<&str> = Vec::new();
    let mut sites: HashMap<&str, Vec<&str>> = HashMap::new();
    for s in allow_exact {
        let entry = sites.entry(s.lint.as_str()).or_default();
        if entry.is_empty() {
            order.push(s.lint.as_str());
        }
        entry.push(s.path.as_str());
    }
    order
        .iter()
        .map(|lint| match sites.get(lint).map(Vec::as_slice) {
            Some([one]) => format!("{lint} at {one}"),
            Some(many) => format!("{lint} ({} files)", many.len()),
            _ => (*lint).to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A sited suppression that matched nothing across every sweep is dead
/// weight: either upstream fixed the site (delete the entry) or the file
/// moved (re-site it). Say so - a notice, not a failure - so the list never
/// accretes silently. Only an unscoped run can testify: a `-p`-narrowed run
/// simply doesn't check the entry's file when it lives in another package,
/// so "suppressed nothing" there is noise, not evidence of staleness. The
/// caller folds every such narrowing into `narrowed` (a CLI `-p`, and for
/// `brokkr clippy` a probe shape smaller than the gate's).
///
/// Each phase testifies only for the entries it can produce: `rustdoc::` lints
/// never appear in clippy's stream, and every other lint is clippy's to judge
/// (rustdoc re-reports a subset of rustc lints, but clippy sees those too). So
/// clippy passes judgement on the non-`rustdoc::` entries and the rustdoc
/// phase on the `rustdoc::` ones - judged by clippy alone, a `rustdoc::`
/// entry warned "suppressed nothing" on every run. A project with no
/// `[rustdoc]` runs no rustdoc phase and so never judges those entries.
fn report_stale_sited_allows(
    console: &ConsoleSession,
    phase: Phase,
    results: &[SweepResult],
    allow_exact: &[SitedAllow],
    narrowed: bool,
) {
    if narrowed {
        return;
    }
    let judged: Vec<&SitedAllow> = allow_exact
        .iter()
        .filter(|s| phase.judges_lint(&s.lint))
        .collect();
    if judged.is_empty() {
        return;
    }
    let mut matched = vec![false; judged.len()];
    for r in results {
        for d in &r.diagnostics {
            for (i, s) in judged.iter().enumerate() {
                if sited_match(s, d) {
                    matched[i] = true;
                }
            }
        }
    }
    for (s, hit) in judged.iter().zip(&matched) {
        if !hit {
            console.warn(&format!(
                "{}: allow_exact {s} suppressed nothing (stale entry?)",
                phase.as_str()
            ));
        }
    }
}

/// Does a `[lints] allow_exact` entry suppress this diagnostic? Lint names
/// match with or without the `clippy::` qualifier (mirroring what `allow`
/// accepts); the file must equal the entry's path exactly - cargo emits
/// build-root-relative paths, which is also what the entry is written from.
fn sited_match(s: &SitedAllow, d: &Diagnostic) -> bool {
    let Some(code) = d.code.as_ref() else {
        return false;
    };
    let lint_matches = s.lint.matches(code);
    lint_matches && d.path() == Some(Path::new(s.path.as_str()))
}

/// Test helper for the JSON diagnostic gate. It applies the same predicate as
/// the production clippy phase, with no owner index or blanket allows because
/// these fixtures focus on exact path matching.
#[cfg(test)]
fn gated_diags(
    console: &ConsoleSession,
    stdout: &str,
    allow_exact: &[SitedAllow],
) -> Vec<Diagnostic> {
    let mut events = cargo_json::parse_cargo_diagnostics(console, stdout);
    events.retain(|d| clippy_keeps(d, &[], allow_exact));
    events
}

struct SweepResult {
    label: String,
    /// The package a per-package sweep ran for.
    resolution: Option<String>,
    /// The sweep's human shape ([`describe_sweep`], or
    /// [`describe_sweep_briefly`] inside a check). A green run never prints
    /// it; a failing run reports each failing sweep with its own, because
    /// the diagnostic phases report after every sweep has run and no ambient
    /// "current sweep" can say which one a failure belongs to.
    shape: String,
    /// The full `cargo clippy ...` line, kept so a failing sweep can reprint it
    /// even when the collapsed (default) log form suppressed it on the way in.
    command: String,
    stdout: String,
    stderr: String,
    success: bool,
    /// The packages this run asked cargo for. What the run covered, for
    /// deciding whether a diagnostic it did not report is news.
    selection: PackageSelection,
    /// Structured diagnostics parsed once from cargo JSON. Clippy appends its
    /// stderr-only manifest lints here after assigning their owners.
    diagnostics: Vec<Diagnostic>,
    /// Manifest warnings already handled by the structured pipeline (selected
    /// or filtered by owner). These blocks never reappear in raw stderr.
    suppressed_manifest_blocks: Vec<usize>,
    /// Denied manifest lints listed in `diagnostics`, with the stderr block
    /// each came from. Such a block is consumed only while the phase's filter
    /// keeps its diagnostic: an error an allow removed from the list is still
    /// cargo's reason for failing, so its raw block prints.
    listed_manifest_errors: Vec<(usize, Diagnostic)>,
}

impl SweepResult {
    /// The run's name among the phase's: a per-package sweep runs once per
    /// package, and its label alone would name them all. The package is the
    /// one selected, which need not own what the run reports.
    fn name(&self) -> String {
        match &self.resolution {
            Some(package) => format!("{} ({package})", self.label),
            None => self.label.clone(),
        }
    }

    /// Whether this run selected the package `id`.
    fn selects(&self, id: &str, info: &build::ProjectInfo) -> bool {
        info.workspace_members
            .get(id)
            .is_some_and(|name| info.members.selected(&self.selection).contains(name))
    }
}

/// One row of merged-across-sweep clippy output for the text formatter.
struct MergedDiag<'a> {
    diag: &'a crate::diagnostic::Diagnostic,
    sweeps: Vec<String>,
}

/// The merge identity of one listed diagnostic: code, primary site, displayed
/// macro caller and message, at the level the list renders every entry at. A diagnostic is an error in
/// this list whatever level cargo gave it (see [`clippy_parse_from_events`]),
/// so a capped lint and its uncapped twin from another sweep are one entry.
fn merge_key(d: &crate::diagnostic::Diagnostic) -> crate::diagnostic::DiagnosticKey {
    d.key_as(Level::Error)
}

/// Merge clippy diagnostics across sweeps, deduplicating by [`merge_key`].
/// `parses` is `(label, parse_result)` pairs from each sweep; sweep labels
/// are owned strings since `[[check]]` entry names are user-defined.
fn merge_clippy<'a>(parses: &'a [(String, cargo_filter::ClippyParse)]) -> Vec<MergedDiag<'a>> {
    let mut order: Vec<crate::diagnostic::DiagnosticKey> = Vec::new();
    let mut by_key: HashMap<crate::diagnostic::DiagnosticKey, MergedDiag<'a>> = HashMap::new();

    for (label, parsed) in parses {
        for d in &parsed.diagnostics {
            let key = merge_key(d);
            if let Some(existing) = by_key.get_mut(&key) {
                if !existing.sweeps.contains(label) {
                    existing.sweeps.push(label.clone());
                }
            } else {
                order.push(key.clone());
                by_key.insert(
                    key,
                    MergedDiag {
                        diag: d,
                        sweeps: vec![label.clone()],
                    },
                );
            }
        }
    }

    order
        .into_iter()
        .filter_map(|k| by_key.remove(&k))
        .collect()
}

/// Render the per-diagnostic sweep tag.
///
/// `active_sweep_count` is the number of sweeps `brokkr check`
/// actually ran for this invocation. The `[both]` shorthand is only
/// honest when the diagnostic appeared in *every* active sweep and
/// there are exactly two of them; with three+ active sweeps,
/// `[both]` would hide which two produced the hit. In that case fall
/// through to the explicit `[a+b]` form.
fn sweep_tag(sweeps: &[String], active_sweep_count: usize) -> Option<String> {
    match sweeps.len() {
        0 => None,
        1 => Some(format!("[{}]", sweeps[0])),
        2 if active_sweep_count == 2 => Some("[both]".to_string()),
        _ => Some(format!("[{}]", sweeps.join("+"))),
    }
}

/// The tag for one merged diagnostic, or `None` when it would say nothing.
///
/// A diagnostic reported by every run that selected its package is a property
/// of the code, not of a build shape, and naming the sweeps only lengthens the
/// line. The tag earns its place when some run covering the package did *not*
/// report it - a diagnostic only one feature shape produces, say - so that is
/// the only time it is printed. `package` is the diagnostic's package id; with
/// no id or no project info every run counts as covering, which tags anything
/// not reported by all of them.
fn coverage_tag(
    reported_by: &[String],
    package: Option<&str>,
    results: &[SweepResult],
    info: Option<&build::ProjectInfo>,
    active_sweep_count: usize,
) -> Option<String> {
    let covering: Vec<String> = results
        .iter()
        .filter(|r| match (package, info) {
            (Some(id), Some(info)) => r.selects(id, info),
            _ => true,
        })
        .map(SweepResult::name)
        .collect();
    let reported_everywhere = !covering.is_empty()
        && covering
            .iter()
            .all(|label| reported_by.iter().any(|s| s == label));
    if reported_everywhere {
        return None;
    }
    sweep_tag(reported_by, active_sweep_count)
}

/// Multi-sweep version of the text formatter: gathers each sweep's
/// diagnostics ([`SweepResult::diagnostics`]), merges + dedups them, orders
/// them by scope, and when `multi` tags a line with the sweeps that reported
/// it - only where some sweep covering its package did not ([`coverage_tag`]).
/// A sweep whose cargo failed with no error-level diagnostic also gets its
/// captured streams after the list ([`failed_run_streams`]).
#[allow(clippy::too_many_arguments)]
fn format_clippy_multi(
    console: &ConsoleSession,
    tool: &str,
    results: &[SweepResult],
    info: Option<&build::ProjectInfo>,
    project_root: &Path,
    active_sweep_count: usize,
    keep: &dyn Fn(&Diagnostic) -> bool,
) -> String {
    // One sweep can be several runs, each with findings of its own.
    let multi = active_sweep_count > 1 || results.len() > 1;
    // Each diagnostic's package, keyed as the merge keys it: identical
    // diagnostics from two runs come from the same source line, so the same
    // package.
    let mut package_of: HashMap<crate::diagnostic::DiagnosticKey, String> = HashMap::new();
    let parses: Vec<(String, cargo_filter::ClippyParse)> = results
        .iter()
        .map(|r| {
            let mut events = r.diagnostics.clone();
            events.retain(|d| keep(d));
            let parse = clippy_parse_from_events(&events, !r.success);
            for d in &parse.diagnostics {
                if let Some(id) = &d.package_id {
                    package_of.entry(merge_key(d)).or_insert_with(|| id.clone());
                }
            }
            (r.name(), parse)
        })
        .collect();

    // A run that failed for a reason the list cannot name gets its captured
    // streams after the list: no error-level diagnostic at all, or an error on
    // stderr the list does not carry - under `--keep-going` a build script can
    // panic in the same run that reports another crate's rustc error, and
    // hiding it until that error is fixed is the one-failure-per-run loop
    // `--keep-going` exists to break.
    let mut streams = String::new();
    for (r, (_, p)) in results.iter().zip(&parses) {
        if r.success || !(p.parse_failed || has_unlisted_stderr_error(r, keep)) {
            continue;
        }
        if multi {
            if !streams.is_empty() {
                streams.push('\n');
            }
            streams.push_str(&format!("[{}]\n", r.name()));
        }
        streams.push_str(&failed_run_streams(console, r, keep));
    }

    let merged = merge_clippy(&parses);

    if merged.is_empty() {
        if !streams.is_empty() {
            return streams;
        }
        return format!("{tool}: no issues");
    }

    let total = merged.len();
    let mut refs: Vec<&MergedDiag<'_>> = merged.iter().collect();
    // Sort so every hit of a single lint clumps together, by lint code, file,
    // line, column; `scope_order` then moves unstaged files to the front,
    // keeping this order within each group. Cached keys keep the location
    // parsing to one pass per diagnostic.
    refs.sort_by_cached_key(|m| clippy_sort_key(m.diag));
    let displayed = scope_order(console, refs, project_root, |m| {
        m.diag.path().unwrap_or_else(|| Path::new(""))
    });

    let errors = output::count(total, "error");
    let header = if active_sweep_count > 1 {
        format!("{tool}: {errors} ({active_sweep_count} sweeps)\n")
    } else {
        format!("{tool}: {errors}\n")
    };

    let mut out = header;
    for m in &displayed {
        out.push_str("  ");
        if multi
            && let Some(tag) = coverage_tag(
                &m.sweeps,
                package_of.get(&merge_key(m.diag)).map(String::as_str),
                results,
                info,
                results.len(),
            )
        {
            out.push_str(&tag);
            out.push(' ');
        }
        out.push_str(&m.diag.format_as(Level::Error));
        out.push('\n');
    }
    if !streams.is_empty() {
        out.push('\n');
        out.push_str(&streams);
    }
    out.trim_end().to_string()
}

/// The stderr blocks the diagnostic list already carries: every manifest
/// warning (including those filtered by owner or selection, which never
/// reappear as raw text) and the denied manifest lints `keep` still lists.
fn consumed_manifest_blocks(
    r: &SweepResult,
    keep: &dyn Fn(&Diagnostic) -> bool,
) -> std::collections::HashSet<usize> {
    r.suppressed_manifest_blocks
        .iter()
        .copied()
        .chain(
            r.listed_manifest_errors
                .iter()
                .filter(|(_, d)| keep(d))
                .map(|(block, _)| *block),
        )
        .collect()
}

/// Whether a failed run's stderr holds an `error` block the list does not
/// explain: anything but a consumed manifest block and cargo's own summaries of
/// a failure reported elsewhere (`rustc_text::BlockKind::FailureSummary`).
/// Text cut off a manifest lint counts too unless it is all cargo progress
/// ([`is_unexplained_tail`]): a `Caused by:` or a build script's print there
/// is evidence the list does not carry.
fn has_unlisted_stderr_error(r: &SweepResult, keep: &dyn Fn(&Diagnostic) -> bool) -> bool {
    let listed = consumed_manifest_blocks(r, keep);
    cargo_json::stderr_blocks(&r.stderr)
        .iter()
        .enumerate()
        .any(|(i, b)| {
            is_unexplained_tail(i, b)
                || (b.level == Level::Error
                    && !listed.contains(&i)
                    && rustc_text::classify_block(b) != BlockKind::FailureSummary)
        })
}

/// Whether block `index` of [`cargo_json::stderr_blocks`] is text cut off a
/// manifest lint (an `Other` block past the first) holding anything but
/// blank lines and cargo's aligned status lines (`   Compiling x`).
fn is_unexplained_tail(index: usize, block: &rustc_text::Block) -> bool {
    index > 0
        && block.level == Level::Other
        && block
            .text
            .lines()
            .any(|line| !line.trim().is_empty() && !build::is_progress_line(line))
}

/// The captured streams of a failed cargo run whose failure the diagnostic
/// list does not explain - a build script that panicked, a manifest cargo
/// refused, an error an allow filtered. Narrowed by kind, never by a line
/// budget:
///
/// - stdout is cargo's `--message-format=json` event stream, so its records
///   are dropped - they are the bulk of the stream (one `compiler-artifact`
///   record per unit, some tens of KB long; measured on a slint workspace
///   whose fontconfig build script failed: 1118 JSON lines, about 850 KB,
///   beside around 130 lines of cargo's own words). The exception is an
///   error-level `compiler-message` the phase's `keep` rejected, formatted
///   from its diagnostic: an allow filtered it from the list, and it is
///   still a reason cargo failed. Undecodable cargo lines are already in the
///   diagnostic list. Other non-JSON lines stay.
/// - stderr, when it holds an `error` block, prints its error blocks and
///   withholds the rest, with a trailer counting the warnings withheld -
///   `append_rustc_errors`'s rule, for the same reason: the same run printed a
///   slint build script's warnings by the hundred beside the one panic that
///   mattered. Every `error` block prints except those the list carries
///   (consumed manifest blocks are already handled structurally), and a build
///   script's `--- stdout` inside one loses
///   its `cargo:` directives ([`drop_build_directives`]). Any other block is
///   withheld only when it is self-contained ([`is_self_contained`]); one that
///   swallowed unindented text after its header prints whole, since that text
///   may be the failure's cause - that check comes before any other reason to
///   drop a block. Text that followed a manifest lint with no header between
///   is its own block ([`cargo_json::stderr_blocks`]) and prints unless it is
///   all cargo progress ([`is_unexplained_tail`]), so dropping the lint never
///   drops it. Not counted as withheld: manifest lints, cargo's
///   `generated N warnings` tallies and its `build failed, waiting` status.
///   With no `error` block, stderr is the evidence and prints without manifest
///   lints already handled by the structured path.
fn failed_run_streams(
    console: &ConsoleSession,
    r: &SweepResult,
    keep: &dyn Fn(&Diagnostic) -> bool,
) -> String {
    let mut out = String::new();
    let blocks = cargo_json::stderr_blocks(&r.stderr);
    if blocks.iter().any(|b| b.level == Level::Error) {
        let listed = consumed_manifest_blocks(r, keep);
        let mut withheld = 0usize;
        for (i, block) in blocks.iter().enumerate() {
            let print = if listed.contains(&i) {
                false
            } else {
                match block.level {
                    Level::Error => true,
                    Level::Warning => {
                        let contained = is_self_contained(&block.text, true);
                        if contained && rustc_text::classify_block(block) != BlockKind::CargoStatus
                        {
                            withheld += 1;
                        }
                        !contained
                    }
                    // Text cut off a manifest lint prints unless it is all
                    // cargo progress: indented is no sign of containment
                    // there.
                    Level::Other if i > 0 => is_unexplained_tail(i, block),
                    // cargo's `Compiling` progress is indented; anything else
                    // ahead of the first header is kept.
                    Level::Other => !is_self_contained(&block.text, false),
                }
            };
            if print {
                let text = if block.level == Level::Error {
                    drop_build_directives(&block.text)
                } else {
                    block.text.clone()
                };
                out.push_str(&text);
                out.push('\n');
            }
        }
        if withheld > 0 {
            out.push_str(&format!(
                "{} not shown\n",
                output::count(withheld, "warning")
            ));
        }
    } else {
        let rest = stderr_without_manifest_lints(&r.stderr);
        // Joined without a final newline; stdout lines follow on their own.
        if !rest.is_empty() {
            out.push_str(rest.trim_end_matches('\n'));
            out.push('\n');
        }
    }
    for text in cargo_json::cargo_lines(&r.stdout)
        .filter_map(|line| failed_stdout_line(console, line, keep))
    {
        out.push_str(&text);
        out.push('\n');
    }
    out
}

/// A failed build script's report with the `cargo:` directives in its
/// `--- stdout` section dropped and counted. Those lines are instructions to
/// cargo - one `cargo:rerun-if-env-changed=` per variable a `-sys` crate
/// probes, dozens before the panic that matters - not an account of the
/// failure. `cargo:warning=` and `cargo::error=` lines are messages and stay,
/// as does everything in `--- stderr` and any non-directive stdout.
fn drop_build_directives(text: &str) -> String {
    let mut out = String::new();
    let mut in_stdout = false;
    let mut dropped = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_start();
        match trimmed {
            "--- stdout" => in_stdout = true,
            "--- stderr" => in_stdout = false,
            _ => {}
        }
        let directive = trimmed
            .strip_prefix("cargo::")
            .or_else(|| trimmed.strip_prefix("cargo:"))
            .is_some_and(|rest| !rest.starts_with("warning=") && !rest.starts_with("error="));
        if in_stdout && directive {
            dropped += 1;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if dropped > 0 {
        out.push_str(&format!(
            "  ({} not shown)\n",
            output::count(dropped, "build-script directive")
        ));
    }
    out.trim_end().to_owned()
}

/// Whether a stderr block holds nothing but its own diagnostic: every line
/// (after the header, when `has_header`) blank, indented, a column-zero
/// `help:`/`note:`/`= ` continuation, or a source-excerpt line whose line
/// number reaches column zero (`150 | config = "0.15"`) - the lines rustc and
/// cargo attach to a diagnostic. Text that fails this is something
/// `rustc_text::rustc_blocks` merged into the block only because no header came
/// between.
fn is_self_contained(text: &str, has_header: bool) -> bool {
    text.lines().skip(usize::from(has_header)).all(|l| {
        let after_number = l.trim_start_matches(|c: char| c.is_ascii_digit());
        l.is_empty()
            || l.starts_with(char::is_whitespace)
            || l.starts_with("help:")
            || l.starts_with("note:")
            || l.starts_with("= ")
            || (after_number.len() < l.len() && after_number.starts_with(" |"))
    })
}

/// What one line of a failed run's stdout contributes to its report
/// ([`failed_run_streams`]): a non-JSON line itself, an error-level
/// `compiler-message` that `keep` rejected as a typed diagnostic, any other
/// cargo record nothing. A cargo JSON decode error is already in the
/// diagnostic list, by position and parser error, without the raw line.
/// Parsed rather than prefix-matched, so a tool line that merely starts with
/// `{` survives.
fn failed_stdout_line(
    console: &ConsoleSession,
    line: cargo_json::CargoLine<'_>,
    keep: &dyn Fn(&Diagnostic) -> bool,
) -> Option<String> {
    use cargo_json::CargoEvent;
    match &line.event {
        CargoEvent::OtherOutput => return Some(line.text.to_owned()),
        CargoEvent::CompilerMessage(_) => {}
        _ => return None,
    }
    // The list's own reading of the record: an event it keeps is already
    // shown, and one it parses to nothing is summary noise (`aborting due
    // to ...`).
    let diagnostic = line.into_diagnostic(console)?;
    if !is_error_level(&diagnostic) || keep(&diagnostic) {
        return None;
    }
    Some(diagnostic.format_as(Level::Error))
}

/// Whether a diagnostic is at error level. The reader maps rustc's ICE
/// spelling (`error: internal compiler error`) to [`Level::Error`] as well.
fn is_error_level(d: &Diagnostic) -> bool {
    d.is_error()
}

/// Parse cargo's `--message-format=json` stdout into a
/// [`ClippyParse`](cargo_filter::ClippyParse).
///
/// Every compiler-message JSON event, in discovery order. `parse_failed`
/// follows [`clippy_parse_from_events`]'s rule.
#[cfg(test)]
fn parse_clippy_from_json(
    console: &ConsoleSession,
    stdout: &str,
    sweep_failed: bool,
    allow_exact: &[SitedAllow],
) -> cargo_filter::ClippyParse {
    clippy_parse_from_events(&gated_diags(console, stdout, allow_exact), sweep_failed)
}

/// Collect already-filtered diagnostic events for the list, in discovery
/// order, levels as cargo gave them. `parse_failed` is set when cargo failed
/// and left no `error`-level event, so callers also print the captured
/// streams: under `--cap-lints=warn` a lint never fails cargo, so a failed run
/// with warnings alone failed for a reason no diagnostic names - a build
/// script's panic beside some crate's lints, which the old "no event at all"
/// rule hid.
///
/// The list renders every entry as an error ([`merge_key`], `format_as`),
/// whatever level cargo gave it: the one kind of warning `check` does not
/// treat as a failure - a dependency's - was dropped upstream through
/// [`Diagnostic::is_dependency_warning`], and clippy runs under `--cap-lints=warn` only
/// so a denied lint cannot abort its crate's compile.
fn clippy_parse_from_events(
    events: &[Diagnostic],
    sweep_failed: bool,
) -> cargo_filter::ClippyParse {
    let parse_failed = sweep_failed && !events.iter().any(is_error_level);
    cargo_filter::ClippyParse {
        diagnostics: events.to_vec(),
        parse_failed,
    }
}

/// Sort key for the diagnostic list: by lint code (so every hit of a rule
/// clumps together), then file, line and column for stable in-rule ordering.
/// A diagnostic with no code sorts to the end.
fn clippy_sort_key(d: &crate::diagnostic::Diagnostic) -> (String, PathBuf, u64, u64) {
    // A key that sorts after any real code.
    let lint_key = d
        .code
        .as_ref()
        .map(|code| code.as_str().to_owned())
        .unwrap_or_else(|| "\u{10FFFF}".to_owned());
    let (file, line, column) = match &d.site {
        Some(site) => (
            site.file.clone(),
            site.line.unwrap_or(0),
            site.column.unwrap_or(0),
        ),
        None => (PathBuf::new(), 0, 0),
    };
    (lint_key, file, line, column)
}

/// Cargo JSON diagnostics plus cargo's stderr-only manifest lints, classified
/// through the same owner index. Duplicate messages from the two channels are
/// collapsed by their typed identity.
pub(super) fn owned_build_diagnostics(
    console: &ConsoleSession,
    stdout: &str,
    stderr: &str,
    owners: &crate::diagnostic::OwnerIndex,
) -> Vec<crate::diagnostic::Diagnostic> {
    let mut diagnostics = cargo_json::parse_cargo_diagnostics(console, stdout);
    diagnostics.extend(
        cargo_json::manifest_lints_by_block(&cargo_json::stderr_blocks(stderr))
            .into_iter()
            .map(|(_, diagnostic)| diagnostic),
    );
    for diagnostic in &mut diagnostics {
        diagnostic.classify_owner(owners);
    }
    // Dependency warnings never print, and they go before the dedupe: the
    // key holds no owner, so a site-less dependency copy seen first would
    // otherwise displace a member's warning of the same text.
    diagnostics.retain(|diagnostic| !diagnostic.is_dependency_warning());

    // Link failures are site-less and share their `linking with ...` header,
    // so two targets' failures differ only in package, linker output and
    // hint; those join the identity to keep each one.
    let mut seen = std::collections::HashSet::new();
    diagnostics.retain(|diagnostic| {
        let link = cargo_json::is_link_failure(&diagnostic.message).then(|| {
            (
                diagnostic.package_id.clone(),
                diagnostic.detail.clone(),
                diagnostic.stale_hint.clone(),
            )
        });
        seen.insert((diagnostic.key_as(diagnostic.level), link))
    });
    diagnostics
}

/// Hold a passing build's warnings for the end of the test phase: compiler
/// ones from its JSON stream and manifest lints from its stderr, filtered by
/// owner. A build repeated with the same warnings adds nothing, since cargo
/// replays them and identical blocks merge.
pub(super) fn note_build_warnings(
    console: &ConsoleSession,
    tool: &str,
    sweep: &str,
    stdout: &str,
    stderr: &str,
    owners: &OwnerIndex,
) {
    let diagnostics = owned_build_diagnostics(console, stdout, stderr, owners);
    note_owned_warnings(console, tool, sweep, &diagnostics);
}

/// [`note_build_warnings`] for a build whose diagnostics are already read.
pub(super) fn note_owned_warnings(
    console: &ConsoleSession,
    tool: &str,
    sweep: &str,
    diagnostics: &[Diagnostic],
) {
    if let Some(warnings) = render_build_diagnostics(tool, diagnostics, true) {
        note_warning(console, &warnings, sweep);
    }
}

/// Stderr without the manifest-lint blocks `owned_build_diagnostics` already
/// represents. The rest stays verbatim for cargo errors and build-script
/// output, including text that followed a lint with no header between
/// ([`cargo_json::stderr_blocks`] cuts it off the lint).
pub(super) fn stderr_without_manifest_lints(stderr: &str) -> String {
    let blocks = cargo_json::stderr_blocks(stderr);
    let listed: std::collections::HashSet<usize> = cargo_json::manifest_lints_by_block(&blocks)
        .into_iter()
        .map(|(index, _)| index)
        .collect();
    blocks
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !listed.contains(index))
        .map(|(_, block)| block.text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render cargo diagnostics with the shared one-line formatter and typed sort
/// order. The input is an [`owned_build_diagnostics`] list, which has already
/// dropped dependency warnings, so everything in it prints.
pub(super) fn render_build_diagnostics(
    tool: &str,
    diagnostics: &[crate::diagnostic::Diagnostic],
    warnings_only: bool,
) -> Option<String> {
    let mut visible: Vec<&crate::diagnostic::Diagnostic> = diagnostics
        .iter()
        .filter(|diagnostic| !warnings_only || diagnostic.is_warning())
        .collect();
    if visible.is_empty() {
        return None;
    }
    visible.sort_by_key(|diagnostic| {
        let (path, line, column) = diagnostic.site.as_ref().map_or_else(
            || (std::path::PathBuf::new(), 0, 0),
            |site| {
                (
                    site.file.clone(),
                    site.line.unwrap_or(0),
                    site.column.unwrap_or(0),
                )
            },
        );
        let level = match diagnostic.level {
            Level::Error => 0,
            Level::Warning => 1,
            Level::Other => 2,
        };
        (
            diagnostic
                .code
                .as_ref()
                .map(|code| code.as_str().to_owned())
                .unwrap_or_else(|| "\u{10FFFF}".into()),
            path,
            line,
            column,
            level,
            diagnostic.message.clone(),
        )
    });
    let errors = visible.iter().filter(|d| d.is_error()).count();
    let warnings = visible.iter().filter(|d| d.is_warning()).count();
    let mut rendered = format!("{tool}: {errors} errors, {warnings} warnings");
    for diagnostic in &visible {
        rendered.push_str("\n  ");
        rendered.push_str(&diagnostic.format_one());
    }
    // As in the stderr-text formatter, the hints follow the list.
    for hint in visible
        .iter()
        .filter(|d| d.is_error())
        .filter_map(|d| d.stale_hint.as_deref())
    {
        rendered.push('\n');
        rendered.push_str(hint);
    }
    Some(rendered)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn plain_override_reaches_the_compiler_in_an_isolated_build() {
        let console = ConsoleSession::new();
        let root = crate::test_scratch::cargo_fixture("diagnostic_flags");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\n[package]\nname = 'probe'\nversion = '0.1.0'\nedition = '2021'\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "#[cfg(any(hooks, not(probe)))] compile_error!(\"wrong flags\");\n",
        )
        .unwrap();
        let sweep = PlannedSweep::from(crate::profile::SweepDecl {
            rustflags: vec![
                "--cfg".into(),
                "hooks".into(),
                "--check-cfg=cfg(mode, values(\"a\"))".into(),
            ],
            env: [("RUSTFLAGS".into(), "--cfg probe".into())].into(),
            ..Default::default()
        });
        let generated = sweep_cargo_env(&console, &root, &sweep).unwrap();
        assert!(
            generated
                .iter()
                .any(|(k, _)| k == "CARGO_ENCODED_RUSTFLAGS")
        );
        let (env, unset) = diagnostic_environment(&sweep, &generated);
        assert_eq!(unset, &["CARGO_ENCODED_RUSTFLAGS"]);
        assert!(!env.iter().any(|(k, _)| k == "CARGO_ENCODED_RUSTFLAGS"));
        let (captured, command) = launch_diagnostic(
            &console,
            Phase::Clippy,
            &root,
            &["check".into(), "--offline".into()],
            (&env, unset),
            "clippy probe",
            Reporter::Clippy,
            crate::front::Owner::command("test", "probe"),
        )
        .unwrap();
        assert!(command.contains("unset CARGO_ENCODED_RUSTFLAGS"));
        assert!(
            captured.success(),
            "{}",
            String::from_utf8_lossy(&captured.stderr)
        );
    }

    #[test]
    fn launch_and_exit_failures_show_the_same_prepared_environment() {
        let console = ConsoleSession::new();
        let root = crate::test_scratch::cargo_fixture("diagnostic_launch");
        // A workspace of its own: without a manifest cargo would find this
        // repository's above the scratch directory and document it.
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\n[package]\nname = 'probe'\nversion = '0.1.0'\nedition = '2021'\n",
        )
        .unwrap();
        std::fs::write(root.join("src/lib.rs"), "compile_error!(\"no\");").unwrap();
        let args = vec!["doc".to_owned(), "--offline".to_owned()];
        let env = vec![
            ("CARGO_TARGET_DIR".to_owned(), "target".to_owned()),
            ("CARGO_BUILD_BUILD_DIR".to_owned(), "build".to_owned()),
            (
                "CARGO_ENCODED_RUSTFLAGS".to_owned(),
                "--cfg=private".to_owned(),
            ),
        ];
        let shape = "rustdoc probe: combined";
        let launch = |dir: &Path| {
            launch_diagnostic(
                &console,
                Phase::Rustdoc,
                dir,
                &args,
                (&env, &[]),
                shape,
                Reporter::Check { commands: false },
                crate::front::Owner::command("test", "probe"),
            )
        };
        // Code that doesn't compile gives a regular nonzero exit. A missing cwd
        // instead fails the launch, after the command has been assembled.
        let (captured, command) = launch(&root).unwrap();
        assert!(!captured.success());
        let missing = root.join("absent");
        let (failed, lines) = console.capture_errors(|| launch(&missing));
        assert!(failed.is_err());
        assert_eq!(lines[0], shape);
        let (_, expected) = command.split_once(" # ").unwrap();
        assert!(lines[1].ends_with(expected));
        for (name, _) in env {
            assert!(lines[1].contains(&name));
        }
        assert!(!lines[1].contains("private"));
    }

    #[test]
    fn sweep_tag_formats() {
        assert_eq!(sweep_tag(&[], 1), None);
        assert_eq!(
            sweep_tag(&["consumer".into()], 2),
            Some("[consumer]".into())
        );
        // Hit in both of two active sweeps -> `[both]` is honest.
        assert_eq!(
            sweep_tag(&["all-features".into(), "consumer".into()], 2),
            Some("[both]".into())
        );
    }

    #[test]
    fn sweep_tag_avoids_both_when_more_than_two_sweeps_active() {
        // B5: `[both]` with three active sweeps would hide which two
        // actually triggered the hit. Fall through to the explicit
        // joined form so the reader sees the real pair.
        assert_eq!(
            sweep_tag(&["a".into(), "b".into()], 3),
            Some("[a+b]".into())
        );
    }

    fn run(label: &str, selected: Option<&[&str]>) -> SweepResult {
        SweepResult {
            label: label.into(),
            resolution: None,
            shape: String::new(),
            command: String::new(),
            stdout: String::new(),
            stderr: String::new(),
            success: true,
            selection: selected.map_or(PackageSelection::Bare, |s| {
                PackageSelection::Packages(s.iter().map(|p| (*p).to_owned()).collect())
            }),
            diagnostics: Vec::new(),
            suppressed_manifest_blocks: Vec::new(),
            listed_manifest_errors: Vec::new(),
        }
    }

    /// `r` with its manifest lints attributed, as the clippy phase does.
    fn attributed(mut r: SweepResult, info: &crate::build::ProjectInfo) -> SweepResult {
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            &info.workspace_root,
            &info.workspace_root,
            &info.workspace_members,
            &info.member_manifests,
        );
        r.suppressed_manifest_blocks =
            cargo_json::manifest_lints_by_block(&cargo_json::stderr_blocks(&r.stderr))
                .into_iter()
                .filter_map(|(block, diagnostic)| diagnostic.is_warning().then_some(block))
                .collect();
        for (block, diagnostic) in attribute_manifest_lints(&r, info, &owners) {
            if diagnostic.is_error() {
                r.listed_manifest_errors.push((block, diagnostic.clone()));
            }
            r.diagnostics.push(diagnostic);
        }
        r
    }

    /// A clippy run that failed in a build script, as cargo reports it: stdout
    /// is JSON records only, stderr carries a manifest lint, its tally, a
    /// build-script error, cargo's status line and a build script's own
    /// warnings. The report lists the manifest lint as a diagnostic, keeps the
    /// error block minus the build script's directives, drops every JSON
    /// record, and counts only the warnings it really withheld.
    #[test]
    fn failed_build_script_run_reports_manifest_lints_and_the_error() {
        let console = &crate::output::ConsoleSession::new();
        let info = two_member_info();
        let mut r = run("default", None);
        r.success = false;
        r.stdout = [
            r#"{"reason":"compiler-artifact","package_id":"registry+https://github.com/rust-lang/crates.io-index#regex@1.13.1","filenames":["a"]}"#,
            r#"{"reason":"build-script-executed","package_id":"registry+https://github.com/rust-lang/crates.io-index#libm@0.2.15"}"#,
            r#"{"reason":"build-finished","success":false}"#,
        ]
        .join("\n");
        r.stderr = "\
warning: unused dependency `anyhow`
  --> core/Cargo.toml:25:1
   |
25 | anyhow = { workspace = true }
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
help: consider removing the dependency on `anyhow`
warning: `core` (manifest) generated 1 warning
   Compiling fontconfig-sys v6.0.1
error: failed to run custom build command for `fontconfig-sys v6.0.1`

Caused by:
  process didn't exit successfully: `build_script_build` (exit status: 101)
  --- stdout
  cargo:rerun-if-env-changed=PKG_CONFIG
  cargo:rerun-if-env-changed=PKG_CONFIG_PATH
  cargo:warning=probing fontconfig

  --- stderr
  The system library `fontconfig` required by crate `fontconfig-sys` was not found.
warning: build failed, waiting for other jobs to finish...
warning: desktop: Exported component 'A' doesn't inherit Window
warning: desktop: Exported component 'B' doesn't inherit Window
"
        .to_owned();
        let r = attributed(r, &info);

        let root = crate::test_scratch::SCRATCH.dir("check-output", "failed_build_script_run");
        let out = format_clippy_multi(
            console,
            "cargo clippy",
            &[r],
            Some(&info),
            &root,
            1,
            &|_| true,
        );

        assert!(out.starts_with("cargo clippy: 1 error\n"), "{out}");
        assert!(
            out.contains(
                "error[cargo::unused_dependencies] core/Cargo.toml:25:1 unused dependency `anyhow`"
            ),
            "{out}"
        );
        assert!(
            out.contains("error: failed to run custom build command"),
            "{out}"
        );
        assert!(out.contains("`fontconfig` required by crate"), "{out}");
        assert!(!out.contains("\"reason\""), "{out}");
        // The listed lint is not repeated from the stream: its excerpt's
        // column-zero line number (`25 | ...`) is part of the diagnostic, not
        // foreign text that would force the block to print.
        assert!(!out.contains("consider removing"), "{out}");
        // A build script's directives go; its messages stay.
        assert!(!out.contains("rerun-if-env-changed"), "{out}");
        assert!(out.contains("cargo:warning=probing fontconfig"), "{out}");
        assert!(
            out.contains("(2 build-script directives not shown)"),
            "{out}"
        );
        // Withheld: the two build-script warnings. Not the listed manifest
        // lint, not the tally, not cargo's `build failed` status.
        assert!(out.contains("2 warnings not shown"), "{out}");
        assert!(!out.contains("Exported component"), "{out}");
    }

    /// Text that follows a listed manifest lint with no header between is not
    /// the lint's: a build script's indented line prints, and cargo's own
    /// `Compiling` line alone would not.
    #[test]
    fn text_after_a_listed_manifest_lint_is_not_dropped_with_it() {
        let console = &crate::output::ConsoleSession::new();
        let info = two_member_info();
        let mut r = run("default", None);
        r.success = false;
        r.stderr = "\
warning: unused dependency `anyhow`
  --> core/Cargo.toml:25:1
   |
25 | anyhow = { workspace = true }
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
help: consider removing the dependency on `anyhow`
   Compiling core v0.1.0
  probe: libfoo not found
error: could not compile `core`
"
        .to_owned();
        let r = attributed(r, &info);
        let root =
            crate::test_scratch::SCRATCH.dir("check-output", "text_after_a_listed_manifest_lint");
        let out = format_clippy_multi(
            console,
            "cargo clippy",
            &[r],
            Some(&info),
            &root,
            1,
            &|_| true,
        );
        assert!(out.contains("probe: libfoo not found"), "{out}");
        assert!(!out.contains("consider removing"), "{out}");

        let mut progress = run("default", None);
        progress.success = false;
        progress.stderr = "\
warning: unused dependency `anyhow`
  --> core/Cargo.toml:25:1
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
   Compiling core v0.1.0
"
        .to_owned();
        let progress = attributed(progress, &info);
        assert!(!has_unlisted_stderr_error(&progress, &|_| true));
    }

    /// Under `--keep-going` one run can carry a rustc error the list shows and
    /// a build-script panic it cannot: the panic prints too, and the listed
    /// error is not repeated. A run whose only stderr error is cargo's
    /// `could not compile` summary prints nothing beyond the list.
    #[test]
    fn a_build_script_panic_beside_a_listed_error_is_shown() {
        let console = &crate::output::ConsoleSession::new();
        let error = r#"{"reason":"compiler-message","package_id":"id-core","message":{"level":"error","code":{"code":"E0425"},"message":"cannot find value `x`","spans":[{"file_name":"core/src/a.rs","line_start":1,"column_start":1,"line_end":1,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-E0425"}}"#;
        let root = crate::test_scratch::SCRATCH.dir("check-output", "a_build_script_panic_beside");

        let mut r = run("default", None);
        r.success = false;
        r.stdout = error.to_owned();
        r.diagnostics = cargo_json::parse_cargo_diagnostics(console, &r.stdout);
        r.stderr = "\
error: failed to run custom build command for `x-sys v1.0.0`

Caused by:
  boom
error: could not compile `core` (lib) due to 1 previous error
"
        .to_owned();
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| true);
        assert!(
            out.contains("error[E0425] core/src/a.rs:1:1 cannot find value `x`"),
            "{out}"
        );
        assert!(
            out.contains("failed to run custom build command for `x-sys"),
            "{out}"
        );
        assert!(!out.contains("RENDERED-E0425"), "{out}");

        let mut r = run("default", None);
        r.success = false;
        r.stdout = error.to_owned();
        r.diagnostics = cargo_json::parse_cargo_diagnostics(console, &r.stdout);
        r.stderr = "error: could not compile `core` (lib) due to 1 previous error\n".to_owned();
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| true);
        assert!(!out.contains("could not compile"), "{out}");
    }

    #[test]
    fn a_deep_macro_diagnostic_survives_the_cargo_json_limit() {
        let console = &crate::output::ConsoleSession::new();
        let backtrace = format!("{}null{}", r#"{"expansion": "#.repeat(160), "}".repeat(160));
        let deep = format!(
            r#"{{"reason":"compiler-message","message":{{"level":"error","message":"recursion limit reached while expanding json_internal","spans":[{backtrace}]}}}}"#
        );
        let next = r#"{"reason":"compiler-message","message":{"level":"error","message":"another compiler error"}}"#;
        let mut r = run("default", None);
        r.success = false;
        r.stdout = format!("{deep}\n{next}\n");
        r.diagnostics = cargo_json::parse_cargo_diagnostics(console, &r.stdout);
        r.stderr = "error: failed to run custom build command for `x-sys v1.0.0`\n".to_owned();

        let root = crate::test_scratch::SCRATCH.dir("check-output", "deep_macro_diagnostic");
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| true);
        assert!(out.contains("malformed cargo JSON on stdout line 1: recursion limit exceeded"));
        assert!(!out.contains(&deep));
        assert!(out.contains("error another compiler error"));
        assert!(out.contains("failed to run custom build command for `x-sys"));
    }

    #[test]
    fn cargo_status_lines_are_not_warnings() {
        for status in [
            "warning: `a` (lib) generated 3 warnings",
            "warning: `a` (lib) generated 1 warning",
            "warning: `a` (lib) generated 3 warnings (1 duplicate)",
            "warning: `a` (lib test) generated 2 warnings (run `cargo clippy --fix --lib -p a --tests` to apply 2 suggestions)",
            "warning: `a` (manifest) generated 2 warnings",
            "warning: build failed, waiting for other jobs to finish...",
        ] {
            assert!(is_cargo_status(status), "{status}");
        }
        for warning in [
            "warning: unused dependency `a`",
            "warning: desktop: the build (x) generated output",
        ] {
            assert!(!is_cargo_status(warning), "{warning}");
        }

        fn is_cargo_status(line: &str) -> bool {
            crate::rustc_text::classify_line(line) == crate::rustc_text::BlockKind::CargoStatus
        }
    }

    /// An error an allow filtered from the list is still why cargo failed: the
    /// report renders its typed fields rather than cargo's rendered duplicate.
    #[test]
    fn a_filtered_error_still_explains_the_failure() {
        let console = &crate::output::ConsoleSession::new();
        let mut r = run("default", None);
        r.success = false;
        r.stdout = [
            r#"{"reason":"compiler-message","package_id":"p","message":{"level":"error","code":{"code":"E0425"},"message":"cannot find value `x`","spans":[],"children":[],"rendered":"error[E0425]: cannot find value `x` in this scope\n --> src/a.rs:1:1\n"}}"#,
            r#"{"reason":"compiler-artifact","package_id":"q","filenames":["a"]}"#,
        ]
        .join("\n");
        r.diagnostics = cargo_json::parse_cargo_diagnostics(console, &r.stdout);
        let root = crate::test_scratch::SCRATCH.dir("check-output", "a_filtered_error");
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| false);
        assert!(out.contains("error[E0425] cannot find value `x`"), "{out}");
        assert!(!out.contains("compiler-artifact"), "{out}");
    }

    /// Text a warning header swallowed only because no header followed it is
    /// printed, not withheld with the warning.
    #[test]
    fn a_warning_block_with_foreign_text_is_printed() {
        let console = &crate::output::ConsoleSession::new();
        let mut r = run("default", None);
        r.success = false;
        r.stderr = "\
warning: relaying tool output
TOOL CRASHED: out of disk
error: could not compile `a`
warning: plain one-liner
"
        .to_owned();
        let root =
            crate::test_scratch::SCRATCH.dir("check-output", "a_warning_block_with_foreign_text");
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| true);
        assert!(out.contains("TOOL CRASHED: out of disk"), "{out}");
        assert!(out.contains("error: could not compile"), "{out}");
        assert!(!out.contains("plain one-liner"), "{out}");
        assert!(out.contains("1 warning not shown"), "{out}");
    }

    /// A denied cargo lint an allow filtered is cargo's reason for failing: its
    /// error block prints. And a tally that swallowed foreign text prints
    /// whole, like any other warning block.
    #[test]
    fn a_filtered_manifest_error_and_a_swallowing_tally_both_print() {
        let console = &crate::output::ConsoleSession::new();
        let mut r = run("default", None);
        r.success = false;
        r.stderr = "\
error: unused dependency `anyhow`
  --> a/Cargo.toml:25:1
   = note: `cargo::unused_dependencies` is set to `deny` in `[lints]`
warning: `a` (manifest) generated 1 warning
TOOL CRASHED: out of disk
warning: `b` (manifest) generated 1 warning
"
        .to_owned();
        let r = attributed(r, &two_member_info());
        let root = crate::test_scratch::SCRATCH.dir("check-output", "a_filtered_manifest_error");
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| false);
        assert!(out.contains("error: unused dependency `anyhow`"), "{out}");
        assert!(out.contains("TOOL CRASHED: out of disk"), "{out}");
        // The self-contained tally is dropped, and never counted.
        assert!(!out.contains("`b` (manifest)"), "{out}");
        assert!(!out.contains("not shown"), "{out}");
    }

    /// A manifest lint is attributed by the `Cargo.toml` it names, resolved
    /// against the workspace root: a member's follows the run's selection,
    /// the root manifest's is every run's, and any other manifest - outside
    /// the tree or inside it but not a member - is a dependency's, whose
    /// warning does not fail the gate.
    #[test]
    fn manifest_lints_are_attributed_by_manifest() {
        let info = two_member_info();
        let lint = |file: &str| {
            format!(
                "warning: unused dependency `x`\n  --> {file}:1:1\n   = note: `cargo::unused_dependencies` is set to `warn` by default\n"
            )
        };
        let stderr = [
            "core/Cargo.toml",
            "./daemon/../core/Cargo.toml",
            "Cargo.toml",
            "../sibling/Cargo.toml",
            "vendor/x/Cargo.toml",
        ]
        .map(lint)
        .concat();
        let owners = |selected: Option<&[&str]>| -> Vec<(String, crate::diagnostic::Owner)> {
            let mut r = run("r", selected);
            r.stderr.clone_from(&stderr);
            let owner_index = crate::diagnostic::OwnerIndex::from_metadata_at(
                &info.workspace_root,
                &info.workspace_root,
                &info.workspace_members,
                &info.member_manifests,
            );
            attribute_manifest_lints(&r, &info, &owner_index)
                .into_iter()
                .map(|(_, e)| {
                    (
                        e.site
                            .as_ref()
                            .map_or_else(String::new, |site| site.file.display().to_string()),
                        e.owner,
                    )
                })
                .collect()
        };
        assert_eq!(
            owners(None),
            [
                (
                    "core/Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::Member("id-core".into())
                ),
                (
                    "./daemon/../core/Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::Member("id-core".into())
                ),
                (
                    "Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::WorkspaceRoot
                ),
                (
                    "../sibling/Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::NonMember(crate::diagnostic::NonMemberOwner::Path(
                        "/sibling/Cargo.toml".into(),
                    )),
                ),
                (
                    "vendor/x/Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::NonMember(crate::diagnostic::NonMemberOwner::Path(
                        "/ws/vendor/x/Cargo.toml".into(),
                    )),
                ),
            ]
        );
        // `-p daemon`: core's manifest is not this run's; the root's still is.
        let narrowed: Vec<String> = owners(Some(&["daemon"]))
            .into_iter()
            .map(|(f, _)| f)
            .collect();
        assert_eq!(
            narrowed,
            ["Cargo.toml", "../sibling/Cargo.toml", "vendor/x/Cargo.toml"]
        );

        let dependency = |file: &str| {
            let r = attributed(
                SweepResult {
                    stderr: lint(file),
                    ..run("r", None)
                },
                &info,
            );
            r.diagnostics[0].is_dependency_warning()
        };
        assert!(!dependency("core/Cargo.toml"));
        assert!(!dependency("Cargo.toml"));
        assert!(dependency("../sibling/Cargo.toml"));
        assert!(dependency("vendor/x/Cargo.toml"));
        let external = attributed(
            SweepResult {
                stderr: lint("../sibling/Cargo.toml"),
                ..run("r", None)
            },
            &info,
        );
        assert!(external.diagnostics[0].package_id.is_none());
    }

    /// Two members, both default: `core` and `daemon`.
    fn two_member_info() -> crate::build::ProjectInfo {
        crate::build::ProjectInfo {
            target_dir: std::path::PathBuf::from("target"),
            workspace_members: [
                ("id-core".to_owned(), "core".to_owned()),
                ("id-daemon".to_owned(), "daemon".to_owned()),
            ]
            .into(),
            members: crate::cargo::packages::WorkspaceMembers::named(&["core", "daemon"]),
            workspace_root: std::path::PathBuf::from("/ws"),
            member_manifests: [
                (
                    std::path::PathBuf::from("/ws/core/Cargo.toml"),
                    "id-core".to_owned(),
                ),
                (
                    std::path::PathBuf::from("/ws/daemon/Cargo.toml"),
                    "id-daemon".to_owned(),
                ),
            ]
            .into(),
        }
    }

    /// One per-package sweep whose runs fail in ways cargo reports only on
    /// stderr: each stream says which package it was for.
    #[test]
    fn the_runs_of_one_sweep_keep_their_failures_apart() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("check-output", "package_runs");
        let failed = |package: &str| SweepResult {
            resolution: Some(package.into()),
            success: false,
            stderr: format!("error: the build script of {package} panicked\n"),
            ..run("alone", Some(&[package]))
        };
        let results = [failed("core"), failed("daemon")];
        let info = two_member_info();
        let out = format_clippy_multi(
            console,
            "cargo clippy",
            &results,
            Some(&info),
            &root,
            1,
            &|_| true,
        );
        for package in ["core", "daemon"] {
            let stream = format!("[alone ({package})]\nerror: the build script of {package}");
            assert!(out.contains(&stream), "{out}");
        }
    }

    /// Shape of the reporting run: a workspace sweep plus a sweep of one
    /// package. A daemon diagnostic both report is the code's, not a shape's.
    #[test]
    fn no_tag_when_every_covering_sweep_reported_it() {
        let info = two_member_info();
        let both = ["default".to_owned(), "daemon-shape".to_owned()];
        // A sweep covers the members its operand selects, however it is spelt:
        // one that stayed silent on a daemon diagnostic is news.
        for operand in ["daemon@0.1.0", "dae*"] {
            let results = [run("default", None), run("daemon-shape", Some(&[operand]))];
            assert_eq!(
                coverage_tag(&both[..1], Some("id-daemon"), &results, Some(&info), 2),
                Some("[default]".to_owned()),
                "{operand}"
            );
        }
        let results = [run("default", None), run("daemon-shape", Some(&["daemon"]))];
        assert_eq!(
            coverage_tag(&both, Some("id-daemon"), &results, Some(&info), 2),
            None
        );
        // A core diagnostic from the workspace sweep alone: the daemon sweep
        // never selected core, so nothing covering it stayed silent.
        let default_only = ["default".to_owned()];
        assert_eq!(
            coverage_tag(&default_only, Some("id-core"), &results, Some(&info), 2),
            None
        );
    }

    /// The case the tag exists for: a shape-specific diagnostic, here one the
    /// package's own sweep found and the workspace sweep did not.
    #[test]
    fn tag_when_a_covering_sweep_did_not_report_it() {
        let info = two_member_info();
        let results = [run("default", None), run("daemon-shape", Some(&["daemon"]))];
        let shape_only = ["daemon-shape".to_owned()];
        assert_eq!(
            coverage_tag(&shape_only, Some("id-daemon"), &results, Some(&info), 2),
            Some("[daemon-shape]".into())
        );
    }

    /// Without a package id, every run counts as covering.
    #[test]
    fn unknown_package_falls_back_to_every_run() {
        let info = two_member_info();
        let results = [run("default", None), run("daemon-shape", Some(&["daemon"]))];
        let default_only = ["default".to_owned()];
        assert_eq!(
            coverage_tag(&default_only, None, &results, Some(&info), 2),
            Some("[default]".into())
        );
    }

    #[test]
    fn merge_clippy_dedups_and_combines_sweeps() {
        let console = &crate::output::ConsoleSession::new();
        let json_a = [
            json_compiler_message("warning", Some("unused_variables"), "x", "src/foo.rs", 1, 1),
            json_compiler_message(
                "warning",
                Some("needless_pass_by_value"),
                "y",
                "src/bar.rs",
                2,
                1,
            ),
        ]
        .join("\n");
        let json_b = [
            json_compiler_message("warning", Some("unused_variables"), "x", "src/foo.rs", 1, 1),
            json_compiler_message("warning", Some("too_many_lines"), "z", "src/baz.rs", 3, 1),
        ]
        .join("\n");
        let parses = vec![
            (
                "all-features".to_owned(),
                parse_clippy_from_json(console, &json_a, false, &[]),
            ),
            (
                "consumer".to_owned(),
                parse_clippy_from_json(console, &json_b, false, &[]),
            ),
        ];
        let merged = merge_clippy(&parses);
        // 3 unique diagnostics: foo (both), bar (a), baz (b).
        assert_eq!(merged.len(), 3);
        let foo = merged
            .iter()
            .find(|m| m.diag.path().unwrap().to_string_lossy().contains("foo.rs"))
            .unwrap();
        assert_eq!(foo.sweeps, vec!["all-features", "consumer"]);
        let bar = merged
            .iter()
            .find(|m| m.diag.path().unwrap().to_string_lossy().contains("bar.rs"))
            .unwrap();
        assert_eq!(bar.sweeps, vec!["all-features"]);
        let baz = merged
            .iter()
            .find(|m| m.diag.path().unwrap().to_string_lossy().contains("baz.rs"))
            .unwrap();
        assert_eq!(baz.sweeps, vec!["consumer"]);
    }

    fn json_compiler_message(
        level: &str,
        code: Option<&str>,
        message: &str,
        file: &str,
        line: u64,
        col: u64,
    ) -> String {
        let code_field = match code {
            Some(c) => format!(r#""code":{{"code":"{c}"}},"#),
            None => "\"code\":null,".to_string(),
        };
        format!(
            r#"{{"reason":"compiler-message","message":{{{code_field}"level":"{level}","message":"{message}","spans":[{{"file_name":"{file}","line_start":{line},"column_start":{col},"line_end":{line},"column_end":{col},"is_primary":true}}],"children":[],"rendered":"rendered"}}}}"#
        )
    }

    #[test]
    fn json_to_clippy_uses_code_for_every_occurrence() {
        let console = &crate::output::ConsoleSession::new();
        // Regression: in cargo's pretty-printed text, only the first
        // occurrence of each lint per crate carries a `= note: #[warn(rule)]`
        // line, so the old text scraper left subsequent warnings as bare
        // `warning`. With JSON ingestion every diagnostic carries
        // `message.code.code`, so they all keep the rule in the header.
        let mut input = json_compiler_message(
            "warning",
            Some("clippy::collapsible_if"),
            "this `if` statement can be collapsed",
            "src/compose.rs",
            219,
            9,
        );
        input.push('\n');
        input.push_str(&json_compiler_message(
            "warning",
            Some("clippy::collapsible_if"),
            "this `if` statement can be collapsed",
            "src/compose.rs",
            228,
            9,
        ));

        let parsed = parse_clippy_from_json(console, &input, false, &[]);
        assert!(!parsed.parse_failed);
        assert_eq!(parsed.diagnostics.len(), 2);
        for d in &parsed.diagnostics {
            assert!(
                d.format_as(crate::rustc_text::Level::Error)
                    .starts_with("error[clippy::collapsible_if] src/compose.rs:")
            );
        }
    }

    #[test]
    fn json_to_clippy_uses_primary_label_for_detail() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0308"},"message":"mismatched types","spans":[{"file_name":"src/foo.rs","line_start":20,"column_start":5,"line_end":20,"column_end":10,"is_primary":true,"label":"expected `i32`, found `&str`"}],"children":[],"rendered":"rendered"}}"#;
        let parsed = parse_clippy_from_json(console, input, false, &[]);
        assert_eq!(parsed.diagnostics.len(), 1);
        let d = &parsed.diagnostics[0];
        assert_eq!(
            d.format_as(crate::rustc_text::Level::Error)
                .split(' ')
                .next(),
            Some("error[E0308]")
        );
        assert_eq!(
            d.format_as(crate::rustc_text::Level::Error),
            "error[E0308] src/foo.rs:20:5 mismatched types - expected `i32`, found `&str`"
        );
    }

    #[test]
    fn json_to_clippy_falls_back_to_child_note_for_detail() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0308"},"message":"mismatched types","spans":[{"file_name":"src/lib.rs","line_start":42,"column_start":12,"line_end":42,"column_end":15,"is_primary":true,"label":"arguments to this function are incorrect"}],"children":[{"level":"note","message":"expected reference `&Vec<u8>`\n   found reference `&Vec<i32>`","spans":[]}],"rendered":"rendered"}}"#;
        let parsed = parse_clippy_from_json(console, input, false, &[]);
        assert_eq!(parsed.diagnostics.len(), 1);
        let d = &parsed.diagnostics[0];
        assert!(
            d.format_one()
                .contains("- expected reference `&Vec<u8>`, found reference `&Vec<i32>`"),
            "got: {}",
            d.format_one()
        );
    }

    #[test]
    fn json_to_clippy_no_code_falls_back_to_bare_level() {
        let console = &crate::output::ConsoleSession::new();
        // Some diagnostics lack a code (e.g. cargo-emitted notes). The
        // header degrades gracefully to a bare `error`.
        let input =
            json_compiler_message("warning", None, "something happened", "src/foo.rs", 10, 5);
        let parsed = parse_clippy_from_json(console, &input, false, &[]);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0]
                .format_as(crate::rustc_text::Level::Error)
                .split(' ')
                .next(),
            Some("error")
        );
    }

    /// Only a warning from outside the workspace is exempt. The same warning
    /// from a member, one with no package id, and a dependency's error all
    /// count - and with no member list nothing is a dependency.
    #[test]
    fn only_a_dependency_warning_is_not_an_error() {
        let console = &crate::output::ConsoleSession::new();
        let event = |level: &str, package: Option<&str>| {
            let mut json =
                json_compiler_message(level, Some("unused_imports"), "unused", "src/a.rs", 1, 1);
            if let Some(id) = package {
                json = json.replacen(
                    "{\"reason\"",
                    &format!("{{\"package_id\":\"{id}\",\"reason\""),
                    1,
                );
            }
            cargo_json::parse_cargo_diagnostics(console, &json).remove(0)
        };
        let members: HashMap<String, String> =
            [("member#a@1.0.0".to_owned(), "a".to_owned())].into();
        let dep = "path+file:///elsewhere#b@1.0.0";

        // The warning with no package id sits at `src/a.rs`, which only the
        // member's manifest directory makes the workspace's own.
        let manifests: HashMap<std::path::PathBuf, String> = [(
            std::path::PathBuf::from("/ws/Cargo.toml"),
            "member#a@1.0.0".to_owned(),
        )]
        .into();
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            Path::new("/ws"),
            Path::new("/ws"),
            &members,
            &manifests,
        );
        let is_dependency_warning = |mut diagnostic: crate::diagnostic::Diagnostic| {
            diagnostic.classify_owner(&owners);
            diagnostic.is_dependency_warning()
        };
        assert!(is_dependency_warning(event("warning", Some(dep))));
        assert!(!is_dependency_warning(event(
            "warning",
            Some("member#a@1.0.0")
        )));
        assert!(!is_dependency_warning(event("warning", None)));
        assert!(!is_dependency_warning(event("error", Some(dep))));
    }

    #[test]
    fn a_capped_lint_is_reported_as_an_error() {
        let console = &crate::output::ConsoleSession::new();
        // Under `--cap-lints=warn` a deny lint arrives at `warning` level; it is
        // an error all the same, in the flag and the header.
        let input = json_compiler_message(
            "warning",
            Some("clippy::manual_string_new"),
            "empty String is being created manually",
            "src/a.rs",
            3,
            5,
        );
        let parsed = parse_clippy_from_json(console, &input, false, &[]);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0].level,
            crate::rustc_text::Level::Warning
        );
        assert_eq!(
            parsed.diagnostics[0]
                .format_as(crate::rustc_text::Level::Error)
                .split(' ')
                .next(),
            Some("error[clippy::manual_string_new]")
        );
    }

    #[test]
    fn allow_exact_drops_matching_diagnostic_at_ingestion() {
        let console = &crate::output::ConsoleSession::new();
        // The sited allow acts after clippy has spoken: even an error-level
        // diagnostic (the `#[expect]`-sibling shape that defeats `-A`) is
        // filtered when lint and file both match. A bare lint name in config
        // matches the `clippy::`-qualified code cargo emits.
        let input = json_compiler_message(
            "error",
            Some("clippy::unused_async_trait_impl"),
            "unused `async` for async trait impl function",
            "crates/system/src/kernel.rs",
            747,
            5,
        );
        let sited =
            [SitedAllow::parse("unused_async_trait_impl@crates/system/src/kernel.rs").unwrap()];
        let parsed = parse_clippy_from_json(console, &input, false, &sited);
        assert!(parsed.diagnostics.is_empty());
        assert!(!parsed.parse_failed);
    }

    #[test]
    fn allow_exact_is_file_scoped_not_workspace_wide() {
        let console = &crate::output::ConsoleSession::new();
        // Same lint in a different file must survive - the whole point of the
        // sited form over `allow`.
        let mut input = json_compiler_message(
            "warning",
            Some("clippy::unused_async"),
            "unused `async`",
            "src/a.rs",
            1,
            1,
        );
        input.push('\n');
        input.push_str(&json_compiler_message(
            "warning",
            Some("clippy::unused_async"),
            "unused `async`",
            "src/b.rs",
            2,
            2,
        ));
        let sited = [SitedAllow::parse("clippy::unused_async@src/a.rs").unwrap()];
        let parsed = parse_clippy_from_json(console, &input, false, &sited);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0].location().as_deref(),
            Some("src/b.rs:2:2")
        );
    }

    #[test]
    fn allow_exact_does_not_touch_other_lints_in_the_file() {
        let console = &crate::output::ConsoleSession::new();
        let input = json_compiler_message(
            "warning",
            Some("clippy::needless_return"),
            "unneeded return statement",
            "src/a.rs",
            3,
            5,
        );
        let sited = [SitedAllow::parse("clippy::unused_async@src/a.rs").unwrap()];
        let parsed = parse_clippy_from_json(console, &input, false, &sited);
        assert_eq!(parsed.diagnostics.len(), 1);
    }

    #[test]
    fn json_to_clippy_sets_parse_failed_when_sweep_failed_with_no_events() {
        let console = &crate::output::ConsoleSession::new();
        // cargo crashed before producing any compiler-message events.
        let parsed = parse_clippy_from_json(console, "", true, &[]);
        assert!(parsed.parse_failed);
        assert!(parsed.diagnostics.is_empty());
    }

    #[test]
    fn json_to_clippy_no_parse_failed_when_sweep_succeeded() {
        let console = &crate::output::ConsoleSession::new();
        // Empty stdout but successful exit (clean compile). Not a parse
        // failure - just nothing to report.
        let parsed = parse_clippy_from_json(console, "", false, &[]);
        assert!(!parsed.parse_failed);
        assert!(parsed.diagnostics.is_empty());
    }

    fn diag(header: &str, location: &str) -> crate::diagnostic::Diagnostic {
        let level = if header.starts_with("error") {
            crate::rustc_text::Level::Error
        } else {
            crate::rustc_text::Level::Warning
        };
        let code = header.find('[').and_then(|start| {
            header[start + 1..]
                .find(']')
                .map(|end| header[start + 1..start + 1 + end].to_owned())
        });
        let mut diagnostic = crate::diagnostic::Diagnostic::new(level, code, "msg".into());
        let mut parts = location.rsplitn(3, ':');
        let column = parts.next().and_then(|part| part.parse().ok());
        let line = parts.next().and_then(|part| part.parse().ok());
        let file = parts.next().unwrap_or(location);
        diagnostic.site = Some(crate::diagnostic::Site {
            file: file.into(),
            line,
            column,
        });
        diagnostic
    }

    #[test]
    fn clippy_sort_key_orders_errors_before_warnings() {
        let warn = diag("warning[clippy::aaaa]", "src/a.rs:1:1");
        let err = diag("error[E0308]", "src/z.rs:99:99");
        assert!(clippy_sort_key(&err) < clippy_sort_key(&warn));
    }

    #[test]
    fn clippy_sort_key_groups_same_lint_together() {
        // Three warnings - two with the same lint code on different files,
        // one with a different code in between alphabetically. After sort,
        // the same-lint pair should be adjacent.
        let mut diags = vec![
            diag("warning[clippy::collapsible_if]", "src/b.rs:1:1"),
            diag("warning[clippy::needless_return]", "src/a.rs:1:1"),
            diag("warning[clippy::collapsible_if]", "src/a.rs:1:1"),
        ];
        diags.sort_by_cached_key(clippy_sort_key);
        assert_eq!(diags[0].code.as_deref(), Some("clippy::collapsible_if"));
        assert_eq!(diags[1].code.as_deref(), Some("clippy::collapsible_if"));
        assert_eq!(diags[2].code.as_deref(), Some("clippy::needless_return"));
        // Within the same lint, file order kicks in: a.rs before b.rs.
        assert_eq!(diags[0].location().as_deref(), Some("src/a.rs:1:1"));
        assert_eq!(diags[1].location().as_deref(), Some("src/b.rs:1:1"));
    }

    #[test]
    fn clippy_sort_key_orders_lines_numerically() {
        // Same lint, same file: line 9 before line 100 (lexical sort
        // would put 100 first - check we're parsing the integer).
        let mut diags = vec![
            diag("warning[clippy::xxx]", "src/a.rs:100:1"),
            diag("warning[clippy::xxx]", "src/a.rs:9:1"),
        ];
        diags.sort_by_cached_key(clippy_sort_key);
        assert_eq!(diags[0].location().as_deref(), Some("src/a.rs:9:1"));
        assert_eq!(diags[1].location().as_deref(), Some("src/a.rs:100:1"));
    }

    #[test]
    fn clippy_sort_key_pushes_bare_level_to_end() {
        // A bare `warning` (no code) should sort after every coded
        // warning, since there's no useful key to group it with.
        let mut diags = vec![
            diag("warning", "src/a.rs:1:1"),
            diag("warning[clippy::zzz]", "src/b.rs:1:1"),
            diag("warning[clippy::aaa]", "src/c.rs:1:1"),
        ];
        diags.sort_by_cached_key(clippy_sort_key);
        assert_eq!(diags[0].code.as_deref(), Some("clippy::aaa"));
        assert_eq!(diags[1].code.as_deref(), Some("clippy::zzz"));
        assert_eq!(diags[2].code, None);
    }
}

#[cfg(test)]
mod sited_summary_tests {
    #![allow(clippy::unwrap_used)]
    use super::summarize_sited;
    use crate::config::SitedAllow;

    fn sited(entries: &[&str]) -> Vec<SitedAllow> {
        entries
            .iter()
            .map(|s| SitedAllow::parse(s).unwrap())
            .collect()
    }

    #[test]
    fn a_lone_site_keeps_its_path() {
        // One entry: the path is short and is the useful part.
        let s = sited(&["deprecated@src/a.rs"]);
        assert_eq!(summarize_sited(&s), "deprecated at src/a.rs");
    }

    #[test]
    fn repeated_lint_collapses_to_a_count() {
        // The regression this exists for: a project with 59 sited entries for
        // one lint printed 59 lines and buried the rest of the run.
        let s = sited(&[
            "clippy::assert_is_empty@a.rs",
            "clippy::assert_is_empty@b.rs",
            "clippy::assert_is_empty@c.rs",
        ]);
        assert_eq!(summarize_sited(&s), "clippy::assert_is_empty (3 files)");
    }

    #[test]
    fn distinct_lints_are_listed_in_first_seen_order() {
        let s = sited(&[
            "deprecated@a.rs",
            "clippy::foo@b.rs",
            "deprecated@c.rs",
            "clippy::foo@d.rs",
        ]);
        assert_eq!(
            summarize_sited(&s),
            "deprecated (2 files), clippy::foo (2 files)"
        );
    }

    #[test]
    fn the_summary_is_one_line_however_many_entries() {
        let entries: Vec<String> = (0..70).map(|i| format!("deprecated@src/f{i}.rs")).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let out = summarize_sited(&sited(&refs));
        assert!(!out.contains('\n'), "got: {out}");
        assert_eq!(out, "deprecated (70 files)");
    }
}

#[cfg(test)]
mod lint_allow_argv_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::super::*;
    use super::*;

    /// The one request a sweep's own selection runs as in `phase`.
    fn only_run(
        console: &crate::output::ConsoleSession,
        sweep: &PlannedSweep,
        phase: SelectionPhase,
    ) -> ResolutionRun {
        let sel = PhaseSelection::for_check(
            console,
            phase,
            std::slice::from_ref(sweep),
            &[],
            &FeatureOracle::unavailable(),
        )
        .unwrap();
        sel.attempt(LaneIdx::new(0)).unwrap().runs()[0].clone()
    }

    /// rustc knows no `cargo` lint tool: a `cargo::` allow is applied at
    /// ingestion, never passed to clippy as `-A`.
    #[test]
    fn clippy_args_leave_cargo_lints_out_of_the_allow_flags() {
        let console = &crate::output::ConsoleSession::new();
        let allow = crate::config::LintsConfig {
            allow: ["clippy::unused_async", "cargo::unused_dependencies"]
                .map(crate::config::lints::LintName::parse)
                .to_vec(),
            allow_exact: Vec::new(),
        };
        let plain = crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default());
        let args = clippy_args(
            &plain,
            &only_run(console, &plain, SelectionPhase::Clippy),
            &allow,
        );
        assert!(args.iter().any(|a| a == "clippy::unused_async"), "{args:?}");
        assert!(!args.iter().any(|a| a.starts_with("cargo::")), "{args:?}");
    }
}
