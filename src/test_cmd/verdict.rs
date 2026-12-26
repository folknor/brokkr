//! Test outcome classification and user-facing verdicts.

use crate::output::ConsoleSession;
use std::cell::RefCell;
use std::path::Path;
use std::time::Duration;

use crate::cargo_filter;
use crate::check_cmd;
use crate::error::{DevError, EXIT_FAILURE};
use crate::output;
use crate::test_runner::{self, CargoLine, LaneVerdict};

use super::display::{
    LineSink, RepeatState, flush_sink, make_stderr_forwarder, make_stdout_forwarder,
    suppressed_stderr_diagnostics,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Pass,
    Fail,
    BuildFailed,
    /// Cargo ran but no test matched the name. Could mean "wrong name" or
    /// "feature-gated out of this sweep" - only distinguishable by checking
    /// the other sweeps' outcomes. The aggregator in `run` decides how to
    /// exit based on whether any sweep saw a Pass.
    NoMatch,
}

/// What a [`Failure`] names: a test libtest gave a failing verdict, or
/// something about the harness itself (a crash, a stream that stopped
/// reporting, a hang, a disagreement with discovery). Only a `Test` failure
/// has a name a rerun can select.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum FailureKind {
    Test,
    Harness,
}

/// One failure a run reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Failure {
    pub(super) kind: FailureKind,
    /// The test harness it came from (`test:cli_sort`, `lib:pkg`), or empty
    /// when the run was one invocation over the whole package (`--timeout`, a
    /// doc-only sweep).
    pub(super) target: String,
    /// What failed: a test name, or a harness-level failure (a crash, a stream
    /// that stopped reporting, a hang).
    pub(super) what: String,
    /// Stable identity for a runner diagnostic, whose text names the stream
    /// by a number that differs on every invocation.
    pub(super) record: Option<test_runner::ReasonKey>,
    pub(super) loc: Option<String>,
    pub(super) msg: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum FailureKey {
    Record(String, test_runner::ReasonKey),
    Report(FailureKind, String, String, String),
}

pub(super) type FailureSet = Vec<FailureKey>;

impl Failure {
    /// What the `-N` summary groups on: the harness, what failed, and where -
    /// the panic location, falling back to the message. Location first because
    /// a flaky assertion's message often carries the varying value
    /// (`rolled 0`, `rolled 2`) while its location does not move.
    pub(super) fn key(&self) -> FailureKey {
        if let Some(record) = &self.record {
            return FailureKey::Record(self.target.clone(), record.clone());
        }
        let site = self.loc.as_deref().or(self.msg.as_deref()).unwrap_or("");
        FailureKey::Report(
            self.kind,
            self.target.clone(),
            self.what.clone(),
            site.to_owned(),
        )
    }

    /// The footer form: the harness is already in the run's tag.
    pub(super) fn describe(&self) -> String {
        match (&self.msg, &self.loc) {
            (Some(m), Some(l)) => format!("{}: {m} @ {l}", self.what),
            (Some(m), None) => format!("{}: {m}", self.what),
            (None, Some(l)) => format!("{} @ {l}", self.what),
            (None, None) => self.what.clone(),
        }
    }
}

/// The summary form of one failure line, which spans harnesses and sweeps and
/// so names the ones it came from: `[LABEL, HARNESS]`, the footer tag's order,
/// with either part dropped when absent (a doc-only failure has no harness).
fn qualify(label: Option<&str>, target: &str, text: &str) -> String {
    let tags: Vec<&str> = label
        .into_iter()
        .chain((!target.is_empty()).then_some(target))
        .collect();
    if tags.is_empty() {
        text.to_owned()
    } else {
        format!("[{}] {text}", tags.join(", "))
    }
}

/// A record or exit diagnostic, shown as the outcome words it and grouped by
/// what the outcome says caused it.
fn record_failure(target: &str, reason: test_runner::Reason) -> Failure {
    Failure {
        kind: FailureKind::Harness,
        target: target.to_owned(),
        what: format!("test record: {}", reason.text),
        record: Some(reason.key),
        loc: None,
        msg: None,
    }
}

/// The identity of a whole failure set: every failure's key, sorted. Two runs
/// failing the same tests the same way share it whatever order their harnesses
/// reported in; a run failing one test more does not.
pub(super) fn failure_set_key(failures: &[Failure]) -> FailureSet {
    let mut keys: FailureSet = failures.iter().map(Failure::key).collect();
    keys.sort();
    keys.dedup();
    keys
}

/// One run's outcome plus every failure it reported - one sweep's iteration,
/// across all of that sweep's test harnesses.
pub(super) struct RunReport {
    /// The run blew a time budget rather than merely failing. Stops the command:
    /// see the `brokkr test` repeat loop.
    pub(super) timed_out: bool,
    pub(super) outcome: Outcome,
    /// Empty for a PASS/SKIP/BUILD FAILED, and for a FAIL nothing could be
    /// attributed to (the summary then says `unknown failure`).
    pub(super) failures: Vec<Failure>,
}

impl RunReport {
    pub(super) fn bare(outcome: Outcome) -> Self {
        Self {
            outcome,
            timed_out: false,
            failures: Vec::new(),
        }
    }

