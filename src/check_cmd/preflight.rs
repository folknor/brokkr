//! The early pass: the phases that only read, run before `brokkr check` queues
//! for the lock.
//!
//! A check can wait half an hour for the lock, and a gremlin or a textlint hit
//! would fail it in the first second after. So when the lock is taken, a
//! check runs its cheap phases once first ([`Phase::early`] says which and
//! holds the rule for what may be one). The first failure ends the command.
//! The locked run checks its own inputs before reusing a file scan.
//!
//! # Before the lock a check reads and may reject, and never writes
//!
//! The pass runs in a process of its own ([`run_early`]), started from this
//! executable with [`WORKER_ARG`]. It takes no lock, records nothing and may
//! start only what `crate::process::early` admits. The parent
//! ([`ask_early`]) can end it whatever it is doing. Only a complete answer
//! can supply scans for the locked process to verify.
//!
//! The parent takes a verdict only from one record that arrived whole and
//! last, together with the exit status that announces it. Everything else,
//! from a crash to a scan that could not finish, says nothing about the tree,
//! so the check queues as if there had been no early pass.
//!
//! # A selection can also pass here
//!
//! `check --textlint NAME` and `--script NAME` certify nothing. They answer
//! whether the named entries match the checkout as it is on disk, and holding
//! the lock would not make that answer better. So while the lock is taken a
//! selection runs in the same process under the same limits
//! ([`run_early_selection`]), and a pass is as final as a finding. It is
//! answered whole or not at all: one script that needs the lock
//! (`ScriptCheck::runs_unlocked`), or anything that can't be settled here,
//! leaves all of it to the locked run.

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
use std::path::Path;
use std::process::Stdio;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::check_plan::{Invocation, Narrator, PlanInputs, plan_schedule, scripts_for_claim};
use super::conventions::{
    ScriptReport, TextlintReport, judge_textlint, report_script_stage, run_script_entry,
    show_scripts, show_textlint,
};
use super::phase::{announce_selection, finish_selection};
use super::phase_type::Early;
use super::script_ledger::ScriptGaps;
use super::verdict::RunReport;
use super::{
    FinishInput, LazyTree, Phase, ScriptLedger, finish_check, run_dependency_rules, run_gremlins,
    run_header, run_manifest, run_publish_cycle, run_textlint,
};
use crate::clean::layout::PROJECT_STATE_DIR;
use crate::config::{
    Certifies, DependencyRule, GremlinsConfig, HeaderConfig, LintsConfig, ManifestConfig,
    ScriptCheck, Stage, TextlintRule,
};
use crate::error::{DevError, EXIT_FAILURE};
use crate::output::child::{ChildLimit, ChildOptions, Ending, Wake};
use crate::output::{self, ConsoleSession};
use crate::process::early;
use crate::process::spawn::{self, ChildPolicy};
use crate::scope::TreeSnapshot;
use crate::script_check::{Outcome, Run};
use crate::shutdown::{ChildIsolation, SigtermGuard};
use crate::tree_policy::{self, TreePolicy};

/// Selects the early pass's process in `main`. Private: the arguments after it
/// are the config fingerprint and the check's own argv.
pub(crate) const WORKER_ARG: &str = "--brokkr-early-check";

/// The worker's exit statuses. Each goes with its own record, and any other
/// status is no answer. Exit 0 is an ordinary check with nothing to report.
const FOUND: i32 = 86;
/// A selection that passed.
const PASSED: i32 = 87;
/// The answer has to come from the locked run.
const DEFERRED: i32 = 88;
/// File scans for the locked run to verify.
const SCANNED: i32 = 89;

/// One line of the worker's stdout.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    /// This phase is about to run.
    Running(String),
    /// Why nothing can be judged before the lock: a clause for the operator.
    Defer(String),
    /// A phase tried something `crate::process::early` refuses.
    Violation(String),
    Found(Finding),
    Scans(super::Scans),
    /// A selection, judged to the end.
    Selected(SelectionReport),
}

