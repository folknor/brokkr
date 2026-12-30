//! A check run's final verdict, stop precedence and test timings, and the
//! one schema-versioned `--json` summary trailer (`CheckSummary`).

use crate::output::ConsoleSession;
brokkr_policy::declare! {
    pub(crate) CHECK_VERDICT_POLICIES in "src/check_cmd/verdict.rs" {
        const LIMIT: Count(usize) = 6;
        "Partial check result preview count";
    }
}

use super::failures::{Failure, digest};
use super::report::{take_failed_tests, take_failures};
use super::script_ledger::{Fallback, NotRun, ScriptGaps};
use super::{
    AccountingBlocks, ContinuationReport, DoctestAccounting, ExecutionAccounting, Phase,
    PolicyCoverage, SummaryScope, TerminationCause, TerminationSummary, WATCHDOG_EXIT_CODE,
    WatchdogDeadline, fmt_wall, render_continuation,
};
#[cfg(test)]
use super::{DoctestObserved, PhaseFailure};
use crate::config::{Certifies, SitedAllow};
use crate::error::{DevError, EXIT_FAILURE};
use crate::output;

/// A successful partial certification must still fail a shell gate.
const PARTIAL_CHECK_EXIT_CODE: i32 = 10;

/// Everything that ran passed, and a script check could not run (or could not
/// count towards a certificate) in this environment. Not a pass, and told
/// apart from a failure so that nobody goes looking for one in the tree.
pub(super) const INCOMPLETE_CHECK_EXIT_CODE: i32 = 11;

/// What a run reports beyond its verdict, for the `--json` trailer.
///
/// The phases record evidence through the operations below and the verdict
/// finalizes it, so the precedence rules live here once: the first
/// termination recorded wins over a later one (the test phase's decisive stop
/// over the coverage audit's account), a stop sampled at the verdict boundary
/// outranks both, and the continuation survives only a failure the runtime
/// budget did not decide.
#[derive(Default)]
pub(super) struct RunReport {
    runtime_budget_failed: bool,
    /// Files the gremlin repair rewrote before the run judged the tree.
    repaired_files: usize,
    /// How the run stopped, when something stopped it.
    termination: Option<TerminationSummary>,
    /// Under a complete claim: the policy, execution-accounting and doctest
    /// blocks, present even when the run failed.
    accounting: Option<AccountingBlocks>,
    /// What the run left unresolved. Built from the plan and journal of ANY
    /// run that has an inventory; reported when the run failed.
    continuation: Option<ContinuationReport>,
    /// The script checks this environment kept from an ordinary run.
    scripts: ScriptGaps,
    failures: Vec<Failure>,
}

impl RunReport {
    pub(super) fn record_scripts(&mut self, gaps: ScriptGaps) {
        self.scripts = gaps;
    }

    pub(super) fn note_repaired(&mut self, files: usize) {
        self.repaired_files = files;
    }

    /// Say at the end of a run that it rewrote files. The list printed at the
    /// start has scrolled away, and staged content still has what the working
    /// tree no longer does.
    pub(super) fn disclose_repairs(&self, console: &ConsoleSession) {
        if self.repaired_files > 0 {
            console.warn(&format!(
                "gremlins: rewrote {} in the working tree; the Git index is unchanged",
                output::count(self.repaired_files, "file")
            ));
        }
    }

    /// Record a termination unless an earlier one is already recorded.
    pub(super) fn note_termination(&mut self, termination: Option<TerminationSummary>) {
        if self.termination.is_none() {
            self.termination = termination;
        }
    }

    pub(super) fn record_accounting(&mut self, blocks: AccountingBlocks) {
        self.accounting = Some(blocks);
    }

    pub(super) fn record_continuation(&mut self, continuation: Option<ContinuationReport>) {
        self.continuation = continuation;
    }

    /// Apply the verdict boundary: a sampled stop replaces the recorded
    /// termination, and a run that did not fail, or that the runtime budget
    /// failed, has nothing to continue.
    fn finalize(
        &mut self,
        stop: Option<RunStop>,
        failing_phase: Option<Phase>,
        failed: bool,
        runtime_budget_failed: bool,
    ) {
        match stop {
            Some(RunStop::Watchdog(_)) => {
                self.termination = Some(TerminationSummary {
                    kind: TerminationCause::PhaseDeadline,
                    scope: failing_phase.map_or(SummaryScope::Run, SummaryScope::Phase),
                });
            }
            Some(RunStop::Interrupt) => {
                self.termination = Some(TerminationSummary {
                    kind: TerminationCause::Interrupt,
                    scope: SummaryScope::Run,
                });
            }
            None => {}
        }
        if !failed || runtime_budget_failed {
            self.continuation = None;
        }
        self.runtime_budget_failed = runtime_budget_failed;
    }
}