    pub(super) fn timeout(
        mut failures: Vec<Failure>,
        target: &str,
        hung: Option<&test_runner::HungTest>,
    ) -> Self {
        let reason = hung.map_or_else(
            || "the runner observed a test budget expiry".to_owned(),
            |hang| format!("hung test exceeded {}s", hang.ceiling.as_secs()),
        );
        let (kind, what, msg) = match hung.map(|hang| &hang.attribution) {
            Some(test_runner::Attribution::Exact { name }) => {
                (FailureKind::Test, name.clone(), Some(reason))
            }
            Some(test_runner::Attribution::Suspect { name }) => (
                FailureKind::Harness,
                reason,
                Some(format!("suspect: {name}")),
            ),
            _ => (FailureKind::Harness, reason, None),
        };
        failures.push(Failure {
            kind,
            target: target.to_owned(),
            what,
            record: None,
            loc: None,
            msg,
        });
        Self {
            outcome: Outcome::Fail,
            timed_out: true,
            failures,
        }
    }

    /// Fold one iteration's per-harness reports into the sweep's. Any FAIL
    /// fails it, then any BUILD FAILED; it passes when some harness ran the
    /// test, and is a SKIP only when no harness matched anything - a name
    /// matching nothing in most harnesses is the normal case once each runs
    /// on its own.
    pub(super) fn merge(parts: Vec<RunReport>) -> Self {
        let has = |o: Outcome| parts.iter().any(|p| p.outcome == o);
        let outcome = if has(Outcome::Fail) {
            Outcome::Fail
        } else if has(Outcome::BuildFailed) {
            Outcome::BuildFailed
        } else if has(Outcome::Pass) {
            Outcome::Pass
        } else {
            Outcome::NoMatch
        };
        Self {
            outcome,
            timed_out: parts.iter().any(|p| p.timed_out),
            failures: parts.into_iter().flat_map(|p| p.failures).collect(),
        }
    }
}

/// A report as the run collects it: tagged with the sweep it belongs to.
pub(super) struct SweepReport<'s> {
    /// The sweep's position among the command's planned sweeps. The summary
    /// groups on it rather than on the label, which is display text: resolve
    /// keeps a profile's labels unique, but nothing types that guarantee.
    pub(super) sweep: usize,
    /// The sweep's label, set only when several sweeps run - the same rule as
    /// the footer tags.
    pub(super) label: Option<&'s str>,
    pub(super) report: RunReport,
}

/// The `-N` closing summary: one counts line across every sweep, then one
/// group per sweep and distinct failure SET with its occurrence count - the
/// first-seen run's failures represent it, one per line when there are
/// several, each qualified `[LABEL, HARNESS]` when several sweeps run.
///
/// Grouped on the whole set, not on the first failure: once every harness runs,
/// one run can fail three tests, and keying on the first of them folded a run
/// that failed A and B into the group of a run that failed A alone - the flake
/// report then said nothing about B. Grouped per sweep too, so a flake in one
/// sweep is told apart from the same flake in every sweep.
pub(super) fn format_repeat_summary(reports: &[SweepReport<'_>]) -> Vec<String> {
    let total = reports.len();
    let count = |o: Outcome| reports.iter().filter(|r| r.report.outcome == o).count();
    let mut parts = vec![format!("{} PASS", count(Outcome::Pass))];
    parts.push(format!("{} FAIL", count(Outcome::Fail)));
    let build_failed = count(Outcome::BuildFailed);
    if build_failed > 0 {
        parts.push(format!("{build_failed} BUILD FAILED"));
    }
    let skipped = count(Outcome::NoMatch);
    if skipped > 0 {
        parts.push(format!("{skipped} SKIP"));
    }
    let mut lines = vec![format!("summary: {total} runs - {}", parts.join(", "))];

    // (group key, display lines, count) - insertion order, the first-seen
    // run's failures represent the group.
    let mut groups: Vec<((usize, FailureSet), Vec<String>, usize)> = Vec::new();
    for SweepReport {
        sweep,
        label,
        report: r,
    } in reports
    {
        if r.outcome != Outcome::Fail {
            continue;
        }
        let key = (*sweep, failure_set_key(&r.failures));
        if let Some(g) = groups.iter_mut().find(|g| g.0 == key) {
            g.2 += 1;
            continue;
        }
        let display = if r.failures.is_empty() {
            vec![qualify(*label, "", "unknown failure")]
        } else {
            r.failures
                .iter()
                .map(|f| qualify(*label, &f.target, &f.describe()))
                .collect()
        };
        groups.push((key, display, 1));
    }
    for (_, display, n) in groups {
        let mut display = display.into_iter();
        if let Some(first) = display.next() {
            lines.push(format!("  {n}x {first}"));
        }
        for more in display {
            lines.push(format!("     + {more}"));
        }
    }
    lines
}

/// Renders a lone failing test's footer tag from its full name and the wall.
pub(super) type TestTag<'a> = dyn Fn(&str, &str) -> String + 'a;

/// How one invocation is labelled and bounded.
pub(super) struct OneRun<'a> {
    pub(super) tag: &'a str,
    /// The footer tag a single failing test leads with instead of `tag`,
    /// rendered from the run's structured context given the test's full name
    /// and the wall time; `None` where the run has no such context (a doc-only
    /// sweep).
    pub(super) test_tag: Option<&'a TestTag<'a>>,
    /// The harness, for attributing failures; empty for a whole-package run.
    pub(super) target: &'a str,
    pub(super) ceilings: test_runner::Ceilings,
    /// Print the "built in Xs; running tests" framing line (the doc-only
    /// cargo run's; a directly run harness has no build phase).
    pub(super) announce: bool,
    /// The names discovery matched. A direct run must report these exact
    /// names, and only these names can be selected for a rerun.
    /// Doc-only runs have no listing.
    pub(super) listed: Option<&'a [String]>,
    /// Where the run's typed observations go (the run's journal), and no
    /// harness isolation: a directly executed harness is already one stream.
    pub(super) observe: test_runner::Observe,
    /// Completed rows and any unfinished test the ceiling caught in flight.
    pub(super) timings: Option<(&'a str, &'a RefCell<Vec<check_cmd::TestTiming>>)>,
}