/// Both halves of a selection. One that names no entry of a kind has that
/// half empty, with a count of zero.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectionReport {
    textlint: TextlintReport,
    scripts: ScriptReport,
}

impl SelectionReport {
    /// Whether this is an answer about that many entries. Each half is printed
    /// by its count, so one that names nothing can't have a finding.
    fn covers(&self, rules: usize, scripts: usize) -> bool {
        self.textlint.rules == rules
            && self.scripts.total == scripts
            && (rules > 0 || self.textlint.findings.is_empty())
            && self.scripts.failures.len() <= scripts
    }

    fn status(&self) -> i32 {
        if self.textlint.findings.is_empty() && self.scripts.failures.is_empty() {
            PASSED
        } else {
            FOUND
        }
    }
}

/// The entries a selection names, resolved.
type Selected = (Vec<TextlintRule>, Vec<ScriptCheck>);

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
    /// Where the locked run edits the tree before its scripts see it, no
    /// script can be judged now.
    pub(crate) tree_policy: &'a TreePolicy,
}

/// Run the early phases in this process, which must already be restricted.
/// Exit with the status for the one record sent, or zero for no answer.
pub(crate) fn run_early(console: &ConsoleSession, i: &EarlyInputs<'_>) -> Result<(), DevError> {
    let scans = std::cell::RefCell::default();
    let result = judge(console, i, &scans);
    // Asked here, so that planning and the inventory are covered too.
    refuse_violation(console)?;
    result?;
    // No answer is preferable to a partial one (e.g. a non-UTF-8 path).
    let scans = scans.into_inner();
    if !scans.is_empty()
        && let Ok(text) = serde_json::to_string(&Line::Scans(scans))
    {
        console.try_data_stdout(&text)?;
        return Err(DevError::ExitCode(SCANNED));
    }
    Ok(())
}

fn refuse_violation(console: &ConsoleSession) -> Result<(), DevError> {
    let Some(what) = early::violation() else {
        return Ok(());
    };
    send(console, &Line::Violation(what.to_owned()))?;
    Err(DevError::ExitCode(EXIT_FAILURE))
}

/// Judge the entries a selection names, in this process, which must already be
/// restricted. Always ends in one of the exit statuses above.
pub(crate) fn run_early_selection(
    console: &ConsoleSession,
    root: &Path,
    policy: &TreePolicy,
    selected: &Selected,
) -> Result<(), DevError> {
    let judged = judge_selection(console, root, policy, selected);
    refuse_violation(console)?;
    match judged {
        Ok(report) => {
            let status = report.status();
            send(console, &Line::Selected(report))?;
            Err(DevError::ExitCode(status))
        }
        Err(error @ (DevError::Interrupted | DevError::ExitCode(_))) => Err(error),
        Err(error) => {
            let text = error.to_string();
            let why = text.lines().next().unwrap_or_default();
            Err(defer(
                console,
                format!("the early run could not finish ({why})"),
            ))
        }
    }
}

fn judge_selection(
    console: &ConsoleSession,
    root: &Path,
    policy: &TreePolicy,
    (rules, checks): &Selected,
) -> Result<SelectionReport, DevError> {
    // Asked before anything runs, since one of them leaves nothing to report.
    if let Some(check) = checks.iter().find(|check| !check.runs_unlocked()) {
        let what = if check.may_write() {
            "can write files"
        } else {
            "needs the lock"
        };
        let why = format!("script-check {:?} {what}", check.name);
        return Err(defer(console, why));
    }
    if !checks.is_empty() {
        require_unedited(console, root, policy)?;
    }
    let tree = settled_tree(console, root)?;
    let mut report = SelectionReport::default();
    if !rules.is_empty() {
        send(console, &Line::Running(Phase::Textlint.as_str().to_owned()))?;
        let judged = judge_textlint(console, &tree, rules)?;
        if let Some(error) = judged.incomplete {
            return Err(error);
        }
        report.textlint = judged.report;
    }
    if !checks.is_empty() {
        tree.observe_all()?;
        crate::scope::check_script_inputs(root)?;
        require_unedited(console, root, policy)?;
        let ledger = ScriptLedger::default();
        for check in checks {
            send(
                console,
                &Line::Running(format!("script-check {:?}", check.name)),
            )?;
            let outcome = judge_script(console, check, root, &ledger)?;
            report.scripts.add(check, &outcome);
        }
        report.scripts.fallback = ledger.take_gaps().fallback_line();
        require_unedited(console, root, policy)?;
    }
    require_settled(console, &tree)?;
    Ok(report)
}