/// How the RUN was stopped, when something stopped it - decided from the
/// stop flags, independently of what the phases returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunStop {
    /// A time ceiling fired: exit 124.
    Watchdog(WatchdogDeadline),
    /// A cooperative interrupt (`brokkr kill`, Ctrl-C): exit 130.
    Interrupt,
}

/// The stop that decides the verdict. Independent of the phase result on
/// purpose: a watchdog can fire, or an interrupt arrive, after the last test
/// finished and the audit accepted the journal, and every phase after it then
/// spawns nothing that could fail - so the outcome reaching the verdict is
/// `Ok(())`. Branching on that outcome signed off a stopped run as `complete`
/// with exit 0.
pub(super) fn run_stop(
    outcome: &Result<(), DevError>,
    watchdog: Option<WatchdogDeadline>,
    shutdown: bool,
) -> Option<RunStop> {
    if let Some(deadline) = watchdog {
        Some(RunStop::Watchdog(deadline))
    } else if shutdown || matches!(outcome, Err(DevError::Interrupted)) {
        Some(RunStop::Interrupt)
    } else {
        None
    }
}

/// Use the phase the watchdog observed even if the run advanced during unwind.
fn reported_failure_phase(stop: Option<RunStop>, phase: Option<Phase>) -> Option<Phase> {
    match stop {
        Some(RunStop::Watchdog(deadline)) => deadline.phase,
        _ => phase,
    }
}

/// Why a check invocation failed after applying stop precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureKind {
    Error,
    Deadline,
    Interrupt,
}

/// The human, JSON and exit-code forms of one completed check invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Passed {
        prose_only: bool,
    },
    Complete,
    Partial {
        narrowed: Vec<String>,
    },
    /// No failure, and script checks left open (`super::script_ledger`).
    Incomplete,
    Failed(FailureKind),
}

impl Verdict {
    fn decide(
        certifies: Option<Certifies>,
        failure: Option<FailureKind>,
        scripts: &ScriptGaps,
        skip_phases: &[String],
        prose_only: bool,
        package: Option<&str>,
    ) -> Self {
        if let Some(failure) = failure {
            return Self::Failed(failure);
        }
        if scripts.leave_incomplete(certifies == Some(Certifies::Complete)) {
            return Self::Incomplete;
        }
        match certifies {
            None => Self::Passed { prose_only },
            Some(Certifies::Complete) => Self::Complete,
            Some(Certifies::Partial) => {
                let mut narrowed = Vec::new();
                if !skip_phases.is_empty() {
                    narrowed.push(format!("skipped phases: {}", skip_phases.join(", ")));
                }
                if let Some(package) = package {
                    narrowed.push(format!("scoped to -p {package}"));
                }
                Self::Partial { narrowed }
            }
        }
    }

    fn word(&self) -> &'static str {
        match self {
            Self::Passed { .. } => "passed",
            Self::Complete => "complete",
            Self::Partial { .. } => "partial",
            Self::Incomplete => "incomplete",
            Self::Failed(FailureKind::Error) => "failed",
            Self::Failed(FailureKind::Deadline) => "stopped by its time ceiling",
            Self::Failed(FailureKind::Interrupt) => "interrupted",
        }
    }

    fn json_word(&self) -> &'static str {
        match self {
            Self::Failed(_) => "failed",
            other => other.word(),
        }
    }

    fn partial_suffix(&self) -> String {
        let Self::Partial { narrowed } = self else {
            return String::new();
        };
        if narrowed.is_empty() {
            String::new()
        } else {
            format!(" ({})", narrowed.join("; "))
        }
    }

    fn exit(&self) -> Result<(), DevError> {
        match self {
            Self::Passed { .. } | Self::Complete => Ok(()),
            Self::Partial { .. } => Err(DevError::ExitCode(PARTIAL_CHECK_EXIT_CODE)),
            Self::Incomplete => Err(DevError::ExitCode(INCOMPLETE_CHECK_EXIT_CODE)),
            Self::Failed(FailureKind::Error) => Err(DevError::ExitCode(EXIT_FAILURE)),
            Self::Failed(FailureKind::Deadline) => Err(DevError::ExitCode(WATCHDOG_EXIT_CODE)),
            Self::Failed(FailureKind::Interrupt) => Err(DevError::Interrupted),
        }
    }
}

