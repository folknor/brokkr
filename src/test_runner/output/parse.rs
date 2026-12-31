//! Recover suite counts, failure rosters and panic details from libtest text.

/// Parse `"N <label>"` from a test result line.
fn parse_count(line: &str, label: &str) -> Option<usize> {
    let idx = line.find(label)?;
    let before = line[..idx].trim_end();
    let num_str = before.rsplit(|c: char| !c.is_ascii_digit()).next()?;
    num_str.parse().ok()
}

/// Parse "finished in N.NNs" from a test result line.
fn parse_duration(line: &str) -> Option<f64> {
    let marker = "finished in ";
    let idx = line.find(marker)?;
    let rest = &line[idx + marker.len()..];
    let end = rest.find('s')?;
    rest[..end].parse().ok()
}

/// A single parsed test failure.
#[derive(Clone)]
pub(crate) struct ParsedTestFailure {
    pub name: String,
    pub location: Option<String>,
    pub message: Option<String>,
}

/// Aggregated test results from one or more test suites.
pub(crate) struct ParsedTestResults {
    pub failures: Vec<ParsedTestFailure>,
    pub passed: usize,
    pub failed: usize,
    pub ignored: usize,
    pub filtered_out: usize,
    /// Number of suites whose *terminal* summary was observed.
    ///
    /// Terminal, not started: a process can report suite one in full and then
    /// die inside suite two, and a count of started suites would make that look
    /// finished. See [`Completeness`] for the part this number cannot carry.
    pub suites: usize,
    pub duration: Option<f64>,
    /// Whether the numbers above describe a run that actually finished
    /// reporting.
    ///
    /// Every count here defaults to zero, and zero is indistinguishable from
    /// "the run never said". That ambiguity is how a crashed harness reads as a
    /// clean empty run: `passed == 0 && failed == 0` looks exactly like "the
    /// filter matched nothing". Callers must consult this before drawing a
    /// conclusion from a zero.
    pub completeness: Completeness,
}

/// Whether a parsed run finished reporting, and if not, why not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Completeness {
    /// Every suite that started also reported a terminal summary.
    #[default]
    Complete,
    /// The stream stopped, or contradicted itself, before every started suite
    /// reported. The counts are whatever was observed up to that point - useful
    /// for a report, never sufficient for a verdict.
    Incomplete { reason: String },
}

impl ParsedTestResults {
    /// Whether these counts may be read as a finished run.
    pub fn is_complete(&self) -> bool {
        matches!(self.completeness, Completeness::Complete)
    }

    /// Tests actually accounted for. Meaningless unless [`Self::is_complete`].
    #[cfg(test)]
    pub fn accounted(&self) -> usize {
        self.passed + self.failed + self.ignored
    }
}

/// Parse cargo test stdout into structured results.
///
/// Handles each suite's two `failures:` sections (detail then name-list),
/// extracts panic locations and messages, and aggregates `test result:`
/// summary lines. The stream may carry many suites back to back - one per
/// test binary - and the section state resets at every `running N tests`,
/// so a failure in the second and later binaries is reported too.
/// Works on any iterator of lines - callers can pre-filter JSON lines out
/// before passing non-JSON lines here.
pub(crate) fn parse_test_output(lines: &[&str]) -> ParsedTestResults {
    parse_test_output_with_stderr(lines, &[])
}