/// Defer when the locked run would edit the tree before a script sees it. A
/// pin or a Cargo config can appear while the script runs, so a script's
/// verdict needs this on both sides of it.
fn require_unedited(
    console: &ConsoleSession,
    root: &Path,
    policy: &TreePolicy,
) -> Result<(), DevError> {
    match policy.owed_edit(root) {
        Some(why) => Err(defer(console, why)),
        None => Ok(()),
    }
}

/// Leave the answer to the locked run and say why. The error ends the worker.
fn defer(console: &ConsoleSession, why: String) -> DevError {
    // `refuse_violation` reports that one instead, and only one answer counts.
    if early::violation().is_some() {
        return DevError::ExitCode(EXIT_FAILURE);
    }
    match send(console, &Line::Defer(why)) {
        Ok(()) => DevError::ExitCode(DEFERRED),
        Err(error) => error,
    }
}

/// The checkout's files, unless an edit of brokkr's own stands in it. The
/// locked run sees through its own edits, and this process sees none of them.
fn settled_tree(console: &ConsoleSession, root: &Path) -> Result<TreeSnapshot, DevError> {
    // Before the inventory, which can't show an ignored file moved aside.
    if let Some(why) = tree_policy::edit_in(root, &[]) {
        return Err(defer(console, why));
    }
    TreeSnapshot::load(console, root)
}

/// Every verdict asks this last. The scan ran beside other commands, so it
/// counts only if it read the project's own files and they held still.
///
/// It is no proof that the locked run would agree.
/// `reference/check-internals.md` names what it can't see.
fn require_settled(console: &ConsoleSession, tree: &TreeSnapshot) -> Result<(), DevError> {
    if let Some(why) = unsettled(console, tree)? {
        return Err(defer(console, why));
    }
    Ok(())
}

fn unsettled(console: &ConsoleSession, tree: &TreeSnapshot) -> Result<Option<String>, DevError> {
    use crate::cargo_config_strip::transaction::BASES;

    // Edits first and changes second: an edit undone between the two shows up
    // as a change.
    if let Some(why) = tree_policy::edit_in(tree.root(), tree.files()) {
        return Ok(Some(why));
    }
    // A locked run can mend an interrupted repair of these before it scans.
    // Which ones depends on its policy, so either defers. The textlint scan
    // itself refuses any other file such a repair left half written.
    for base in BASES {
        let config = Path::new(".cargo").join(base);
        if tree.owes_recovery(&config)? {
            return Ok(Some(format!(
                "{} has an interrupted gremlin repair",
                output::path(&config)
            )));
        }
    }
    // A locked run writes here, so what a rule sees there would differ.
    if let Some(state) = tree
        .files()
        .iter()
        .find(|rel| rel.starts_with(PROJECT_STATE_DIR))
    {
        return Ok(Some(format!(
            "Git lists brokkr's own state ({})",
            output::path(state)
        )));
    }
    tree.change(console)
}

