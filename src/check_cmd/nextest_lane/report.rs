//! What the engine lane prints, from the engine's typed events. The engine's
//! own reporter is not used: it prints a line per passing test and writes past
//! the run log.
//!
//! Two threads share the work, so output cannot hold up the run. [`Narrator`]
//! lives on the engine's thread. It writes the run log, which takes no console
//! lock, and sends everything meant for the console down a channel that never
//! blocks it. [`Presenter`] lives on the check's own thread, renders what
//! arrives, and collects timings.
//!
//! A pass goes to the run log only. A failure's whole output goes to the run
//! log as it happens, beside a one-line headline on the console, and prints on
//! the console at the very end of the check
//! (`check_cmd::report::note_failed_test`), where a reader who keeps only the
//! last lines still finds it.

use std::error::Error;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use nextest_runner::{
    output_spec::LiveSpec,
    reporter::events::{
        ChildExecutionOutputDescription, ChildOutputDescription, ExecuteStatus,
        ExecutionResultDescription,
    },
};

use crate::check_cmd::TestTiming;
use crate::check_cmd::report::{FailedTest, note_failed_test};
use crate::output::{self, ConsoleSession};
use crate::test_runner::{TestResult, strip_ansi};

/// The console's share of one engine event.
pub(super) enum Shown {
    Started {
        test: String,
    },
    Finished {
        test: String,
        took: Duration,
    },
    Interrupted {
        test: String,
    },
    Leaked {
        line: String,
    },
    /// `logged` is whether the run log took the output.
    Failed {
        failed: FailedTest,
        logged: bool,
    },
}

/// The engine thread's half. A send fails only once the presenter is gone,
/// which its panic flag reports to the lane, so the result is dropped here.
pub(super) struct Narrator<'a> {
    pub(super) console: &'a ConsoleSession,
    pub(super) label: &'a str,
    pub(super) screen: Sender<Shown>,
}

impl Narrator<'_> {
    /// `test` is the test's display name, binary included, on every method.
    pub(super) fn started(&self, test: &str) {
        self.send(Shown::Started { test: test.into() });
    }

    pub(super) fn finished(
        &self,
        test: &str,
        result: TestResult,
        status: &ExecuteStatus<LiveSpec>,
    ) {
        let took = output::format_duration(status.time_taken);
        if result == TestResult::Interrupted {
            self.console.detail(&format!("INTERRUPTED {test} ({took})"));
            self.send(Shown::Interrupted { test: test.into() });
            return;
        }
        self.send(Shown::Finished {
            test: test.into(),
            took: status.time_taken,
        });
        if result != TestResult::Ok {
            let failed = FailedTest {
                heading: format!(
                    "FAIL {}: {test} ({took}): {}",
                    self.label,
                    describe_failure(&status.result)
                ),
                output: captured_output(&status.output),
            };
            let logged = self
                .console
                .error_in_log(&format!("{}\n{}", failed.heading, failed.output));
            self.send(Shown::Failed { failed, logged });
        } else if matches!(status.result, ExecutionResultDescription::Leak { .. }) {
            self.send(Shown::Leaked {
                line: format!(
                    "LEAK {}: {test} ({took}): passed, but its output was still held open after \
                     it exited",
                    self.label
                ),
            });
        } else {
            self.console.detail(&format!("PASS {test} ({took})"));
        }
    }

    fn send(&self, shown: Shown) {
        self.screen.send(shown).ok();
    }
}

/// The check thread's half.
pub(super) struct Presenter<'a> {
    console: &'a ConsoleSession,
    label: &'a str,
    /// Tests the lane selected.
    total: usize,
    finished: usize,
    failed: usize,
    interrupted: usize,
    /// Tests in flight, oldest first.
    running: Vec<String>,
    timings: Option<&'a mut Vec<TestTiming>>,
}