/// Whether every suite that announced itself also reported a summary.
///
/// A suite that started and never summarised is the shape a crashed or killed
/// harness leaves behind, and it is exactly the shape that reads as a clean empty
/// run when only the counts are consulted: every total stays zero because nothing
/// reported them, which is indistinguishable from "the filter matched nothing".
/// Naming the difference is the whole point of [`Completeness`].
fn judge_completeness(started: usize, summarised: usize) -> Completeness {
    // Strict inequality both ways. Only rejecting `started > summarised` left two
    // holes: a lone forged or malformed `test result:` line counted as a complete
    // run, and a summary printed by test output could numerically compensate for
    // a suite summary that never arrived. If the two do not agree exactly, the
    // stream is not describing a run this parser can vouch for.
    if started != summarised {
        return Completeness::Incomplete {
            reason: format!(
                "{started} suite(s) announced themselves but {summarised} reported a summary - \
                 the stream is inconsistent, so its counts describe no run"
            ),
        };
    }
    // Zero of each is not agreement, it is silence: no suite ever announced
    // itself and none summarised, which is what unrecognised output, an empty
    // stream, or a harness that never started looks like. Complete would make
    // every count below a fact about a run that was never observed.
    if started == 0 {
        return Completeness::Incomplete {
            reason: "no test suite was observed at all - the output carries no libtest run".into(),
        };
    }
    Completeness::Complete
}

