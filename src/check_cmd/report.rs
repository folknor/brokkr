//! What a `brokkr check` run's grouped green lines are built from, and the
//! per-run log they are backed by.
//!
//! A passing run used to print one line per sweep per phase - the sweep's
//! shape before each cargo run, a count after it - and a caller that runs
//! `check` twenty times a session paid for all of it every time, while the
//! only line it acted on was the verdict. Phases now record facts here and
//! print one grouped line each when they complete. Streamed per phase rather
//! than rendered once at the end: a run the watchdog kills, or one that
//! panics, still shows which phases finished.
//!
//! Nothing is lost, only moved. The per-sweep narration (shapes, full cargo
//! argv, build and fan-out times, claims) goes to the run log through
//! `output::detail`, written as it happens so an incomplete run keeps
//! everything up to the point it stopped.
//!
//! Deep lane reporters look up the active command. The watchdog's run
//! handle carries their grouped output state, a [`ReportState`] only this
//! module reads or writes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::nextest_lane::FAILED_TEST_OUTPUT_BYTES;
use super::phase_type::Phase;
use super::selection::{Provenance, Selection};
use super::watchdog::{CheckRun, active_check_run};
use crate::error::DevError;
use crate::output::{self, ConsoleSession, format_duration as fmt_wall};

/// One convention phase's green result: its name and, where it has them,
/// the counts that make the line falsifiable (a rule whose glob stopped
/// matching shows up as a shrinking number).
struct Pass {
    name: &'static str,
    counts: Option<String>,
}

#[derive(Default)]
struct TestTally {
    passed: usize,
    ignored: usize,
    filtered_out: usize,
    pkg_skipped: usize,
    /// Execution units - one cargo resolution, not one configured sweep, since
    /// a package-mode sweep runs once per package and one of them can be
    /// empty while its siblings are not - that passed having run nothing.
    empty_units: Vec<String>,
    /// (sweep, binary, wall): the slowest binary of any parallel lane.
    slowest_parallel: Option<(String, String, std::time::Duration)>,
}

/// One failed test as the run's closing report shows it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FailedTest {
    pub(super) heading: String,
    pub(super) output: String,
}

/// The failures held for the closing report, and how much of the output
/// budget they have used.
#[derive(Default)]
struct FailedTests {
    held: Vec<FailedTest>,
    output_bytes: usize,
}

impl FailedTests {
    /// Hold one failure. Every heading is kept; output that would pass
    /// `budget` is left to the run log, which has it already.
    fn hold(&mut self, mut failed: FailedTest, budget: usize) {
        let total = self.output_bytes.saturating_add(failed.output.len());
        if total <= budget {
            self.output_bytes = total;
        } else {
            failed.output = "its output is in the run log".into();
        }
        self.held.push(failed);
    }
}

#[derive(Default)]
struct Report {
    /// `Some` while the convention phases are running and collecting their
    /// passes into one line; `None` before and after, when a pass prints its
    /// own line (a pre-test script-check stage, `--textlint` selection).
    conventions: Option<Vec<Pass>>,
    test: TestTally,
    /// Distinct warning blocks with the sweeps that produced each, in
    /// first-seen order. Keyed by the whole block, never by line: a block is
    /// a diagnostic and splitting it would corrupt it.
    warnings: Vec<(String, Vec<String>)>,
    failed_tests: FailedTests,
}

impl Report {
    /// Hold one warning block for `sweep`, merged with an identical one.
    fn hold_warning(&mut self, block: &str, sweep: &str) {
        match self.warnings.iter_mut().find(|(b, _)| b == block) {
            Some((_, sweeps)) => {
                if !sweeps.iter().any(|s| s == sweep) {
                    sweeps.push(sweep.to_owned());
                }
            }
            None => self
                .warnings
                .push((block.to_owned(), vec![sweep.to_owned()])),
        }
    }
}

/// A run's grouped report: `Some` between [`RunScope::begin`] and its drop.
/// A poisoned report stops taking updates (what it holds may be half
/// written) and says so once per run.
#[derive(Default)]
pub(super) struct ReportState {
    report: Mutex<Option<Report>>,
    poison_reported: AtomicBool,
}

