//! `isolation = "process"` execution.
//!
//! `--test-threads=1` serializes tests inside one process per test binary;
//! it does not isolate them. Tests that touch process-global state (a
//! global logger) pass under CI's nextest - which runs process-per-test -
//! and fail in any shared-process libtest lane, because the first test's
//! init is still resident for the ninth. This path provides the guarantee
//! the tests actually need: the prepared plan holds each binary of the
//! sweep's prebuilt selection and the names its filters select
//! (`prepare_direct`), and the lane runs that exact binary once per selected
//! test. Re-entering cargo with -p changes the feature graph; re-entering
//! with the whole selection runs same-named tests in other binaries under one
//! wall cap. DirectRuntime supplies cargo's launch environment for the
//! prebuilt binary.

use std::path::Path;

use super::report::{failing_command, report_uncaptured_stderr};
use super::selection::Attempt;
use super::{
    BinaryUnit, ChargedTo, DirectRuntime, JournalRecord, LaneTap, PreparedLane, StreamOrigin,
    Termination, TerminationCause, TerminationScope, TestBinary, TestTiming, announce_sweep,
    cargo_line, describe_sweep, note_pkg_skipped, note_tests,
};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;
use crate::test_runner;

/// Run one prepared process-isolated sweep. Runs every test even after
/// failures (the per-test failure list is the point of the mode), returns
/// Ok(false) when any failed.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn run_isolated_sweep(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    prepared: &PreparedLane,
    tap: &LaneTap,
    commands: bool,
    mut timings: Option<&mut Vec<TestTiming>>,
) -> Result<bool, DevError> {
    // Doctests require a serial/doc-only carrier. This binary-only lane has
    // no doctest executable; carrier admission belongs to invocation planning,
    // as it does for parallel and nextest lanes.
    let env_refs = prepared.env.refs();

    announce_sweep(
        console,
        &format!(
            "test {}: {}",
            sweep.label,
            describe_sweep(
                sweep,
                true,
                attempt.selection(),
                attempt.described_features()
            )
        ),
        None,
        commands,
    );
    let mut plan = IsolatedPlan::default();
    for resolution in &prepared.resolutions {
        for binary in &resolution.binaries {
            plan.add_binary(
                console,
                binary,
                resolution.resolution.as_deref(),
                prepared.include_ignored,
            );
        }
    }
    let pkg_skipped = prepared.pkg_skipped;
    let ignored = plan.ignored;
    if plan.cases.is_empty()
        && (prepared.filtered_by_ignored
            || (ignored > 0 && !test_runner::LibtestArgs::has_filter(&prepared.libtest_extra)))
    {
        note_tests(console, 0, ignored, 0);
        note_pkg_skipped(console, pkg_skipped);
        super::report::defer_empty_unit(
            console,
            if ignored > 0 {
                format!("{} (all {ignored} ignored)", sweep.label)
            } else {
                sweep.label.clone()
            },
        );
        return Ok(true);
    }
    let Some(runnable) = plan_runnable(console, plan, pkg_skipped, &sweep.label) else {
        return Ok(false);
    };

    let (options, forwarded_ignored_mode) =
        test_runner::LibtestArgs::isolated_options(&prepared.libtest_extra)?;
    let add_include_ignored = prepared.include_ignored && !forwarded_ignored_mode;
    let ran = runnable.len();
    let mut failed = 0usize;
    for case in &runnable {
        let name = &case.name;
        // The harness too: the same name in two harnesses is two runs now.
        console.status(&format!(
            "test {}: {}/{} {name}",
            sweep.label, case.binary.package, case.binary.target
        ));
        let outcome = run_one_isolated_test(
            console,
            project_root,
            state_root,
            case,
            prepared.runtime_for(&case.resolution)?,
            add_include_ignored,
            &options,
            &env_refs,
            tap,
            commands,
            &sweep.label,
        )?;
        match outcome {
            // A blown budget stops the lane. Collapsing it into `Failed` made it
            // indistinguishable from an assertion failure, so the loop counted it
            // and ran the next selected test - and the next, and the next -
            // returning an ordinary failed-sweep result at the end. Whatever
            // wedged the killed test is still there for its successors to
            // inherit, and the contract says stop.
            IsolatedOutcome::TimedOut(report) => {
                record_isolated_timeout(tap, case);
                return Err(DevError::ReportedDiagnostic(report));
            }
            IsolatedOutcome::Failed => failed += 1,
            IsolatedOutcome::Passed(elapsed) => {
                if let Some(out) = timings.as_deref_mut()
                    && let Some(e) = elapsed
                {
                    out.push(TestTiming {
                        sweep: sweep.label.clone(),
                        name: name.clone(),
                        elapsed: e,
                    });
                }
            }
        }
    }

    let ignored_note = ignored_note(ignored);

    if failed > 0 {
        console.error(&format!(
            "{}: {failed} of {} process-isolated failed{ignored_note}",
            sweep.label,
            count_tests(ran)
        ));
        return Ok(false);
    }
    console.detail(&format!(
        "{}: {} process-isolated passed{ignored_note}{}",
        sweep.label,
        count_tests(ran),
        skip_note(pkg_skipped)
    ));
    note_tests(console, ran, ignored, 0);
    note_pkg_skipped(console, pkg_skipped);
    Ok(true)
}

