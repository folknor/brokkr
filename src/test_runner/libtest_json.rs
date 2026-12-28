//! libtest JSON parsing and reconstruction into the human output shape.

use std::io::{self, Read};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use super::{
    BuildGate, FailureText, ObsEvent, ProtocolIssue, StreamEnd, StreamOutcome, StreamSource,
    StreamTap, TestResult, TestTracker,
};
use crate::process::pipe_capture::{self, PipeRead};
use serde_json::Value;

/// Line-buffered drain of the parallel runner's stdout, which is libtest's
/// JSON event stream (plus, in `--json` mode, cargo's own `{"reason":...}`
/// message lines).
///
/// Each line is fed to a [`JsonReconstructor`], which updates the shared
/// [`TestTracker`] (so the watchdog can age in-flight tests) and turns the JSON
/// events back into the human libtest text the downstream cargo parsers expect.
/// The reconstructed text - not the raw JSON - is what lands in `buf`; cargo
/// message lines and any non-JSON output pass through verbatim.
///
/// With a `boundary` gate, `on_drained` runs once, the first time the pipe is
/// idle after a shim [arrived](BuildGate::arrive): the arrival is loaded
/// first and the pipe polled fresh after it, so every byte cargo wrote
/// before spawning that shim has been read and forwarded. Its argument says
/// whether bytes after the last line feed were left unframed. Returns
/// whether the stream ended at EOF on a line boundary.
#[allow(clippy::too_many_arguments)] // One drain: its pipe, sinks, stop and boundary.
pub(super) fn drain_libtest_json<R, F, D>(
    mut pipe: R,
    buf: &Mutex<Vec<u8>>,
    tracker: &Mutex<TestTracker>,
    cancel: &AtomicBool,
    tap: Option<StreamTap>,
    boundary: Option<&BuildGate>,
    mut forward_line: F,
    mut on_drained: D,
) -> io::Result<bool>
where
    R: Read + std::os::fd::AsRawFd,
    F: FnMut(&[u8]),
    D: FnMut(bool),
{
    let mut recon = JsonReconstructor::new(tap);
    let emit = |out: &[Vec<u8>], buf: &Mutex<Vec<u8>>, forward_line: &mut F| {
        for text in out {
            if let Ok(mut b) = buf.lock() {
                b.extend_from_slice(text);
                b.push(b'\n');
            }
            forward_line(text);
        }
    };

    let mut read_buf = [0_u8; 4096];
    let mut line = Vec::<u8>::new();
    let mut boundary = boundary;
    let end = loop {
        let n = match pipe_capture::read_or_idle(&mut pipe, &mut read_buf, cancel) {
            Ok(None) => {
                if let Some(gate) = boundary
                    && gate.arrived()
                    && pipe_capture::is_idle(pipe.as_raw_fd())
                {
                    boundary = None;
                    on_drained(!line.is_empty());
                }
                continue;
            }
            Ok(Some(PipeRead::Data(n))) => n,
            Ok(Some(PipeRead::Eof)) => break Ok(StreamEnd::Eof),
            Ok(Some(PipeRead::Stopped)) => break Ok(StreamEnd::Cancelled),
            Err(error) => break Err(error),
        };
        for &byte in &read_buf[..n] {
            if byte == b'\n' {
                let out = recon.observe_bytes(&line, tracker);
                emit(&out, buf, &mut forward_line);
                line.clear();
            } else {
                line.push(byte);
            }
        }
    };
    let framed = line.is_empty();
    if !framed {
        let out = recon.unframed_bytes(&line);
        emit(&out, buf, &mut forward_line);
    }
    recon.report(ObsEvent::StreamEnded {
        end: end.as_ref().copied().unwrap_or(StreamEnd::ReadError),
    });
    end.map(|end| end == StreamEnd::Eof && framed)
}

