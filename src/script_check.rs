//! The `[[script_check]]` phase: run a command and assert its output.
//!
//! Some pre-commit gates do not fit a built-in phase because their logic is
//! semantic or formatter-specific (e.g. a `# Panics`/`# Errors` doc analyser). A
//! `[[script_check]]` runs an arbitrary `command` via `sh -c` and passes iff
//! its selected output matches the configured sentinel and the shell exits
//! normally. The sentinel catches a check silently stubbed to exit 0. All
//! numeric exit codes are accepted, including nonzero codes. Signal death
//! fails the entry. Spawn failure and cooperative shutdown are errors.
//!
//! A script-check may run cargo under the lock brokkr already holds; it is
//! admitted by the inherited hold capability like every other child - see
//! [`run_one`].
//!
//! Each entry runs under a deadline the caller derives from the phase ceiling,
//! so one hung script fails as that entry - its captured output shown, the
//! other entries still run - instead of taking the whole run down through the
//! phase watchdog.
//! Each output stream retains at most [`CAPTURE_LIMIT`] bytes. If a selected
//! stream exceeds that cap or the reader does not reach EOF, the
//! entry fails because capture cannot prove the complete stream matched.
//!
//! This module is the logic (`evaluate` + `run_one`); orchestration and
//! failure formatting live in `check_cmd::conventions::run_script_checks`, mirroring
//! how `textlint`/`manifest` split scan-logic from phase-plumbing.

use crate::output::ConsoleSession;
use std::path::Path;
use std::time::Duration;

use crate::config::{MatchMode, ScriptCheck, Stream};
use crate::error::DevError;
use crate::output::child::DrainIssue;

brokkr_policy::declare! {
    pub(crate) SCRIPT_CHECK_POLICIES in "src/script_check.rs" {
        /// Maximum retained bytes per stream for one script-check. The child keeps
        /// running after this point, but the supervisor drains and discards the rest.
        const CAPTURE_LIMIT: Bytes(usize) = 1024 * 1024;
        "Script check capture cap per stream";
        /// At most this many note lines are shown per entry; the rest are counted.
        const NOTE_LINES: Lines(usize) = 5;
        "Script check diagnostic line cap";
        /// A shown note line is clipped to this many characters, ellipsis included.
        const NOTE_WIDTH: Chars(usize) = 240;
        "Script check diagnostic width";
    }
}

/// The captured result of running one script-check.
pub struct Outcome {
    /// Whether the output matched the `expect` sentinel. Always false for a
    /// run killed on its deadline, whatever it printed before the kill.
    pub passed: bool,
    /// The entry's pass-time disclosures, ready to print: empty unless the
    /// entry declares a `note` prefix and passed. See [`collect_notes`].
    pub notes: Vec<String>,
    /// `Some(deadline)` when the command was killed for running past it.
    pub timed_out: Option<Duration>,
    /// The retained stdout prefix (shown on failure).
    pub stdout: Vec<u8>,
    /// The retained stderr prefix (shown on failure).
    pub stderr: Vec<u8>,
    /// True when stdout exceeded the retained prefix.
    pub stdout_truncated: bool,
    /// True when stderr exceeded the retained prefix.
    pub stderr_truncated: bool,
    /// The signal that killed the shell, if any.
    pub signal: Option<i32>,
    pub stdout_drain_issue: Option<DrainIssue>,
    pub stderr_drain_issue: Option<DrainIssue>,
}

impl Outcome {
    pub fn selected_drain_failed(&self, stream: Stream) -> bool {
        selected_stream_has(
            stream,
            self.stdout_drain_issue.is_some(),
            self.stderr_drain_issue.is_some(),
        )
    }

    pub fn selected_truncated(&self, stream: Stream) -> bool {
        selected_stream_has(stream, self.stdout_truncated, self.stderr_truncated)
    }
}

fn selected_stream_has(stream: Stream, stdout: bool, stderr: bool) -> bool {
    match stream {
        Stream::Stdout => stdout,
        Stream::Stderr => stderr,
        Stream::Both => stdout || stderr,
    }
}

