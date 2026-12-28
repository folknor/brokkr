//! The early pass: the phases that only read, run before `brokkr check` queues
//! for the lock.
//!
//! A check can wait half an hour for the lock, and a gremlin or a textlint hit
//! would fail it in the first second after. So when the lock is taken, a
//! check runs its cheap phases once first ([`Phase::early`] says which and
//! holds the rule for what may be one). The first failure ends the command.
//! A pass earns nothing: the locked run does every phase again, since the
//! tree can change during the wait.
//!
//! # Before the lock a check reads and may reject, and never writes
//!
//! The pass runs in a process of its own ([`run_early`]), started from this
//! executable with [`WORKER_ARG`]. It takes no lock, records nothing and may
//! start only what `crate::process::early` admits. The parent
//! ([`reject_early`]) can end it whatever it is doing, and a cache it filled
//! dies with it, so the locked run can't inherit an answer from an older tree.
//!
//! The parent rejects only on a [`Finding`] that arrived whole, together with
//! the exit status that announces it. Everything else, from a crash to a scan
//! that could not finish, says nothing about the tree, so the check queues as
//! if there had been no early pass.

brokkr_policy::declare! {
    pub(crate) PREFLIGHT_POLICIES in "src/check_cmd/preflight.rs" {
        /// The whole pass, from before its process starts. It runs beside
        /// whatever holds the lock, a benchmark included, so past this it
        /// stops costing the holder and the check just queues.
        const EARLY_PASS_LIMIT: Seconds = 10;
        "Check early pass ceiling";
    }
}

use std::collections::HashSet;
use std::process::Stdio;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::check_plan::{Invocation, Narrator, PlanInputs, plan_schedule, scripts_for_claim};
use super::conventions::{report_script_stage, run_script_entry};
use super::phase_type::Early;
use super::verdict::RunReport;
use super::{
    FinishInput, LazyTree, Phase, finish_check, run_dependency_rules, run_gremlins, run_header,
    run_manifest, run_publish_cycle, run_textlint,
};
use crate::config::{
    Certifies, DependencyRule, GremlinsConfig, HeaderConfig, LintsConfig, ManifestConfig,
    ScriptCheck, Stage, TextlintRule,
};
use crate::error::{DevError, EXIT_FAILURE};
use crate::output::child::{ChildLimit, ChildOptions, Ending, Wake};
use crate::output::{self, ConsoleSession};
use crate::process::early;
use crate::process::spawn::{self, ChildPolicy};
use crate::shutdown::{ChildIsolation, SigtermGuard};

/// Selects the early pass's process in `main`. Private: the arguments after it
/// are the config fingerprint and the check's own argv.
pub(crate) const WORKER_ARG: &str = "--brokkr-early-check";

/// The worker's exit status for a finding. Any other status is no answer.
const FOUND: i32 = 86;

/// One line of the worker's stdout.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    /// This phase is about to run.
    Running(String),
    /// The gremlin repair would write this file, so what the other phases
    /// would judge is not what the locked run will.
    Repair(String),
    /// A phase tried something `crate::process::early` refuses.
    Violation(String),
    Found(Finding),
}

/// A phase that failed, and what the verdict says beside it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Finding {
    phase: String,
    /// The phase's error blocks, complete and in order.
    errors: Vec<String>,
    profile: Option<String>,
    certifies: Option<Claimed>,
    prose_only: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Claimed {
    Complete,
    Partial,
}

impl From<Certifies> for Claimed {
    fn from(certifies: Certifies) -> Self {
        match certifies {
            Certifies::Complete => Self::Complete,
            Certifies::Partial => Self::Partial,
        }
    }
}

impl From<Claimed> for Certifies {
    fn from(claimed: Claimed) -> Self {
        match claimed {
            Claimed::Complete => Self::Complete,
            Claimed::Partial => Self::Partial,
        }
    }
}

// --- The worker -----------------------------------------------------------

/// The config the early phases judge by.
pub(crate) struct EarlyInputs<'a> {
    pub(crate) plan: PlanInputs<'a>,
    pub(crate) gremlins_cfg: Option<&'a GremlinsConfig>,
    pub(crate) header_cfg: Option<&'a HeaderConfig>,
    pub(crate) textlint_rules: &'a [TextlintRule],
    pub(crate) manifest_cfg: Option<&'a ManifestConfig>,
    pub(crate) dependency_rules: &'a [DependencyRule],
    /// The locked run edits the tree before its scripts see it, so no script
    /// can be judged now.
    pub(crate) tree_edits_owed: bool,
}