impl<'a> Presenter<'a> {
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
            failed: 0,
            interrupted: 0,
            running: Vec::new(),
            timings,
        }
    }

    /// Render until the engine thread drops its sender.
    pub(super) fn run(&mut self, screen: &Receiver<Shown>) {
        while let Ok(first) = screen.recv() {
            self.show(first);
            // One status for everything already waiting: a burst of short
            // tests would otherwise redraw it for each.
            while let Ok(next) = screen.try_recv() {
                self.show(next);
            }
            if let Some(oldest) = self.running.first() {
                self.console.status(&format!(
                    "test {}: {}/{} {oldest}",
                    self.label, self.finished, self.total
                ));
            }
        }
    }

    fn show(&mut self, shown: Shown) {
        match shown {
            Shown::Started { test } => self.running.push(test),
            Shown::Finished { test, took } => {
                self.ended(&test);
                self.finished += 1;
                if let Some(out) = self.timings.as_deref_mut() {
                    out.push(TestTiming {
                        sweep: self.label.to_owned(),
                        name: test,
                        elapsed: took,
                    });
                }
            }
            Shown::Interrupted { test } => {
                self.ended(&test);
                self.interrupted += 1;
            }
            Shown::Leaked { line } => self.console.warn(&line),
            Shown::Failed { failed, logged } => {
                self.failed += 1;
                self.console.error_on_screen(&failed.heading);
                // The closing report may leave output to the run log, so
                // output no log took prints now.
                if !logged {
                    self.console.error_on_screen(&failed.output);
                }
                note_failed_test(self.console, failed);
            }
        }
    }

    fn ended(&mut self, test: &str) {
        if let Some(at) = self.running.iter().position(|running| running == test) {
            self.running.remove(at);
        }
    }

    /// The lane's one-line tally, when anything failed.
    pub(super) fn close(&self) {
        if self.failed == 0 {
            return;
        }
        let mut line = format!(
            "test {}: {} of {} failed",
            self.label,
            self.failed,
            output::count(self.finished, "finished test")
        );
        // Started with no end is what a crashed engine task leaves.
        let interrupted = self.interrupted + self.running.len();
        if interrupted > 0 {
            line.push_str(&format!(", {interrupted} interrupted"));
        }
        let not_run = self.total.saturating_sub(self.finished + interrupted);
        if not_run > 0 {
            line.push_str(&format!(", {not_run} not run"));
        }
        self.console.error(&line);
    }
}

fn describe_failure(result: &ExecutionResultDescription) -> String {
    match result {
        ExecutionResultDescription::Fail { failure, leaked } => {
            let held = if *leaked {
                ", and its output was still held open"
            } else {
                ""
            };
            format!("{failure}{held}")
        }
        ExecutionResultDescription::Timeout { .. } => "exceeded its time budget".into(),
        ExecutionResultDescription::ExecFail => "could not be run or observed".into(),
        ExecutionResultDescription::Leak { .. } => {
            "its output was still held open after it exited".into()
        }
        other => other.as_static_str().into(),
    }
}

/// Everything the test wrote, never shortened: a panic message can carry a
/// program's entire output, and cutting it loses the evidence of a rare
/// failure. Only what a terminal would act on is changed ([`printable`]).
pub(super) fn captured_output(output: &ChildExecutionOutputDescription<LiveSpec>) -> String {
    let mut sections = Vec::new();
    let mut section = |title: &str, text: &str| {
        let text = printable(text);
        let text = text.trim_end();
        if !text.is_empty() {
            sections.push(format!("--- {title}\n{text}"));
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
                section("engine error", &error_chain(errors));
            }
        }
        ChildExecutionOutputDescription::StartError(error) => {
            section("engine error", &error_chain(error));
        }
    }
    if sections.is_empty() {
        "(the test wrote nothing)".into()
    } else {
        sections.join("\n")
    }
}

/// An error with every cause below it.
pub(super) fn error_chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

/// `text` with nothing left that a terminal acts on: colour and cursor
/// sequences are dropped, and any other control character but a newline or tab
/// is spelled out, so a test cannot overwrite its own diagnosis.
pub(super) fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in strip_ansi(&text.replace("\r\n", "\n")).chars() {
        if c.is_control() && c != '\n' && c != '\t' {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::printable;

    #[test]
    fn a_test_cannot_drive_the_terminal() {
        assert_eq!(
            printable("\u{1b}[31mred\u{1b}[0m\r\nnext\tcol"),
            "red\nnext\tcol"
        );
        assert_eq!(
            printable("50%\r100%\u{0}\u{7}\u{1b}]0;title"),
            "50%\\r100%\\u{0}\\u{7}\\u{1b}]0;title"
        );
        assert_eq!(printable("plain \u{e6}\n"), "plain \u{e6}\n");
    }
}