/// Run one `[[script_check]]` and evaluate its output.
///
/// The command is run as `sh -c "<command>"` with `cwd` as the working
/// directory (the code tree), so pipes, redirects, and env expansion work.
/// Returns `Err` only when the process could not be spawned, or on a
/// cooperative shutdown (`Interrupted`).
///
/// `deadline` bounds the command's wall time. The shell runs in its own
/// process group, so a deadline kill takes the whole pipeline down, not just
/// `sh`; that is safe because every caller runs inside `check`'s
/// `SigtermGuard`, whose flag poll forwards an interrupt to the group.
///
/// A script-check runs *inside* a brokkr command that already holds the lock,
/// so a cargo it starts is brokkr's own work and must not be refused by the
/// rustc guard (`src/bin/rustc_guard/main.rs`). It gets that admission the same way
/// every other child of a hold does: the inherited capability, stamped by the
/// spawn choke point (`crate::hold`). Nothing special is needed here any more.
///
/// This used to export `BROKKR_CARGO=1` explicitly, because the guard's other
/// admission path was a `/proc` ancestor walk that arbitrary shell could break
/// by detaching, re-execing or reparenting - observed as a `cargo doc`
/// script-check refused at its `rustc -vV` probe. The capability survives all
/// three, so the hand-granted override is gone: `BROKKR_CARGO` is a *human*
/// escape hatch that bypasses the lease protocol entirely, and handing it to
/// brokkr's own children would let a script descendant keep compiling into
/// later holds it was never authorized for.
pub fn run_one(
    console: &ConsoleSession,
    check: &ScriptCheck,
    cwd: &Path,
    deadline: Duration,
) -> Result<Outcome, DevError> {
    let signal_guard = crate::shutdown::SigtermGuard::install(console);
    // Gates deliberately use the host shell and inherit its ordinary environment.
    // Confining shell effects would require a new OS isolation boundary.
    let run = crate::output::child::run_captured_bounded(
        console,
        "sh",
        &["-c", &check.command],
        cwd,
        &[],
        deadline,
        None,
        crate::shutdown::ChildIsolation::ProcessGroup(&signal_guard),
        crate::output::child::CaptureCap {
            stdout: CAPTURE_LIMIT + 1,
            stderr: CAPTURE_LIMIT + 1,
        },
    )?;
    let mut outcome = Outcome {
        passed: false,
        notes: Vec::new(),
        timed_out: run.killed_on_deadline().then_some(deadline),
        signal: run.captured.ending.signal(),
        stdout_truncated: run.captured.stdout.len() > CAPTURE_LIMIT,
        stderr_truncated: run.captured.stderr.len() > CAPTURE_LIMIT,
        stdout: run.captured.stdout,
        stderr: run.captured.stderr,
        stdout_drain_issue: run.stdout_drain_issue,
        stderr_drain_issue: run.stderr_drain_issue,
    };
    outcome.stdout.truncate(CAPTURE_LIMIT);
    outcome.stderr.truncate(CAPTURE_LIMIT);
    // A numeric shell exit can also represent a descendant's signal death.
    // The gate contract accepts every numeric exit when the sentinel matches.
    outcome.passed = run.captured.ending.exit_code().is_some()
        && !outcome.selected_drain_failed(check.stream)
        && !outcome.selected_truncated(check.stream)
        && evaluate(
            &check.expect,
            check.match_mode,
            check.stream,
            &outcome.stdout,
            &outcome.stderr,
        );
    if let (Some(prefix), true) = (&check.note, outcome.passed) {
        outcome.notes = collect_notes(
            prefix,
            [
                (
                    &outcome.stdout,
                    outcome.stdout_truncated || outcome.stdout_drain_issue.is_some(),
                ),
                (
                    &outcome.stderr,
                    outcome.stderr_truncated || outcome.stderr_drain_issue.is_some(),
                ),
            ],
        );
    }
    Ok(outcome)
}