/// Like [`parse_test_output`], but also scans stderr for inline panic
/// lines. Rust panics print to *stderr*, so under `--nocapture` (no
/// captured `---- name stdout ----` blocks) the failure location and
/// message are only recoverable from there. The `failures:` name list
/// on stdout still vets which panics belong to actual failures.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)] // state-machine parser - splitting hurts clarity
pub(crate) fn parse_test_output_with_stderr(
    lines: &[&str],
    stderr_lines: &[&str],
) -> ParsedTestResults {
    let mut failures: Vec<ParsedTestFailure> = Vec::new();
    let mut summary_lines: Vec<String> = Vec::new();
    let mut in_failure_detail = false;
    let mut seen_failure_section = false;
    let mut current_name = String::new();
    let mut current_panic_loc = String::new();
    let mut current_panic_msg = String::new();
    // The location so far came from a panic on the test's own thread.
    let mut own_panic = false;
    // Under --nocapture there are no `---- name stdout ----` blocks (the
    // failure detail section is empty), so the loop below never collects
    // anything. The panic instead streams inline as
    // `thread '<name>' panicked at <loc>:` followed by the message line.
    // Collect those as a fallback; the thread name is the test name under
    // --test-threads=1.
    let mut inline_panics = InlinePanicCollector::default();
    // Names from the `failures:` name-list section, used to vet the
    // inline panics: a passing test may legitimately print panic lines
    // (`catch_unwind`), and only listed names actually failed.
    let mut failed_names: Vec<String> = Vec::new();
    let mut in_name_list = false;
    // Suites that announced themselves. Compared against the number that
    // summarised, to tell a finished run from a truncated one.
    let mut started_suites: usize = 0;
    // `test NAME ... FAILED` verdicts of the suite currently open, cleared at
    // every suite boundary and summary. What survives to the end belongs to a
    // suite that never summarised - a harness that crashed after failing some
    // tests. Its failures block was never rendered (the reconstructor holds it
    // for the summary), so these verdicts are the only record that those tests
    // failed. Consulted only for that unclosed suite: a verdict-shaped line a
    // passing test prints cannot add a failure to a run that finished.
    let mut open_suite_verdicts: Vec<String> = Vec::new();

    for line in lines {
        if line.starts_with(super::REJECTED) {
            continue;
        }
        // Start of a new test binary. Cargo concatenates every suite's
        // output into one stream and each suite prints its own *pair* of
        // `failures:` sections (detail, then name list), so the section
        // state is per-suite. Latching `seen_failure_section` across the
        // whole stream made suite 2's detail block parse as a name list,
        // and every failure after the first failing binary's was dropped
        // from the rendered list - the exit code stayed honest, so a red
        // run silently under-reported which tests failed.
        //
        // Guarded on `!in_failure_detail`: a captured `---- x stdout ----`
        // block can contain the test's own output, `running ...` included,
        // and that is not a suite boundary.
        let suite_start = line.starts_with("running ") && !in_failure_detail;
        if suite_start {
            started_suites += 1;
            flush_parsed_failure(
                &current_name,
                &current_panic_loc,
                &current_panic_msg,
                &mut failures,
            );
            current_name.clear();
            current_panic_loc.clear();
            current_panic_msg.clear();
            seen_failure_section = false;
            in_name_list = false;
            open_suite_verdicts.clear();
        }
        if line.starts_with("test result:") {
            open_suite_verdicts.clear();
        } else if !in_failure_detail
            && let Some(name) = line
                .strip_prefix("test ")
                .and_then(|rest| rest.strip_suffix(" ... FAILED"))
        {
            open_suite_verdicts.push(name.to_owned());
        }

        if suite_start
            || line.starts_with("running ")
            || (line.starts_with("test ") && line.ends_with("... ok"))
        {
            continue;
        }

        if *line == "failures:" {
            if !seen_failure_section {
                in_failure_detail = true;
                seen_failure_section = true;
            } else {
                in_failure_detail = false;
                in_name_list = true;
                flush_parsed_failure(
                    &current_name,
                    &current_panic_loc,
                    &current_panic_msg,
                    &mut failures,
                );
                current_name.clear();
                current_panic_loc.clear();
                current_panic_msg.clear();
            }
            continue;
        }

        if in_name_list {
            let t = line.trim();
            if t.is_empty() || line.starts_with("test result:") {
                in_name_list = false;
            } else {
                failed_names.push(t.to_string());
                continue;
            }
        }

        if in_failure_detail {
            if line.starts_with("test result:") {
                in_failure_detail = false;
                flush_parsed_failure(
                    &current_name,
                    &current_panic_loc,
                    &current_panic_msg,
                    &mut failures,
                );
                current_name.clear();
                current_panic_loc.clear();
                current_panic_msg.clear();
                summary_lines.push(line.to_string());
            } else if line.starts_with("---- ") && line.ends_with(" stdout ----") {
                flush_parsed_failure(
                    &current_name,
                    &current_panic_loc,
                    &current_panic_msg,
                    &mut failures,
                );
                current_name = line
                    .strip_prefix("---- ")
                    .unwrap_or("")
                    .strip_suffix(" stdout ----")
                    .unwrap_or("")
                    .to_string();
                current_panic_loc.clear();
                current_panic_msg.clear();
                own_panic = false;
            } else if line.contains("panicked at ") {
                // A message can quote another program's panic, which names
                // another thread. The one-liner stays a guess among panics
                // under the test's own name; the whole output is reported
                // from the record.
                let own = parse_inline_panic_line(line.trim_start())
                    .is_some_and(|(thread, _, _)| thread == current_name);
                if (own || !own_panic)
                    && let Some(idx) = line.find("panicked at ")
                {
                    own_panic = own;
                    let (loc, msg) = parse_panicked_at(&line[idx + "panicked at ".len()..]);
                    current_panic_loc = loc;
                    current_panic_msg = msg.unwrap_or_default();
                }
            } else if current_panic_msg.is_empty()
                && !current_panic_loc.is_empty()
                && !line.trim().is_empty()
            {
                current_panic_msg = line.trim().to_string();
            }
        }

        if !in_failure_detail {
            inline_panics.observe(line);
        }

        if !in_failure_detail && line.starts_with("test result:") {
            summary_lines.push(line.to_string());
        }
    }

    flush_parsed_failure(
        &current_name,
        &current_panic_loc,
        &current_panic_msg,
        &mut failures,
    );

    // Aggregate summary lines.
    let mut passed: usize = 0;
    let mut failed: usize = 0;
    let mut ignored: usize = 0;
    let mut filtered_out: usize = 0;
    let mut duration: f64 = 0.0;
    let mut has_duration = false;
    let mut suites: usize = 0;

    for line in &summary_lines {
        suites += 1;
        if let Some(n) = parse_count(line, "passed") {
            passed += n;
        }
        if let Some(n) = parse_count(line, "failed") {
            failed += n;
        }
        if let Some(n) = parse_count(line, "ignored") {
            ignored += n;
        }
        if let Some(n) = parse_count(line, "filtered out") {
            filtered_out += n;
        }
        if let Some(d) = parse_duration(line) {
            duration += d;
            has_duration = true;
        }
    }

    // The suite still open at the end never summarised, so its failed tests
    // reached no name list: its verdicts stand in for one. See
    // `open_suite_verdicts` for why nothing else consults them.
    let unclosed_failures = started_suites > suites && !open_suite_verdicts.is_empty();
    if unclosed_failures {
        for name in open_suite_verdicts {
            if !failed_names.contains(&name) {
                failed_names.push(name);
            }
        }
    }

    // --nocapture fallback: no `---- name stdout ----` blocks, so the
    // detail section yielded nothing, but the stream carried inline
    // panics. Gated on a failure being on record - a summary's count or an
    // unclosed suite's verdict - because a *passing* test can print
    // panic lines too (`catch_unwind`). When the name-list section is
    // present, vet by name and take the *last* panic per failing test
    // (a caught panic may precede the fatal one); fall back to the raw
    // inline list only if no name matched (thread-name mismatch).
    if failures.is_empty() && (failed > 0 || unclosed_failures) {
        // Panic lines live on stderr; run them through their own
        // collector (the message line follows its panic line within the
        // same stream) and pool with any stdout-side hits before vetting.
        let mut stderr_panics = InlinePanicCollector::default();
        for line in stderr_lines {
            stderr_panics.observe(line);
        }
        inline_panics.panics.extend(stderr_panics.panics);
        failures = inline_panics.into_failures(&failed_names);
    }

    // The detail sections are best-effort - a suite can fail a test whose
    // `---- name stdout ----` block the parser never saw (an aborted suite
    // truncating the stream, a detail block nested inside another test's
    // captured output, a libtest format we don't model). The `failures:`
    // NAME LIST is the authoritative roster, so anything it names that the
    // detail pass missed is appended bare rather than dropped. Filtering
    // failing tests out of a failure report is how a red run under-reports
    // which tests are down while the exit code stays honest.
    complete_roster(&mut failures, &failed_names);

    let completeness = judge_completeness(started_suites, suites);

    ParsedTestResults {
        failures,
        passed,
        failed,
        ignored,
        filtered_out,
        suites,
        duration: if has_duration { Some(duration) } else { None },
        completeness,
    }
}