fn judge(
    console: &ConsoleSession,
    i: &EarlyInputs<'_>,
    scans: &std::cell::RefCell<super::Scans>,
) -> Result<(), DevError> {
    let root = i.plan.project_root;
    let run = Invocation::resolve(&i.plan)?;
    // Before the first inventory, which can't show an ignored file moved aside.
    if let Some(why) = tree_policy::edit_in(root, &[]) {
        return Err(defer(console, why));
    }
    let tree = LazyTree::collecting(root, scans);
    // The locked run says all of this when it plans.
    let silent = Narrator::collecting();
    send(console, &Line::Running("planning".to_owned()))?;
    let schedule = plan_schedule(console, &i.plan, &run, &tree, &silent)?;
    // Without an answer from Git the schedule has every phase, also those the
    // locked run may skip on a markdown-only tree.
    if tree.get(console)?.dirt() == crate::scope::Dirt::Unknown {
        return Ok(());
    }

    if !schedule.skips(Phase::Gremlins) && !i.gremlins_cfg.is_some_and(|c| c.disable) {
        require_repaired(console, tree.get(console)?, i.gremlins_cfg)?;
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
                if phase == Phase::ScriptCheck {
                    require_unedited(console, root, i.tree_policy)?;
                }
                require_settled(console, tree.get(console)?)?;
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
                if background_writer {
                    continue;
                }
                for check in early_scripts(console, i, &scripts, &tree)? {
                    attempt(phase, &|| {
                        // The locked run records it again if this passes.
                        let ledger = ScriptLedger::default();
                        let outcome = judge_script(console, check, root, &ledger)?;
                        let failed = if outcome.passed {
                            Vec::new()
                        } else {
                            vec![(check, outcome)]
                        };
                        report_script_stage(console, 1, &failed, "check")
                    })?;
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
                        i.plan.test_cfg,
                        false,
                        // Planning a sweep makes cargo resolve, so it waits
                        // for the lock.
                        None,
                    ),
                    Phase::PublishCycle => run_publish_cycle(console, root, false),
                    _ => Err(unwired(phase)),
                })?;
            }
        }
    }
    Ok(())
}

/// The pre-clippy entries an ordinary check can judge now, in order. None
/// where the locked run would edit the tree before they see it.
fn early_scripts<'s>(
    console: &ConsoleSession,
    i: &EarlyInputs<'_>,
    scripts: &'s [ScriptCheck],
    tree: &LazyTree<'_>,
) -> Result<Vec<&'s ScriptCheck>, DevError> {
    let early: Vec<&ScriptCheck> = scripts
        .iter()
        .filter(|c| c.stage == Stage::PreClippy)
        // A later entry can depend on what this one writes. One that only
        // needs the lock promises later ones nothing.
        .take_while(|c| !c.may_write())
        .filter(|c| c.runs_unlocked())
        .collect();
    if early.is_empty() {
        return Ok(early);
    }
    tree.get(console)?.observe_all()?;
    if i.tree_policy.owed_edit(i.plan.project_root).is_some() {
        return Ok(Vec::new());
    }
    Ok(early)
}

/// Defer when the locked run would rewrite a file first: what the phases would
/// judge now is not what it will.
fn require_repaired(
    console: &ConsoleSession,
    tree: &TreeSnapshot,
    config: Option<&GremlinsConfig>,
) -> Result<(), DevError> {
    send(
        console,
        &Line::Running("the gremlin repair scan".to_owned()),
    )?;
    let Some(path) = crate::gremlins::pending_repair(tree, config)? else {
        return Ok(());
    };
    let why = format!("{} has gremlins to rewrite", output::path(path));
    Err(defer(console, why))
}

fn unwired(phase: Phase) -> DevError {
    DevError::Internal(format!("the early pass cannot run {}", phase.as_str()))
}