pub(super) struct FinishInput<'a> {
    /// What the verdict line names: `check`, or `tests` for the tests alone.
    pub(super) what: &'static str,
    pub(super) outcome: &'a Result<(), DevError>,
    pub(super) stop: Option<RunStop>,
    pub(super) certifies: Option<Certifies>,
    pub(super) profile_label: &'a Option<String>,
    pub(super) sweep_labels: &'a [&'a str],
    pub(super) lints: &'a crate::config::LintsConfig,
    pub(super) skip_phases: &'a [String],
    pub(super) prose_only: bool,
    pub(super) package: Option<&'a str>,
    pub(super) failing_phase: Option<Phase>,
    pub(super) report: RunReport,
    /// The runtime budget failed a run its phases passed.
    pub(super) runtime_budget_failed: bool,
    pub(super) json: bool,
    pub(super) elapsed: std::time::Duration,
}

/// Print the summary line, emit the `--json` trailer, and return the enum's
/// exit contract. All run facts arrive together so the human and JSON forms
/// cannot select different outcomes.
#[allow(clippy::too_many_lines)]
pub(super) fn finish_check(
    console: &ConsoleSession,
    input: FinishInput<'_>,
) -> Result<(), DevError> {
    let FinishInput {
        what,
        outcome,
        stop,
        certifies,
        profile_label,
        sweep_labels,
        lints,
        skip_phases,
        prose_only,
        package,
        failing_phase,
        mut report,
        runtime_budget_failed,
        json,
        elapsed,
    } = input;

    // A stop sampled at the verdict boundary outranks the lane-level account.
    let failing_phase = reported_failure_phase(stop, failing_phase);
    let context = verdict_context(profile_label, sweep_labels.len(), lints);
    // A stopped run is a failed run whatever its phases returned (see
    // [`run_stop`]): the stop takes the failure path even from `Ok(())`.
    let stopped_ok = DevError::Interrupted;
    let failure = match (outcome, stop) {
        (Ok(()), None) => None,
        (Ok(()), Some(_)) => Some(&stopped_ok),
        (Err(error), _) => Some(error),
    };
    report.finalize(
        stop,
        failing_phase,
        failure.is_some(),
        runtime_budget_failed,
    );
    let failure_kind = failure.map(|_| match stop {
        Some(RunStop::Watchdog(_)) => FailureKind::Deadline,
        Some(RunStop::Interrupt) => FailureKind::Interrupt,
        None => FailureKind::Error,
    });
    let verdict = Verdict::decide(
        certifies,
        failure_kind,
        &report.scripts,
        skip_phases,
        prose_only,
        package,
    );
    report.disclose_repairs(console);
    if verdict != Verdict::Incomplete
        && let Some(line) = report.scripts.fallback_line()
    {
        console.run_msg(&line);
    }

    match (&verdict, failure) {
        (Verdict::Passed { prose_only }, None) => {
            let scope = if *prose_only {
                " (markdown only - build phases skipped)"
            } else {
                ""
            };
            console.result_msg(&format!(
                "{what} {}{scope} in {}{context}",
                verdict.word(),
                fmt_wall(elapsed)
            ));
            if json {
                emit_json_summary(
                    console,
                    &verdict,
                    certifies,
                    profile_label,
                    sweep_labels,
                    package,
                    None,
                    *prose_only,
                    report,
                    elapsed,
                );
            }
            verdict.exit()
        }
        (Verdict::Complete, None) => {
            console.result_msg(&format!(
                "{what} {} in {}{context}",
                verdict.word(),
                fmt_wall(elapsed)
            ));
            if json {
                emit_json_summary(
                    console,
                    &verdict,
                    certifies,
                    profile_label,
                    sweep_labels,
                    package,
                    None,
                    false,
                    report,
                    elapsed,
                );
            }
            verdict.exit()
        }
        (Verdict::Partial { .. }, None) => {
            console.result_msg(&format!(
                "{what} {} in {}{}{context}",
                verdict.word(),
                fmt_wall(elapsed),
                verdict.partial_suffix()
            ));
            if json {
                emit_json_summary(
                    console,
                    &verdict,
                    certifies,
                    profile_label,
                    sweep_labels,
                    package,
                    None,
                    false,
                    report,
                    elapsed,
                );
            }
            verdict.exit()
        }
        (Verdict::Incomplete, None) => {
            let scope = if prose_only {
                " (markdown only - build phases skipped)"
            } else {
                ""
            };
            console.error(&format!(
                "{what} {}{scope} in {}{context}",
                verdict.word(),
                fmt_wall(elapsed)
            ));
            let complete_claim = certifies == Some(Certifies::Complete);
            console.error(&report.scripts.explain(complete_claim).join("\n"));
            if json {
                emit_json_summary(
                    console,
                    &verdict,
                    certifies,
                    profile_label,
                    sweep_labels,
                    package,
                    None,
                    prose_only,
                    report,
                    elapsed,
                );
            }
            verdict.exit()
        }
        (Verdict::Failed(kind), Some(error)) => {
            // Show pending evidence before the verdict and the JSON trailer.
            let stopped = *kind == FailureKind::Deadline;
            let interrupted = *kind == FailureKind::Interrupt;
            if !stopped && !interrupted && error.has_pending_diagnostic() {
                console.error(&error.to_string());
            }
            console.error(&format!(
                "{what} {} in {}{context}",
                verdict.word(),
                fmt_wall(elapsed)
            ));
            if let Some(continuation) = &report.continuation {
                console.error(&render_continuation(continuation).join("\n"));
            }
            // Late, because a reader who keeps only the end of a long output
            // must still find the cause.
            for failed in take_failed_tests(console) {
                console.error_on_screen(&failed.text());
            }
            // That output can be longer than what a reader keeps, so the names
            // come once more after all of it.
            report.failures = take_failures(console);
            let digest = digest(
                &report.failures,
                *kind,
                failing_phase,
                report.runtime_budget_failed,
            );
            console.error(&digest.join("\n"));
            if json {
                emit_json_summary(
                    console,
                    &verdict,
                    certifies,
                    profile_label,
                    sweep_labels,
                    package,
                    failing_phase,
                    prose_only,
                    report,
                    elapsed,
                );
            }
            verdict.exit()
        }
        _ => unreachable!("a failed verdict has a cause and a green verdict does not"),
    }
}