impl ReportState {
    fn with<R>(&self, console: &ConsoleSession, f: impl FnOnce(&mut Report) -> R) -> Option<R> {
        let mut guard = match self.report.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                // Release the lock before reporting: the console may block.
                drop(poisoned.into_inner());
                self.poisoned(console);
                return None;
            }
        };
        guard.as_mut().map(f)
    }

    fn poisoned(&self, console: &ConsoleSession) {
        if !self.poison_reported.swap(true, Ordering::Relaxed) {
            console.error("check report state is poisoned; check output may be incomplete");
        }
    }

    fn begin(&self) -> Result<(), DevError> {
        let mut report = self
            .report
            .lock()
            .map_err(|_| DevError::Build("check report state is poisoned".into()))?;
        if report.is_some() {
            return Err(DevError::Build(
                "a check report is already active in this process".into(),
            ));
        }
        *report = Some(Report::default());
        Ok(())
    }

    fn end(&self, console: &ConsoleSession) {
        match self.report.lock() {
            Ok(mut report) => {
                report.take();
            }
            Err(poisoned) => {
                poisoned.into_inner().take();
                self.poisoned(console);
            }
        }
    }
}

fn with_report<R>(console: &ConsoleSession, f: impl FnOnce(&mut Report) -> R) -> Option<R> {
    active_check_run()?.report().with(console, f)
}

/// Record a green phase. Collected into the conventions line while that
/// group is open, else printed as `<name>: ok (<counts>)` on its own.
pub(super) fn phase_ok(console: &ConsoleSession, name: &'static str, counts: Option<String>) {
    let mut pending = Some(Pass { name, counts });
    with_report(console, |r| {
        if let Some(passes) = r.conventions.as_mut() {
            passes.extend(pending.take());
        }
    });
    if let Some(p) = pending {
        match &p.counts {
            Some(c) => console.run_msg(&format!("{}: ok ({c})", p.name)),
            None => console.run_msg(&format!("{}: ok", p.name)),
        }
    }
}

/// Log that `phase` had nothing to run, pairing its `started` line: without
/// it an unconfigured phase reads in the log as one that checked something.
pub(super) fn phase_inert(console: &ConsoleSession, phase: Phase) {
    console.detail(&format!("phase {}: not configured", phase.as_str()));
}

pub(super) fn conventions_open(console: &ConsoleSession) {
    with_report(console, |r| r.conventions = Some(Vec::new()));
}

/// Close the conventions group and print its one line. Silent when no
/// convention phase ran (all skipped or inert), and on a failing group - the
/// failing phase already printed its own detail, and the verdict names it.
pub(super) fn conventions_close(
    console: &ConsoleSession,
    passed: bool,
    elapsed: std::time::Duration,
) {
    let Some(passes) = with_report(console, |r| r.conventions.take()).flatten() else {
        return;
    };
    if !passed || passes.is_empty() {
        return;
    }
    let parts: Vec<String> = passes
        .iter()
        .map(|p| match &p.counts {
            Some(c) => format!("{} ({c})", p.name),
            None => p.name.to_owned(),
        })
        .collect();
    console.run_msg(&format!(
        "{}: ok in {}",
        parts.join(", "),
        fmt_wall(elapsed)
    ));
}

pub(super) fn note_tests(
    console: &ConsoleSession,
    passed: usize,
    ignored: usize,
    filtered_out: usize,
) {
    with_report(console, |r| {
        r.test.passed += passed;
        r.test.ignored += ignored;
        r.test.filtered_out += filtered_out;
    });
}

pub(super) fn note_pkg_skipped(console: &ConsoleSession, n: usize) {
    with_report(console, |r| r.test.pkg_skipped += n);
}

pub(super) fn note_empty_unit(console: &ConsoleSession, label: String) {
    with_report(console, |r| r.test.empty_units.push(label));
}

/// Hold a failed test for the run's closing report. Does nothing when no
/// report is active.
pub(super) fn note_failed_test(console: &ConsoleSession, failed: FailedTest) {
    with_report(console, |r| {
        r.failed_tests.hold(failed, FAILED_TEST_OUTPUT_BYTES);
    });
}

/// Take every failed test held so far, in the order they were noted.
pub(super) fn take_failed_tests(console: &ConsoleSession) -> Vec<FailedTest> {
    with_report(console, |r| std::mem::take(&mut r.failed_tests).held).unwrap_or_default()
}

/// What a passing execution unit ran.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct UnitCounts {
    pub(super) passed: usize,
    pub(super) ignored: usize,
    pub(super) filtered_out: usize,
}

/// What the grouped test line and a zero-test note call an execution unit:
/// the sweep, qualified by its package when one sweep runs as several
/// resolutions, or by the CLI `-p` set that replaced its selection.
pub(super) fn unit_label(sweep: &str, resolution: Option<&str>, selection: &Selection) -> String {
    match (resolution, selection) {
        (Some(package), _) => format!("{sweep} ({package})"),
        (None, Selection::Override { packages, .. }) => {
            format!("{sweep} ({})", packages.join(", "))
        }
        (None, _) => sweep.to_owned(),
    }
}