/// Turns libtest's JSON event stream back into the human libtest text the
/// downstream parsers ([`super::output::parse_test_output`],
/// [`crate::test_runner::filter_test`]) expect, while driving the
/// [`TestTracker`] the watchdog ages.
///
/// libtest (nightly, `--format json`) emits one JSON object per line:
/// - `{"type":"suite","event":"started","test_count":N}`
/// - `{"type":"test","event":"started","name":"..."}`
/// - `{"type":"test","event":"ok"|"failed"|"ignored","name":"...","stdout":"..."}`
/// - `{"type":"suite","event":"ok"|"failed","passed":P,"failed":F,...}`
///
/// Failing tests are buffered until the suite summary, then rendered as
/// libtest's two-part `failures:` block (detail `---- name stdout ----` blocks
/// followed by the name list) so the parser recovers the panic messages exactly
/// as it does from a serial run.
#[derive(Default)]
pub(super) struct JsonReconstructor {
    /// (test name, failure text) for failures seen since the last suite
    /// summary, held back so they render as one block in libtest order.
    pub(super) failures: Vec<(String, FailureText)>,
    /// Where each recognised record is reported as a typed observation, when
    /// the caller asked for them. Only records parsed off the stream are
    /// reported - text this reconstructor synthesizes (a dead suite's closure)
    /// is display, never evidence.
    pub(super) tap: Option<StreamTap>,
    state: StreamOutcome,
}

/// Split a stdout line into any leading test output and a trailing libtest
/// event, or `None` when the line carries no event.
///
/// # Why a line can carry both
///
/// libtest writes each JSON record, newline included, as one write, and reserves
/// no boundary against whatever preceded it. A test that prints without a
/// trailing newline - `print!("breadcrumb")` - therefore produces
/// `breadcrumb{"type":"test","event":"ok",...}` on a single line. Requiring the
/// line to *start* with `{` dropped that event on the floor: the test stayed in
/// the tracker as in-flight, its duration inflated to the next transition, and
/// the per-test clock aged the wrong thing. This is reachable without
/// `--nocapture` and without malice, because libtest's capture installs Rust's
/// capture mechanism rather than redirecting the process's stdout descriptor, so
/// a `write!(std::io::stdout(), ..)` or a subprocess that inherited the
/// descriptor writes straight past it.
///
/// # Why right to left
///
/// Candidate boundaries are tried from the last `{` backwards. If test output
/// itself ends in JSON immediately before the real record, only the real
/// record's `{` parses cleanly through end-of-line, so the later boundary is the
/// correct one. Scanning left to right would hand the earlier, wrong object back.
///
/// An object with an unrelated schema is ordinary output. Libtest and test
/// code share the stdout descriptor, so a correctly shaped record in a
/// valid position is indistinguishable from a record emitted by libtest.
pub(super) fn trailing_record(line: &[u8]) -> Option<(&[u8], Value)> {
    for (start, byte) in line.iter().enumerate().rev() {
        if *byte == b'{'
            && let Ok(record) = serde_json::from_slice(&line[start..])
        {
            return Some((&line[..start], record));
        }
    }
    None
}

fn is_execution_record(value: &Value) -> bool {
    matches!(
        value.get("type").and_then(Value::as_str),
        Some("suite" | "test" | "bench")
    )
}

#[derive(Default)]
pub(super) struct SuiteSummary {
    passed: u64,
    failed: u64,
    ignored: u64,
    aborted: bool,
    measured: u64,
    filtered_out: u64,
    exec_time: f64,
}

impl SuiteSummary {
    pub(super) fn aborted(failed: u64) -> Self {
        Self {
            failed,
            aborted: true,
            ..Self::default()
        }
    }
}

struct Record {
    event: ObsEvent,
    /// Set when the event is a failed test.
    failure: Option<FailureText>,
    summary: Option<SuiteSummary>,
}