/// The verdict line's parenthesised context: the profile, how many sweeps
/// ran, and a bounded preview of the lint suppressions in force.
///
/// The suppressions are summarized here, once, rather than on each phase's line:
/// they narrow clippy (`-A`), rustdoc (dropped at ingestion) and every
/// compiling phase (test, coverage enumeration, member-check, through
/// rustflags) alike, so a clause on any one phase's line would let the others
/// read as unsuppressed - and this is the one line every run prints, green or
/// red. `allow_exact` lists only the lint names: file-scoped in the diagnostic
/// phases, but the compiling phases have no per-file mechanism, so there it
/// applies build-wide - a fixed fact that lives in `docs/commands/check.md`,
/// not on the line. `cargo::` lints never reach a build, so they are marked
/// `(sited)`.
///
/// Empty when there is nothing to say (no profile, one sweep, no allows).
pub(super) fn verdict_context(
    profile: &Option<String>,
    sweeps: usize,
    lints: &crate::config::LintsConfig,
) -> String {
    let allow_exact: &[SitedAllow] = &lints.allow_exact;
    let allow: Vec<&str> = lints
        .allow
        .iter()
        .map(crate::config::lints::LintName::as_str)
        .collect();
    let mut parts: Vec<String> = Vec::new();
    let mut run = Vec::new();
    if let Some(p) = profile {
        run.push(format!("profile {p}"));
    }
    if sweeps > 1 || (profile.is_some() && sweeps > 0) {
        run.push(output::count(sweeps, "sweep"));
    }
    if !run.is_empty() {
        parts.push(run.join(", "));
    }
    if !allow.is_empty() {
        parts.push(format!("lints allowed: {}", summarize_lint_names(&allow)));
    }
    if !allow_exact.is_empty() {
        // Only rustc's own lints reach a build (`test_phase_allow_flags`), so
        // only they widen there - each group gets its own scope.
        let mut widened: Vec<&str> = Vec::new();
        let mut sited: Vec<&str> = Vec::new();
        for s in allow_exact {
            let group = if crate::config::lints::reaches_test_build(&s.lint) {
                &mut widened
            } else {
                &mut sited
            };
            if !group.contains(&s.lint.as_str()) {
                group.push(s.lint.as_str());
            }
        }
        let mut groups: Vec<String> = Vec::new();
        if !widened.is_empty() {
            // Where each is sited is constant: `brokkr man check` (the
            // `allow_exact` scope), not worth repeating on every verdict.
            groups.push(summarize_lint_names(&widened));
        }
        if !sited.is_empty() {
            groups.push(format!("{} (sited)", summarize_lint_names(&sited)));
        }
        parts.push(format!("allow_exact: {}", groups.join(", ")));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join("; "))
    }
}

fn summarize_lint_names(names: &[&str]) -> String {
    let shown = names
        .iter()
        .take(LIMIT)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    let omitted = names.len().saturating_sub(LIMIT);
    if omitted == 0 {
        shown
    } else {
        format!("{shown} (+{})", output::count(omitted, "additional lint"))
    }
}

#[cfg(test)]
mod verdict_context_tests {
    use super::summarize_lint_names;

    #[test]
    fn lint_context_caps_names_and_reports_the_omitted_count() {
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        assert_eq!(
            summarize_lint_names(&names),
            "a, b, c, d, e, f (+2 additional lints)"
        );
    }
}