/// Run one read-only entry. An entry that was cut off did not say what it
/// thinks of the tree, so it is an error and not a finding. The same goes for
/// one the kernel let brokkr put under no restriction.
fn judge_script(
    console: &ConsoleSession,
    check: &ScriptCheck,
    root: &Path,
    ledger: &ScriptLedger,
) -> Result<Outcome, DevError> {
    let run = match run_script_entry(console, check, root)? {
        Run::Refused(_) => {
            return Err(DevError::Refused(format!(
                "script-check {:?} could not run here",
                check.name
            )));
        }
        run => run,
    };
    let outcome = ledger
        .observe(console, check, run)
        .ok_or_else(|| DevError::Internal("a judged script check has an outcome".into()))?;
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
    Ok(outcome)
}

fn send(console: &ConsoleSession, line: &Line) -> Result<(), DevError> {
    let text = serde_json::to_string(line)
        .map_err(|error| DevError::Internal(format!("early check record: {error}")))?;
    Ok(console.try_data_stdout(&text)?)
}

// --- The parent -----------------------------------------------------------

/// What the command does after the early pass.
#[derive(Debug)]
pub(crate) enum Next {
    /// Take the lock and run.
    Lock,
    Verify(super::Scans),
    /// The early pass answered it.
    Done,
}

/// Whether this invocation runs the early pass: an ordinary check or a
/// selection that would have to wait. One its own ancestor's hold,
/// compile or script check refuses anyway goes straight to that refusal.
pub(crate) fn early_pass_applies(check: &crate::cli::CheckCmd) -> bool {
    !check.audit
        && !check.graph
        && crate::hold::inherited_capability_hash().is_none()
        && !crate::hold::inside_admitted_compilation()
        && !crate::hold::inside_script_check()
        && !crate::hold::inside_lock_run()
        && crate::lockfile::live_hold().is_none()
        && crate::lockfile::contended(crate::cli::CommandId::Check)
}

/// Run the early pass. `Err` is its verdict as the command's result, and
/// [`Next::Done`] a selection that passed. `selected` is what the flags name,
/// `None` for an ordinary check. `fingerprint` identifies the config
/// as this process read it; a worker that loads another one judges nothing.
pub(crate) fn ask_early(
    console: &ConsoleSession,
    check: &crate::cli::CheckCmd,
    selected: Option<&Selected>,
    argv: &[String],
    fingerprint: &str,
    lints: &LintsConfig,
) -> Result<Next, DevError> {
    let started = Instant::now();
    let asked = selected.map_or(Asked::Check, |(rules, checks)| Asked::Selection {
        rules: rules.len(),
        scripts: checks.len(),
    });
    let guard = SigtermGuard::install(console);
    let _timer = crate::recording::span("preflight");
    let answer = ask_worker(console, argv, fingerprint, &guard, started, asked);
    if guard.leave() {
        return Err(DevError::Interrupted);
    }
    match answer {
        Ok(Answer::Found(finding)) => {
            reject(console, check, lints, &finding, started)?;
        }
        Ok(Answer::Scans(scans)) => return Ok(Next::Verify(scans)),
        Ok(Answer::Selected(report)) => {
            show_selection(console, &report, started)?;
            return Ok(Next::Done);
        }
        Ok(Answer::Late(phase)) => console.run_msg(&format!(
            "early checks stopped after {} in {phase}; it runs again under the lock",
            output::format_duration(EARLY_PASS_LIMIT)
        )),
        Ok(Answer::Defer(why)) => {
            let what = match asked {
                Asked::Check => "every check",
                Asked::Selection { .. } => "the selection",
            };
            console.run_msg(&format!("{why}, so {what} waits for the lock"));
        }
        Ok(Answer::Violation(what)) => console.warn(&format!(
            "early checks stopped, a brokkr bug: {what} is not allowed before the lock"
        )),
        // Nothing to report is what an ordinary check mostly gets.
        Ok(Answer::Nothing) | Err(_) => {
            if asked != Asked::Check {
                console
                    .run_msg("the early run gave no answer, so the selection waits for the lock");
            }
        }
    }
    Ok(Next::Lock)
}

