//! Cargo test stderr phrases and the failed-target reports built from them.
//!
//! Cargo runs every target in turn, prints a status banner before each
//! (`     Running ...`, `   Doc-tests NAME`) and, when one fails, its own
//! wrapper (`error: test failed, to rerun pass ...` or `error: doctest
//! failed, to rerun pass ...`) before the next banner. Under `--no-fail-fast`
//! a failed target does not stop the run, so a named unit failure on stdout
//! can be followed by a rustdoc that dies before its own summary; the only
//! record of that second failure is its wrapper and the diagnostic before it,
//! both on stderr. A roster of named failures cannot stand in for it, and
//! counting summaries against wrappers does not either: one rustdoc
//! invocation can print several summaries (merged doctest groups) and the
//! harness shim synthesises summaries of its own.
//!
//! So every recognised wrapper yields one [`FailedTarget`], with the stderr
//! its target wrote as the body: the lines after its banner, or, with no
//! banner since the previous wrapper (`--quiet`), the lines after that
//! wrapper, or, before the first wrapper of a bannerless run, a bounded tail
//! of everything before it, which can include the build and is labelled as
//! unconfirmed. A fatal `error:` after the last wrapper that no wrapper
//! owns (cargo failing to prepare a later target) is kept as an unmatched
//! tail. Bodies share a fixed byte budget and long lines are clipped at
//! both ends, so the report is bounded diagnostic context, not a replay.
//!
//! Only the serial lane's stderr is cargo's. A directly launched binary's
//! stderr never goes through here, so text shaped like cargo's cannot
//! displace the excerpt the direct lanes show.

/// Body bytes the whole report may spend, shared evenly by every body.
const BODY_BUDGET: usize = 32 * 1024;
/// The most one body may take, whatever its share.
const BODY_CAP: usize = 8 * 1024;
/// The tail kept before the first wrapper of a bannerless run.
const UNOWNED_TAIL: usize = 4 * 1024;
/// A line longer than this is clipped, keeping both ends.
const LINE_CAP: usize = 2 * 1024;
const LINE_HEAD: usize = 1024;
const LINE_TAIL: usize = 512;

/// What a run's cargo stderr says about its failed targets.
#[derive(Debug, Default)]
pub(super) struct CargoEvidence {
    pub(super) targets: Vec<FailedTarget>,
    /// From the first unowned `error:` line after the last wrapper (or after
    /// the first banner when no wrapper was seen), cargo's footer removed.
    pub(super) unmatched: Option<Vec<String>>,
}

#[derive(Debug)]
pub(super) struct FailedTarget {
    /// The status banner lines, trimmed, when one introduced the target.
    banner: Vec<String>,
    body: Vec<String>,
    /// Whether the body's owner is a guess (no banner introduced it).
    body_unconfirmed: bool,
    /// The wrapper and its `Caused by:` and `note:` lines.
    wrapper: Vec<String>,
}

impl CargoEvidence {
    pub(super) fn is_empty(&self) -> bool {
        self.targets.is_empty() && self.unmatched.is_none()
    }

    /// The evidence as indented report lines.
    pub(super) fn render(&self) -> String {
        let bodies = self.targets.iter().filter(|t| !t.body.is_empty()).count()
            + usize::from(self.unmatched.is_some());
        let share = (BODY_BUDGET / bodies.max(1)).min(BODY_CAP);
        let mut out = Vec::new();
        for target in &self.targets {
            out.push(String::new());
            for line in &target.banner {
                out.push(format!("  {}", clip_line(line)));
            }
            if !target.body.is_empty() {
                if target.body_unconfirmed {
                    out.push("  stderr before this failure, target unconfirmed:".to_owned());
                }
                for line in bound(&target.body, share) {
                    out.push(format!("  {line}"));
                }
            }
            for line in &target.wrapper {
                out.push(format!("  {}", clip_line(line)));
            }
        }
        if let Some(tail) = &self.unmatched {
            out.push(String::new());
            out.push("  stderr after the last failed target:".to_owned());
            for line in bound(tail, share) {
                out.push(format!("  {line}"));
            }
        }
        out.join("\n")
    }
}