/// The version of the `--json` summary. 2 split the old `coverage` object
/// into `policy_coverage` (what the profile selects) and
/// `execution_accounting` (what ran, execution by execution), added
/// `termination` and `doctests`, and dropped `coverage` - a semantic change,
/// since the old `run` count meant "a reached lane listed it".
const SUMMARY_SCHEMA: u32 = 2;

impl serde::Serialize for Certifies {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
        })
    }
}

/// The `--json` summary object: one line, last on stdout. Versioned and
/// additive within a version: fields are only ever added, consumers must
/// tolerate unknown ones, and a bump is reserved for renames or semantic
/// changes. `certifies` mirrors the resolved profile's claim (`null` for
/// unclaimed profiles); `verdict` is
/// `passed`/`complete`/`partial`/`incomplete`/`failed`, paired with exit codes
/// 0/0/10/11/1 - except a cooperatively interrupted run,
/// which reports `failed` and exits 130, and a run its time ceiling stopped,
/// which reports `failed` and exits 124.
#[derive(serde::Serialize)]
struct CheckSummary<'a> {
    schema: u32,
    certifies: Option<Certifies>,
    verdict: &'a str,
    profile: Option<&'a str>,
    sweeps: Vec<&'a str>,
    /// The CLI `-p` scope, when one narrowed the run - a consumer must be
    /// able to see that a green covered specific packages, not the
    /// workspace. A multi-package run joins the names with commas.
    package: Option<&'a str>,
    failed_phase: Option<Phase>,
    /// `"prose_only"` when the markdown-only shortcut skipped the build
    /// phases, `null` on a full run. Without it a shortened run's `passed`
    /// was indistinguishable from a full one to a machine reader, which is
    /// the one reader that never sees the human verdict line's
    /// "(markdown only - build phases skipped)".
    scope: Option<&'a str>,
    /// How the run stopped, when something stopped it: a time ceiling, an
    /// interrupt, a per-test timeout, the fail-fast after a failing lane.
    termination: Option<TerminationSummary>,
    /// Complete profiles only: whether every pair the profile could run is
    /// selected or justified. Present on a failed run too.
    policy_coverage: Option<PolicyCoverage>,
    /// Complete profiles only: every expected execution's outcome, counted.
    execution_accounting: Option<ExecutionAccounting>,
    /// Complete profiles only: what the doctest streams said. No inventory,
    /// so no accounting.
    doctests: Option<DoctestAccounting>,
    /// Failed runs that have an inventory, certifying or not: what the run
    /// left unresolved (every candidate's full execution identity, outcome
    /// and detail) and whether the inventory is whole. Diagnostic: it
    /// certifies nothing, and says so. `null` on a run that passed, one that left
    /// nothing unresolved, and one that failed before `prepare`.
    diagnostic_continuation: Option<ContinuationReport>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    runtime_budget_failed: bool,
    /// How many files the run rewrote before it judged the tree.
    repaired_files: usize,
    /// Script checks the kernel let brokkr put under no restriction, on every
    /// verdict.
    scripts_not_run: Vec<NotRun>,
    /// Script checks that ran under the fallback restriction.
    scripts_under_fallback: Vec<Fallback>,
    elapsed_ms: u64,
    /// What failed, by name. Last, so that a reader who keeps only the end of
    /// a long line keeps this.
    failures: Vec<Failure>,
}

