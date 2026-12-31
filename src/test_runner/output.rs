//! Libtest output parsing and compact test failure rendering.
//!
//! This belongs with test execution: it interprets harness suites, panic
//! output, and cargo's test-process failure wrapper. It reads no Cargo JSON
//! and never reads stderr as a build failure: whether the build phase ended
//! is its callers' decision, and they report a build failure themselves.

use super::printable;

mod parse;
use parse::ParsedTestResults;
pub(crate) use parse::{parse_test_output, parse_test_output_with_stderr};

#[cfg(test)]
mod failure_completeness_tests;
#[cfg(test)]
mod tests;

// Mark every line so even a quoted test run stays outside the parser's
// roster and survives a compact report. Raw reports already have the lines.
const REJECTED: &str = "brokkr: rejected libtest failure: ";

pub(super) fn rejected_failure(name: &str, text: &str) -> Vec<Vec<u8>> {
    let mut lines = vec![format!("{REJECTED}{name:?}").into_bytes()];
    lines.extend(
        printable(text)
            .lines()
            .map(|line| format!("{REJECTED}    {line}").into_bytes()),
    );
    lines
}

fn append_rejections(report: &mut String, lines: &[&str]) {
    for line in lines.iter().filter(|line| line.starts_with(REJECTED)) {
        report.push('\n');
        report.push_str(&printable(line));
    }
}

/// The report for a failed launch of a test binary or a library's rustdoc, one
/// line per failure.
///
/// Its stderr is wholly the binary's own: no cargo wraps it, so nothing on it
/// is cargo chatter to strip or a cargo crash line to parse, and a line such
/// as `Running cleanup failed` may be the reason. Only failed launches come
/// here, so a passing summary never stands alone: it says the run failed
/// anyway and replays all of stderr, as does a tally the roster falls short
/// of. The run's verdict, not its exit status, decides failure, so the
/// headline does not claim a nonzero exit.
///
/// On failure:
/// ```text
/// cargo test: 2 failures, 14 passed
///   FAILED foo::test_b src/lib.rs:15:9 assertion `left == right` failed
///   FAILED foo::test_c src/lib.rs:20:9 something went wrong
/// ```
///
/// With no summary and no attributable failure it headlines a run that
/// failed with no test summary and keeps both streams.
///
/// It never reads stderr as a build failure: what runs here was built before. An
/// error block on it is replayed as evidence, not labelled.
pub(crate) fn filter_test(stdout: &str, stderr: &str) -> TestReport {
    let lines: Vec<&str> = stdout.lines().collect();
    let parsed = parse_test_output(&lines);

    // All passed by libtest's count, and the run failed all the same: a
    // destructor that double-panics into SIGABRT, an at-exit nonzero. The
    // reason may be on stderr in any shape, so all of it shows.
    //
    // Gated on the COUNT, not on the roster: an empty failure list with a
    // non-zero `failed` tally means the parser could not attribute the
    // failures, not that there were none, and routing that to the compact
    // "all passed" summary is how a red run reads as green-ish.
    if parsed.failures.is_empty() && parsed.failed == 0 && parsed.is_complete() {
        let mut text = format!("{} - but the run failed", format_test_summary(&parsed));
        let stderr = whole_stderr(stderr);
        if !stderr.is_empty() {
            text.push_str(":\n");
            text.push_str(&stderr);
        }
        append_rejections(&mut text, &lines);
        return TestReport {
            text,
            replays_stderr: true,
        };
    }

    // Parser found no failures. Surface a FAILED line the parser missed, or
    // a harness-level abort - never silently succeed. Skipped when libtest
    // counted failures: those belong in the failure report below, which
    // states the tally and the unattributed shortfall.
    if parsed.failures.is_empty() && parsed.failed == 0 {
        let has_failed = stdout.lines().any(|l| l.contains("FAILED"));
        if has_failed {
            let mut raw = String::new();
            if !stderr.is_empty() {
                raw.push_str(stderr);
            }
            if !stdout.is_empty() {
                if !raw.is_empty() {
                    raw.push('\n');
                }
                raw.push_str(stdout);
            }
            return TestReport {
                text: raw,
                replays_stderr: true,
            };
        }
        // Every suite that printed a summary passed was handled above, so
        // here no suite reported one. Zero failures is not a count the
        // renderer observed, so the headline says so and both streams follow:
        // the reason (a rustdoc error behind `error: doctest failed`, a
        // binary's own fatal message, a harness wrapper) is on one of them.
        let mut out = "cargo test: the run failed with no test summary".to_owned();
        for stream in [stderr.trim(), stdout.trim()] {
            if !stream.is_empty() {
                out.push('\n');
                out.push_str(stream);
            }
        }
        return TestReport {
            text: out,
            replays_stderr: true,
        };
    }

    // Failures present - format as one-liners, and name a suite that was cut
    // short beside them: its failures before that are on the roster, but a list
    // that omits it reads as "these tests failed" when a whole harness died.
    let mut out = format_test_failures(&parsed, stderr);
    append_rejections(&mut out, &lines);
    for line in stdout
        .lines()
        .filter(|l| l.starts_with("brokkr: this test harness ended with its suite still open"))
    {
        out.push_str("\n  ");
        out.push_str(line);
    }
    TestReport {
        text: out,
        replays_stderr: parsed.failed > parsed.failures.len(),
    }
}