/// Append every `failures:`-name-list entry the detail pass did not already
/// account for, as a bare name with no location or message.
///
/// Skipped when the `--nocapture` fallback fell back to raw thread names
/// (nothing it produced is on the roster): there the existing entries describe
/// the same failures under a different naming, so appending the roster on top
/// would double-count them.
fn complete_roster(failures: &mut Vec<ParsedTestFailure>, failed_names: &[String]) {
    let comparable = failures.is_empty()
        || failures
            .iter()
            .any(|f| failed_names.iter().any(|n| n == &f.name));
    if !comparable {
        return;
    }
    for name in failed_names {
        if !failures.iter().any(|f| &f.name == name) {
            failures.push(ParsedTestFailure {
                name: name.clone(),
                location: None,
                message: None,
            });
        }
    }
}

/// Collects `thread '<name>' panicked at <loc>:` lines streamed outside
/// the failure-detail section, plus the message line that follows in the
/// rustc 1.73+ format. Feeds the --nocapture fallback in
/// [`parse_test_output`].
#[derive(Default)]
struct InlinePanicCollector {
    panics: Vec<ParsedTestFailure>,
    awaiting_msg: bool,
}

impl InlinePanicCollector {
    fn observe(&mut self, line: &str) {
        if let Some((name, loc, msg)) = parse_inline_panic_line(line) {
            self.awaiting_msg = msg.is_none();
            self.panics.push(ParsedTestFailure {
                name,
                location: Some(loc),
                message: msg,
            });
            return;
        }
        if self.awaiting_msg && !line.trim().is_empty() {
            // First non-blank line after `panicked at <loc>:` is the
            // panic message - unless it's libtest's own verdict line
            // (a panic with an empty message glues straight to it).
            self.awaiting_msg = false;
            let trimmed = line.trim();
            if !matches!(trimmed, "ok" | "FAILED" | "ignored")
                && let Some(last) = self.panics.last_mut()
            {
                last.message = Some(trimmed.to_string());
            }
        }
    }