/// Record an isolated case's timeout and the stop it causes. Two records,
/// because they are two facts: the deadline is charged to that one execution,
/// its test in its binary, so a same-named test in another binary of the
/// lane is not touched; and every case the lane will now never run is
/// stopped by a sibling's timeout, which is not its own.
fn record_isolated_timeout(tap: &LaneTap, case: &IsolatedCase) {
    for rec in isolated_timeout_records(tap.lane(), case) {
        tap.record(rec);
    }
}

/// The records [`record_isolated_timeout`] makes, for lane `lane`.
fn isolated_timeout_records(lane: usize, case: &IsolatedCase) -> [JournalRecord; 2] {
    [
        JournalRecord::Terminated(Termination {
            scope: TerminationScope::Lane,
            lane: Some(lane),
            stream: None,
            cause: TerminationCause::PerTestDeadline,
            test: Some(case.name.clone()),
            charged: Some(ChargedTo {
                resolution: case.resolution.clone(),
                unit: case.unit.clone(),
            }),
        }),
        JournalRecord::Terminated(Termination {
            scope: TerminationScope::Lane,
            lane: Some(lane),
            stream: None,
            cause: TerminationCause::SiblingTimeout,
            test: None,
            charged: None,
        }),
    ]
}

/// `", N ignored"` when any test was skipped as `#[ignore]`d, else empty.
fn ignored_note(n: usize) -> String {
    if n > 0 {
        format!(", {n} ignored")
    } else {
        String::new()
    }
}

/// `1 test` / `12 tests`.
fn count_tests(n: usize) -> String {
    if n == 1 {
        "1 test".into()
    } else {
        format!("{n} tests")
    }
}

enum IsolatedOutcome {
    /// Ran and passed; carries the test's own wall time when libtest
    /// reported one.
    Passed(Option<std::time::Duration>),
    /// Failed; already reported with its command. The lane keeps going, because
    /// a per-test failure list is the point of running isolated.
    Failed,
    /// Blew its time budget. Distinct from `Failed` because it ends the lane:
    /// see the loop in [`run_isolated_sweep`].
    TimedOut(output::ErrorReport),
}

/// The runnable binary/test pairs after lane exclusions.
fn plan_runnable(
    console: &ConsoleSession,
    plan: IsolatedPlan,
    pkg_skipped: usize,
    label: &str,
) -> Option<Vec<IsolatedCase>> {
    let runnable = plan.cases;

    if runnable.is_empty() {
        console.error(&format!(
            "sweep '{label}' enumerated zero runnable tests under its filters \
             and skips - a process-isolated lane that runs nothing must not \
             read as green"
        ));
        return None;
    }
    console.detail(&format!(
        "{label}: {}, one process each{}",
        count_tests(runnable.len()),
        skip_note(pkg_skipped)
    ));
    Some(runnable)
}

/// `", N pkg-skipped"` when a package-qualified skip excluded names.
fn skip_note(n: usize) -> String {
    if n > 0 {
        format!(", {n} pkg-skipped")
    } else {
        String::new()
    }
}

/// One test in one prebuilt harness.
struct IsolatedCase {
    binary: TestBinary,
    unit: BinaryUnit,
    resolution: Option<String>,
    name: String,
}

/// What a process-isolated sweep will run, from the prepared plan.
#[derive(Default)]
struct IsolatedPlan {
    cases: Vec<IsolatedCase>,
    ignored: usize,
}

