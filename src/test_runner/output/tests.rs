//! Parsing and rendering of single and multi-suite runs.

#![allow(
    clippy::unwrap_used,
    clippy::unwrap_in_result,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    clippy::too_many_arguments,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::approx_constant,
    clippy::needless_pass_by_value,
    clippy::let_underscore_must_use,
    clippy::useless_vec
)]
use super::parse::Completeness;
use super::*;

#[test]
fn test_all_pass_single_suite() {
    let stdout = "\
running 15 tests
test utils::test_a ... ok
test utils::test_b ... ok
test utils::test_c ... ok

test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
    let result = filter_test(stdout, "").text;
    assert_eq!(
        result,
        "cargo test: 15 passed (1 suite, 0.01s) - but the run failed"
    );
}

#[test]
fn test_all_pass_multi_suite() {
    let stdout = "\
running 50 tests
test result: ok. 50 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.45s

running 30 tests
test result: ok. 30 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.30s
";
    let result = filter_test(stdout, "").text;
    assert_eq!(
        result,
        "cargo test: 80 passed (2 suites, 0.75s) - but the run failed"
    );
}

#[test]
fn test_failure_one_liner() {
    let stdout = "\
running 5 tests
test foo::test_a ... ok
test foo::test_b ... FAILED
test foo::test_c ... ok

failures:

---- foo::test_b stdout ----
thread 'foo::test_b' panicked at 'assert_eq!(1, 2)', src/lib.rs:15:9

failures:
    foo::test_b

test result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
";
    let result = filter_test(stdout, "").text;
    assert!(result.contains("1 failure"), "got: {result}");
    assert!(result.contains("FAILED foo::test_b"), "got: {result}");
    // Should be one line per failure, not multi-line.
    let failure_lines: Vec<&str> = result
        .lines()
        .filter(|l| l.starts_with("  FAILED"))
        .collect();
    assert_eq!(failure_lines.len(), 1, "got: {result}");
}

/// A suite that started and never summarised must not read as a finished
/// run. Its zeros mean "never reported", and a caller that cannot tell the
/// difference calls a crashed harness an empty test selection.
#[test]
fn a_truncated_stream_is_incomplete_not_an_empty_run() {
    let lines = ["", "running 3 tests", "test a::one ... ok"];
    let parsed = parse_test_output(&lines);
    assert!(
        !parsed.is_complete(),
        "a suite with no summary is not complete"
    );
    assert_eq!(
        parsed.accounted(),
        0,
        "nothing was reported, so nothing is accounted"
    );
    match &parsed.completeness {
        Completeness::Incomplete { reason } => {
            assert!(reason.contains("announced"), "{reason}");
        }
        Completeness::Complete => panic!("expected Incomplete"),
    }
}

/// A summary with no suite that announced itself is just as inconsistent as
/// the reverse. A lone forged or malformed `test result:` line used to count
/// as a complete run, and test output could numerically compensate for a real
/// suite summary that never arrived.
#[test]
fn a_lone_summary_with_no_suite_is_incomplete() {
    let lines = [
        "test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
    ];
    let parsed = parse_test_output(&lines);
    assert!(
        !parsed.is_complete(),
        "a summary with no suite start describes no run"
    );
}

/// Silence is not agreement. No suite announced and none summarised is what
/// unrecognised output, an empty stream, or a harness that never started
/// looks like - and calling it complete would make every zero below a fact
/// about a run nobody observed.
#[test]
fn no_suite_at_all_is_incomplete_not_complete() {
    assert!(!parse_test_output(&[]).is_complete());
    assert!(!parse_test_output(&["my own harness says hello"]).is_complete());
}

/// The genuinely empty suite: it announced itself, summarised, and reported
/// nothing. Complete, and a real - if empty - run.
#[test]
fn a_legitimately_empty_suite_is_complete() {
    let lines = [
        "",
        "running 0 tests",
        "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s",
    ];
    let parsed = parse_test_output(&lines);
    assert!(parsed.is_complete());
    assert_eq!(parsed.accounted(), 0);
    assert_eq!(parsed.filtered_out, 0);
}