/// Run the early phases in this process, which must already be restricted.
/// `Err(ExitCode(FOUND))` after a finding, `Ok` when there was none.
pub(crate) fn run_early(console: &ConsoleSession, i: &EarlyInputs<'_>) -> Result<(), DevError> {
    let result = judge(console, i);
    // Asked here, so that planning and the inventory are covered too.
    if let Some(what) = early::violation() {
        send(console, &Line::Violation(what.to_owned()))?;
        return Err(DevError::ExitCode(EXIT_FAILURE));
    }
    result
}

fn judge(console: &ConsoleSession, i: &EarlyInputs<'_>) -> Result<(), DevError> {
    let root = i.plan.project_root;
    let run = Invocation::resolve(&i.plan)?;
    let tree = LazyTree::new(root);
    // The locked run says all of this when it plans.
    let silent = Narrator::collecting();
    send(console, &Line::Running("planning".to_owned()))?;
    let schedule = plan_schedule(console, &i.plan, &run, &tree, &silent)?;
    // Without an answer from Git the schedule has every phase, also those the
    // locked run may skip on a markdown-only tree.
    if tree.get(console)?.dirt() == crate::scope::Dirt::Unknown {
        return Ok(());
    }

    let repairs = !schedule.skips(Phase::Gremlins) && !i.gremlins_cfg.is_some_and(|c| c.disable);
    if repairs {
        send(
            console,
            &Line::Running("the gremlin repair scan".to_owned()),
        )?;
    }
    if repairs
        && let Some(path) = crate::gremlins::pending_repair(tree.get(console)?, i.gremlins_cfg)?
    {
        return send(console, &Line::Repair(output::path(path).to_string()));
    }

    let scripts = if schedule.skips(Phase::ScriptCheck) {
        Vec::new()
    } else {
        scripts_for_claim(console, i.plan.script_checks, run.claim, &silent)
    };
    let writer_at = |stage| scripts.iter().any(|c| c.stage == stage && c.may_write());
    let background_writer = writer_at(Stage::Background);

    let attempt = |phase: Phase, work: &dyn Fn() -> Result<(), DevError>| {
        send(console, &Line::Running(phase.as_str().to_owned()))?;
        let (result, errors) = console.capture_errors(work);
        if early::violation().is_some() {
            return Err(DevError::ExitCode(EXIT_FAILURE));
        }
        match result {
            Err(DevError::ReportedDiagnostic(_)) if !errors.is_empty() => {
                send(
                    console,
                    &Line::Found(Finding {
                        phase: phase.as_str().to_owned(),
                        errors,
                        profile: run.profile_label.clone(),
                        certifies: run.certifies.map(Into::into),
                        prose_only: schedule.prose_only,
                    }),
                )?;
                Err(DevError::ExitCode(FOUND))
            }
            // Any other error is one of a phase that could not finish.
            other => other,
        }
    };

    for phase in Phase::ALL {
        if schedule.skips(phase) {
            continue;
        }
        match phase.early() {
            Early::Locked(_) => {}
            Early::Scan => attempt(phase, &|| match phase {
                Phase::Gremlins => run_gremlins(console, &tree, i.gremlins_cfg),
                Phase::Header => run_header(console, &tree, i.header_cfg),
                Phase::Textlint => run_textlint(console, &tree, i.textlint_rules),
                Phase::Manifest => run_manifest(console, &tree, i.manifest_cfg),
                _ => Err(unwired(phase)),
            })?,
            Early::ReadOnlyScripts => {
                if i.tree_edits_owed || background_writer {
                    continue;
                }
                for check in scripts
                    .iter()
                    .filter(|c| c.stage == Stage::PreClippy)
                    // A later entry can depend on what this one writes.
                    .take_while(|c| !c.may_write())
                {
                    attempt(phase, &|| judge_script(console, check, root))?;
                }
            }
            Early::Manifests => {
                if background_writer || writer_at(Stage::PreClippy) {
                    continue;
                }
                attempt(phase, &|| match phase {
                    Phase::DependencyRules => run_dependency_rules(
                        console,
                        root,
                        i.dependency_rules,
                        (i.plan.check_entries, i.plan.lint_sweeps),
                        false,
                        // A rule over a sweep's resolved graph makes cargo
                        // resolve, so it waits for the lock.
                        false,
                    ),
                    Phase::PublishCycle => run_publish_cycle(console, root, false),
                    _ => Err(unwired(phase)),
                })?;
            }
        }
    }
    Ok(())
}

fn unwired(phase: Phase) -> DevError {
    DevError::Internal(format!("the early pass cannot run {}", phase.as_str()))
}

