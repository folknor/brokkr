//! Streaming output cleanup, repeat suppression, and reproduction labels.

use crate::output::ConsoleSession;
use crate::output::Stream;
use crate::test_runner;
use crate::test_runner::CargoLine;

use super::run::SweepPlan;
use super::verdict::FailureSet;

/// What one sweep has already shown in full, shared across its `-N`
/// iterations: failure sets, reproduction lines and doc-only build failures.
/// A later iteration repeating one has its block suppressed - the FAIL footer
/// alone carries the per-run message. One state per sweep, never per command:
/// another sweep (other features, env or profile) failing the same way is
/// news, not a repeat, so every rule here is "first sighting in this sweep".
#[derive(Default)]
pub(super) struct RepeatState {
    /// Failure sets (`failure_set_key`) whose streamed block has printed.
    pub(super) seen_failures: std::sync::Mutex<std::collections::HashSet<FailureSet>>,
    /// Reproduction lines already printed, so a harness failing on every
    /// iteration names its command once.
    pub(super) seen_hints: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Doc-only build failures already shown in full, by their formatted
    /// diagnostics.
    pub(super) seen_build_failures: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl RepeatState {
    /// Record a reproduction line; true if this is its first occurrence.
    pub(super) fn first_hint(&self, line: &str) -> bool {
        self.seen_hints
            .lock()
            .map(|mut s| s.insert(line.to_owned()))
            .unwrap_or(true)
    }

    /// Record a signature; true if this is its first occurrence.
    pub(super) fn first_sighting(&self, sig: &FailureSet) -> bool {
        self.seen_failures
            .lock()
            .map(|mut s| s.insert(sig.clone()))
            .unwrap_or(true)
    }

    /// Record a doc-only build failure; true the first time this sweep
    /// reports these diagnostics.
    pub(super) fn first_build_failure(&self, diagnostics: &str) -> bool {
        self.seen_build_failures
            .lock()
            .map(|mut s| s.insert(diagnostics.to_owned()))
            .unwrap_or(true)
    }
}

/// Display destination for the streamed test output: live (run 1) or
/// buffered (repeats), where the buffer is flushed - or dropped for an
/// already-seen failure - once the outcome is known.
pub(super) type LineSink = std::sync::Arc<std::sync::Mutex<Vec<(Stream, Vec<u8>)>>>;

/// Print a failed run's invocation on the console: the reproduction line. A
/// passing run's goes to the run log only. Once per distinct line per sweep,
/// so a test failing on every `-N` iteration names its invocation once, and
/// another sweep's failure names it again beside its own block.
pub(super) fn show_reproduction(
    console: &ConsoleSession,
    repeat_state: &RepeatState,
    failed: bool,
    invocation: &str,
) {
    if failed {
        show_failed_invocation(console, repeat_state, invocation);
    }
}

pub(super) fn show_failed_invocation(
    console: &ConsoleSession,
    repeat_state: &RepeatState,
    invocation: &str,
) {
    if repeat_state.first_hint(invocation) {
        console.run_msg(invocation);
    }
}

/// The footer tag a lone failing test leads with: its full name, then the same
/// qualifiers as the filter-led tag, built from the parts rather than by
/// rewriting that tag. The filter joins the wall time when it differs.
pub(super) fn lone_test_tag(
    plan: &SweepPlan<'_>,
    harness: &str,
    n: u32,
    test: &str,
    wall: &str,
) -> String {
    let (pkg, name, sweep_label, repeat) =
        (plan.shape.pkg(), plan.name, plan.sweep_label, plan.repeat);
    let quals: Vec<&str> = sweep_label
        .into_iter()
        .chain(std::iter::once(harness))
        .collect();
    let run_n = if repeat > 1 {
        format!(" run {n}/{repeat}")
    } else {
        String::new()
    };
    let filter = if test == name {
        String::new()
    } else {
        format!("; filter: {name}")
    };
    format!(
        "{pkg}::{test} [{}]{run_n} ({wall}{filter})",
        quals.join(", ")
    )
}

/// Replay a repeat's display buffer with each line's original stream.
/// Drop the buffer if an earlier run already showed the same failure.
pub(super) fn flush_sink(console: &ConsoleSession, sink: Option<LineSink>, suppress: bool) {
    let Some(s) = sink else { return };
    if suppress {
        return;
    }
    let lines = s
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default();
    for (stream, line) in lines {
        console.child_line(stream, &line);
    }
}

pub(super) fn make_stdout_forwarder(
    console: &ConsoleSession,
    sink: Option<LineSink>,
) -> impl FnMut(&[u8]) + Send + 'static {
    let mut cond = StdoutCondenser::new();
    let console = console.clone();
    move |line| {
        let lines = cond.next(line);
        if lines.is_empty() {
            return;
        }
        if let Some(s) = &sink {
            if let Ok(mut v) = s.lock() {
                v.extend(lines.into_iter().map(|line| (Stream::Out, line)));
            }
            return;
        }
        for line in lines {
            console.child_line(Stream::Out, &line);
        }
    }
}