#[allow(clippy::too_many_arguments)]
fn check_summary<'a>(
    verdict: &Verdict,
    certifies: Option<Certifies>,
    profile: Option<&'a str>,
    sweeps: &[&'a str],
    package: Option<&'a str>,
    failed_phase: Option<Phase>,
    prose_only: bool,
    report: RunReport,
    elapsed: std::time::Duration,
) -> CheckSummary<'a> {
    let (policy_coverage, execution_accounting, doctests) = match report.accounting {
        Some(blocks) => (
            Some(blocks.policy_coverage),
            Some(blocks.execution_accounting),
            Some(blocks.doctests),
        ),
        None => (None, None, None),
    };
    CheckSummary {
        schema: SUMMARY_SCHEMA,
        certifies,
        verdict: verdict.json_word(),
        profile,
        sweeps: sweeps.to_vec(),
        package,
        failed_phase,
        scope: prose_only.then_some("prose_only"),
        termination: report.termination,
        policy_coverage,
        execution_accounting,
        doctests,
        diagnostic_continuation: report.continuation,
        runtime_budget_failed: report.runtime_budget_failed,
        repaired_files: report.repaired_files,
        scripts_not_run: report.scripts.not_run,
        scripts_under_fallback: report.scripts.fallback,
        elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        failures: report.failures,
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_json_summary(
    console: &ConsoleSession,
    verdict: &Verdict,
    certifies: Option<Certifies>,
    profile: &Option<String>,
    sweeps: &[&str],
    package: Option<&str>,
    failed_phase: Option<Phase>,
    prose_only: bool,
    report: RunReport,
    elapsed: std::time::Duration,
) {
    let summary = check_summary(
        verdict,
        certifies,
        profile.as_deref(),
        sweeps,
        package,
        failed_phase,
        prose_only,
        report,
        elapsed,
    );
    match serde_json::to_string(&summary) {
        // Unprefixed, but through the renderer so the run log records the
        // machine-readable verdict too.
        Ok(line) => console.plain(&line),
        Err(e) => console.error(&format!("--json summary serialization failed: {e}")),
    }
}

/// One test timing observation, tagged with its sweep label so the merged
/// descending list can show which sweep an entry came from.
pub(crate) struct TestTiming {
    pub(crate) sweep: String,
    pub(crate) name: String,
    pub(crate) elapsed: std::time::Duration,
}

pub(crate) fn emit_timings(console: &ConsoleSession, timings: &[TestTiming], multi_sweep: bool) {
    if timings.is_empty() {
        console.run_msg("timings: no tests ran");
        return;
    }

    let mut sorted: Vec<&TestTiming> = timings.iter().collect();
    sorted.sort_by_key(|t| std::cmp::Reverse(t.elapsed));

    let mut msg = format!(
        "timings: {}, slowest first\n",
        output::count(sorted.len(), "test")
    );
    for t in sorted {
        let secs = t.elapsed.as_secs_f64();
        if multi_sweep {
            msg.push_str(&format!("  {secs:>7.3}s [{}] {}\n", t.sweep, t.name));
        } else {
            msg.push_str(&format!("  {secs:>7.3}s {}\n", t.name));
        }
    }
    console.run_msg(msg.trim_end());
}

#[cfg(test)]
mod json_summary_tests {
    #![allow(clippy::unwrap_used)]

    use super::{
        CheckSummary, DoctestAccounting, DoctestObserved, ExecutionAccounting, FailureKind, Phase,
        PolicyCoverage, RunReport, SummaryScope, TerminationCause, TerminationSummary, Verdict,
        check_summary,
    };
    use crate::check_cmd::AccountingBlocks;
    use crate::config::Certifies;

    fn summary<'a>(
        verdict: &Verdict,
        profile: Option<&'a str>,
        package: Option<&'a str>,
        failed_phase: Option<Phase>,
        prose_only: bool,
        report: RunReport,
    ) -> CheckSummary<'a> {
        check_summary(
            verdict,
            None,
            profile,
            &["default", "ffi"],
            package,
            failed_phase,
            prose_only,
            report,
            std::time::Duration::from_millis(1234),
        )
    }

    #[test]
    fn summary_carries_schema_and_null_certifies() {
        let verdict = Verdict::Passed { prose_only: true };
        let s = summary(
            &verdict,
            Some("tier1"),
            None,
            None,
            true,
            RunReport::default(),
        );
        let line = serde_json::to_string(&s).unwrap();
        assert!(line.contains("\"scope\":\"prose_only\""), "{line}");
        // The two contract-critical fields: the version consumers key on,
        // and `certifies` present-but-null until certification exists.
        assert!(line.contains("\"schema\":2"), "{line}");
        assert!(line.contains("\"certifies\":null"), "{line}");
        assert!(line.contains("\"verdict\":\"passed\""), "{line}");
        assert!(line.contains("\"sweeps\":[\"default\",\"ffi\"]"), "{line}");
        // Unknown accounting is null, never zero.
        assert!(line.contains("\"execution_accounting\":null"), "{line}");
    }

    #[test]
    fn failed_summary_names_the_phase() {
        let verdict = Verdict::Failed(FailureKind::Error);
        let s = summary(
            &verdict,
            None,
            Some("nautilus-betfair"),
            Some(Phase::Clippy),
            false,
            RunReport::default(),
        );
        let line = serde_json::to_string(&s).unwrap();
        assert!(line.contains("\"verdict\":\"failed\""), "{line}");
        assert!(line.contains("\"failed_phase\":\"clippy\""), "{line}");
        // The names a reader needs are the end of the line.
        assert!(line.ends_with("\"failures\":[]}"), "{line}");
        assert!(line.contains("\"profile\":null"), "{line}");
        // The `-p` scope must be visible to consumers - a green that
        // covered one package may not be mistaken for a workspace green.
        assert!(line.contains("\"package\":\"nautilus-betfair\""), "{line}");
    }

    /// Schema 2's separate objects: policy coverage, execution accounting,
    /// the doctest block, and the termination - each its own claim.
    #[test]
    fn schema_two_keeps_policy_and_execution_apart() {
        let verdict = Verdict::Failed(FailureKind::Error);
        let mut report = RunReport::default();
        report.note_termination(Some(TerminationSummary {
            kind: TerminationCause::PerTestDeadline,
            scope: SummaryScope::Lane("serial".into()),
        }));
        report.record_accounting(AccountingBlocks {
            policy_coverage: PolicyCoverage {
                status: "passed",
                plan_complete: true,
                pairs: 10,
                selected: 9,
                ignored: 1,
                quarantined: 0,
                curated: 0,
                orphaned: 0,
                dead_filters: 0,
                unmet_requirements: 0,
            },
            execution_accounting: ExecutionAccounting {
                scope: "binary_tests",
                status: "incomplete",
                expected_executions: 9,
                passed: 4,
                failed: 0,
                timed_out: 1,
                interrupted: 1,
                ignored: 0,
                unobserved: 3,
                anomalies: 0,
            },
            doctests: DoctestAccounting {
                inventory: "unavailable",
                accounting: "unknown",
                observed: DoctestObserved::default(),
            },
        });
        let s = check_summary(
            &verdict,
            Some(Certifies::Complete),
            Some("tier1"),
            &["default", "ffi"],
            None,
            Some(Phase::Test),
            false,
            report,
            std::time::Duration::from_millis(1234),
        );
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(v["termination"]["kind"], "per_test_timeout");
        assert_eq!(v["policy_coverage"]["status"], "passed");
        assert_eq!(v["policy_coverage"]["selected"], 9);
        assert_eq!(v["execution_accounting"]["status"], "incomplete");
        assert_eq!(v["execution_accounting"]["timed_out"], 1);
        assert_eq!(v["doctests"]["inventory"], "unavailable");
        assert!(v.get("coverage").is_none(), "the schema-1 object is gone");
    }
}