pub(super) fn aggregate_exit(
    outcomes: &[Outcome],
    pkg: &str,
    name: &str,
    searched: &str,
) -> Result<(), DevError> {
    // Every FAIL and BUILD FAILED already printed its footer.
    if outcomes.contains(&Outcome::Fail) || outcomes.contains(&Outcome::BuildFailed) {
        return Err(DevError::ExitCode(EXIT_FAILURE));
    }
    let all_no_match = outcomes.iter().all(|o| *o == Outcome::NoMatch);
    if all_no_match {
        // The one place the fact is stated: the closing `[error]` line carries
        // it, with what was searched, so no per-sweep SKIP line repeats it.
        return Err(DevError::Refused(format!(
            "no test matches `{name}` in {pkg}{searched}"
        )));
    }
    // At least one sweep passed; NoMatch in other sweeps is informational
    // (the test was feature-gated out of those sweeps).
    Ok(())
}

/// Run one `cargo test` invocation. Prints the `[test]` footer and returns
/// the run report. Err only on spawn failure. `shape.announce` gates the
/// "test binaries built in Xs" framing line - false for `-N` repeats
/// after the first, where the build is cached and the line is noise, and
/// for a split run, whose prebuild already said it.
/// `buffered` (repeats only) routes the streamed display into a buffer
/// that is flushed once the outcome is known - and dropped entirely when
/// the failure set was already shown by an earlier run, leaving
/// just the footer.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn run_one(
    console: &ConsoleSession,
    launch: test_runner::Launch<'_>,
    args: test_runner::LibtestArgs,
    cwd: &Path,
    state_root: &Path,
    env: test_runner::LibtestEnv<'_>,
    shape: &OneRun<'_>,
    repeat_state: &RepeatState,
    buffered: bool,
) -> Result<RunReport, DevError> {
    let tag = shape.tag;
    let target = shape.target;
    let announce = shape.announce;
    let direct = launch != test_runner::Launch::Cargo;
    let sink: Option<LineSink> = buffered.then(LineSink::default);
    let built_tag = tag.to_owned();
    let mut stdout = test_stdout_forwarder(console, sink.clone(), direct);
    let run = shape.observe.run_observed(
        console,
        launch,
        test_runner::LibtestInvocation {
            args,
            cwd,
            state_root,
            env,
            context: test_runner::RunContext::process(console),
            abort: None,
        },
        shape.ceilings.clone(),
        move |event, _| {
            if let test_runner::StdoutEvent::Line(line) = event {
                stdout(line);
            }
        },
        // A direct run has no cargo compile phase: everything on its stderr
        // is the test talking.
        make_stderr_forwarder(console, sink.clone(), direct),
        {
            let console = console.clone();
            move |elapsed| {
                if announce {
                    console.test_msg(&format!(
                        "{built_tag}: built in {}; running tests",
                        output::format_duration(elapsed)
                    ));
                }
            }
        },
        |completed| {
            if let Some((sweep, out)) = shape.timings {
                record_completed(sweep, completed, &mut out.borrow_mut());
            }
        },
    )?;
    if let Some((sweep, out)) = shape.timings
        && let Some(hung) = &run.hung
        && let Some(row) = unfinished_timing(sweep, &run.in_flight, hung)
    {
        out.borrow_mut().push(row);
    }

    let stdout_text = String::from_utf8_lossy(&run.captured.stdout);
    let stderr_text = String::from_utf8_lossy(&run.captured.stderr);
    let stdout_lines: Vec<&str> = stdout_text.lines().collect();
    let stderr_lines: Vec<&str> = stderr_text.lines().collect();
    // stderr matters: panics print there, and under --nocapture it's the
    // only place the FAIL footer can recover the message/location from.
    let parsed = test_runner::parse_test_output_with_stderr(&stdout_lines, &stderr_lines);

    // Display the test-runtime wall: total minus the cargo build phase
    // (which the `[test] test binaries built in ...s` line already
    // surfaces). Falls back to total if cargo never reported `Finished`.
    let test_wall = run.build_elapsed.map_or(run.captured.elapsed, |b| {
        run.captured.elapsed.saturating_sub(b)
    });
    let wall = output::format_duration(test_wall);

    let verdict = test_runner::lane_verdict(&run.outcome);
    let build_status = (!direct)
        .then(|| check_cmd::cargo_build_status(stdout_lines.iter().copied()))
        .flatten();
    let unannounced_stderr = (!direct
        && (build_status == Some(Ok(true)) || run.outcome.has_test_activity())
        && !stderr_lines.iter().copied().any(cargo_launch_banner))
    .then(|| suppressed_stderr_diagnostics(stderr_lines.iter().copied()));
    let replay_stderr = |show: bool| {
        if let Some(diagnostics) = unannounced_stderr.as_deref().map(str::trim_end)
            && !diagnostics.is_empty()
        {
            if show {
                console.error(diagnostics);
            } else {
                console.detail(diagnostics);
            }
        }
    };
    // Every failure this harness reported, not the first: the footer is how a
    // mutation check reads which tests went red, and a list cut to one entry
    // reads as "only this one".
    let mut failures: Vec<Failure> = run
        .outcome
        .failed_tests()
        .into_iter()
        .map(|name| {
            let display = parsed.failures.iter().find(|failure| failure.name == name);
            Failure {
                kind: failure_kind(&name, shape.listed),
                target: target.to_owned(),
                what: name,
                record: None,
                loc: display.and_then(|failure| failure.location.clone()),
                msg: display.and_then(|failure| failure.message.clone()),
            }
        })
        .collect();
    if verdict == LaneVerdict::BudgetBlown {
        // A timeout stops the command, so its diagnostics are always new.
        flush_sink(console, sink, false);
        replay_stderr(true);
        let hung = run.hung.as_ref();
        if let Some(hang) = hung {
            console.error(&test_runner::format_hung_test(hang, cwd));
        }
        let report = RunReport::timeout(failures, target, hung);
        let test_tag = hung.and_then(|hang| hung_test_tag(shape, hang));
        print_fail_footer(console, tag, test_tag, &wall, &report.failures);
        return Ok(report);
    }
    if verdict == LaneVerdict::Stopped {
        return Err(DevError::Interrupted);
    }
    if !direct
        && !run.captured.ending.success()
        && !run.outcome.has_test_activity()
        && cargo_build_failed(build_status, &stderr_lines)
    {
        let report = doc_build_failure(tag, &wall, stderr_text.as_ref());
        // One call: `first_build_failure` records the sighting, so asking
        // twice would answer `true` then `false` and suppress the block it
        // just decided to show.
        let first = repeat_state.first_build_failure(&report.diagnostics);
        flush_sink(console, sink, !first);
        report.print(console, first);
        return Ok(RunReport::bare(Outcome::BuildFailed));
    }

    // A broken record and a signal both belong beside any failed tests.
    // An ordinary unsuccessful exit needs its own diagnosis only when no
    // failed test explains it.
    let red = !failures.is_empty();
    let harness_died = !run.captured.ending.success()
        && (!red
            || run.captured.ending.signal().is_some()
            || (!direct && cargo_harness_signal(&stderr_lines).is_some()));
    let record_reasons = run.outcome.record_reasons();
    let exit_reasons = if harness_died {
        Vec::new()
    } else {
        run.outcome.exit_reasons()
    };
    let silent = record_reasons.is_empty() && exit_reasons.is_empty();
    failures.extend(
        record_reasons
            .into_iter()
            .chain(exit_reasons)
            .map(|reason| record_failure(target, reason)),
    );
    if verdict == LaneVerdict::Fail && (harness_died || (!red && silent)) {
        failures.push(harness_failure(
            target,
            &run.captured.ending,
            direct,
            &stderr_lines,
            &run.in_flight,
        ));
    }
    // Even a failing harness must account for the names discovery matched.
    if matches!(verdict, LaneVerdict::Pass | LaneVerdict::Fail)
        && let Some(listed) = shape.listed
        && let Some(failure) = discovery_mismatch(target, listed, &run.outcome)
    {
        failures.push(failure);
    }
    if !failures.is_empty() {
        // Suppress the streamed block when this exact failure set already
        // printed in full on an earlier iteration of this sweep - the footer
        // carries the list. The state is per sweep, so the key needs no sweep.
        let first = repeat_state.first_sighting(&failure_set_key(&failures));
        flush_sink(console, sink, !first);
        replay_stderr(first);
        print_fail_footer(console, tag, shape.test_tag, &wall, &failures);
        return Ok(RunReport {
            outcome: Outcome::Fail,
            timed_out: false,
            failures,
        });
    }

    // Zero tests ran in the doc-only run (a directly run harness answered
    // above): the name matched no doctest in this sweep. Nothing prints here;
    // the caller decides whether this is a real error (all sweeps missed) or
    // fine (feature-gated out of this one), and says so once, with the sweeps
    // that did run the name in view.
    //
    // Three guards, each for a way a zero can lie:
    //
    // - Ordered AFTER the unsuccessful-exit check. A run that crashed hard
    //   enough to report no counts - a SIGABRT or stack overflow before the
    //   first `test result:` line, a harness dying in a static initializer -
    //   has zero counts too, and calling that "no tests matched" turned a red
    //   run green: the name was fine, the binary blew up.
    // - The typed lane verdict: an incomplete stream has zeros because
    //   nothing reported them, not because nothing matched.
    // - `accounted()` rather than passed+failed: an invocation that matched
    //   only `#[ignore]`d tests really did match. Currently unreachable, since
    //   this command always passes `--include-ignored`, but the check should
    //   say what it means rather than rely on a flag elsewhere staying put.
    if verdict == LaneVerdict::Pass && run.outcome.terminal_count() == 0 {
        flush_sink(console, sink, false);
        replay_stderr(false);
        return Ok(RunReport::bare(Outcome::NoMatch));
    }

    // An incomplete stream cannot reach PASS. Requiring completeness for the
    // no-match branch and then falling through to an unconditional PASS was a
    // wrong verdict with a short recipe: emit a start-shaped line, exit 0, and a
    // run that reported no result for anything was declared green. A test can do
    // that by printing and terminating the harness; an abnormal or custom harness
    // gets there without trying.
    //
    // Fail closed. The counts are whatever was observed, so they still go in the
    // message - a partial report is useful, it just is not a pass.
    if verdict == LaneVerdict::Incomplete {
        let reason = run.outcome.incomplete_reason();
        flush_sink(console, sink, false);
        replay_stderr(true);
        return Ok(report_incomplete(
            console,
            tag,
            target,
            &wall,
            &reason,
            &run.outcome,
        ));
    }

    flush_sink(console, sink, false);
    replay_stderr(false);
    console.test_msg(&format!("PASS {tag} ({wall})"));
    Ok(RunReport::bare(Outcome::Pass))
}