/// Display-side condenser for the streamed test stdout. Pure state
/// machine (returns the lines to print) so the framing rules are unit
/// testable without capturing the process's stdout.
///
/// Rules:
/// - framing lines rejected by `keep_stdout_line` are dropped;
/// - a `failures:` header is held back until a non-blank line follows.
///   Libtest prints the section twice (per-test output blocks, then the
///   name list) and under `--nocapture` the first is always empty -
///   consecutive headers collapse to one and a dangling empty header
///   is dropped entirely;
/// - leading blanks and runs of consecutive blanks collapse to one.
pub(super) struct StdoutCondenser {
    pub(super) prev_blank: bool,
    pending_failures: Option<Vec<u8>>,
}

impl StdoutCondenser {
    pub(super) fn new() -> Self {
        Self {
            // Starts `true` so any blank line before we print anything is
            // eaten - that gets rid of the gap cargo leaves between
            // "Finished ..." and the test output.
            prev_blank: true,
            pending_failures: None,
        }
    }

    pub(super) fn next(&mut self, raw: &[u8]) -> Vec<Vec<u8>> {
        let text = crate::test_runner::line_text(raw);
        let line = text.as_ref();
        if !keep_stdout_line(line) {
            return Vec::new();
        }
        if line.trim() == "failures:" {
            self.pending_failures = Some(raw.to_vec());
            return Vec::new();
        }
        let is_blank = line.trim().is_empty();
        if let Some(header) = self.pending_failures.take() {
            if is_blank {
                self.pending_failures = Some(header);
                return Vec::new();
            }
            self.prev_blank = false;
            return vec![header, raw.to_vec()];
        }
        if is_blank && self.prev_blank {
            return Vec::new();
        }
        self.prev_blank = is_blank;
        vec![raw.to_vec()]
    }
}

/// `direct` starts the forwarder in the test phase: a directly executed
/// harness has no cargo in front of it, so no compile chatter and no
/// `Running ...` line will ever arrive to switch it over - without this its
/// whole stderr was filtered as compile output.
pub(super) fn make_stderr_forwarder(
    console: &ConsoleSession,
    sink: Option<LineSink>,
    direct: bool,
) -> impl FnMut(&[u8]) + Send + 'static {
    // Cargo and its children share stderr. Cargo's launch marker ends
    // compile filtering before the child writes its own diagnostics. The
    // `Doc-tests` banner stays visible and starts the test phase even when
    // a doc-only invocation has no `Running` line.
    let mut in_test_phase = direct;
    let mut in_compile_block = false;
    let mut prev_blank = true;
    let console = console.clone();
    move |raw| {
        let text = crate::test_runner::line_text(raw);
        let line = text.as_ref();
        let kind = CargoLine::parse(line);
        let want = match kind {
            CargoLine::Running if !direct => {
                in_test_phase = true;
                false
            }
            CargoLine::DocTests if !direct => {
                in_test_phase = true;
                true
            }
            CargoLine::BacktraceHint => false,
            wrapper if !direct && rerun_wrapper(&wrapper) => false,
            _ if in_test_phase => true,
            _ => keep_stderr_compile_line(line, &mut in_compile_block),
        };
        if want {
            let is_blank = line.trim().is_empty();
            if !(is_blank && prev_blank) {
                prev_blank = is_blank;
                if let Some(s) = &sink {
                    if let Ok(mut v) = s.lock() {
                        v.push((Stream::Err, raw.to_vec()));
                    }
                    return;
                }
                console.child_line(Stream::Err, raw);
            }
        }
    }
}

/// Recover diagnostic blocks filtered before a missing launch banner.
/// Cargo and rustdoc share stderr, and build status arrives on a different
/// pipe. Replay after a failed run so a scheduling race between the drains
/// cannot expose compiler warnings on a successful one.
pub(super) fn suppressed_stderr_diagnostics<'a>(
    lines: impl IntoIterator<Item = &'a str>,
) -> String {
    let mut in_block = false;
    let mut diagnostics = Vec::new();
    for line in lines {
        let in_diagnostic = in_block || starts_compile_diagnostic(line);
        if !keep_stderr_compile_line(line, &mut in_block)
            && in_diagnostic
            && !rerun_wrapper(&CargoLine::parse(line))
            && CargoLine::parse(line) != CargoLine::BacktraceHint
        {
            diagnostics.push(line);
        }
    }
    diagnostics.join("\n")
}