#[cfg(test)]
mod failure_exit_tests {
    use super::{
        Certifies, FailureKind, FinishInput, Phase, PhaseFailure, RunReport, RunStop, ScriptGaps,
        Verdict, WatchdogDeadline, finish_check, reported_failure_phase, run_stop,
    };
    use crate::check_cmd::ScriptLedger;
    use crate::error::{DevError, ProcessVerdict};

    #[test]
    fn a_partial_certification_reports_partial_and_exits_ten() {
        let gaps = ScriptGaps::default();
        let verdict = Verdict::decide(Some(Certifies::Partial), None, &gaps, &[], false, None);
        assert_eq!(verdict.json_word(), "partial");
        let result = verdict.exit();
        assert_eq!(ProcessVerdict::from_result(&result).code(), 10);
    }

    /// A script check that could not run is no pass under any claim, and a
    /// real failure still outranks it.
    #[test]
    fn a_script_check_that_could_not_run_makes_the_check_incomplete() {
        let console = &crate::output::ConsoleSession::new();
        let check =
            toml::from_str("name = 'gate'\ncommand = 'true'\nexpect = 'ok'").expect("an entry");
        let ledger = ScriptLedger::default();
        let refused = crate::script_check::Run::Refused(vec!["no namespaces".into()]);
        assert!(ledger.observe(console, &check, refused).is_none());
        let gaps = ledger.take_gaps();
        for certifies in [None, Some(Certifies::Partial), Some(Certifies::Complete)] {
            let verdict = Verdict::decide(certifies, None, &gaps, &[], false, None);
            assert_eq!(verdict.json_word(), "incomplete");
            let result = verdict.exit();
            assert_eq!(ProcessVerdict::from_result(&result).code(), 11);
        }
        let failure = Some(FailureKind::Error);
        let failed = Verdict::decide(None, failure, &gaps, &[], false, None);
        assert_eq!(failed, Verdict::Failed(FailureKind::Error));
    }

    fn finish(
        console: &crate::output::ConsoleSession,
        outcome: &Result<(), DevError>,
    ) -> Result<(), DevError> {
        finish_stopped(console, outcome, run_stop(outcome, None, false), None)
    }

    fn finish_stopped(
        console: &crate::output::ConsoleSession,
        outcome: &Result<(), DevError>,
        stop: Option<RunStop>,
        certifies: Option<Certifies>,
    ) -> Result<(), DevError> {
        finish_check(
            console,
            FinishInput {
                what: "check",
                outcome,
                stop,
                certifies,
                profile_label: &None,
                sweep_labels: &[],
                lints: &crate::config::LintsConfig::default(),
                skip_phases: &[],
                prose_only: false,
                package: None,
                failing_phase: Some(Phase::Test),
                report: RunReport::default(),
                runtime_budget_failed: false,
                json: false,
                elapsed: std::time::Duration::ZERO,
            },
        )
    }