/// Print a selection the worker judged, as the locked run would have.
fn show_selection(
    console: &ConsoleSession,
    report: &SelectionReport,
    started: Instant,
) -> Result<(), DevError> {
    announce_selection(console);
    console.run_msg("judged without waiting for the lock: no run log, no check-history row");
    let mut failed = Vec::new();
    if report.textlint.rules > 0 {
        failed.extend(show_textlint(console, &report.textlint, None).err());
    }
    if report.scripts.total > 0 {
        failed.extend(show_scripts(console, &report.scripts).err());
    }
    // An entry that could not run left the whole selection to the locked run.
    finish_selection(console, &failed, &ScriptGaps::default(), started.elapsed())
}

/// What the worker was asked. A check must never pass on a selection's answer,
/// nor a selection on an answer about fewer entries than it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asked {
    Check,
    Selection { rules: usize, scripts: usize },
}

/// What the worker's run amounts to.
#[derive(Debug)]
enum Answer {
    /// It found nothing, or could not tell.
    Nothing,
    Found(Box<Finding>),
    Scans(super::Scans),
    Selected(SelectionReport),
    Defer(String),
    Violation(String),
    /// The limit passed in this phase.
    Late(String),
}

fn ask_worker(
    console: &ConsoleSession,
    argv: &[String],
    fingerprint: &str,
    guard: &SigtermGuard,
    started: Instant,
    asked: Asked,
) -> Result<Answer, DevError> {
    let mut args = vec![WORKER_ARG, fingerprint];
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
    Ok(answer(&run.stdout, &run.ending, whole, late, asked))
}