impl Record {
    fn decode(value: &Value) -> Result<Self, String> {
        let field = |key| format!("missing or invalid {key} field");
        let count = |key| {
            value
                .get(key)
                .and_then(Value::as_u64)
                .ok_or_else(|| field(key))
        };
        let name = || {
            value
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| field("name"))
        };
        let number = |key| {
            value
                .get(key)
                .and_then(Value::as_f64)
                .ok_or_else(|| field(key))
        };
        let kind = value["type"].as_str();
        let event = value.get("event").and_then(Value::as_str);
        let mut failure = None;
        let mut summary = None;
        let event = match (kind, event) {
            (Some("suite"), Some("started")) => ObsEvent::SuiteStarted {
                test_count: count("test_count")?,
            },
            (Some("suite"), Some(verb @ ("ok" | "failed"))) => {
                let parsed = SuiteSummary {
                    aborted: false,
                    passed: count("passed")?,
                    failed: count("failed")?,
                    ignored: count("ignored")?,
                    measured: count("measured")?,
                    filtered_out: count("filtered_out")?,
                    exec_time: if value.get("exec_time").is_some() {
                        number("exec_time")?
                    } else {
                        0.0
                    },
                };
                if (verb == "failed") != (parsed.failed != 0) {
                    return Err("the suite verdict disagrees with its failed count".into());
                }
                let event = ObsEvent::LibtestSuiteFinished {
                    passed: parsed.passed,
                    failed: parsed.failed,
                    ignored: parsed.ignored,
                    measured: parsed.measured,
                    filtered_out: parsed.filtered_out,
                };
                summary = Some(parsed);
                event
            }
            (Some("test"), Some("started")) => ObsEvent::Started { name: name()? },
            (Some("test"), Some("timeout")) => ObsEvent::SlowWarning { name: name()? },
            (Some("test"), Some(verb @ ("ok" | "failed" | "ignored"))) => {
                let result = match verb {
                    "ok" => TestResult::Ok,
                    "ignored" => TestResult::Ignored,
                    _ => TestResult::Failed,
                };
                let captured = value
                    .get("stdout")
                    .map(|stdout| {
                        stdout
                            .as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| field("stdout"))
                    })
                    .transpose()?;
                if result == TestResult::Failed {
                    failure = Some(failure_text(value, captured.unwrap_or_default()));
                }
                ObsEvent::Finished {
                    name: name()?,
                    result,
                }
            }
            (Some("bench"), None) if value.get("event").is_none() => {
                number("median")?;
                number("deviation")?;
                ObsEvent::Measured { name: name()? }
            }
            _ => return Err("unrecognised type and event combination".into()),
        };
        Ok(Self {
            event,
            failure,
            summary,
        })
    }
}

/// A failed record's output with libtest's own verdict after it. A
/// `should_panic` mismatch arrives as `message` and an overrun time limit as
/// `reason`, both beside `stdout`; libtest's console output appends the first
/// as a note, and so does this.
fn failure_text(value: &Value, mut text: String) -> FailureText {
    let captured = !text.trim().is_empty();
    for key in ["message", "reason"] {
        if let Some(note) = value.get(key).and_then(Value::as_str) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("note: ");
            text.push_str(note);
        }
    }
    FailureText {
        text: text.into(),
        captured,
    }
}

impl JsonReconstructor {
    pub(super) fn new(tap: Option<StreamTap>) -> Self {
        let source = tap
            .as_ref()
            .map_or(StreamSource::Process, StreamTap::source);
        Self {
            tap,
            state: StreamOutcome::for_source(source),
            failures: Vec::new(),
        }
    }

    pub(super) fn suite_open(&self) -> bool {
        self.state.suite_open()
    }

    pub(super) fn unframed_bytes(&self, line: &[u8]) -> Vec<Vec<u8>> {
        self.report_malformed_candidate(line, "record ended before its newline");
        vec![line.to_vec()]
    }

    fn report_malformed_candidate(&self, line: &[u8], message: &str) {
        let lossy = String::from_utf8_lossy(line);
        if trailing_record(lossy.as_bytes()).is_some_and(|(_, record)| is_execution_record(&record))
        {
            self.report(ObsEvent::RejectedLibtest {
                issue: ProtocolIssue::MalformedRecord {
                    detail: message.to_owned(),
                },
            });
        }
    }

    /// Decode and reduce one framed line before updating clocks or rendering.
    #[cfg(test)]
    pub(super) fn observe(
        &mut self,
        line: impl AsRef<[u8]>,
        tracker: &Mutex<TestTracker>,
    ) -> Vec<String> {
        self.observe_bytes(line.as_ref(), tracker)
            .into_iter()
            .map(|line| String::from_utf8_lossy(&line).into_owned())
            .collect()
    }