    /// A graceful `brokkr kill` must reach main as `Interrupted`, which is
    /// what buys exit 130 - not a plain exit 1.
    #[test]
    fn an_interrupted_run_keeps_its_exit_path() {
        let console = &crate::output::ConsoleSession::new();
        assert!(matches!(
            finish(console, &Err(DevError::Interrupted)),
            Err(DevError::Interrupted)
        ));
    }

    /// A watchdog that fires after the last test finished and the audit
    /// accepted the journal leaves the phases returning `Ok(())`. The stop
    /// decides the verdict anyway: exit 124, never `complete` with exit 0 -
    /// and an interrupt the same way, exit 130, complete claim or not.
    #[test]
    fn a_late_stop_fails_a_run_whose_phases_succeeded() {
        let console = &crate::output::ConsoleSession::new();
        let ok: Result<(), DevError> = Ok(());
        let deadline = WatchdogDeadline {
            phase: Some(Phase::Coverage),
            at: std::time::Instant::now(),
        };
        assert_eq!(
            run_stop(&ok, Some(deadline), true),
            Some(RunStop::Watchdog(deadline))
        );
        assert_eq!(run_stop(&ok, None, true), Some(RunStop::Interrupt));
        assert_eq!(run_stop(&ok, None, false), None);
        for certifies in [Some(Certifies::Complete), Some(Certifies::Partial), None] {
            assert!(matches!(
                finish_stopped(console, &ok, Some(RunStop::Watchdog(deadline)), certifies),
                Err(DevError::ExitCode(124))
            ));
            assert!(matches!(
                finish_stopped(console, &ok, Some(RunStop::Interrupt), certifies),
                Err(DevError::Interrupted)
            ));
        }
        assert!(finish_stopped(console, &ok, None, Some(Certifies::Complete)).is_ok());
    }

    #[test]
    fn watchdog_scope_comes_from_the_expired_clock() {
        let script = Some(Phase::ScriptCheck);
        let at = std::time::Instant::now();
        let phase_stop = Some(RunStop::Watchdog(WatchdogDeadline {
            phase: Some(Phase::Prepare),
            at,
        }));
        assert_eq!(
            reported_failure_phase(phase_stop, script),
            Some(Phase::Prepare)
        );
        assert_eq!(
            reported_failure_phase(phase_stop, None),
            Some(Phase::Prepare)
        );
        assert_eq!(
            reported_failure_phase(
                Some(RunStop::Watchdog(WatchdogDeadline { phase: None, at })),
                script
            ),
            None
        );
        assert_eq!(reported_failure_phase(None, script), script);
    }

    #[test]
    fn any_other_failure_exits_one() {
        let console = &crate::output::ConsoleSession::new();
        for e in [
            DevError::ExitCode(1),
            DevError::Config("printed by the summary".into()),
        ] {
            assert!(matches!(
                finish(console, &Err(e)),
                Err(DevError::ExitCode(1))
            ));
        }
    }

    #[test]
    fn typed_findings_keep_their_phase_at_the_command_boundary() {
        assert!(matches!(
            PhaseFailure::Findings(Phase::Clippy).into_dev_error(),
            DevError::ExitCode(1)
        ));
        assert!(matches!(
            PhaseFailure::from(DevError::Build("cargo metadata failed".into())),
            PhaseFailure::Error(DevError::Build(message)) if message == "cargo metadata failed"
        ));
    }
}

#[cfg(test)]
mod verdict_line_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::*;

    /// A `cargo::` `allow_exact` entry never reaches a build, so the verdict
    /// line does not claim it widens there - not even beside entries that do.
    #[test]
    fn the_verdict_line_calls_cargo_allow_exact_entries_sited() {
        let sited = |s: &str| SitedAllow::parse(s).unwrap();
        let lints = |exact: Vec<SitedAllow>| crate::config::LintsConfig {
            allow: Vec::new(),
            allow_exact: exact,
        };
        let cargo_only = verdict_context(
            &None,
            1,
            &lints(vec![sited("cargo::unused_dependencies@a/Cargo.toml")]),
        );
        assert!(
            cargo_only.contains("allow_exact: cargo::unused_dependencies (sited)"),
            "{cargo_only}"
        );
        let mixed = verdict_context(
            &None,
            1,
            &lints(vec![
                sited("cargo::unused_dependencies@a/Cargo.toml"),
                sited("dead_code@src/a.rs"),
            ]),
        );
        assert!(
            mixed.contains("allow_exact: dead_code, cargo::unused_dependencies (sited)"),
            "{mixed}"
        );
    }
}