impl IsolatedPlan {
    fn add_binary(
        &mut self,
        console: &ConsoleSession,
        binary: &super::PreparedBinary,
        resolution: Option<&str>,
        include_ignored: bool,
    ) {
        // Only selected names count: a qualified skip can leave names in
        // the ignored-only listing that no longer belong to this lane.
        for name in &binary.selected {
            if binary.executes(name, include_ignored) {
                self.cases.push(IsolatedCase {
                    binary: binary.binary.clone(),
                    unit: binary.unit.clone(),
                    resolution: resolution.map(str::to_owned),
                    name: name.clone(),
                });
            } else {
                self.ignored += 1;
                console.detail(&format!(
                    "SKIP {name} (#[ignore], lane runs without --include-ignored)"
                ));
            }
        }
    }
}

/// One prebuilt binary with one exact test, under the standard per-test cap.
fn isolated_args<'a>(name: &'a str, include_ignored: bool, options: &[&'a str]) -> Vec<&'a str> {
    let needs_separator = test_runner::LibtestArgs::needs_separator(name);
    let mut args = Vec::new();
    if !needs_separator {
        args.push(name);
    }
    args.extend(["--exact", "--test-threads=1"]);
    if include_ignored {
        args.push("--include-ignored");
    }
    args.extend_from_slice(options);
    if needs_separator {
        args.extend(["--", name]);
    }
    args
}

/// One process for one test. Its stream is attributed to exactly that test,
/// which is what lets a kill or a crash be charged to it.
#[allow(clippy::too_many_arguments)]
#[allow(
    clippy::too_many_lines,
    reason = "Keep one isolated test launch and its verdict together."
)]
fn run_one_isolated_test(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    case: &IsolatedCase,
    runtime: &DirectRuntime,
    add_include_ignored: bool,
    options: &[&str],
    env_refs: &[(&str, &str)],
    tap: &LaneTap,
    commands: bool,
    sweep_label: &str,
) -> Result<IsolatedOutcome, DevError> {
    let name = &case.name;
    let args = isolated_args(name, add_include_ignored, options);

    let launch = test_runner::Launch::Direct {
        program: &case.binary.executable,
    };
    let libtest = test_runner::LibtestArgs::from_argv(&args)?;
    let (cwd, env) = runtime.envelope(&case.binary, env_refs)?;
    let env_pairs: Vec<_> = env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_os_str()))
        .collect();
    let command = output::CommandLine {
        program: case.binary.executable.as_ref(),
        args: &libtest.render(),
        cwd: &cwd,
    }
    .with_environment(env_pairs.iter().map(|&(key, _)| key), &[]);
    cargo_line(console, commands, &command);
    let origin = StreamOrigin::Binary {
        resolution: case.resolution.clone(),
        unit: case.unit.clone(),
        one_test: Some(name.clone()),
    };
    let sink_origin = origin.clone();
    let sink = tap.sink(move |_| sink_origin.clone(), false);
    let observe = test_runner::Observe { sink: Some(sink) };
    let run = test_runner::run_libtest(
        console,
        launch,
        test_runner::LibtestInvocation {
            args: libtest,
            cwd: &cwd,
            state_root,
            env: &env_pairs,
            context: test_runner::RunContext::process(),
            abort: None,
        },
        test_runner::Ceilings::one_test(test_runner::TEST_TIMEOUT, name.clone()),
        &observe,
        |_| {},
        |_| {},
    );
    if let Err(DevError::Spawn { error, .. }) = &run {
        tap.record(JournalRecord::SpawnFailed {
            lane: tap.lane(),
            origin,
            detail: error.to_string(),
        });
    }
    tap.report_failures(console);
    let run = run?;

    // A wall kill, or a hung test: this process has exactly one selected test,
    // so the kill is attributed from the selection even if its output hid a
    // JSON event.
    let stdout = String::from_utf8_lossy(&run.captured.stdout);
    let stderr = String::from_utf8_lossy(&run.captured.stderr);
    if run.uncaptured_failure {
        let process = format!("{} running {name}", case.unit.id());
        report_uncaptured_stderr(console, sweep_label, &process, &stderr);
    }
    let failing = format!("failing command: {command}");
    let place = format!("in {}/{}", case.binary.package, case.binary.target);
    match test_runner::lane_verdict(&run.outcome) {
        test_runner::LaneVerdict::BudgetBlown => {
            let mut lines = vec![format!(
                "test '{name}' in {}/{} exceeded its time budget in sweep '{sweep_label}' - stopping",
                case.binary.package, case.binary.target
            )];
            if let Some(hung) = &run.hung {
                lines.push(test_runner::format_hung_test(hung, project_root));
            }
            lines.push(failing_command(console, &failing, ""));
            return Ok(IsolatedOutcome::TimedOut(console.report_errors(lines)));
        }
        test_runner::LaneVerdict::Stopped => return Err(DevError::Interrupted),
        test_runner::LaneVerdict::Fail => {
            console.error(&format!("FAIL {name}"));
            console.error(&failing_command(console, &failing, &place));
            console.error(&test_runner::filter_test(&stdout, &stderr).text);
            run.outcome
                .structural_reasons()
                .iter()
                .for_each(|r| console.error(&format!("test record: {r}")));
            return Ok(IsolatedOutcome::Failed);
        }
        test_runner::LaneVerdict::Incomplete => {
            console.error(&format!(
                "FAIL {name}: the observation stream did not report a complete run. The test may \
                 have stopped talking before it reported a result."
            ));
            console.error(&failing_command(console, &failing, &place));
            return Ok(IsolatedOutcome::Failed);
        }
        test_runner::LaneVerdict::Pass => {
            if let Err(reason) = selected_result(run.outcome.test_result(name)) {
                console.error(&format!("FAIL {name}: {reason}"));
                console.error(&failing_command(console, &failing, &place));
                return Ok(IsolatedOutcome::Failed);
            }
        }
    }

    // The roll-call: one line per test, into the run log. It used to print,
    // because this is the slowest-per-test lane in the run and so the one
    // where progress is worth watching - but a passing run's reader pays for
    // every line, and the live view is the status line's job: it names the
    // test in flight on a terminal, which is what the roll-call was for.
    let elapsed = selected_elapsed(name, &run.completed);
    match elapsed {
        Some(e) => console.detail(&format!("PASS {name} ({})", output::format_duration(e))),
        None => console.detail(&format!("PASS {name}")),
    }
    Ok(IsolatedOutcome::Passed(elapsed))
}