/// Hide Cargo's machine records from the live display. The runner keeps
/// them in the capture for classification. After the first build status,
/// Cargo shares stdout with rustdoc and JSON can be ordinary test output.
/// A proc macro's lookalike terminator, which nothing tells from cargo's,
/// only shows the rest of the build's records live; it decides nothing.
fn test_stdout_forwarder(
    console: &ConsoleSession,
    sink: Option<LineSink>,
    direct: bool,
) -> impl FnMut(&[u8]) + Send + 'static {
    let mut forward = make_stdout_forwarder(console, sink);
    let mut reading_build = !direct;
    move |line| {
        if reading_build
            && let Some(record) = check_cmd::CargoRecord::parse(&test_runner::line_text(line))
        {
            reading_build = !matches!(record, check_cmd::CargoRecord::BuildFinished(_));
        } else {
            forward(line);
        }
    }
}

/// Cargo puts the build status before rustdoc output on the same pipe.
/// Cargo can exit before emitting that record (for example, on argument or
/// workspace errors). Keep the stderr fallback for that path so those failures
/// retain their build diagnostics and footer. A complete typed replacement
/// needs Cargo to emit an outcome for failures before build initialization.
fn cargo_build_failed(status: Option<Result<bool, ()>>, stderr_lines: &[&str]) -> bool {
    if let Some(Ok(succeeded)) = status {
        return !succeeded;
    }
    let mut error = false;
    for line in stderr_lines {
        let kind = CargoLine::parse(line);
        if kind.is_launch() || kind == CargoLine::Finished {
            return false;
        }
        error |= kind == CargoLine::Error;
    }
    error
}