    pub(super) fn observe_bytes(
        &mut self,
        line: &[u8],
        tracker: &Mutex<TestTracker>,
    ) -> Vec<Vec<u8>> {
        let Some((prefix, value)) =
            trailing_record(line).filter(|(_, value)| is_execution_record(value))
        else {
            if std::str::from_utf8(line).is_err() {
                self.report_malformed_candidate(line, "record was not valid UTF-8");
            }
            return vec![line.to_vec()];
        };
        let record = match Record::decode(&value) {
            Ok(record) => record,
            Err(detail) => {
                self.report(ObsEvent::RejectedLibtest {
                    issue: ProtocolIssue::MalformedRecord { detail },
                });
                return vec![line.to_vec()];
            }
        };
        let accepted = self.state.accept(&record.event);
        let mut out = Vec::new();
        if !prefix.is_empty() {
            out.push(prefix.to_vec());
        }
        match accepted {
            Ok(()) => {
                if matches!(record.event, ObsEvent::Measured { .. }) {
                    // Keep libtest's measurement and optional throughput
                    // fields in the display output.
                    out.push(line[prefix.len()..].to_vec());
                }
                let mut generated = Vec::new();
                self.apply(record, tracker, &mut generated);
                out.extend(generated.into_iter().map(String::into_bytes));
            }
            Err(issue) => self.report(ObsEvent::RejectedLibtest { issue }),
        }
        out
    }

    fn apply(&mut self, record: Record, tracker: &Mutex<TestTracker>, out: &mut Vec<String>) {
        let event = record.event;
        if let ObsEvent::Finished { name, .. } = &event
            && let Some(failure) = &record.failure
        {
            self.failures.push((name.clone(), failure.clone()));
        }
        match &event {
            ObsEvent::SuiteStarted { test_count } => {
                self.failures.clear();
                if let Ok(mut t) = tracker.lock() {
                    t.observe_suite_start();
                }
                out.extend([String::new(), format!("running {test_count} tests")]);
            }
            ObsEvent::LibtestSuiteFinished { .. } => {
                if let Some(summary) = record.summary {
                    out.extend(self.render_suite_summary(&summary));
                }
            }
            ObsEvent::Started { name } => {
                if let Ok(mut t) = tracker.lock() {
                    t.observe_start(name.clone());
                }
            }
            ObsEvent::Finished { name, result } => {
                if let Ok(mut t) = tracker.lock() {
                    t.observe_result(name, *result != TestResult::Ignored);
                }
                let label = match result {
                    TestResult::Ok => "ok",
                    TestResult::Ignored => "ignored",
                    _ => "FAILED",
                };
                out.push(format!("test {name} ... {label}"));
            }
            ObsEvent::Measured { name } => {
                if let Ok(mut t) = tracker.lock() {
                    t.observe_result(name, true);
                }
            }
            _ => {}
        }
        match (&self.tap, record.failure) {
            (Some(tap), Some(failure)) => tap.emit_failure(event, failure),
            _ => self.report(event),
        }
    }

    fn report(&self, event: ObsEvent) {
        if let Some(tap) = &self.tap {
            tap.emit(event);
        }
    }

    /// Render a decoded or display-only suite summary.
    pub(super) fn render_suite_summary(&mut self, summary: &SuiteSummary) -> Vec<String> {
        let SuiteSummary {
            passed,
            failed,
            ignored,
            measured,
            filtered_out,
            exec_time,
            aborted,
        } = summary;
        let mut out = Vec::new();
        if !self.failures.is_empty() {
            out.push(String::new());
            out.push("failures:".to_owned());
            for (name, failure) in &self.failures {
                if !failure.text.is_empty() {
                    out.push(String::new());
                    out.push(format!("---- {name} stdout ----"));
                    // Indented, because the check's summary parser reads this
                    // block's structure at column 0 and a message can carry
                    // another test run's whole output.
                    for l in failure.text.lines() {
                        out.push(if l.is_empty() {
                            String::new()
                        } else {
                            format!("    {l}")
                        });
                    }
                }
            }
            out.push(String::new());
            out.push("failures:".to_owned());
            for (name, _) in &self.failures {
                out.push(format!("    {name}"));
            }
            out.push(String::new());
        }
        self.failures.clear();

        let verb = if *failed > 0 || *aborted {
            "FAILED"
        } else {
            "ok"
        };
        out.push(format!(
            "test result: {verb}. {passed} passed; {failed} failed; \
             {ignored} ignored; {measured} measured; {filtered_out} filtered out; \
             finished in {exec_time:.2}s"
        ));
        out
    }
}

#[cfg(test)]
#[test]
fn ordinary_output_keeps_invalid_bytes_and_cr() {
    let mut recon = JsonReconstructor::default();
    let tracker = Mutex::new(TestTracker::default());
    let raw = b"a\xff\r";
    assert_eq!(recon.observe_bytes(raw, &tracker), [raw.to_vec()]);
    assert_eq!(recon.unframed_bytes(raw), [raw.to_vec()]);
}