fn selected_result(result: Option<test_runner::TestResult>) -> Result<(), &'static str> {
    match result {
        Some(test_runner::TestResult::Ok) => Ok(()),
        Some(test_runner::TestResult::Ignored) => Err("the harness ignored this selected test"),
        Some(_) => Err("the harness reported a non-passing result"),
        None => Err("the invocation did not report this selected test's result"),
    }
}

fn selected_elapsed(
    name: &str,
    completed: &[(String, std::time::Duration)],
) -> Option<std::time::Duration> {
    completed
        .iter()
        .find(|(test, _)| test == name)
        .map(|(_, e)| *e)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{BinaryUnit, IsolatedCase, IsolatedPlan, isolated_args, plan_runnable};

    fn case(package: &str, executable: &str) -> IsolatedCase {
        let mut binary = crate::check_cmd::test_binary_for_tests(package, "test", "suite");
        binary.executable = executable.into();
        IsolatedCase {
            unit: BinaryUnit::of(&binary),
            binary,
            resolution: None,
            name: "same_name".into(),
        }
    }

    #[test]
    fn plan_keeps_same_named_tests_in_distinct_harnesses() {
        let console = &crate::output::ConsoleSession::new();
        let mut plan = IsolatedPlan::default();
        plan.cases.push(case("a", "/a/suite"));
        plan.cases.push(case("b", "/b/suite"));
        let runnable = plan_runnable(console, plan, 1, "sweep").expect("runnable plan");
        assert_eq!(runnable.len(), 2);
        assert_eq!(runnable[0].binary.executable, "/a/suite");
        assert_eq!(runnable[1].binary.executable, "/b/suite");
    }

    #[test]
    fn only_ignored_names_remain_after_listing_or_a_qualified_skip() {
        let console = &crate::output::ConsoleSession::new();
        let c = case("a", "/a/suite");
        let binary = crate::check_cmd::PreparedBinary {
            binary: c.binary,
            unit: c.unit,
            hash: String::new(),
            unlisted: None,
            selected: vec![c.name.clone()],
            ignored: [c.name].into(),
            benchmarks: Vec::new(),
            existence: None,
        };
        for skipped in [0, 1] {
            for include in [false, true] {
                let mut plan = IsolatedPlan::default();
                plan.add_binary(console, &binary, None, include);
                assert_eq!(plan.ignored, usize::from(!include));
                assert_eq!(
                    plan_runnable(console, plan, skipped, "sweep").is_some(),
                    include
                );
            }
        }
    }

    #[test]
    fn a_passing_suite_still_owes_the_selected_test_a_pass_and_its_own_timing() {
        use super::{selected_elapsed, selected_result};
        use crate::test_runner::TestResult;
        use std::time::Duration;

        assert!(selected_result(Some(TestResult::Ignored)).is_err());
        assert!(selected_result(None).is_err());
        assert!(selected_result(Some(TestResult::Ok)).is_ok());
        let elapsed = Duration::from_secs(2);
        let completed = [
            ("other".into(), Duration::ZERO),
            ("selected".into(), elapsed),
        ];
        assert_eq!(selected_elapsed("selected", &completed), Some(elapsed));
        assert_eq!(selected_elapsed("missing", &completed), None);
    }

    /// Binary A's `same_name` timing out is charged to A's execution alone.
    /// The lane-wide record used to carry only the test name, and B's queued
    /// `same_name` - same name, other binary, never started - read as timed
    /// out too; it is a sibling's timeout, unobserved.
    #[test]
    fn an_isolated_timeout_is_charged_to_its_binary_not_to_a_same_named_test() {
        use super::isolated_timeout_records;
        use crate::check_cmd::{
            AccountingPlan, Detail, Inventory, JournalRecord, LaneIdx, LaneKind, LaneRecord,
            Outcome, PairId, Resolution, StreamOrigin, reconcile,
        };
        use crate::test_runner::ObsEvent;
        let a = case("a", "/a/suite");
        let b = case("b", "/b/suite");
        let pair = |c: &IsolatedCase| PairId {
            shape: "s".into(),
            resolution: Resolution::Combined,
            unit: c.unit.clone(),
            test: c.name.clone().into(),
        };
        let plan = AccountingPlan {
            run_id: "t".into(),
            complete: true,
            lanes: vec![LaneRecord {
                inventory: Inventory::Prepared {
                    executions: vec![pair(&a), pair(&b)],
                    ignored_selected: Vec::new(),
                    outside_claim: Vec::new(),
                    artifacts: Vec::new(),
                    unlisted: Vec::new(),
                },
                ..LaneRecord::empty(
                    LaneIdx::new(0),
                    "isolated".into(),
                    LaneKind::Isolated,
                    "s".into(),
                )
            }],
            ..AccountingPlan::default()
        };
        let mut records = vec![JournalRecord::Observed {
            lane: 0,
            stream: 1,
            origin: StreamOrigin::Binary {
                resolution: None,
                unit: a.unit.clone(),
                one_test: Some(a.name.clone()),
            },
            event: ObsEvent::Started {
                name: a.name.clone(),
            },
        }];
        records.extend(isolated_timeout_records(0, &a));
        let r = reconcile(&plan, &records, true, Vec::new());
        let of = |c: &IsolatedCase| {
            let x = r
                .accounted
                .iter()
                .find(|x| x.id.pair.unit == c.unit)
                .expect("planned");
            (x.outcome, x.detail)
        };
        assert_eq!(of(&a), (Outcome::TimedOut, Some(Detail::PerTestDeadline)));
        assert_eq!(of(&b), (Outcome::Unobserved, Some(Detail::SiblingTimeout)));
    }

    #[test]
    fn one_case_selects_exactly_one_test_in_its_binary() {
        for name in ["module::case", "--", "-Z", "--list", "--test-threads=8"] {
            for ignored in [false, true] {
                let args = isolated_args(name, ignored, &["--nocapture"]);
                let rendered = crate::test_runner::LibtestArgs::from_argv(&args)
                    .expect("valid isolated invocation")
                    .render();
                let tokens: Vec<_> = rendered.iter().map(String::as_str).collect();
                let (options, selected) = if name.starts_with('-') {
                    let at = tokens
                        .iter()
                        .position(|arg| *arg == "--")
                        .expect("separator");
                    (&tokens[..at], &tokens[at + 1..])
                } else {
                    (&tokens[1..], &tokens[..1])
                };
                assert!(options.contains(&"--exact"));
                assert!(options.contains(&"--test-threads=1"));
                assert!(options.contains(&"--nocapture"));
                assert_eq!(options.contains(&"--include-ignored"), ignored);
                assert_eq!(selected, [name]);
            }
        }
    }
}