fn cargo_launch_banner(line: &str) -> bool {
    CargoLine::parse(line).is_launch()
}

pub(super) fn record_completed(
    sweep: &str,
    completed: &[(String, Duration)],
    out: &mut Vec<check_cmd::TestTiming>,
) {
    for (name, elapsed) in completed {
        out.push(check_cmd::TestTiming {
            sweep: sweep.to_owned(),
            name: name.clone(),
            elapsed: *elapsed,
        });
    }
}

/// Selection names the process even during startup and teardown. Only
/// an unmatched start can also supply an unfinished test row.
pub(super) fn unfinished_timing(
    sweep: &str,
    in_flight: &[String],
    hung: &test_runner::HungTest,
) -> Option<check_cmd::TestTiming> {
    let name = hung.attribution.test_name()?;
    if !in_flight.iter().any(|running| running == name) {
        return None;
    }
    let cap = output::format_duration(hung.ceiling);
    Some(check_cmd::TestTiming {
        sweep: sweep.to_owned(),
        // An overrun seen only after the exit was never killed.
        name: if hung.killed {
            format!("{name} (killed at the {cap} cap, did not finish)")
        } else {
            format!("{name} (over the {cap} cap)")
        },
        elapsed: hung.elapsed,
    })
}

/// Classify an observation-backed failed test for reporting. A listed harness
/// cannot report a name discovery did not find; doc-only runs have no list.
pub(super) fn failure_kind(name: &str, listed: Option<&[String]>) -> FailureKind {
    let selectable = listed.is_none_or(|tests| tests.iter().any(|test| test == name));
    if selectable {
        FailureKind::Test
    } else {
        FailureKind::Harness
    }
}

/// The footer tag renderer a hung test leads with, when its name is a verified
/// identity: the run held exactly one test, named by the caller
/// (`WallShape::OneTest`), and the kill charged that test. The runner attributes
/// a tracker expiry and this one-test invocation's wall expiry alike to the
/// caller's resolved name (`Attribution::Exact`). On a shared harness the name
/// is the tracker's best-known suspect, and an idle kill has no test to name at
/// all, so those keep the filter-led form.
pub(super) fn hung_test_tag<'a>(
    shape: &OneRun<'a>,
    hung: &test_runner::HungTest,
) -> Option<&'a TestTag<'a>> {
    let one_test = matches!(shape.ceilings.shape, test_runner::WallShape::OneTest { .. });
    let charged = matches!(hung.attribution, test_runner::Attribution::Exact { .. });
    if one_test && charged {
        shape.test_tag
    } else {
        None
    }
}

/// Compare names with multiplicity so an extra terminal record cannot stand
/// in for a listed test, even when the verdict's totals agree.
fn discovery_mismatch(
    target: &str,
    listed: &[String],
    outcome: &test_runner::ExecutionOutcome,
) -> Option<Failure> {
    let mut want: Vec<&str> = listed.iter().map(String::as_str).collect();
    // Focused runs always request --include-ignored. Check lanes may skip tests.
    let mut ignored = Vec::new();
    let mut got = Vec::new();
    for (name, result) in outcome.terminal_results() {
        got.push(name);
        if result == test_runner::TestResult::Ignored {
            ignored.push(name);
        }
    }
    want.sort_unstable();
    got.sort_unstable();
    let msg = if want == got {
        if ignored.is_empty() {
            return None;
        }
        ignored.sort_unstable();
        format!("harness ignored selected tests despite --include-ignored: {ignored:?}")
    } else if want.len() == got.len() {
        let (listed, reported) = want.iter().zip(&got).find(|(a, b)| a != b)?;
        format!("first differing name: discovery listed {listed:?}, the run reported {reported:?}")
    } else {
        format!(
            "discovery listed {} matching here, the run reported {}",
            output::count(want.len(), "test"),
            got.len()
        )
    };
    Some(Failure {
        kind: FailureKind::Harness,
        target: target.to_owned(),
        what: "run disagrees with discovery".to_owned(),
        record: None,
        loc: None,
        msg: Some(msg),
    })
}

