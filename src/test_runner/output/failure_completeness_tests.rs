//! Failure rosters when a suite or its detail blocks are incomplete.

#![allow(clippy::unwrap_used)]
use super::{filter_test, parse_test_output, parse_test_output_with_stderr};

/// Two tests down, but only one produced a `---- name stdout ----`
/// detail block the parser could read. The `failures:` name list is the
/// authoritative roster and must fill in the rest - the defect was a
/// report headed "1 failure" while two tests were red.
const ONE_DETAIL_TWO_NAMED: &str = "\
running 2 tests
test alpha ... FAILED
test beta ... FAILED

failures:

---- alpha stdout ----
thread 'alpha' panicked at src/lib.rs:10:5:
boom

failures:
    alpha
    beta

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";

#[test]
fn the_name_list_completes_a_short_failure_roster() {
    let lines: Vec<&str> = ONE_DETAIL_TWO_NAMED.lines().collect();
    let parsed = parse_test_output(&lines);
    assert_eq!(parsed.failed, 2);
    let names: Vec<&str> = parsed.failures.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    // The one with a detail block keeps its location; the recovered one
    // is bare rather than absent.
    assert!(parsed.failures[0].location.is_some());
    assert!(parsed.failures[1].location.is_none());
}

#[test]
fn the_rendered_report_names_every_failing_test() {
    let out = filter_test(ONE_DETAIL_TWO_NAMED, "error: test failed").text;
    assert!(out.starts_with("cargo test: 2 failures"), "got: {out}");
    assert!(out.contains("FAILED alpha"), "got: {out}");
    assert!(out.contains("FAILED beta"), "got: {out}");
}

/// When nothing can be attributed to a name, the headline still reports
/// libtest's own tally and says so - never the shorter roster alone.
#[test]
fn an_unattributable_failure_is_counted_not_dropped() {
    let stdout = "\
running 3 tests

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
    let out = filter_test(stdout, "error: test failed, to rerun pass `-p a --test b`").text;
    assert!(out.starts_with("cargo test: 2 failures"), "got: {out}");
    assert!(out.contains("libtest counted 2 failed"), "got: {out}");
    // The binary cargo names is the reader's only handle on the unnamed
    // failures, and no hint may point at a flag that does not exist.
    assert!(out.contains("-p a --test b"), "got: {out}");
    assert!(!out.contains("--raw"), "got: {out}");
}

/// A harness that fails one test and then aborts in the next never
/// summarises, so its failures block is never rendered. The failed
/// verdict of that unclosed suite is the only record of the first failure,
/// and the stderr panic still supplies its message.
#[test]
fn a_crashed_suite_keeps_the_failures_it_reported_before_dying() {
    let stdout = "\
running 3 tests
test a::first ... FAILED
";
    let stderr = "\
thread 'a::first' panicked at src/a.rs:3:5:
boom
";
    let lines: Vec<&str> = stdout.lines().collect();
    let err: Vec<&str> = stderr.lines().collect();
    let parsed = parse_test_output_with_stderr(&lines, &err);
    assert!(!parsed.is_complete());
    assert_eq!(parsed.failures.len(), 1);
    assert_eq!(parsed.failures[0].name, "a::first");
    assert_eq!(parsed.failures[0].message.as_deref(), Some("boom"));
    assert_eq!(parsed.failures[0].location.as_deref(), Some("src/a.rs:3:5"));
}

/// A suite that was cut short is named beside the failures it reported.
#[test]
fn a_suite_left_open_is_named_beside_the_failures() {
    let stdout = "\
running 1 test
test a_fails ... FAILED

failures:
    a_fails

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
brokkr: this test harness ended with its suite still open; last test seen starting: b_aborts (a suspect - named by the harness's own output)
";
    let out = filter_test(stdout, "").text;
    assert!(out.contains("last test seen starting: b_aborts"), "{out}");
}

/// The verdicts stand in for a name list only for a suite that never
/// summarised. A passing test printing a verdict-shaped line into a suite
/// that finished adds nothing.
#[test]
fn a_verdict_line_in_a_finished_suite_adds_no_failure() {
    let stdout = "\
running 1 test
test fake::name ... FAILED
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
    let lines: Vec<&str> = stdout.lines().collect();
    let parsed = parse_test_output(&lines);
    assert!(parsed.is_complete());
    assert!(parsed.failures.is_empty());
}