/// Walk `stderr` once and collect every failed target and any unmatched
/// fatal tail.
pub(super) fn cargo_evidence(stderr: &str) -> CargoEvidence {
    let lines: Vec<String> = stderr.lines().map(strip_ansi).collect();
    let end = footer_start(&lines);
    let lines = &lines[..end];

    let mut targets = Vec::new();
    // Where the stretch not yet owned by a wrapper block begins.
    let mut free_from = 0usize;
    let mut banner: Option<(Vec<String>, usize)> = None;
    let mut first_banner: Option<usize> = None;
    let mut last_banner = CargoLine::Other;
    let mut seen_wrapper = false;
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        let kind = CargoLine::parse_plain(line);
        if kind.is_launch() {
            let joins = kind == CargoLine::Running
                && last_banner == CargoLine::DocTests
                && banner.as_ref().is_some_and(|(_, body)| *body == i);
            last_banner = kind;
            if joins {
                if let Some((b, body)) = banner.as_mut() {
                    b.push(line.trim().to_owned());
                    *body = i + 1;
                }
            } else {
                banner = Some((vec![line.trim().to_owned()], i + 1));
            }
            first_banner.get_or_insert(i);
            i += 1;
            continue;
        }
        if matches!(kind, CargoLine::TestFailed | CargoLine::DoctestFailed) {
            let block_end = wrapper_block_end(lines, i);
            let (banner_lines, body, body_unconfirmed) = match banner.take() {
                Some((b, start)) if start >= free_from => (b, trim_blank(&lines[start..i]), false),
                _ if seen_wrapper => (Vec::new(), trim_blank(&lines[free_from..i]), true),
                _ => {
                    let before = trim_blank(&lines[free_from..i]);
                    (Vec::new(), tail_bytes(&before, UNOWNED_TAIL), true)
                }
            };
            targets.push(FailedTarget {
                banner: banner_lines,
                body,
                body_unconfirmed,
                wrapper: trim_blank(&lines[i..block_end]),
            });
            seen_wrapper = true;
            free_from = block_end;
            i = block_end;
            continue;
        }
        i += 1;
    }

    // A fatal error after the last wrapper, or after the first banner of a run
    // with none, that no wrapper claimed.
    let stretch = if seen_wrapper {
        Some(free_from)
    } else {
        first_banner
    };
    let unmatched = stretch.and_then(|from| {
        let trigger = (from..lines.len()).find(|&k| {
            matches!(
                CargoLine::parse_plain(&lines[k]),
                CargoLine::Error | CargoLine::TestFailed | CargoLine::DoctestFailed
            )
        })?;
        Some(trim_blank(&lines[trigger..]))
    });

    CargoEvidence { targets, unmatched }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CargoLine {
    Running,
    DocTests,
    Finished,
    Progress,
    TestFailed,
    DoctestFailed,
    ProcessExit {
        command: String,
        signal: Option<String>,
    },
    BacktraceHint,
    Error,
    Other,
}

impl CargoLine {
    pub(crate) fn parse(line: &str) -> Self {
        if line.as_bytes().contains(&0x1b) {
            Self::parse_plain(&strip_ansi(line))
        } else {
            Self::parse_plain(line)
        }
    }