/// Several suites, all of which reported: complete, and the counts add up.
#[test]
fn every_suite_reporting_is_complete() {
    let lines = [
        "",
        "running 1 test",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.01s",
        "",
        "running 1 test",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s",
    ];
    let parsed = parse_test_output(&lines);
    assert!(parsed.is_complete());
    assert_eq!(parsed.suites, 2, "suites counts terminal summaries");
    assert_eq!(parsed.passed, 2);
    assert_eq!(parsed.filtered_out, 2);
}

#[test]
fn nocapture_failure_extracted_from_stderr_panic() {
    // The `brokkr test` shape: --nocapture means no `---- name
    // stdout ----` blocks; stdout carries the framing and `failures:`
    // sections, while the panic prints to *stderr* (rustc 1.73+
    // format with thread id). The FAIL footer needs
    // name/location/message recovered from stderr.
    let stdout = "\
running 1 test
some test output before the failure
FAILED

failures:

failures:
    test_cmd::tests::scratch

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
    let stderr = "\
thread 'test_cmd::tests::scratch' (2365348) panicked at src/test_cmd.rs:601:9:
assertion `left == right` failed: intentional failure
  left: 4
 right: 5
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
";
    let stdout_lines: Vec<&str> = stdout.lines().collect();
    let stderr_lines: Vec<&str> = stderr.lines().collect();
    let parsed = parse_test_output_with_stderr(&stdout_lines, &stderr_lines);
    assert_eq!(parsed.failed, 1);
    assert_eq!(parsed.failures.len(), 1, "expected inline-panic fallback");
    let f = &parsed.failures[0];
    assert_eq!(f.name, "test_cmd::tests::scratch");
    assert_eq!(f.location.as_deref(), Some("src/test_cmd.rs:601:9"));
    assert_eq!(
        f.message.as_deref(),
        Some("assertion `left == right` failed: intentional failure")
    );
}

#[test]
fn nocapture_caught_panic_in_passing_run_is_not_a_failure() {
    // A passing test that uses catch_unwind prints a panic line on
    // stderr. With 0 failed, the inline fallback must not fire -
    // run_one checks failures *before* the exit status.
    let stdout = "\
running 3 tests
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
    let stderr = "\
thread 'foo::probes_panic_path' (1234) panicked at src/probe.rs:10:5:
expected panic, caught fine
";
    let stdout_lines: Vec<&str> = stdout.lines().collect();
    let stderr_lines: Vec<&str> = stderr.lines().collect();
    let parsed = parse_test_output_with_stderr(&stdout_lines, &stderr_lines);
    assert_eq!(parsed.failed, 0);
    assert!(
        parsed.failures.is_empty(),
        "caught panic misread as failure"
    );
}

#[test]
fn nocapture_name_list_vets_stderr_panics_and_takes_last() {
    // One test catches a panic then fails with a second, fatal one;
    // another test's caught panic must not appear in failures. The
    // name list says only `foo::fails` failed; its *last* panic wins.
    let stdout = "\
running 2 tests
FAILED

failures:

failures:
    foo::fails

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
";
    let stderr = "\
thread 'foo::passes' (1) panicked at src/a.rs:1:1:
caught and ignored
thread 'foo::fails' (2) panicked at src/b.rs:5:5:
caught inside the test
thread 'foo::fails' (2) panicked at src/b.rs:9:9:
the fatal assertion
";
    let stdout_lines: Vec<&str> = stdout.lines().collect();
    let stderr_lines: Vec<&str> = stderr.lines().collect();
    let parsed = parse_test_output_with_stderr(&stdout_lines, &stderr_lines);
    assert_eq!(parsed.failures.len(), 1);
    let f = &parsed.failures[0];
    assert_eq!(f.name, "foo::fails");
    assert_eq!(f.location.as_deref(), Some("src/b.rs:9:9"));
    assert_eq!(f.message.as_deref(), Some("the fatal assertion"));
}

#[test]
fn nocapture_old_style_stderr_panic_parses_msg_and_loc() {
    // pre-1.73 format: message inline in quotes, location after.
    let stdout = "\
running 1 test
FAILED

failures:

failures:
    foo::old

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
    let stderr = "thread 'foo::old' panicked at 'assert_eq!(1, 2)', src/lib.rs:15:9\n";
    let stdout_lines: Vec<&str> = stdout.lines().collect();
    let stderr_lines: Vec<&str> = stderr.lines().collect();
    let parsed = parse_test_output_with_stderr(&stdout_lines, &stderr_lines);
    assert_eq!(parsed.failures.len(), 1);
    let f = &parsed.failures[0];
    assert_eq!(f.name, "foo::old");
    assert_eq!(f.location.as_deref(), Some("src/lib.rs:15:9"));
    assert_eq!(f.message.as_deref(), Some("assert_eq!(1, 2)"));
}