/// Decide whether captured output matches `expect`. Pure - no process spawn -
/// so the match matrix is unit-testable in isolation.
pub fn evaluate(
    expect: &str,
    mode: MatchMode,
    stream: Stream,
    stdout: &[u8],
    stderr: &[u8],
) -> bool {
    let text = match stream {
        Stream::Stdout => String::from_utf8_lossy(stdout).into_owned(),
        Stream::Stderr => String::from_utf8_lossy(stderr).into_owned(),
        Stream::Both => {
            // The streams are captured separately, so their original write
            // order is unavailable. Define `both` as stdout, then a newline,
            // then stderr; exact can match either stream alone (after trim)
            // or the combined text, while last-line uses stderr's final
            // non-empty line when stderr has one.
            let mut s = String::from_utf8_lossy(stdout).into_owned();
            s.push('\n');
            s.push_str(&String::from_utf8_lossy(stderr));
            s
        }
    };
    match mode {
        // Preserve the configured trim semantics, including a whitespace-only
        // sentinel matching empty output.
        MatchMode::Exact => text.trim() == expect.trim(),
        MatchMode::LastLine => last_non_empty_line(&text).map(str::trim) == Some(expect.trim()),
        MatchMode::Contains => text.contains(expect),
    }
}

/// The display lines for a passing entry's notes: every complete retained line
/// of stdout, then stderr, whose leading-whitespace-trimmed text starts with
/// `prefix`. Matching uses the original text; each shown line is then stripped
/// of terminal escapes and control characters, passed through the credential
/// and home-path redactor, and clipped. Past [`NOTE_LINES`] matches the rest are
/// counted, not shown. An incomplete stream drops its unterminated final
/// fragment and earns a disclosure even when no retained line matched.
pub(crate) fn collect_notes(prefix: &str, streams: [(&[u8], bool); 2]) -> Vec<String> {
    let mut matched: Vec<String> = Vec::new();
    let mut unscanned = false;
    for (bytes, incomplete) in streams {
        let bytes = if incomplete {
            unscanned = true;
            match bytes.iter().rposition(|&b| b == b'\n') {
                Some(end) => &bytes[..end],
                None => &[][..],
            }
        } else {
            bytes
        };
        let text = String::from_utf8_lossy(bytes);
        matched.extend(
            text.lines()
                .map(str::trim_start)
                .filter(|line| line.starts_with(prefix))
                .map(str::to_owned),
        );
    }
    let extra = matched.len().saturating_sub(NOTE_LINES);
    let mut shown: Vec<String> = matched
        .iter()
        .take(NOTE_LINES)
        .map(|line| render_note(line))
        .collect();
    if extra > 0 {
        shown.push(format!("and {extra} more note line(s)"));
    }
    if unscanned {
        shown.push("incomplete capture left some output unscanned for notes".into());
    }
    shown
}

/// One note line made safe to print: escapes stripped before redaction (an
/// escape inside a header name would hide it from the redactor), then clipped.
fn render_note(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' || matches!(c, '\u{80}'..='\u{9f}') {
            let control = if c == '\u{1b}' {
                chars.next().map(|next| match next {
                    '@'..='_' => char::from(next as u8 + 0x40),
                    other => other,
                })
            } else {
                Some(c)
            };
            match control {
                Some('\u{9b}') => {
                    for byte in chars.by_ref() {
                        if ('@'..='~').contains(&byte) {
                            break;
                        }
                    }
                }
                // OSC also accepts BEL. All control strings end at ST.
                Some(kind @ ('\u{90}' | '\u{98}' | '\u{9d}'..='\u{9f}')) => {
                    while let Some(ch) = chars.next() {
                        if ch == '\u{9c}'
                            || (kind == '\u{9d}' && ch == '\u{7}')
                            || (ch == '\u{1b}' && chars.next_if_eq(&'\\').is_some())
                        {
                            break;
                        }
                    }
                }
                Some(' '..='/') => {
                    while chars.next_if(|ch| (' '..='/').contains(ch)).is_some() {}
                    chars.next();
                }
                _ => {}
            }
        } else if c == '\t' {
            plain.push(' ');
        } else if !c.is_control() {
            plain.push(c);
        }
    }
    let redacted = crate::history::redact_secret_text(&plain);
    let redacted = redacted.trim_end();
    if redacted.chars().count() <= NOTE_WIDTH {
        return redacted.to_owned();
    }
    let mut clipped: String = redacted.chars().take(NOTE_WIDTH - 3).collect();
    clipped.push_str("...");
    clipped
}