    /// Resolve into the failure list: vet by the `failures:` name list
    /// when present, taking the *last* panic per failing test (a caught
    /// panic may precede the fatal one); fall back to the raw inline
    /// list only if no name matched (thread-name mismatch).
    fn into_failures(self, failed_names: &[String]) -> Vec<ParsedTestFailure> {
        let vetted: Vec<ParsedTestFailure> = failed_names
            .iter()
            .filter_map(|n| self.panics.iter().rfind(|p| &p.name == n).cloned())
            .collect();
        if vetted.is_empty() {
            self.panics
        } else {
            vetted
        }
    }
}

/// Parse the tail of a `panicked at ` line into (location, message).
///
/// Two rustc shapes:
/// - pre-1.73: `panicked at 'msg', src/lib.rs:15:9` - message inline,
///   location after the closing quote;
/// - 1.73+: `panicked at src/lib.rs:15:9:` - location only, message on
///   the following line(s).
fn parse_panicked_at(rest: &str) -> (String, Option<String>) {
    let rest = rest.trim_end().trim_end_matches(':');
    if let Some(body) = rest.strip_prefix('\'')
        && let Some(end_quote) = body.find('\'')
    {
        let msg = body[..end_quote].to_string();
        let loc = body[end_quote + 1..].trim_start_matches(", ").to_string();
        return (loc, Some(msg));
    }
    (rest.to_string(), None)
}

/// Parse a streamed (non-detail-section) panic line:
/// `thread '<name>' panicked at <loc>:` - rustc 1.73+ also inserts the
/// thread id: `thread '<name>' (12345) panicked at <loc>:`. Returns
/// (test name, location, inline message if the pre-1.73 shape).
fn parse_inline_panic_line(line: &str) -> Option<(String, String, Option<String>)> {
    let rest = line.strip_prefix("thread '")?;
    let (name, after) = rest.split_once('\'')?;
    if name.is_empty() {
        return None;
    }
    let idx = after.find("panicked at ")?;
    let (loc, msg) = parse_panicked_at(&after[idx + "panicked at ".len()..]);
    if loc.is_empty() {
        return None;
    }
    Some((name.to_string(), loc, msg))
}

fn flush_parsed_failure(
    name: &str,
    panic_loc: &str,
    panic_msg: &str,
    failures: &mut Vec<ParsedTestFailure>,
) {
    if name.is_empty() {
        return;
    }
    failures.push(ParsedTestFailure {
        name: name.to_string(),
        location: if panic_loc.is_empty() {
            None
        } else {
            Some(panic_loc.to_string())
        },
        message: if panic_msg.is_empty() {
            None
        } else {
            Some(panic_msg.to_string())
        },
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn parse_count_works() {
        let line = "test result: ok. 15 passed; 0 failed; 3 ignored; 0 measured; 2 filtered out";
        assert_eq!(parse_count(line, "passed"), Some(15));
        assert_eq!(parse_count(line, "failed"), Some(0));
        assert_eq!(parse_count(line, "ignored"), Some(3));
        assert_eq!(parse_count(line, "filtered out"), Some(2));
    }

    #[test]
    fn parse_duration_works() {
        let line = "test result: ok. 15 passed; finished in 0.45s";
        assert!((parse_duration(line).unwrap() - 0.45).abs() < 0.001);
    }
}