/// Read the worker's lines. `whole` says that its stdout was read to the end.
/// Progress comes first, then at most one answer of the kind asked for.
fn answer(stdout: &[u8], ending: &Ending, whole: bool, late: bool, asked: Asked) -> Answer {
    let mut running = "startup".to_owned();
    let mut last = Answer::Nothing;
    let mut malformed = !(stdout.is_empty() || stdout.ends_with(b"\n"));
    for line in stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        // No worker writes on after its answer.
        malformed |= !matches!(last, Answer::Nothing);
        match (serde_json::from_slice(line), asked) {
            (Ok(Line::Running(phase)), _) => running = phase,
            (Ok(Line::Defer(why)), _) => last = Answer::Defer(why),
            (Ok(Line::Violation(what)), _) => last = Answer::Violation(what),
            (Ok(Line::Scans(scans)), Asked::Check) => last = Answer::Scans(scans),
            (Ok(Line::Found(finding)), Asked::Check) => last = Answer::Found(Box::new(finding)),
            (Ok(Line::Selected(report)), Asked::Selection { rules, scripts })
                if report.covers(rules, scripts) =>
            {
                last = Answer::Selected(report);
            }
            _ => malformed = true,
        }
    }
    if late {
        return Answer::Late(running);
    }
    let status = match &last {
        Answer::Found(_) => FOUND,
        Answer::Scans(_) => SCANNED,
        Answer::Selected(report) => report.status(),
        Answer::Defer(_) => DEFERRED,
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
            what: "check",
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
            answer(&lines, &exited, true, false, Asked::Check),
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
            let answer = answer(stdout, &ending, whole, false, Asked::Check);
            assert!(matches!(answer, Answer::Nothing), "{ending:?} {whole}");
        }
    }

    #[test]
    fn a_selection_is_answered_only_by_its_one_last_record_and_status() {
        const ASKED: Asked = Asked::Selection {
            rules: 1,
            scripts: 0,
        };
        let line = |line: Line| serde_json::to_string(&line).unwrap() + "\n";
        let record = |findings: &[&str]| {
            let textlint = TextlintReport {
                warnings: Vec::new(),
                findings: findings.iter().map(|&f| f.to_owned()).collect(),
                rules: 1,
                files: 2,
            };
            line(Line::Selected(SelectionReport {
                textlint,
                ..SelectionReport::default()
            }))
        };
        let read = |stdout: &str, status, whole, asked| {
            let ending = Ending::Exited(status);
            answer(stdout.as_bytes(), &ending, whole, false, asked)
        };
        let (clean, dirty) = (record(&[]), record(&["a.txt:1: [r] m"]));
        let running = line(Line::Running("textlint".into()));
        for (stdout, status, answered) in [
            (format!("{running}{clean}"), PASSED, true),
            (dirty.clone(), FOUND, true),
            (clean.clone(), 0, false),
            (clean.clone(), FOUND, false),
            (dirty.clone(), PASSED, false),
            (String::new(), PASSED, false),
            (format!("{dirty}{clean}"), PASSED, false),
            (format!("{clean}{running}"), PASSED, false),
            (
                line(Line::Defer("busy".into())) + clean.as_str(),
                PASSED,
                false,
            ),
        ] {
            let answer = read(&stdout, status, true, ASKED);
            assert_eq!(
                matches!(answer, Answer::Selected(_)),
                answered,
                "{stdout} {status}"
            );
        }
        let cut = read(&clean, PASSED, false, ASKED);
        assert!(matches!(cut, Answer::Nothing));

        // Nor does an answer that leaves out half of what was asked.
        let both = Asked::Selection {
            rules: 1,
            scripts: 1,
        };
        let half = read(&clean, PASSED, true, both);
        assert!(matches!(half, Answer::Nothing));
        let mut whole = SelectionReport::default();
        whole.textlint.rules = 1;
        whole.scripts.total = 1;
        whole.scripts.failures.push("gate: failed".into());
        let whole = line(Line::Selected(whole));
        for (status, answered) in [(FOUND, true), (PASSED, false)] {
            let answer = read(&whole, status, true, both);
            assert_eq!(matches!(answer, Answer::Selected(_)), answered);
        }

        let mut stray = SelectionReport::default();
        stray.scripts.total = 1;
        stray.textlint.findings.push("a.txt:1: [r] m".into());
        let scripts_only = Asked::Selection {
            rules: 0,
            scripts: 1,
        };
        let stray = read(&line(Line::Selected(stray)), FOUND, true, scripts_only);
        assert!(matches!(stray, Answer::Nothing));

        // A gate must never pass on a selection's answer.
        let gate = read(&clean, PASSED, true, Asked::Check);
        assert!(matches!(gate, Answer::Nothing));
        let finding = String::from_utf8(found()).unwrap();
        let crossed = read(&finding, FOUND, true, ASKED);
        assert!(matches!(crossed, Answer::Nothing));
    }

    #[test]
    fn early_scans_need_a_complete_ordinary_answer() {
        let wire = serde_json::to_string(&Line::Scans(Default::default())).unwrap() + "\n";
        let read = |text: &str, code, whole, asked| {
            answer(text.as_bytes(), &Ending::Exited(code), whole, false, asked)
        };
        assert!(matches!(
            read(&wire, SCANNED, true, Asked::Check),
            Answer::Scans(_)
        ));
        for answer in [
            read(&wire, 0, true, Asked::Check),
            read(&wire, SCANNED, false, Asked::Check),
            read(&wire.repeat(2), SCANNED, true, Asked::Check),
            read(
                &wire,
                SCANNED,
                true,
                Asked::Selection {
                    rules: 1,
                    scripts: 0,
                },
            ),
        ] {
            assert!(matches!(answer, Answer::Nothing));
        }
    }

    #[test]
    fn past_the_limit_only_the_running_phase_counts() {
        let killed = Ending::StopMarker("limit".into());
        assert!(matches!(
            answer(&found(), &killed, true, true, Asked::Check),
            Answer::Late(phase) if phase == "textlint"
        ));
        assert!(matches!(
            answer(b"", &killed, true, true, Asked::Check),
            Answer::Late(phase) if phase == "startup"
        ));
    }
}