/// The last line of `text` that is not blank (after trimming), or `None` when
/// every line is blank. Lets `last-line` tolerate a trailing newline and any
/// blank progress lines above the final verdict.
fn last_non_empty_line(text: &str) -> Option<&str> {
    text.lines().rev().find(|l| !l.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::{collect_notes, evaluate, render_note, run_one};
    use crate::config::{Diagnostics, MatchMode, ScriptCheck, Stage, Stream};
    use crate::rustc_text::{Level, rustc_blocks};

    /// A hung script fails as its own entry at its deadline - pipeline and all,
    /// since the shell runs in its own process group - instead of holding the
    /// phase until the watchdog ends the whole run.
    #[test]
    fn a_hung_script_fails_at_its_deadline() {
        let console = &crate::output::ConsoleSession::new();
        let check = ScriptCheck {
            name: "hangs".into(),
            // The sentinel is printed before the hang: a killed run must not
            // pass on output it produced before its deadline.
            command: "echo DONE; sleep 30 | cat".into(),
            expect: "DONE".into(),
            match_mode: MatchMode::Contains,
            stream: Stream::Stdout,
            stage: Stage::PreClippy,
            diagnostics: Diagnostics::Opaque,
            when: crate::config::Cadence::Always,
            note: None,
        };
        let started = std::time::Instant::now();
        let deadline = std::time::Duration::from_millis(300);
        let outcome =
            run_one(console, &check, std::path::Path::new("."), deadline).expect("spawned");
        assert_eq!(outcome.timed_out, Some(deadline));
        assert!(!outcome.passed);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn matching_output_requires_a_normal_shell_exit() {
        let console = &crate::output::ConsoleSession::new();
        let mut check = ScriptCheck {
            name: "shell-exit".into(),
            command: "echo DONE; kill -TERM $$".into(),
            expect: "DONE".into(),
            match_mode: MatchMode::Exact,
            stream: Stream::Stdout,
            stage: Stage::PreClippy,
            diagnostics: Diagnostics::Opaque,
            when: crate::config::Cadence::Always,
            note: None,
        };
        let here = std::path::Path::new(".");
        let deadline = std::time::Duration::from_secs(10);
        let outcome = run_one(console, &check, here, deadline).expect("spawned");
        assert_eq!(outcome.stdout, b"DONE\n");
        assert_eq!(outcome.signal, Some(libc::SIGTERM));
        assert!(!outcome.passed);

        check.command = "echo DONE; exit 7".into();
        assert!(
            run_one(console, &check, here, deadline)
                .expect("spawned")
                .passed
        );
    }

    #[test]
    fn an_open_unselected_pipe_does_not_fail_the_entry() {
        let console = &crate::output::ConsoleSession::new();
        let mut check = ScriptCheck {
            name: "open-stderr".into(),
            command: "sleep 4 >/dev/null & echo DONE".into(),
            expect: "DONE".into(),
            match_mode: MatchMode::Exact,
            stream: Stream::Stdout,
            stage: Stage::PreClippy,
            diagnostics: Diagnostics::Opaque,
            when: crate::config::Cadence::Always,
            note: Some("note:".into()),
        };
        let here = std::path::Path::new(".");
        let deadline = std::time::Duration::from_secs(10);
        let outcome = run_one(console, &check, here, deadline).expect("spawned");
        assert_eq!(outcome.stdout_drain_issue, None);
        assert_eq!(
            outcome.stderr_drain_issue,
            Some(super::DrainIssue::GraceExpired)
        );
        assert!(outcome.passed);
        assert_eq!(
            outcome.notes,
            ["incomplete capture left some output unscanned for notes"]
        );

        check.stream = Stream::Both;
        assert!(
            !run_one(console, &check, here, deadline)
                .expect("spawned")
                .passed
        );
    }

    #[test]
    fn blocks_split_on_column_zero_headers_only() {
        // The shape the feature was built for: a handful of errors buried in
        // warnings, each diagnostic several lines deep.
        let text = "\
warning: public documentation for `Foo` links to private item `Bar`
  --> crates/a/src/lib.rs:3:5
   |
   = note: this link resolves only for private docs
error: unused imports: `Mutex` and `cell::RefCell`
  --> crates/daemon/src/worker_handle/binary.rs:10:5
   |
   = note: `-D unused-imports` implied by `-D warnings`
error[E0432]: unresolved import `crate::nope`
  --> crates/a/src/lib.rs:1:5
warning: unused variable: `x`
";
        let blocks = rustc_blocks(text);
        let levels: Vec<Level> = blocks.iter().map(|b| b.level).collect();
        assert_eq!(
            levels,
            vec![Level::Warning, Level::Error, Level::Error, Level::Warning]
        );
        // The continuation lines ride with their header, not as blocks of
        // their own - that grouping is what makes the error count meaningful.
        assert!(blocks[1].text.contains("binary.rs:10:5"));
        assert!(blocks[1].text.contains("-D unused-imports"));
        assert_eq!(blocks[3].text, "warning: unused variable: `x`");
    }

    #[test]
    fn indented_and_uncolonned_occurrences_are_not_headers() {
        // Source context quoting the word, a path containing it, and a
        // column-zero note: none of these may open a block, or the error
        // count stops meaning "errors".
        let text = "\
error: something broke
  --> src/error_handling.rs:1:1
   |
 1 | let error: u8 = 0;
   |
note: the lint level is defined here
errors are bad prose
";
        let blocks = rustc_blocks(text);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].level, Level::Error);
        assert!(blocks[0].text.contains("errors are bad prose"));
    }

    #[test]
    fn preamble_before_any_header_is_kept_as_other() {
        let text = "Documenting broadarrow v0.1.0\nerror: boom\n";
        let blocks = rustc_blocks(text);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].level, Level::Other);
        assert_eq!(blocks[1].level, Level::Error);
        // Empty input has no blocks at all, so a caller counting errors sees
        // zero rather than one empty `Other`.
        assert!(rustc_blocks("").is_empty());
    }

    #[test]
    fn exact_matches_trimmed_full_stream() {
        assert!(evaluate(
            "all good",
            MatchMode::Exact,
            Stream::Stdout,
            b"  all good\n",
            b"",
        ));
        // Extra output above the sentinel breaks exact.
        assert!(!evaluate(
            "all good",
            MatchMode::Exact,
            Stream::Stdout,
            b"working...\nall good\n",
            b"",
        ));
    }

    #[test]
    fn last_line_ignores_progress_above() {
        assert!(evaluate(
            "all good",
            MatchMode::LastLine,
            Stream::Stdout,
            b"checking a\nchecking b\nall good\n",
            b"",
        ));
        // Trailing blank lines are skipped to the real last line.
        assert!(evaluate(
            "all good",
            MatchMode::LastLine,
            Stream::Stdout,
            b"all good\n\n\n",
            b"",
        ));
        assert!(!evaluate(
            "all good",
            MatchMode::LastLine,
            Stream::Stdout,
            b"all good\nbut then a warning\n",
            b"",
        ));
    }

    #[test]
    fn contains_finds_substring_anywhere() {
        assert!(evaluate(
            "conventions are valid",
            MatchMode::Contains,
            Stream::Stdout,
            b"lots\nof\nnoise conventions are valid more noise\n",
            b"",
        ));
        assert!(!evaluate(
            "conventions are valid",
            MatchMode::Contains,
            Stream::Stdout,
            b"nothing relevant here\n",
            b"",
        ));
    }

    #[test]
    fn stream_selects_the_right_source() {
        // Sentinel only on stderr: stdout matching fails, stderr succeeds.
        assert!(!evaluate(
            "done",
            MatchMode::LastLine,
            Stream::Stdout,
            b"",
            b"done\n"
        ));
        assert!(evaluate(
            "done",
            MatchMode::LastLine,
            Stream::Stderr,
            b"",
            b"done\n"
        ));
        // `both` concatenates stdout then stderr, so a stderr verdict is the
        // combined last line.
        assert!(evaluate(
            "done",
            MatchMode::LastLine,
            Stream::Both,
            b"progress on stdout\n",
            b"done\n",
        ));
    }

    #[test]
    fn notes_are_prefixed_lines_stdout_then_stderr() {
        let notes = collect_notes(
            "note:",
            [
                (b"  note: cross-check did not run\nprogress\nok\n", false),
                (b"note: from stderr", false),
            ],
        );
        assert_eq!(
            notes,
            vec!["note: cross-check did not run", "note: from stderr"]
        );
    }

    #[test]
    fn note_control_strings_leave_room_for_the_label() {
        for end in ["\x07", "\x1b\\"] {
            let url = "x".repeat(300);
            let line = format!("n: \x1b]8;;https://example.org/{url}{end}label\x1b]8;;{end} done");
            assert_eq!(render_note(&line), "n: label done");
        }
        assert_eq!(render_note("n: \x1bPdata\x1b\\ok"), "n: ok");
        assert_eq!(render_note("n: \u{9d}title\u{9c}ok"), "n: ok");
    }

    #[test]
    fn notes_past_the_quota_are_counted_and_lines_are_cleaned() {
        let out = "n: a\nn: b\nn: c\nn: d\nn: e\nn: f\nn: g\n";
        let notes = collect_notes("n:", [(out.as_bytes(), false), (b"", false)]);
        assert_eq!(notes.len(), 6);
        assert_eq!(notes[5], "and 2 more note line(s)");

        let long = format!("n: \u{1b}[31mred\u{1b}[0m\u{7}{}", "x".repeat(500));
        let notes = collect_notes("n:", [(long.as_bytes(), false), (b"", false)]);
        assert!(notes[0].starts_with("n: red"));
        assert_eq!(notes[0].chars().count(), 240);
        assert!(notes[0].ends_with("..."));
    }

    #[test]
    fn a_truncated_stream_drops_its_fragment_and_says_so() {
        let notes = collect_notes("n:", [(b"n: whole\nn: cut", true), (b"", false)]);
        assert_eq!(
            notes,
            vec![
                "n: whole",
                "incomplete capture left some output unscanned for notes"
            ]
        );
        // The capture loss is disclosed even with no retained match.
        let notes = collect_notes("n:", [(b"nothing", true), (b"", false)]);
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn a_failing_or_unopted_entry_has_no_notes() {
        let console = &crate::output::ConsoleSession::new();
        let mut check = crate::config::ScriptCheck {
            name: "n".into(),
            command: "echo 'n: hi'; echo DONE".into(),
            expect: "DONE".into(),
            match_mode: MatchMode::LastLine,
            stream: Stream::Stdout,
            stage: Stage::PreClippy,
            diagnostics: Diagnostics::Opaque,
            when: crate::config::Cadence::Always,
            note: None,
        };
        let deadline = std::time::Duration::from_secs(10);
        let here = std::path::Path::new(".");
        assert!(
            run_one(console, &check, here, deadline)
                .expect("spawned")
                .notes
                .is_empty()
        );
        check.note = Some("n:".into());
        assert_eq!(
            run_one(console, &check, here, deadline)
                .expect("spawned")
                .notes,
            vec!["n: hi"]
        );
        check.expect = "NOPE".into();
        assert!(
            run_one(console, &check, here, deadline)
                .expect("spawned")
                .notes
                .is_empty()
        );
    }

    #[test]
    fn empty_output_never_matches_a_sentinel() {
        // A check stubbed to exit 0 with no output must not pass.
        assert!(!evaluate(
            "done",
            MatchMode::LastLine,
            Stream::Stdout,
            b"",
            b""
        ));
        assert!(!evaluate(
            "done",
            MatchMode::Exact,
            Stream::Stdout,
            b"",
            b""
        ));
        assert!(!evaluate(
            "done",
            MatchMode::Contains,
            Stream::Stdout,
            b"",
            b""
        ));
    }
}