/// Run one read-only entry. An entry that was cut off did not say what it
/// thinks of the tree, so it is an error and not a finding.
fn judge_script(
    console: &ConsoleSession,
    check: &ScriptCheck,
    root: &std::path::Path,
) -> Result<(), DevError> {
    let outcome = run_script_entry(console, check, root)?;
    let cut_off = outcome.timed_out.is_some()
        || outcome.signal.is_some()
        || outcome.selected_drain_failed(check.stream)
        || outcome.selected_truncated(check.stream);
    if cut_off {
        return Err(DevError::Refused(format!(
            "script-check {:?} did not finish",
            check.name
        )));
    }
    let failed = if outcome.passed {
        Vec::new()
    } else {
        vec![(check, outcome)]
    };
    report_script_stage(console, 1, &failed, "check")
}

fn send(console: &ConsoleSession, line: &Line) -> Result<(), DevError> {
    let text = serde_json::to_string(line)
        .map_err(|error| DevError::Internal(format!("early check record: {error}")))?;
    Ok(console.try_data_stdout(&text)?)
}

// --- The parent -----------------------------------------------------------

/// Whether this invocation runs the early pass: an ordinary check that would
/// have to wait. A check its own ancestor's hold, compile or script check
/// refuses anyway goes straight to that refusal.
pub(crate) fn early_pass_applies(check: &crate::cli::CheckCmd) -> bool {
    !check.audit
        && check.textlint_names.is_empty()
        && check.script_names.is_empty()
        && crate::hold::inherited_capability_hash().is_none()
        && !crate::hold::inside_admitted_compilation()
        && !crate::hold::inside_script_check()
        && crate::lockfile::live_hold().is_none()
        && crate::lockfile::contended()
}

/// Run the early pass and return its verdict as the command's result, or
/// `Ok(())` to go on to the lock. `fingerprint` identifies the config as this
/// process read it; a worker that loads another one judges nothing.
pub(crate) fn reject_early(
    console: &ConsoleSession,
    check: &crate::cli::CheckCmd,
    argv: &[String],
    fingerprint: u64,
    lints: &LintsConfig,
) -> Result<(), DevError> {
    let started = Instant::now();
    let guard = SigtermGuard::install(console);
    let answer = ask_worker(console, argv, fingerprint, &guard, started);
    if guard.leave() {
        return Err(DevError::Interrupted);
    }
    match answer {
        Ok(Answer::Found(finding)) => reject(console, check, lints, &finding, started),
        Ok(Answer::Late(phase)) => {
            console.run_msg(&format!(
                "early checks stopped after {} in {phase}; it runs again under the lock",
                output::format_duration(EARLY_PASS_LIMIT)
            ));
            Ok(())
        }
        Ok(Answer::Repair(path)) => {
            console.run_msg(&format!(
                "{path} has gremlins to rewrite, so every check waits for the lock"
            ));
            Ok(())
        }
        Ok(Answer::Violation(what)) => {
            console.warn(&format!(
                "early checks stopped, a brokkr bug: {what} is not allowed before the lock"
            ));
            Ok(())
        }
        Ok(Answer::Nothing) | Err(_) => Ok(()),
    }
}

/// What the worker's run amounts to.
#[derive(Debug)]
enum Answer {
    /// It found nothing, or could not tell.
    Nothing,
    Found(Box<Finding>),
    Repair(String),
    Violation(String),
    /// The limit passed in this phase.
    Late(String),
}

fn ask_worker(
    console: &ConsoleSession,
    argv: &[String],
    fingerprint: u64,
    guard: &SigtermGuard,
    started: Instant,
) -> Result<Answer, DevError> {
    let fingerprint = fingerprint.to_string();
    let mut args = vec![WORKER_ARG, fingerprint.as_str()];
    args.extend(argv.iter().map(String::as_str));
    let isolation = ChildIsolation::ProcessGroup(guard);
    let mut command =
        ChildPolicy::plain().command(console, "/proc/self/exe", &args, None, &[], isolation)?;
    command.stdin(Stdio::null());
    crate::shutdown::die_with_parent(&mut command);
    spawn::capture_stdio(&mut command);
    let child = spawn::spawn(console, command, None)?;

    // Its children stay in its group, which dies with it. What left the group
    // is found while the worker still links to it, just before the kill.
    let worker = crate::process::procfs_is_own_namespace()
        .then(|| crate::process::Pid::new(child.id()))
        .flatten()
        .and_then(|pid| crate::process::ProcStat::read(pid).ok())
        .map(|stat| stat.identity());
    let mut left = Vec::new();
    let mut late = false;
    let run = crate::output::child::supervise_child(
        console,
        child,
        "early checks",
        started,
        // Also bounds what the observer can't: an exit whose status the kernel
        // holds back.
        ChildLimit::Wall(EARLY_PASS_LIMIT),
        isolation,
        ChildOptions {
            cleanup_group_on_exit: true,
            ..ChildOptions::DEFAULT
        },
        |wake| {
            if wake != Wake::Tick {
                return None;
            }
            late = started.elapsed() >= EARLY_PASS_LIMIT;
            if (late || crate::shutdown::should_unwind())
                && let Some(worker) = worker
                && let Ok(census) = crate::shutdown::descendants(worker, &HashSet::new())
            {
                left = census.targets.iter().map(|d| d.identity).collect();
            }
            late.then(|| "limit".to_owned())
        },
    );
    crate::shutdown::signal_descendants(left, |_, _| {});
    late |= matches!(run.ending, Ending::Deadline(_));
    let whole = !run.output_cut && !run.stdout_truncated;
    Ok(answer(&run.stdout, &run.ending, whole, late))
}