/// End the command because a test blew its time budget.
///
/// Distinct from a failing test, where a `-N` run's whole purpose is to keep
/// going and count the flakes. A timeout means the run is already outside the
/// contract every later measurement assumes, and whatever wedged it - a deadlock,
/// a lock nobody will release, a runaway child - is still there for the next
/// iteration and the next sweep to inherit. The repeat summary still prints, so
/// the iterations that did run are not lost.
pub(super) fn stop_for_budget(
    console: &ConsoleSession,
    reports: &[SweepReport<'_>],
    repeat: u32,
) -> DevError {
    if repeat > 1 {
        for line in format_repeat_summary(reports) {
            console.test_msg(&line);
        }
    }
    // The hung test's FAIL line and diagnosis already printed. Its budget
    // expiry is a test failure (exit 1). The outer phase watchdog owns 124.
    DevError::ExitCode(EXIT_FAILURE)
}

/// The ceilings for one invocation.
///
/// Both shapes enforce the same cap - every test gets `ceiling` of wall time and
/// no more. They differ only in what a kill can be *called*: with `--exact` on a
/// resolved single test the process runs exactly one test, so the caller knows
/// the name; without it the substring filter can match several tests in one
/// process and the name is the tracker's best-known suspect.
pub(super) fn ceilings_for(exact: &Option<String>, ceiling: Duration) -> test_runner::Ceilings {
    match exact {
        Some(resolved) => test_runner::Ceilings::one_test(ceiling, resolved),
        None => test_runner::Ceilings::shared_harness_with(ceiling),
    }
}

/// What a doc-only run that failed to build reports. Its sweep shows the
/// diagnostics once; a later `-N` repeat failing the same way collapses to
/// the verdict line, while different diagnostics or another sweep print in
/// full.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct DocBuildFailure {
    /// Stderr read into one-line diagnostics. Never empty: an unparsed
    /// failure says so. Also the repeat-suppression key within the sweep.
    pub(super) diagnostics: String,
    /// The `BUILD FAILED` line, last.
    pub(super) verdict: String,
}

pub(super) fn doc_build_failure(tag: &str, wall: &str, stderr_text: &str) -> DocBuildFailure {
    DocBuildFailure {
        diagnostics: cargo_filter::filter_test_build_failure(stderr_text),
        verdict: format!("BUILD FAILED {tag} ({wall})"),
    }
}

impl DocBuildFailure {
    /// Print the report after the held display was flushed. `first` is the
    /// sweep's first sighting of these diagnostics.
    fn print(&self, console: &ConsoleSession, first: bool) {
        if first {
            console.error(&self.diagnostics);
        }
        console.test_msg(&self.verdict);
    }
}

/// Report a run whose stream never finished describing itself.
///
/// Fail, never PASS. Requiring completeness for the no-match branch and then
/// falling through to an unconditional PASS was a wrong verdict with a short
/// recipe: emit a start-shaped line, exit 0, and a run that reported no result
/// for anything was declared green. A test can do that by printing and
/// terminating the harness; an abnormal or custom harness gets there without
/// trying. The observed counts still go in the message, because a partial report
/// is useful - it just is not a pass.
pub(super) fn report_incomplete(
    console: &ConsoleSession,
    tag: &str,
    target: &str,
    wall: &str,
    reason: &str,
    outcome: &test_runner::ExecutionOutcome,
) -> RunReport {
    let (passed, failed, ignored) = outcome.counts();
    console.test_msg(&format!(
        "FAIL {tag} ({wall}) - the test stream did not finish reporting: {reason}. \
         Observed {passed} passed, {failed} failed, {ignored} ignored. The observation stream \
         stopped before it could establish a complete run."
    ));
    RunReport {
        outcome: Outcome::Fail,
        timed_out: false,
        failures: vec![Failure {
            kind: FailureKind::Harness,
            target: target.to_owned(),
            what: "incomplete test stream".to_owned(),
            record: None,
            loc: None,
            msg: Some(reason.to_owned()),
        }],
    }
}

fn cargo_harness_exit(line: &str) -> Option<&str> {
    let (_, suffix) = line
        .trim_start()
        .strip_prefix("process didn't exit successfully: `")?
        .rsplit_once("` (")?;
    suffix.strip_suffix(')')
}

fn cargo_harness_signal<'a>(stderr_lines: &[&'a str]) -> Option<&'a str> {
    stderr_lines
        .iter()
        .rev()
        .filter_map(|line| cargo_harness_exit(line))
        .find(|detail| detail.starts_with("signal: "))
}

/// A harness that failed as a process rather than through a test verdict.
///
/// For a directly run harness (`direct`) the status brokkr holds is the
/// harness's own, so the detail is read from it. Under cargo the status is
/// cargo's (101), so the detail comes from cargo's `process didn't exit
/// successfully: ... (signal: 6, SIGABRT: process abort signal)` line when
/// there is one. Tests still in flight are suspects based on self-reported
/// records. A crash before the first start names nothing.
pub(super) fn harness_failure(
    target: &str,
    status: &crate::output::Ending,
    direct: bool,
    stderr_lines: &[&str],
    in_flight: &[String],
) -> Failure {
    let detail = if direct || status.signal().is_some() {
        describe_harness_status(status)
    } else {
        cargo_harness_signal(stderr_lines)
            .or_else(|| {
                stderr_lines
                    .iter()
                    .rev()
                    .find_map(|line| cargo_harness_exit(line))
            })
            .map_or_else(
                || match status.exit_code() {
                    Some(code) => format!("cargo exited with code {code}"),
                    None => "cargo exited unsuccessfully".to_owned(),
                },
                str::to_owned,
            )
    };
    let msg = (!in_flight.is_empty()).then(|| {
        format!(
            "tests still in flight (suspects from the harness's own output): {}",
            in_flight.join(", ")
        )
    });
    Failure {
        kind: FailureKind::Harness,
        target: target.to_owned(),
        what: format!("test harness failed ({detail})"),
        record: None,
        loc: None,
        msg,
    }
}