#[test]
fn detail_blocks_take_precedence_over_inline_panics() {
    // When the `----` blocks exist (capture mode), they're strictly
    // richer - the inline fallback must not fire or duplicate.
    let stdout = "\
thread 'foo::test_b' panicked at 'assert_eq!(1, 2)', src/lib.rs:15:9

failures:

---- foo::test_b stdout ----
thread 'foo::test_b' panicked at 'assert_eq!(1, 2)', src/lib.rs:15:9

failures:
    foo::test_b

test result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
";
    let lines: Vec<&str> = stdout.lines().collect();
    let parsed = parse_test_output(&lines);
    assert_eq!(parsed.failures.len(), 1);
    assert_eq!(parsed.failures[0].name, "foo::test_b");
}

#[test]
fn failures_in_every_suite_are_reported_not_just_the_first() {
    // The masking bug: cargo runs the lib unit tests and each
    // integration binary in one stream, and the section state used to
    // latch on the first suite - so a lib failure hid every failure
    // after it, exit code honest, list short. Both must be named.
    let stdout = "\
running 2 tests
test validator::tests::rejects_empty ... FAILED

failures:

---- validator::tests::rejects_empty stdout ----
thread 'validator::tests::rejects_empty' panicked at src/validator.rs:88:9:
assertion failed: parsed.is_err()

failures:
    validator::tests::rejects_empty

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 1 test
test provider_hints_prioritize_binance_for_perpetuals ... FAILED

failures:

---- provider_hints_prioritize_binance_for_perpetuals stdout ----
thread 'provider_hints_prioritize_binance_for_perpetuals' panicked at tests/provider_hints.rs:17:5:
assertion `left == right` failed

failures:
    provider_hints_prioritize_binance_for_perpetuals

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
";
    let lines: Vec<&str> = stdout.lines().collect();
    let parsed = parse_test_output(&lines);
    assert_eq!(parsed.suites, 2);
    assert_eq!(parsed.failed, 2);
    let names: Vec<&str> = parsed.failures.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "validator::tests::rejects_empty",
            "provider_hints_prioritize_binance_for_perpetuals",
        ],
        "second suite's failure was dropped from the rendered list",
    );
    assert_eq!(
        parsed.failures[1].location.as_deref(),
        Some("tests/provider_hints.rs:17:5"),
    );

    // ...and it survives the render, since that is what the user reads.
    let rendered = filter_test(stdout, "").text;
    assert!(rendered.contains("cargo test: 2 failures"), "{rendered}");
    assert!(
        rendered.contains("provider_hints_prioritize_binance_for_perpetuals"),
        "{rendered}",
    );
}

#[test]
fn suite_boundary_inside_a_captured_stdout_block_is_not_a_boundary() {
    // A test that prints `running ...` itself must not reset the
    // per-suite state mid-detail-block and split its own failure off.
    let stdout = "\
running 1 test

failures:

---- foo::chatty stdout ----
running the widget pipeline
thread 'foo::chatty' panicked at src/foo.rs:3:1:
boom

failures:
    foo::chatty

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
";
    let lines: Vec<&str> = stdout.lines().collect();
    let parsed = parse_test_output(&lines);
    assert_eq!(parsed.suites, 1);
    assert_eq!(parsed.failures.len(), 1);
    assert_eq!(parsed.failures[0].name, "foo::chatty");
    assert_eq!(
        parsed.failures[0].location.as_deref(),
        Some("src/foo.rs:3:1")
    );
}