/// What a passing unit that ran no test says about it.
#[derive(Debug, Default, PartialEq, Eq)]
struct EmptyUnit {
    /// Its entry on the grouped test line.
    named: Option<String>,
    /// An explicit package spot-check that validated nothing.
    warning: Option<String>,
}

impl EmptyUnit {
    fn of(unit: &str, selection: &Selection, counts: UnitCounts) -> Self {
        if counts.passed > 0 {
            return Self::default();
        }
        if counts.ignored > 0 {
            return Self {
                named: Some(format!("{unit} (all {} ignored)", counts.ignored)),
                warning: None,
            };
        }
        let warning = match selection {
            Selection::Override {
                packages,
                provenance: Provenance::Cli,
            } => {
                let flags = packages
                    .iter()
                    .map(|p| format!("-p {p}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                Some(format!("`{flags}` ran no tests in {unit}"))
            }
            _ => None,
        };
        Self {
            named: Some(unit.to_owned()),
            warning,
        }
    }
}

/// Close a passing execution unit: its counts into the phase's grouped test
/// line and the run log, and an empty one named. The one close the serial
/// and nextest lanes share, so an empty suite reads the same from both.
pub(super) fn close_passing_unit(
    console: &ConsoleSession,
    sweep: &str,
    resolution: Option<&str>,
    selection: &Selection,
    counts: UnitCounts,
) {
    let unit = unit_label(sweep, resolution, selection);
    let UnitCounts {
        passed,
        ignored,
        filtered_out,
    } = counts;
    note_tests(console, passed, ignored, filtered_out);
    console.detail(&format!(
        "test {unit}: {passed} passed, {ignored} ignored, {filtered_out} filtered out"
    ));
    let empty = EmptyUnit::of(&unit, selection, counts);
    if let Some(named) = empty.named {
        note_empty_unit(console, named);
    }
    if let Some(warning) = empty.warning {
        console.warn(&warning);
    }
}

pub(super) fn note_parallel_slowest(
    console: &ConsoleSession,
    sweep: &str,
    binary: &str,
    wall: std::time::Duration,
) {
    with_report(console, |r| {
        if r.test
            .slowest_parallel
            .as_ref()
            .is_none_or(|(_, _, w)| wall > *w)
        {
            r.test.slowest_parallel = Some((sweep.to_owned(), binary.to_owned(), wall));
        }
    });
}

/// Hold a warning block for the end of its phase, merged with any identical
/// block another sweep produced. Printed at once when no report is active.
pub(super) fn note_warning(console: &ConsoleSession, block: &str, sweep: &str) {
    let held = with_report(console, |r| r.hold_warning(block, sweep)).is_some();
    if !held {
        console.warn(block);
    }
}

/// Print every held warning once, with the sweeps that produced it when more
/// than one sweep ran - `every sweep` when that is all of them, so a reader
/// can tell a property of the code from a property of one build shape.
pub(super) fn flush_warnings(console: &ConsoleSession, sweeps_run: usize) {
    let held = with_report(console, |r| std::mem::take(&mut r.warnings)).unwrap_or_default();
    for (block, sweeps) in held {
        let from = if sweeps_run <= 1 {
            String::new()
        } else if sweeps.len() == sweeps_run {
            "\n  (every sweep)".to_owned()
        } else {
            format!("\n  (sweeps: {})", sweeps.join(", "))
        };
        console.warn(&format!("{block}{from}"));
    }
}

/// The test phase's grouped green line.
pub(super) fn print_test_line(
    console: &ConsoleSession,
    sweeps_run: usize,
    elapsed: std::time::Duration,
) {
    let Some(t) = with_report(console, |r| std::mem::take(&mut r.test)) else {
        return;
    };
    let mut extra = String::new();
    if t.ignored > 0 {
        extra.push_str(&format!(", {} ignored", t.ignored));
    }
    if t.filtered_out > 0 {
        extra.push_str(&format!(", {} filtered out", t.filtered_out));
    }
    if t.pkg_skipped > 0 {
        extra.push_str(&format!(", {} pkg-skipped", t.pkg_skipped));
    }
    let mut detail = vec![output::count(sweeps_run, "sweep")];
    if let Some((sweep, binary, wall)) = &t.slowest_parallel {
        detail.push(format!(
            "slowest parallel binary {binary} {} in {sweep}",
            output::format_duration(*wall)
        ));
    }
    // Named, never folded into the total: a lane that validated nothing is
    // invisible behind thousands of tests from its siblings.
    if !t.empty_units.is_empty() {
        detail.push(format!("no tests ran in {}", t.empty_units.join(", ")));
    }
    console.run_msg(&format!(
        "test: {} passed{extra} ({}) in {}",
        t.passed,
        detail.join("; "),
        fmt_wall(elapsed)
    ));
}

/// Log a sweep's shape and full cargo argv, and show it as the status. Under
/// `--commands` the argv also prints, before the run, exactly as it always
/// did; otherwise a green run prints nothing for it - the shape is config
/// plus invocation, identical run to run, and a failing sweep reprints it.
pub(super) fn announce_sweep(
    console: &ConsoleSession,
    line_shape: &str,
    command: Option<&str>,
    commands: bool,
) {
    console.detail(line_shape);
    if let Some(cmd) = command {
        cargo_line(console, commands, cmd);
    }
    console.status(line_shape);
}

/// A cargo invocation about to run: printed under `--commands`, logged always.
pub(super) fn cargo_line(console: &ConsoleSession, commands: bool, line: &str) {
    if commands {
        console.run_msg(line);
    } else {
        console.detail(line);
    }
}

/// Holds a check's report and status line open. The run log outlives it, up
/// to the final diagnostic.
pub(super) struct RunScope {
    console: ConsoleSession,
    run: Arc<CheckRun>,
}

impl RunScope {
    pub(super) fn begin(console: &ConsoleSession) -> Result<Self, DevError> {
        let run = active_check_run()
            .ok_or_else(|| DevError::Internal("check started without its watchdog".into()))?;
        run.report().begin()?;
        console.enable_status_line();
        Ok(Self {
            console: console.clone(),
            run,
        })
    }

    /// The run this scope reports for.
    pub(super) fn run(&self) -> &Arc<CheckRun> {
        &self.run
    }
}

impl Drop for RunScope {
    fn drop(&mut self) {
        self.console.disable_status_line();
        self.run.report().end(&self.console);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(name: &str, output: &str) -> FailedTest {
        FailedTest {
            heading: name.into(),
            output: output.into(),
        }
    }

    /// Past the budget a failure keeps its heading, and a later one that
    /// still fits keeps its output.
    #[test]
    fn failed_output_past_the_budget_is_left_to_the_run_log() {
        let mut tests = FailedTests::default();
        tests.hold(failed("a", "12345"), 8);
        tests.hold(failed("b", "6789"), 8);
        tests.hold(failed("c", "678"), 8);
        assert_eq!(tests.held[0], failed("a", "12345"));
        assert_eq!(tests.held[1].heading, "b");
        assert_eq!(tests.held[1].output, "its output is in the run log");
        assert_eq!(tests.held[2], failed("c", "678"));
        assert_eq!(tests.output_bytes, 8);
    }

    #[test]
    fn an_identical_warning_block_is_held_once() {
        let mut report = Report::default();
        report.hold_warning("w", "one");
        report.hold_warning("w", "one");
        report.hold_warning("w", "two");
        report.hold_warning("other", "one");
        assert_eq!(
            report.warnings,
            [
                ("w".to_owned(), vec!["one".to_owned(), "two".to_owned()]),
                ("other".to_owned(), vec!["one".to_owned()]),
            ]
        );
    }

    #[test]
    fn package_resolution_alone_does_not_make_a_spot_check() {
        let selection = Selection::Explicit(vec!["leaf".into()]);
        let unit = unit_label("serial", Some("leaf"), &selection);
        let empty = EmptyUnit::of(&unit, &selection, UnitCounts::default());
        assert_eq!(empty.named.as_deref(), Some("serial (leaf)"));
        assert_eq!(empty.warning, None);
    }

    #[test]
    fn an_empty_unit_is_named_and_a_spot_check_on_it_warns() {
        let cli = Selection::Override {
            packages: vec!["leaf".into()],
            provenance: Provenance::Cli,
        };
        let close = |selection: &Selection, passed: usize, ignored: usize| {
            let unit = unit_label("default", None, selection);
            let counts = UnitCounts {
                passed,
                ignored,
                filtered_out: 0,
            };
            EmptyUnit::of(&unit, selection, counts)
        };
        assert_eq!(close(&cli, 1, 0), EmptyUnit::default());

        let empty = close(&cli, 0, 0);
        assert_eq!(empty.named.as_deref(), Some("default (leaf)"));
        assert_eq!(
            empty.warning.as_deref(),
            Some("`-p leaf` ran no tests in default (leaf)")
        );

        let ignored = close(&cli, 0, 3);
        assert_eq!(
            ignored.named.as_deref(),
            Some("default (leaf) (all 3 ignored)")
        );
        assert_eq!(ignored.warning, None);

        let whole = close(&Selection::Bare, 0, 0);
        assert_eq!(whole.named.as_deref(), Some("default"));
        assert_eq!(whole.warning, None, "only a hand-typed scope warns");
    }
}