/// Read the worker's lines. `whole` says that its stdout was read to the end.
fn answer(stdout: &[u8], ending: &Ending, whole: bool, late: bool) -> Answer {
    let mut running = "startup".to_owned();
    let mut last = Answer::Nothing;
    let mut malformed = !(stdout.is_empty() || stdout.ends_with(b"\n"));
    for line in stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice(line) {
            Ok(Line::Running(phase)) => running = phase,
            Ok(Line::Repair(path)) => last = Answer::Repair(path),
            Ok(Line::Violation(what)) => last = Answer::Violation(what),
            Ok(Line::Found(finding)) => last = Answer::Found(Box::new(finding)),
            Err(_) => malformed = true,
        }
    }
    if late {
        return Answer::Late(running);
    }
    let status = match last {
        Answer::Found(_) => FOUND,
        Answer::Violation(_) => EXIT_FAILURE,
        _ => 0,
    };
    if whole && !malformed && ending.exit_code() == Some(status) {
        last
    } else {
        Answer::Nothing
    }
}

/// Give the finding the verdict the locked run would have given it.
fn reject(
    console: &ConsoleSession,
    check: &crate::cli::CheckCmd,
    lints: &LintsConfig,
    finding: &Finding,
    started: Instant,
) -> Result<(), DevError> {
    let Ok(phase) = finding.phase.parse::<Phase>() else {
        return Ok(());
    };
    for block in &finding.errors {
        console.error(block);
    }
    console.run_msg("stopped before queueing for the lock: nothing was built or rewritten");
    let package = (!check.package.is_empty()).then(|| check.package.join(","));
    finish_check(
        console,
        FinishInput {
            outcome: &Err(DevError::ExitCode(EXIT_FAILURE)),
            stop: None,
            certifies: finding.certifies.map(Into::into),
            profile_label: &finding.profile,
            sweep_labels: &[],
            lints,
            skip_phases: &[],
            prose_only: finding.prose_only,
            package: package.as_deref(),
            failing_phase: Some(phase),
            report: RunReport::default(),
            runtime_budget_failed: false,
            json: check.json,
            elapsed: started.elapsed(),
        },
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn found() -> Vec<u8> {
        let lines = [
            Line::Running("header".into()),
            Line::Running("textlint".into()),
            Line::Found(Finding {
                phase: "textlint".into(),
                errors: vec!["textlint: 1 violation\n  a.md:1".into()],
                profile: None,
                certifies: Some(Claimed::Partial),
                prose_only: true,
            }),
        ];
        let text: String = lines
            .iter()
            .map(|line| serde_json::to_string(line).unwrap() + "\n")
            .collect();
        text.into_bytes()
    }

    #[test]
    fn a_rejection_needs_its_record_whole_and_its_own_exit_status() {
        let lines = found();
        let exited = Ending::Exited(FOUND);
        assert!(matches!(
            answer(&lines, &exited, true, false),
            Answer::Found(finding) if finding.phase == "textlint" && finding.errors.len() == 1
        ));

        let cut = &lines[..lines.len() - 5];
        let mut noisy = lines.clone();
        noisy.extend_from_slice(b"thread panicked\n");
        for (stdout, ending, whole) in [
            (&lines[..], Ending::Exited(0), true),
            (&lines[..], Ending::Exited(EXIT_FAILURE), true),
            (&lines[..], Ending::Signalled(libc::SIGKILL), true),
            (&lines[..], Ending::Exited(FOUND), false),
            (cut, Ending::Exited(FOUND), true),
            (&noisy[..], Ending::Exited(FOUND), true),
            (b"", Ending::Exited(FOUND), true),
        ] {
            assert!(
                matches!(answer(stdout, &ending, whole, false), Answer::Nothing),
                "{ending:?} {whole}"
            );
        }
    }

    #[test]
    fn past_the_limit_only_the_running_phase_counts() {
        let killed = Ending::StopMarker("limit".into());
        assert!(matches!(
            answer(&found(), &killed, true, true),
            Answer::Late(phase) if phase == "textlint"
        ));
        assert!(matches!(
            answer(b"", &killed, true, true),
            Answer::Late(phase) if phase == "startup"
        ));
    }
}