    fn parse_plain(line: &str) -> Self {
        // Cargo's progress display may put several messages on the same line.
        // Leave it intact so a diagnostic after a carriage return stays visible.
        if line.contains('\r') {
            return Self::Other;
        }
        if let Some(command) = line.strip_prefix("     Running ")
            && ((command.starts_with('`') && command.ends_with('`'))
                || command
                    .strip_suffix(')')
                    .and_then(|s| s.rsplit_once(" ("))
                    .is_some_and(|(target, executable)| {
                        target.ends_with(".rs") && !executable.is_empty()
                    }))
        {
            return Self::Running;
        }
        if line
            .strip_prefix("   Doc-tests ")
            .is_some_and(|name| !name.is_empty())
        {
            return Self::DocTests;
        }
        if let Some(profile) = line.strip_prefix("    Finished ")
            && profile.starts_with('`')
            && profile.contains(" target(s) in ")
        {
            return Self::Finished;
        }
        if [
            "Compiling",
            "Checking",
            "Downloading",
            "Downloaded",
            "Locking",
            "Updating",
            "Blocking",
        ]
        .iter()
        .any(|label| has_status_shape(line, label))
        {
            return Self::Progress;
        }

        let text = line.trim_start();
        if text.starts_with("error: test failed, to rerun pass ") {
            return Self::TestFailed;
        }
        if text.starts_with("error: doctest failed, to rerun pass ") {
            return Self::DoctestFailed;
        }
        if let Some((command, tail)) = text
            .strip_prefix("process didn't exit successfully: `")
            .and_then(|rest| rest.rsplit_once("` ("))
            && let Some(reason) = tail.strip_suffix(')')
        {
            return Self::ProcessExit {
                command: command.to_owned(),
                signal: reason.strip_prefix("signal: ").map(str::to_owned),
            };
        }
        if text.starts_with(
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
        ) {
            return Self::BacktraceHint;
        }
        if text.starts_with("error:") || text.starts_with("error[") {
            return Self::Error;
        }
        Self::Other
    }

    pub(crate) fn is_launch(&self) -> bool {
        matches!(self, Self::Running | Self::DocTests)
    }

    pub(crate) fn is_status(&self) -> bool {
        self.is_launch() || matches!(self, Self::Progress | Self::Finished)
    }
}

/// Cargo right-aligns progress labels to width 12.
fn has_status_shape(line: &str, label: &str) -> bool {
    let pad = 12 - label.len();
    line.len() > 12
        && line.as_bytes()[..pad].iter().all(|b| *b == b' ')
        && line[pad..].starts_with(label)
        && line.as_bytes()[12] == b' '
}

/// The index after a wrapper's block: the wrapper, then blank lines, any
/// number of `Caused by:` sections with their indented lines, and cargo's
/// `note: test exited abnormally` lines.
fn wrapper_block_end(lines: &[String], wrapper: usize) -> usize {
    let mut k = wrapper + 1;
    let mut in_cause = false;
    while k < lines.len() {
        let line = &lines[k];
        if line.trim().is_empty() {
            k += 1;
        } else if line == "Caused by:" {
            in_cause = true;
            k += 1;
        } else if in_cause && line.starts_with(' ') && !CargoLine::parse_plain(line).is_launch() {
            k += 1;
        } else if line.starts_with("note: test exited abnormally") {
            in_cause = false;
            k += 1;
        } else {
            break;
        }
    }
    // Trailing blanks belong to whatever comes next.
    while k > wrapper + 1 && lines[k - 1].trim().is_empty() {
        k -= 1;
    }
    k
}

/// Where cargo's `error: N target(s) failed:` footer begins, or the end: only
/// when it and every line after it are blank or indented selectors.
fn footer_start(lines: &[String]) -> usize {
    for (k, line) in lines.iter().enumerate().rev() {
        if is_footer_head(line) {
            let rest_ok = lines[k + 1..]
                .iter()
                .all(|l| l.trim().is_empty() || (l.starts_with(' ') && l.trim().starts_with('`')));
            return if rest_ok { k } else { lines.len() };
        }
        if !(line.trim().is_empty() || line.starts_with(' ')) {
            break;
        }
    }
    lines.len()
}

fn is_footer_head(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("error: ") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && matches!(&rest[digits..], " target failed:" | " targets failed:")
}

fn trim_blank(lines: &[String]) -> Vec<String> {
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(start, |e| e + 1);
    lines[start..end].to_vec()
}

/// The last lines of `lines` that fit in `max` bytes, one at least.
fn tail_bytes(lines: &[String], max: usize) -> Vec<String> {
    let mut used = 0;
    let mut start = lines.len();
    while start > 0 {
        let len = lines[start - 1].len() + 1;
        if used + len > max && start < lines.len() {
            break;
        }
        used += len;
        start -= 1;
    }
    lines[start..].to_vec()
}