/// Strip test-harness framing on stdout. The test's own `println!` output,
/// panic messages, and `failures:` sections pass through.
pub(super) fn keep_stdout_line(line: &str) -> bool {
    if line.starts_with("running ") && line.contains(" test") {
        return false;
    }
    if line.starts_with("test ")
        && (line.ends_with(" ... ok")
            || line.ends_with(" ... FAILED")
            || line.ends_with(" ... ignored"))
    {
        return false;
    }
    if line.starts_with("test result:") {
        return false;
    }
    // Under --nocapture the verdict arrives on its own line after the
    // test's output ("FAILED"/"ok"/"ignored", optional `<X.Xs>` suffix).
    // A test's own bare println!("ok") is indistinguishable and gets
    // dropped from display too - it's still in the captured buffer.
    if test_runner::is_bare_status_line(line) {
        return false;
    }
    true
}

/// Strip cargo's compile-phase chatter on stderr: `Compiling`/`Finished`/
/// `Blocking` progress, `warning:`/`error:` blocks (multi-line, terminated
/// by a blank line), the `N warnings emitted` summary, and rustc's trailing
/// `--explain` hints. Compile errors are still shown via
/// `filter_test_build_failure` in the BUILD FAILED path.
pub(super) fn keep_stderr_compile_line(line: &str, in_block: &mut bool) -> bool {
    let trimmed = line.trim_start();
    if *in_block {
        if trimmed.is_empty() {
            *in_block = false;
        }
        return false;
    }
    if starts_compile_diagnostic(trimmed) {
        *in_block = true;
        return false;
    }
    if CargoLine::parse(line).is_status() {
        return false;
    }
    if trimmed.contains("generated") && trimmed.contains("warning") {
        return false;
    }
    // Rustc's trailing hints after the error blocks: the `[error]` summary
    // already carries the error codes, so these would leak unprefixed.
    if trimmed.starts_with("Some errors have detailed explanations")
        || trimmed.starts_with("For more information about")
    {
        return false;
    }
    true
}

fn rerun_wrapper(kind: &CargoLine) -> bool {
    matches!(kind, CargoLine::TestFailed | CargoLine::DoctestFailed)
}

fn starts_compile_diagnostic(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("warning:")
        || CargoLine::parse(line) == CargoLine::Error
        || rerun_wrapper(&CargoLine::parse(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::expect_used)]
    fn live_and_repeated_lines_keep_bytes_on_both_streams() {
        let raw = b"a\xff\r";
        for (buffered, name) in [
            (false, "display-bytes-live"),
            (true, "display-bytes-buffered"),
        ] {
            let console = ConsoleSession::new();
            let path = crate::test_scratch::SCRATCH.path("test", name);
            console.open_run_log(std::fs::File::create(&path).expect("create log"));
            let sink = buffered.then(LineSink::default);
            let mut out = make_stdout_forwarder(&console, sink.clone());
            let mut err = make_stderr_forwarder(&console, sink.clone(), true);
            out(b"running 1 test\r");
            out(b"failures:\r");
            out(raw);
            err(b"b\xfe\r");
            flush_sink(&console, sink, false);
            console.close_run_log();
            assert_eq!(
                std::fs::read(path).expect("read log"),
                b"failures:\r\na\xff\r\nb\xfe\r\n"
            );
        }
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn cargo_doctest_banner_ends_compile_stderr_filtering() {
        let console = &crate::output::ConsoleSession::new();
        let sink = LineSink::default();
        let mut forward = make_stderr_forwarder(console, Some(std::sync::Arc::clone(&sink)), false);
        for line in [
            "   Compiling example v0.1.0",
            "warning: compile diagnostic",
            "   Doc-tests example",
            "warning: doctest diagnostic",
            "error[E0425]: cannot find value",
            "error: doctest failed, to rerun pass `--doc`",
            "error: test failed, to rerun pass `--doc`",
        ] {
            forward(line.as_bytes());
        }
        let expected = [
            "   Doc-tests example",
            "warning: doctest diagnostic",
            "error[E0425]: cannot find value",
        ]
        .map(|line| (Stream::Err, line.as_bytes().to_vec()));
        assert_eq!(
            sink.lock().expect("stderr buffer").as_slice(),
            expected.as_slice()
        );
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn rerun_wrappers_are_hidden_on_replay_and_visible_on_direct_runs() {
        let lines = [
            "error: diagnostic",
            "  detail",
            "error: doctest failed, to rerun pass `--doc`",
            "error: test failed, to rerun pass `--lib`",
        ];
        assert_eq!(
            suppressed_stderr_diagnostics(lines),
            "error: diagnostic\n  detail"
        );
        let console = crate::output::ConsoleSession::new();
        let sink = LineSink::default();
        let mut forward = make_stderr_forwarder(&console, Some(std::sync::Arc::clone(&sink)), true);
        for line in lines {
            forward(line.as_bytes());
        }
        assert_eq!(sink.lock().expect("stderr buffer").len(), lines.len());
    }
}
