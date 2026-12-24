//! What the engine lane prints, from the engine's typed events. The engine's
//! own reporter is not used: it prints a line per passing test, writes past
//! the run log, and cannot say which failure a truncated reader lost.
//!
//! A pass goes to the run log only. A failure prints at once with everything
//! the test wrote, so a run killed later still shows it, and the lane closes
//! with a roster naming every failure again. A test the lane's own stop cut
//! down is not a failure and only the log names it.

use nextest_runner::{
    output_spec::LiveSpec,
    reporter::events::{
        ChildExecutionOutputDescription, ChildOutputDescription, ExecuteStatus,
        ExecutionResultDescription,
    },
};

use crate::check_cmd::TestTiming;
use crate::output::{self, ConsoleSession};
use crate::test_runner::TestResult;

pub(super) struct LaneReport<'a> {
    console: &'a ConsoleSession,
    label: &'a str,
    /// Tests the lane selected.
    total: usize,
    finished: usize,
    interrupted: usize,
    /// One line per failed or timed-out test, in the order they finished.
    failed: Vec<String>,
    timings: Option<&'a mut Vec<TestTiming>>,
}

impl<'a> LaneReport<'a> {
    pub(super) fn new(
        console: &'a ConsoleSession,
        label: &'a str,
        total: usize,
        timings: Option<&'a mut Vec<TestTiming>>,
    ) -> Self {
        Self {
            console,
            label,
            total,
            finished: 0,
            interrupted: 0,
            failed: Vec::new(),
            timings,
        }
    }

    /// `test` is the test's display name, binary included.
    pub(super) fn started(&self, test: &str) {
        self.console.status(&format!(
            "test {}: {}/{} {test}",
            self.label, self.finished, self.total
        ));
    }

    /// `name` is the bare test name the timing list carries, as on every
    /// other lane.
    pub(super) fn finished(
        &mut self,
        test: &str,
        name: &str,
        result: TestResult,
        status: &ExecuteStatus<LiveSpec>,
    ) {
        let took = output::format_duration(status.time_taken);
        if result == TestResult::Interrupted {
            self.interrupted += 1;
            self.console.detail(&format!("INTERRUPTED {test} ({took})"));
            return;
        }
        self.finished += 1;
        if let Some(out) = self.timings.as_deref_mut() {
            out.push(TestTiming {
                sweep: self.label.to_owned(),
                name: name.to_owned(),
                elapsed: status.time_taken,
            });
        }
        if result == TestResult::Ok {
            if matches!(status.result, ExecutionResultDescription::Leak { .. }) {
                self.console.warn(&format!(
                    "LEAK {test} ({took}): passed, but a process it started still held its \
                     output open"
                ));
            } else {
                self.console.detail(&format!("PASS {test} ({took})"));
            }
            return;
        }
        let headline = format!("{test} ({took}): {}", describe_failure(&status.result));
        let mut lines = vec![format!("FAIL {headline}")];
        lines.extend(captured_output(&status.output));
        self.console.report_errors(lines);
        self.failed.push(headline);
    }

    /// Name every failure once more, as the last thing the lane prints.
    pub(super) fn close(&self) {
        if self.failed.is_empty() {
            return;
        }
        let mut head = format!(
            "test {}: {} of {} failed",
            self.label,
            self.failed.len(),
            output::count(self.finished, "finished test")
        );
        if self.interrupted > 0 {
            head.push_str(&format!(", {} interrupted", self.interrupted));
        }
        let not_run = self.total.saturating_sub(self.finished + self.interrupted);
        if not_run > 0 {
            head.push_str(&format!(", {not_run} not run"));
        }
        let mut lines = vec![head];
        lines.extend(self.failed.iter().map(|line| format!("  FAIL {line}")));
        self.console.report_errors(lines);
    }
}

fn describe_failure(result: &ExecutionResultDescription) -> String {
    match result {
        ExecutionResultDescription::Fail { failure, .. } => failure.to_string(),
        ExecutionResultDescription::Timeout { .. } => "exceeded its time budget".into(),
        ExecutionResultDescription::ExecFail => "could not be executed".into(),
        ExecutionResultDescription::Leak { .. } => {
            "a process it started still held its output open".into()
        }
        other => other.as_static_str().into(),
    }
}

/// Everything the test wrote, whole: a panic message can carry a program's
/// entire output, and cutting it loses the evidence of a rare failure.
fn captured_output(output: &ChildExecutionOutputDescription<LiveSpec>) -> Vec<String> {
    let mut lines = Vec::new();
    let mut section = |title: &str, text: &str| {
        let text = text.trim_end();
        if !text.trim().is_empty() {
            lines.push(format!("--- {title}\n{text}"));
        }
    };
    match output {
        ChildExecutionOutputDescription::Output { output, errors, .. } => {
            match output {
                ChildOutputDescription::Split { stdout, stderr } => {
                    if let Some(stdout) = stdout {
                        section("stdout", stdout.as_str_lossy());
                    }
                    if let Some(stderr) = stderr {
                        section("stderr", stderr.as_str_lossy());
                    }
                }
                ChildOutputDescription::Combined { output } => {
                    section("output", output.as_str_lossy());
                }
                ChildOutputDescription::NotLoaded => {}
            }
            if let Some(errors) = errors {
                section("engine error", &errors.to_string());
            }
        }
        ChildExecutionOutputDescription::StartError(error) => {
            let mut text = error.to_string();
            let mut source = std::error::Error::source(error);
            while let Some(cause) = source {
                text.push_str(&format!(": {cause}"));
                source = cause.source();
            }
            section("engine error", &text);
        }
    }
    lines
}