#[test]
/// An error block on stderr after the build ended (a doctest rustdoc
/// rejected, a test tool's compiler run) is not read as a build failure:
/// the run headlines a missing summary and keeps both streams verbatim.
fn a_stderr_error_block_without_a_summary_keeps_both_streams() {
    let stderr = "\
error[E0425]: cannot find value `missing_symbol` in this scope
 --> src/lib.rs:3:13
  |
3 |     let _ = missing_symbol;
  |             ^^^^^^^^^^^^^^ not found in this scope

error: doctest failed, to rerun pass `-p pbfhogg --doc`
";
    let stdout = "running 2 tests\ntest src/lib.rs - a (line 1) ... ok\n";
    let report = filter_test(stdout, stderr);
    let result = &report.text;
    assert!(
        result.starts_with("cargo test: the run failed with no test summary\n"),
        "got: {result}"
    );
    assert!(
        result.contains("error[E0425]: cannot find value `missing_symbol` in this scope"),
        "got: {result}"
    );
    assert!(result.contains("error: doctest failed"), "got: {result}");
    assert!(
        result.contains("test src/lib.rs - a (line 1) ... ok"),
        "got: {result}"
    );
    assert!(!result.contains("0 failures"), "got: {result}");
    assert!(report.replays_stderr);
}

#[test]
fn a_direct_launchs_own_running_line_survives_the_fallback() {
    let result = filter_test("", "Running cleanup failed: permission denied\n").text;
    assert!(result.contains("Running cleanup failed"), "got: {result}");
}

#[test]
fn a_failed_doctest_after_a_passing_suite_surfaces_its_wrapper() {
    let stdout = "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
    let stderr = "error: doctest failed, to rerun pass `--doc`\n";
    let result = filter_test(stdout, stderr).text;
    assert!(result.contains("but the run failed:"), "got: {result}");
    assert!(result.contains("error: doctest failed"), "got: {result}");
}

/// A failed direct launch whose summary passed shows all of its stderr,
/// even a line with no harness marker shaped like a cargo status.
#[test]
fn a_direct_launch_with_a_passing_summary_replays_its_stderr() {
    let stdout = "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
    let report = filter_test(stdout, "\n     Running cleanup failed: EPERM  \n\n");
    assert_eq!(
        report.text,
        "cargo test: 1 passed (1 suite, 0.01s) - but the run failed:\n     Running cleanup failed: EPERM  "
    );
    assert!(report.replays_stderr);
    let report = filter_test(stdout, "");
    assert_eq!(
        report.text,
        "cargo test: 1 passed (1 suite, 0.01s) - but the run failed"
    );
    assert!(report.replays_stderr);
}

/// A direct launch's unattributed shortfall shows all of its stderr.
#[test]
fn a_direct_shortfall_keeps_every_stderr_line() {
    let stdout = "running 3 tests\n\ntest result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
    let report = filter_test(
        stdout,
        "Running cleanup failed\n    Finished teardown badly\n",
    );
    assert!(
        report.text.contains("  Running cleanup failed"),
        "{}",
        report.text
    );
    assert!(
        report.text.contains("      Finished teardown badly"),
        "{}",
        report.text
    );
    assert!(report.replays_stderr);
}

#[test]
fn an_empty_failed_run_never_headlines_zero_failures() {
    let result = filter_test("", "").text;
    assert_eq!(result, "cargo test: the run failed with no test summary");
}

#[test]
fn a_raw_replay_reports_that_it_carries_all_of_stderr() {
    let report = filter_test("weird FAILED line\n", "boom\n");
    assert!(report.replays_stderr);
    assert!(report.text.contains("boom"), "got: {}", report.text);
}

// brokkr#207: a direct launch has no cargo crash line, so the abort
// guard's own last word is all there is, and the tail keeps it.
#[test]
fn signal_stderr_tail_keeps_the_last_lines() {
    let line = "test v::apply: apply: no return within 15s; ending the test binary";
    let tail = super::signal_stderr_tail(&format!("\nnoise\n{line}\n"), 40)
        .expect("nonempty stderr has a tail");
    assert!(tail.starts_with("stderr:"), "got: {tail}");
    assert!(tail.ends_with(line), "got: {tail}");
    let long: String = (0..50).map(|i| format!("line {i}\n")).collect();
    let tail = super::signal_stderr_tail(&long, 3).expect("tail");
    assert_eq!(
        tail,
        "stderr, last 3 of 50 lines:\n  line 47\n  line 48\n  line 49"
    );
    assert!(super::signal_stderr_tail("\n \n", 40).is_none());
}