/// All of a launch's stderr with only its leading and trailing blank
/// lines dropped; a kept line keeps its trailing whitespace.
fn whole_stderr(stderr: &str) -> String {
    let mut lines: Vec<&str> = stderr.lines().collect();
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// What [`filter_test`] renders, and whether it replayed the whole of stderr,
/// so a caller that would add a stderr tail of its own knows the tail is
/// already there. An excerpt does not count: it drops lines a tail keeps.
#[derive(Debug)]
pub(crate) struct TestReport {
    pub(crate) text: String,
    pub(crate) replays_stderr: bool,
}

/// The last `max` lines, leading blanks dropped, of a directly launched binary's own
/// stderr, for a binary that ended by a signal. [`filter_test`] shows it only
/// where the roster falls short; whatever the binary wrote before it died (an abort guard's last
/// word, a panic in a destructor) is at its end. `None` when it wrote nothing.
pub(crate) fn signal_stderr_tail(stderr: &str, max: usize) -> Option<String> {
    let lines: Vec<&str> = stderr.trim_end().lines().collect();
    let start = lines.len().saturating_sub(max);
    let tail = &lines[start..];
    let first = tail.iter().position(|l| !l.trim().is_empty())?;
    let tail = &tail[first..];
    let mut out = if start > 0 {
        format!("stderr, last {} of {} lines:", tail.len(), lines.len())
    } else {
        "stderr:".to_owned()
    };
    for line in tail {
        out.push_str("\n  ");
        out.push_str(line);
    }
    Some(out)
}

/// Format parsed test results as a compact summary line.
fn format_test_summary(parsed: &ParsedTestResults) -> String {
    let mut parts = vec![format!("{} passed", parsed.passed)];
    if parsed.failed > 0 {
        parts.push(format!("{} failed", parsed.failed));
    }
    if parsed.ignored > 0 {
        parts.push(format!("{} ignored", parsed.ignored));
    }
    if parsed.filtered_out > 0 {
        parts.push(format!("{} filtered out", parsed.filtered_out));
    }

    let counts = parts.join(", ");
    let suite_text = if parsed.suites == 1 {
        "1 suite".to_string()
    } else {
        format!("{} suites", parsed.suites)
    };

    if let Some(d) = parsed.duration {
        format!("cargo test: {counts} ({suite_text}, {d:.2}s)")
    } else {
        format!("cargo test: {counts} ({suite_text})")
    }
}

/// Format parsed test failures as one-liner text output. `stderr` is shown
/// only when some failures could not be attributed to a name.
fn format_test_failures(parsed: &ParsedTestResults, stderr: &str) -> String {
    // The headline count is the larger of the parsed roster and libtest's own
    // tally - never the roster alone, which is what let "1 failure" head a run
    // with two tests down.
    let count = parsed.failed.max(parsed.failures.len());
    let mut result = format!(
        "cargo test: {count} failure{}\n",
        if count == 1 { "" } else { "s" }
    );
    for f in &parsed.failures {
        let mut line = format!("  FAILED {}", f.name);
        for part in [&f.location, &f.message].into_iter().flatten() {
            line.push(' ');
            line.push_str(part);
        }
        result.push_str(&printable(&line));
        result.push('\n');
    }

    // libtest's own `test result:` tally is the ground truth for HOW MANY
    // failed; the list above is only as complete as the output we could
    // parse. When they disagree the tally wins and the shortfall is stated,
    // so a reader never mistakes a short list for the whole story.
    //
    // The evidence rides along: the harness's stderr is the one handle a reader
    // has on failures libtest never named.
    if parsed.failed > parsed.failures.len() {
        result.push_str(&format!(
            "  (libtest counted {} failed; {} could not be attributed to a test name)\n",
            parsed.failed,
            parsed.failed - parsed.failures.len(),
        ));
        let excerpt = whole_stderr(stderr);
        if !excerpt.is_empty() {
            for line in excerpt.lines() {
                result.push_str("  ");
                result.push_str(line);
                result.push('\n');
            }
        }
    }

    // Newlines only: the last stderr line shown keeps its own whitespace.
    result.trim_end_matches('\n').to_string()
}