/// `lines` within `max` bytes: whole when it fits, else head and tail halves
/// around a line naming what was left out. Every line is clipped first.
fn bound(lines: &[String], max: usize) -> Vec<String> {
    let lines: Vec<String> = lines.iter().map(|l| clip_line(l)).collect();
    let total: usize = lines.iter().map(|l| l.len() + 1).sum();
    if total <= max {
        return lines;
    }
    let half = max / 2;
    let mut head = Vec::new();
    let mut used = 0;
    for line in &lines {
        if used + line.len() + 1 > half {
            break;
        }
        used += line.len() + 1;
        head.push(line.clone());
    }
    let mut tail = Vec::new();
    let mut used_tail = 0;
    for line in lines[head.len()..].iter().rev() {
        if used_tail + line.len() + 1 > half {
            break;
        }
        used_tail += line.len() + 1;
        tail.push(line.clone());
    }
    tail.reverse();
    let omitted = total - used - used_tail;
    let mut out = head;
    out.push(format!("... {omitted} bytes of stderr omitted ..."));
    out.extend(tail);
    out
}

/// A line over [`LINE_CAP`] keeps its first and last bytes (the rerun
/// selector leads a wrapper, the exit reason ends a cause).
fn clip_line(line: &str) -> String {
    if line.len() <= LINE_CAP {
        return line.to_owned();
    }
    let head_end = floor_char(line, LINE_HEAD);
    let tail_start = ceil_char(line, line.len() - LINE_TAIL);
    format!(
        "{} ... {} bytes clipped ... {}",
        &line[..head_end],
        tail_start - head_end,
        &line[tail_start..]
    )
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Drop CSI escape sequences, so a forced-colour cargo still matches.
pub(crate) fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            // Parameters and intermediates, then one final byte. A sequence
            // cut short is kept, so it cannot take the text after it along.
            let mut sequence = String::from("\u{1b}[");
            while let Some(c) = chars.next_if(|c| (' '..='?').contains(c)) {
                sequence.push(c);
            }
            if chars.next_if(|c| ('@'..='~').contains(c)).is_none() {
                out.push_str(&sequence);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `text` with nothing left that a terminal acts on: colour and cursor
/// sequences are dropped, and any other control character but a newline or tab
/// is spelled out, so a test cannot overwrite its own diagnosis.
pub(crate) fn printable(text: &str) -> String {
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
    use super::*;
    use crate::test_runner::filter_cargo_test;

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
        // A sequence cut short takes none of the evidence after it.
        assert_eq!(
            printable("cut \u{1b}[3\nthe cause"),
            "cut \\u{1b}[3\nthe cause"
        );
    }

    #[test]
    fn cargo_status_fixtures_cover_toolchain_layout_and_colour_changes() {
        for line in [
            "     Running unittests src/lib.rs (target/debug/deps/example-abc)",
            "     Running tests/stream.rs (target/debug/build/example-abc/out/stream-abc)",
            "     Running `rustdoc --test src/lib.rs`",
            "     \u{1b}[1m\u{1b}[32mRunning\u{1b}[0m tests/a.rs (target/debug/deps/a-1)",
        ] {
            assert_eq!(CargoLine::parse(line), CargoLine::Running, "{line}");
        }
        for line in [
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.10s",
            "    \u{1b}[1m\u{1b}[32mFinished\u{1b}[0m `release` profile [optimized] target(s) in 1m 01s",
        ] {
            assert_eq!(CargoLine::parse(line), CargoLine::Finished, "{line}");
        }
        for line in [
            "Running cleanup failed",
            "    Finished setup",
            "    Finished `test` profile target(s) in 0.1s\rtest diagnostic",
        ] {
            assert_eq!(CargoLine::parse(line), CargoLine::Other, "{line}");
        }
        assert_eq!(
            CargoLine::parse("   Doc-tests example"),
            CargoLine::DocTests
        );
    }

    #[test]
    fn cargo_diagnostic_fixtures_distinguish_build_and_test_failures() {
        for (line, kind) in [
            ("error[E0425]: cannot find value", CargoLine::Error),
            ("error: could not compile `example`", CargoLine::Error),
            (
                "error: test failed, to rerun pass `--lib`",
                CargoLine::TestFailed,
            ),
            (
                "error: doctest failed, to rerun pass `--doc`",
                CargoLine::DoctestFailed,
            ),
            (
                "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
                CargoLine::BacktraceHint,
            ),
            ("thread 'foo' panicked at src/lib.rs:1:1:", CargoLine::Other),
            ("note: something else entirely", CargoLine::Other),
            (
                "  process didn't exit successfully: `path to executable` (signal: 6, SIGABRT: process abort signal)",
                CargoLine::ProcessExit {
                    command: "path to executable".into(),
                    signal: Some("6, SIGABRT: process abort signal".into()),
                },
            ),
        ] {
            assert_eq!(CargoLine::parse(line), kind, "{line}");
        }
    }

    const NAMED_FAILURE: &str = "\
running 2 tests
test a ... ok
test b ... FAILED

failures:

---- b stdout ----

thread 'b' panicked at src/lib.rs:9:5:
boom

failures:
    b

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";

    const PASSING: &str = "\
running 1 test
test a ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";

    /// The reported shape: a named unit failure, then a rustdoc that dies
    /// before its summary. Both the wrapper and rustdoc's diagnostic show.
    #[test]
    fn a_doctest_that_died_shows_beside_an_earlier_named_failure() {
        let stderr = "\
warning: unused variable: `x`
     Running unittests src/lib.rs (target/debug/deps/foo-abc)
error: test failed, to rerun pass `--lib`
   Doc-tests foo
error[E0425]: cannot find value `y` in this scope
error: doctest failed, to rerun pass `--doc`

Caused by:
  process didn't exit successfully: `rustdoc --test src/lib.rs` (exit status: 1)
error: 2 targets failed:
    `--lib`
    `--doc`
";
        let out = filter_cargo_test(NAMED_FAILURE, stderr).text;
        assert!(out.contains("FAILED b src/lib.rs:9:5 boom"), "{out}");
        assert!(out.contains("Doc-tests foo"), "{out}");
        assert!(out.contains("error[E0425]: cannot find value `y`"), "{out}");
        assert!(
            out.contains("error: doctest failed, to rerun pass `--doc`"),
            "{out}"
        );
        assert!(out.contains("(exit status: 1)"), "{out}");
        assert!(
            out.contains("error: test failed, to rerun pass `--lib`"),
            "{out}"
        );
        assert!(
            !out.contains("unused variable"),
            "the build stays out: {out}"
        );
        assert!(
            !out.contains("2 targets failed"),
            "the footer is dropped: {out}"
        );
    }

    /// The direct-launch entry point keeps its old report for the same text.
    #[test]
    fn the_direct_renderer_is_unchanged() {
        let stderr = "error: doctest failed, to rerun pass `--doc`\n";
        let out = crate::test_runner::filter_test(NAMED_FAILURE, stderr).text;
        assert!(!out.contains("doctest failed"), "{out}");
    }

    /// Under `--quiet` there are no banners: the wrapper still shows, and the
    /// first failure keeps a bounded, labelled tail of what came before it.
    #[test]
    fn a_quiet_run_keeps_the_diagnostic_before_its_first_wrapper() {
        let stderr = "\
error[E0425]: cannot find value `y` in this scope
error: doctest failed, to rerun pass `--doc`
";
        let out = filter_cargo_test(PASSING, stderr).text;
        assert!(out.starts_with("cargo test: 1 passed"), "{out}");
        assert!(out.contains("target unconfirmed"), "{out}");
        assert!(out.contains("error[E0425]"), "{out}");
        assert!(out.contains("error: doctest failed"), "{out}");
    }

    /// Verbose cargo prints `Running` with the rustdoc command right after
    /// `Doc-tests`; both stay the target's banner.
    #[test]
    fn a_verbose_doctest_keeps_both_banners() {
        let stderr = "   Doc-tests foo\n     Running `rustdoc --test src/lib.rs`\nfatal\nerror: doctest failed, to rerun pass `--doc`\n";
        let ev = cargo_evidence(stderr);
        assert_eq!(ev.targets.len(), 1);
        assert_eq!(
            ev.targets[0].banner,
            ["Doc-tests foo", "Running `rustdoc --test src/lib.rs`"]
        );
        assert_eq!(ev.targets[0].body, ["fatal"]);
    }

    /// A target's own line that starts with `Running ` is not a banner.
    #[test]
    fn a_targets_own_running_line_stays_in_its_body() {
        let stderr = "     Running tests/it.rs (target/debug/deps/it-1)\nRunning cleanup failed\nerror: test failed, to rerun pass `--test it`\n";
        let ev = cargo_evidence(stderr);
        assert_eq!(ev.targets[0].body, ["Running cleanup failed"]);
    }

    /// Two failed summaries from one rustdoc target, then another rustdoc
    /// target that died: both wrappers and the second diagnostic show.
    #[test]
    fn several_summaries_never_cancel_a_later_wrapper() {
        let stdout = format!("{NAMED_FAILURE}{}", NAMED_FAILURE.replace('b', "c"));
        let stderr = "   Doc-tests a\nerror: doctest failed, to rerun pass `-p a --doc`\n   Doc-tests z\nerror: rustdoc died\nerror: doctest failed, to rerun pass `-p z --doc`\n";
        let out = filter_cargo_test(&stdout, stderr).text;
        assert!(out.contains("-p a --doc"), "{out}");
        assert!(out.contains("error: rustdoc died"), "{out}");
        assert!(out.contains("-p z --doc"), "{out}");
    }

    /// Cargo failing to prepare a later target leaves an error no wrapper owns.
    #[test]
    fn an_unowned_error_after_the_last_wrapper_is_kept() {
        let stderr = "     Running unittests src/lib.rs (x)\nerror: test failed, to rerun pass `--lib`\n   Doc-tests foo\nerror: could not execute process `rustdoc`\n\nCaused by:\n  No such file\n";
        let ev = cargo_evidence(stderr);
        assert_eq!(ev.targets.len(), 1);
        let tail = ev.unmatched.expect("tail");
        assert_eq!(tail[0], "error: could not execute process `rustdoc`");
        assert!(tail.contains(&"  No such file".to_owned()));
    }

    #[test]
    fn every_cause_section_stays_in_the_wrapper_block() {
        let stderr = "error: test failed, to rerun pass `--lib`\n\nCaused by:\n  could not execute\n\nCaused by:\n  Permission denied\nnote: test exited abnormally; to see the full output pass --no-capture\n";
        let ev = cargo_evidence(stderr);
        let wrapper = &ev.targets[0].wrapper;
        assert!(wrapper.contains(&"  Permission denied".to_owned()));
        assert!(
            wrapper
                .last()
                .is_some_and(|l| l.starts_with("note: test exited"))
        );
        assert!(ev.unmatched.is_none());
    }

    #[test]
    fn a_coloured_wrapper_still_matches() {
        let stderr = "\u{1b}[1m\u{1b}[31merror\u{1b}[0m: test failed, to rerun pass `--lib`\n";
        assert_eq!(cargo_evidence(stderr).targets.len(), 1);
    }

    #[test]
    fn a_long_body_is_bounded_and_says_so() {
        let body: String = (0..5000).map(|n| format!("line {n}\n")).collect();
        let stderr = format!(
            "     Running unittests src/lib.rs (target/debug/deps/example)\n{body}error: test failed, to rerun pass `--lib`\n"
        );
        let out = cargo_evidence(&stderr).render();
        assert!(out.len() < BODY_CAP + 2048, "{}", out.len());
        assert!(out.contains("bytes of stderr omitted"));
        assert!(out.contains("line 0") && out.contains("line 4999"));
        assert!(out.contains("to rerun pass `--lib`"));
    }

    #[test]
    fn a_long_line_keeps_both_ends() {
        let line = format!("start{}end", "x".repeat(5000));
        let clipped = clip_line(&line);
        assert!(clipped.starts_with("start") && clipped.ends_with("end"));
        assert!(clipped.len() < LINE_CAP);
    }
}