/// A directly run harness's exit status in cargo's words (`signal: 6,
/// SIGABRT`, `exit status: 101`), so a crash reads the same whichever way the
/// harness was launched.
pub(super) fn describe_harness_status(status: &crate::output::Ending) -> String {
    if let Some(sig) = status.signal() {
        let name = match sig {
            libc::SIGABRT => ", SIGABRT",
            libc::SIGSEGV => ", SIGSEGV",
            libc::SIGBUS => ", SIGBUS",
            libc::SIGILL => ", SIGILL",
            libc::SIGFPE => ", SIGFPE",
            libc::SIGKILL => ", SIGKILL",
            libc::SIGTERM => ", SIGTERM",
            _ => "",
        };
        return format!("signal: {sig}{name}");
    }
    match status.exit_code() {
        Some(code) => format!("exit status: {code}"),
        None => "ended without an exit status".to_owned(),
    }
}

/// The FAIL footer: one line for a single failure, a counted header and one
/// line per failure otherwise.
///
/// A lone failing test leads with its own full name (`test_tag`), not the
/// user's filter: that is the identity a reader acts on. Only when it is the
/// sole failure - a test failure beside a harness failure keeps the
/// filter-led form, since the harness failure has no test name to lead with.
pub(super) fn print_fail_footer(
    console: &ConsoleSession,
    tag: &str,
    test_tag: Option<&TestTag<'_>>,
    wall: &str,
    failures: &[Failure],
) {
    if let [only] = failures
        && only.kind == FailureKind::Test
        && let Some(test_tag) = test_tag
    {
        let detail = match (&only.msg, &only.loc) {
            (Some(m), Some(l)) => format!(" - {m} @ {l}"),
            (Some(m), None) => format!(" - {m}"),
            (None, Some(l)) => format!(" - @ {l}"),
            (None, None) => String::new(),
        };
        console.test_msg(&format!("FAIL {}{detail}", test_tag(&only.what, wall)));
    } else if let [only] = failures {
        console.test_msg(&format!("FAIL {tag} ({wall}) - {}", only.describe()));
    } else {
        console.test_msg(&format!(
            "FAIL {tag} ({wall}) - {} failures:",
            failures.len()
        ));
        for f in failures {
            console.test_msg(&format!("  {}", f.describe()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ProcessVerdict;
    use test_runner::{ExecutionOutcome, ObsEvent, StreamEnd, StreamSource, TestResult};

    #[test]
    fn duplicate_starts_group_across_streams_and_keep_the_original_detail() {
        let duplicate = |id, name: &str| {
            let mut outcome = ExecutionOutcome::default();
            let mut send = |event| outcome.observe_event(id, StreamSource::Process, &event);
            send(ObsEvent::SuiteStarted { test_count: 2 });
            send(ObsEvent::Started { name: name.into() });
            send(ObsEvent::Started { name: name.into() });
            outcome
                .record_reasons()
                .into_iter()
                .map(|reason| record_failure("lib", reason))
                .collect::<Vec<_>>()
        };
        let state = RepeatState::default();
        let name = "a|b\nstream 12 (x)";
        let first = duplicate(41, name);
        assert_eq!(first.len(), 1);
        assert!(first[0].what.contains("stream 41 "));
        assert!(first[0].record.is_some());
        let mut reports = Vec::new();
        for id in 41..44 {
            let failures = duplicate(id, name);
            assert_eq!(state.first_sighting(&failure_set_key(&failures)), id == 41);
            let mut report = RunReport::bare(Outcome::Fail);
            report.failures = failures;
            reports.push(SweepReport {
                sweep: 0,
                label: None,
                report,
            });
        }
        let summary = format_repeat_summary(&reports);
        assert_eq!(summary.len(), 2);
        assert!(summary[1].contains("3x "));
        assert!(summary[1].contains("stream 41 "));
        assert_ne!(
            failure_set_key(&first),
            failure_set_key(&duplicate(42, "b"))
        );
    }

    const E0425: &str = "error[E0425]: cannot find value `x` in this scope\n --> src/lib.rs:3:5\n";

    #[test]
    fn a_doc_build_failure_reports_its_diagnostics_then_the_verdict() {
        let report = doc_build_failure("pkg::name [doc]", "1.2s", E0425);
        assert_eq!(report.verdict, "BUILD FAILED pkg::name [doc] (1.2s)");
        assert_eq!(
            report.diagnostics,
            cargo_filter::filter_test_build_failure(E0425)
        );
        assert!(report.diagnostics.contains("cannot find value"));
        // Unparsed stderr still has something to show.
        assert!(!doc_build_failure("pkg", "0s", "").diagnostics.is_empty());
    }

    #[test]
    fn a_doc_build_failure_collapses_only_within_its_sweep() {
        // `run_ready` builds one state per sweep.
        let (sweep_a, sweep_b) = (RepeatState::default(), RepeatState::default());
        let same = doc_build_failure("a run 1/3", "1s", E0425);
        let repeat = doc_build_failure("a run 2/3", "2s", E0425);
        let changed = doc_build_failure("a run 3/3", "1s", "error: could not compile `pkg`\n");
        assert!(sweep_a.first_build_failure(&same.diagnostics));
        assert!(!sweep_a.first_build_failure(&repeat.diagnostics));
        assert!(
            sweep_b.first_build_failure(&same.diagnostics),
            "another sweep failing the same way still shows its diagnostics"
        );
        assert!(sweep_a.first_build_failure(&changed.diagnostics));
    }

    #[test]
    fn an_expired_test_budget_exits_as_a_test_failure() {
        let console = &crate::output::ConsoleSession::new();
        let result = Err(stop_for_budget(console, &[], 1));
        let verdict = ProcessVerdict::from_result(&result);
        assert!(matches!(verdict, ProcessVerdict::SilentExit(1)));
    }

    #[test]
    fn cargo_build_status_wins_when_banners_are_missing() {
        let passed = r#"{"reason":"build-finished","success":true}"#;
        let failed = r#"{"reason":"build-finished","success":false}"#;
        let error = "error[E0425]: cannot find value";
        assert!(cargo_build_failed(
            check_cmd::cargo_build_status([failed]),
            &[]
        ));
        assert!(!cargo_build_failed(
            check_cmd::cargo_build_status([passed]),
            &[error]
        ));
        assert!(!cargo_build_failed(
            check_cmd::cargo_build_status([passed, failed]),
            &[error],
        ));
    }

    #[test]
    fn stderr_fallback_requires_an_error_and_no_launch_marker() {
        let error = "error[E0425]: cannot find value";
        for marker in [
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.10s",
            "   Doc-tests my_crate",
            "     Running unittests src/lib.rs (/target/debug/deps/my_crate)",
        ] {
            assert!(!cargo_build_failed(None, &[marker, error]));
            assert!(!cargo_build_failed(None, &[error, marker]));
        }
        assert!(cargo_build_failed(
            None,
            &["   Compiling my_crate v0.1.0", error]
        ));
        assert!(!cargo_build_failed(
            None,
            &["error: test failed, to rerun pass `--doc`"]
        ));
    }

    #[test]
    fn cargo_machine_records_are_hidden_only_during_the_build() {
        let console = &crate::output::ConsoleSession::new();
        let artifact = r#"{"reason":"compiler-artifact","package_id":"example"}"#;
        let finished = r#"{"reason":"build-finished","success":true}"#;
        for (direct, expected) in [
            (false, vec!["build note", artifact]),
            (true, vec![artifact, "build note", finished, artifact]),
        ] {
            let sink = LineSink::default();
            let mut forward = test_stdout_forwarder(console, Some(LineSink::clone(&sink)), direct);
            for line in [artifact, "build note", finished, artifact] {
                forward(line.as_bytes());
            }
            assert!(sink.lock().is_ok_and(|lines| {
                lines
                    .iter()
                    .map(|(stream, line)| (*stream, line.as_slice()))
                    .eq(expected
                        .into_iter()
                        .map(|line| (output::Stream::Out, line.as_bytes())))
            }));
        }
    }

    #[test]
    fn equal_terminal_counts_do_not_prove_the_exact_test_ran() {
        let mut outcome = ExecutionOutcome::default();
        for event in [
            ObsEvent::SuiteStarted { test_count: 1 },
            ObsEvent::Started {
                name: "other".into(),
            },
            ObsEvent::Finished {
                name: "other".into(),
                result: TestResult::Ok,
            },
            ObsEvent::SuiteFinished {
                passed: 1,
                failed: 0,
                ignored: 0,
            },
            ObsEvent::StreamEnded {
                end: StreamEnd::Eof,
            },
        ] {
            outcome.observe_event(1, StreamSource::Process, &event);
        }
        assert_eq!(test_runner::lane_verdict(&outcome), LaneVerdict::Pass);
        let failure = discovery_mismatch("lib", &["wanted".into()], &outcome)
            .expect("same count with a substituted name must fail");
        assert_eq!(failure.kind, FailureKind::Harness);
        let detail = failure.msg.expect("name mismatch detail");
        assert!(detail.contains("wanted") && detail.contains("other"));
        assert!(discovery_mismatch("lib", &["other".into()], &outcome).is_none());
    }

    #[test]
    fn focused_runs_require_execution_of_every_match() {
        for passed in [0, 1] {
            let mut outcome = ExecutionOutcome::default();
            let mut listed = vec![String::from("skipped")];
            if passed == 1 {
                listed.push("ran".into());
            }
            let mut emit = |event| outcome.observe_event(1, StreamSource::Process, &event);
            emit(ObsEvent::SuiteStarted {
                test_count: listed.len() as u64,
            });
            for name in &listed {
                emit(ObsEvent::Started { name: name.clone() });
                emit(ObsEvent::Finished {
                    name: name.clone(),
                    result: if name == "skipped" {
                        TestResult::Ignored
                    } else {
                        TestResult::Ok
                    },
                });
            }
            emit(ObsEvent::SuiteFinished {
                passed,
                failed: 0,
                ignored: 1,
            });
            emit(ObsEvent::StreamEnded {
                end: StreamEnd::Eof,
            });
            assert_eq!(test_runner::lane_verdict(&outcome), LaneVerdict::Pass);
            let failure = discovery_mismatch("lib", &listed, &outcome).expect("ignored match");
            let detail = failure.msg.expect("ignored names");
            assert!(detail.contains("skipped") && !detail.contains("ran"));
        }
    }

    #[test]
    fn cargo_signal_detail_survives_an_ordinary_failure_exit() {
        let stderr = [
            "process didn't exit successfully: `rustdoc --test lib.rs` (signal: 6, SIGABRT)",
            "process didn't exit successfully: `rustdoc --test other.rs` (exit status: 101)",
        ];
        assert_eq!(cargo_harness_signal(&stderr), Some("signal: 6, SIGABRT"));
        assert_eq!(cargo_harness_signal(&stderr[1..]), None);
    }
}
