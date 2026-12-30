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
//! A script check has to stay cheap and leave the tree alone, because brokkr
//! may run it beside another command's work. Two rules make that so. The
//! config refuses a command that runs `cargo` or `rustc`
//! (`config_parts/script_check.rs`). And an entry that doesn't declare
//! `writes = true` can't write a file: [`run_one`] starts it in a read-only
//! view the kernel enforces (`crate::process::read_only`), at every stage.
//! Where the kernel refuses the view, as inside an agent's sandbox, the entry
//! runs under `crate::process::landlocked`, which refuses the same writes.
//! Where that is refused too the entry doesn't run, which is an answer of its
//! own ([`Run::Refused`]) and no failure. It never runs unrestricted. A cargo
//! build started from inside a script file fails there too,
//! since it can't open its build directory's lock. With `writes = true` the
//! rustc guard refuses it, by the marker `spawn_script_check` sets.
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
use std::time::{Duration, Instant};

use crate::config::{MatchMode, ScriptCheck, Stream};
use crate::error::{DevError, Program};
use crate::output::child::{CaptureCap, ChildLimit, ChildOptions, DrainIssue, Ending};
use crate::process::early;
use crate::process::read_only::ViewRefused;
use crate::process::spawn::{self, ChildPolicy, FileAccess};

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

/// What became of one script-check.
pub enum Run {
    Judged(Outcome),
    /// The kernel allowed no restriction, so the command never started. Why,
    /// one reason per restriction tried.
    Refused(Vec<String>),
}

/// The captured result of running one script-check.
pub struct Outcome {
    /// It ran under `crate::process::landlocked` because the kernel refused
    /// the mount view.
    pub fallback: bool,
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
/// Returns `Err` only when the process could not be spawned or waited for, or
/// on a cooperative shutdown (`Interrupted`).
///
/// Every path that runs an entry comes through here, so this is where its
/// file access is decided: read-only unless the entry declares `writes`. A
/// refused write is the command's own error, `Read-only file system`; it
/// doesn't fail the entry by itself, the sentinel still decides.
///
/// `deadline` bounds the command's wall time. The shell runs in its own
/// process group, so a deadline kill takes the whole pipeline down, not just
/// `sh`; that is safe because every caller runs inside `check`'s
/// `SigtermGuard`, whose flag poll forwards an interrupt to the group.
///
/// When the shell exits and its output has settled, whatever it left in its
/// group is killed. Without that, a background job of a `writes` entry could
/// keep writing after the lock is released. In the early checks nothing has a
/// group of its own, so there everything the entry started is ended instead,
/// also what left the group (`early::end_descendants`). An entry that can't be
/// cleaned up after there is an `Err`.
pub fn run_one(
    console: &ConsoleSession,
    check: &ScriptCheck,
    cwd: &Path,
    deadline: Duration,
) -> Result<Run, DevError> {
    let access: &[FileAccess] = if check.may_write() {
        &[FileAccess::ReadWrite]
    } else {
        &[FileAccess::ReadOnly, FileAccess::Landlocked]
    };
    run_with(console, check, cwd, deadline, access)
}

/// [`run_one`] under the first of `access` the kernel allows.
fn run_with(
    console: &ConsoleSession,
    check: &ScriptCheck,
    cwd: &Path,
    deadline: Duration,
    access: &[FileAccess],
) -> Result<Run, DevError> {
    if !early::active() {
        return supervise_one(console, check, cwd, deadline, access);
    }
    let refused = |error: std::io::Error| {
        if crate::shutdown::should_unwind() {
            return DevError::Interrupted;
        }
        DevError::Refused(format!(
            "script-check {:?} can't be cleaned up after: {error}",
            check.name
        ))
    };
    early::adopt_orphans().map_err(refused)?;
    let outcome = supervise_one(console, check, cwd, deadline, access);
    // Also after an error, which can come with the script still running.
    let cleaned = early::end_descendants().map_err(refused);
    let outcome = outcome?;
    cleaned?;
    Ok(outcome)
}

fn supervise_one(
    console: &ConsoleSession,
    check: &ScriptCheck,
    cwd: &Path,
    deadline: Duration,
    access: &[FileAccess],
) -> Result<Run, DevError> {
    let signal_guard = crate::shutdown::SigtermGuard::install(console);
    let isolation = crate::shutdown::ChildIsolation::ProcessGroup(&signal_guard);
    let start = Instant::now();
    let launch = |access| {
        // Gates deliberately use the host shell and inherit its ordinary
        // environment; only their file access is confined.
        let mut command = ChildPolicy::plain().command(
            console,
            "sh",
            &["-c", &check.command],
            Some(cwd),
            &[],
            isolation,
        )?;
        spawn::capture_stdio(&mut command);
        spawn::spawn_script_check(console, command, access)
    };
    let (child, fallback) = match first_allowed(access, launch)? {
        Launch::Started(child, access) => (child, access == FileAccess::Landlocked),
        Launch::Refused(reasons) => return Ok(Run::Refused(reasons)),
    };
    let options = ChildOptions {
        capture_cap: CaptureCap {
            stdout: CAPTURE_LIMIT + 1,
            stderr: CAPTURE_LIMIT + 1,
        },
        cleanup_group_on_exit: true,
        ..ChildOptions::DEFAULT
    };
    let run = crate::output::child::supervise_child(
        console,
        child,
        "sh",
        start,
        ChildLimit::Wall(deadline),
        isolation,
        options,
        |_| None,
    );
    match &run.ending {
        Ending::Interrupted => return Err(DevError::Interrupted),
        Ending::WaitFailed(failure) => {
            return Err(DevError::Wait {
                program: Program::from("sh"),
                failure: failure.clone(),
            });
        }
        _ => {}
    }
    let mut outcome = Outcome {
        fallback,
        passed: false,
        notes: Vec::new(),
        timed_out: run.ending.is_deadline().then_some(deadline),
        signal: run.ending.signal(),
        stdout_truncated: run.stdout.len() > CAPTURE_LIMIT,
        stderr_truncated: run.stderr.len() > CAPTURE_LIMIT,
        stdout: run.stdout,
        stderr: run.stderr,
        stdout_drain_issue: run.stdout_drain_issue,
        stderr_drain_issue: run.stderr_drain_issue,
    };
    outcome.stdout.truncate(CAPTURE_LIMIT);
    outcome.stderr.truncate(CAPTURE_LIMIT);
    // A numeric shell exit can also represent a descendant's signal death.
    // The gate contract accepts every numeric exit when the sentinel matches.
    outcome.passed = run.ending.exit_code().is_some()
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
    Ok(Run::Judged(outcome))
}

enum Launch<C> {
    Started(C, FileAccess),
    Refused(Vec<String>),
}

/// Launch under the first of `access` the kernel allows, each in a child of
/// its own: a view refused halfway leaves its process in a namespace. Only a
/// refusal the child itself reported moves on to the next, since after any
/// other launch error the command may have been at fault.
fn first_allowed<C>(
    access: &[FileAccess],
    launch: impl Fn(FileAccess) -> Result<C, DevError>,
) -> Result<Launch<C>, DevError> {
    let mut reasons = Vec::new();
    for access in access {
        let error = match launch(*access) {
            Ok(child) => return Ok(Launch::Started(child, *access)),
            Err(error) => error,
        };
        let refused = match &error {
            DevError::Spawn { error: source, .. } => source
                .get_ref()
                .and_then(|source| source.downcast_ref::<ViewRefused>()),
            _ => None,
        };
        let Some(refused) = refused else {
            return Err(error);
        };
        reasons.push(refused.to_string());
        if !refused.is_of_the_mounts() {
            break;
        }
    }
    Ok(Launch::Refused(reasons))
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
    use super::{FileAccess, Outcome, Run, collect_notes, evaluate, render_note};
    use crate::config::{Diagnostics, MatchMode, ScriptCheck, Stage, Stream};
    use crate::rustc_text::{Level, rustc_blocks};

    fn judged(run: Run) -> Outcome {
        match run {
            Run::Judged(outcome) => outcome,
            Run::Refused(reasons) => panic!("the kernel refused: {reasons:?}"),
        }
    }

    fn run_one(
        console: &crate::output::ConsoleSession,
        check: &ScriptCheck,
        cwd: &std::path::Path,
        deadline: std::time::Duration,
    ) -> Result<Outcome, crate::error::DevError> {
        super::run_one(console, check, cwd, deadline).map(judged)
    }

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
            writes: false,
            needs_lock: None,
        };
        let started = std::time::Instant::now();
        let deadline = std::time::Duration::from_millis(300);
        let outcome =
            run_one(console, &check, std::path::Path::new("."), deadline).expect("spawned");
        assert_eq!(outcome.timed_out, Some(deadline));
        assert!(!outcome.passed);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    fn entry(command: &str, writes: bool) -> ScriptCheck {
        ScriptCheck {
            name: "access".into(),
            command: command.into(),
            expect: "ok".into(),
            match_mode: MatchMode::LastLine,
            stream: Stream::Stdout,
            stage: Stage::PreClippy,
            diagnostics: Diagnostics::Opaque,
            when: crate::config::Cadence::Always,
            note: None,
            writes,
            needs_lock: None,
        }
    }

    /// Creating, writing, renaming and removing, and the metadata changes a
    /// path-based restriction would miss.
    #[test]
    fn an_entry_without_writes_cannot_change_a_file() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("script_check", "read_only");
        let victim = dir.join("victim");
        std::fs::write(&victim, "text").expect("victim");
        let before = std::fs::metadata(&victim).expect("metadata");
        let deadline = std::time::Duration::from_secs(10);
        for change in [
            "touch victim",
            "touch new",
            "chmod 600 victim",
            "echo x >> victim",
            "true > victim",
            "mv victim moved",
            "rm -f victim",
            "mkdir made",
            "sh -c 'echo x > victim'",
        ] {
            let command = format!("export LC_ALL=C; {change} && echo changed; echo ok");
            let check = entry(&command, false);
            let outcome = run_one(console, &check, &dir, deadline).expect("spawned");
            // The denial is the command's to report; the sentinel decides.
            assert!(outcome.passed, "{change}");
            assert_eq!(outcome.stdout, b"ok\n", "{change}");
            let stderr = String::from_utf8_lossy(&outcome.stderr);
            // Inside a sandbox these run under the fallback, whose own test
            // knows both of its errors.
            assert!(
                outcome.fallback || stderr.contains("Read-only file system"),
                "{change}: {stderr}"
            );
        }
        let after = std::fs::metadata(&victim).expect("metadata");
        assert_eq!(
            before.modified().expect("mtime"),
            after.modified().expect("mtime")
        );
        assert_eq!(before.permissions(), after.permissions());
        assert_eq!(std::fs::read(&victim).expect("text"), b"text");
        assert_eq!(std::fs::read_dir(&dir).expect("scratch").count(), 1);

        let check = entry("echo x > new && rm victim && echo ok", true);
        assert!(
            run_one(console, &check, &dir, deadline)
                .expect("spawned")
                .passed
        );
        assert!(dir.join("new").exists() && !victim.exists());
    }

    /// What an ordinary read-only check does, in the restricted view.
    #[test]
    fn a_read_only_entry_keeps_pipes_devices_and_its_identity() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("script_check", "identity");
        std::fs::write(dir.join("own"), "text").expect("own");
        let deadline = std::time::Duration::from_secs(10);
        for command in [
            "echo noise > /dev/null && printf 'b\\nok\\n' | LC_ALL=C sort | tail -n 1",
            "ls /missing 2> /dev/null; echo ok > /dev/stdout",
            "test -z \"$(cat)\" && echo ok",
            "test -n \"$(cat own)\" && echo ok",
            "test -z \"$MAKEFLAGS$MFLAGS$CARGO_MAKEFLAGS\" && echo ok",
            "grep -q 'NoNewPrivs:.1' /proc/self/status && echo ok",
            "grep -q 'CapBnd:.0*$' /proc/self/status && echo ok",
            "test -O own && echo ok",
        ] {
            let outcome =
                run_one(console, &entry(command, false), &dir, deadline).expect("spawned");
            assert!(
                outcome.passed,
                "{command}: {} {}",
                String::from_utf8_lossy(&outcome.stdout),
                String::from_utf8_lossy(&outcome.stderr)
            );
        }
    }

    /// Neither kind of entry can have a compile admitted, not even one brokkr
    /// itself was started with.
    #[test]
    fn an_entry_carries_the_marker_and_no_capability() {
        let console = &crate::output::ConsoleSession::new();
        let here = std::path::Path::new(".");
        let deadline = std::time::Duration::from_secs(10);
        let command = format!(
            "test \"${}\" = 1 && test -z \"${}\" && echo ok",
            brokkr_child_env::SCRIPT_CHECK_ENV,
            brokkr_child_env::CAPABILITY_ENV,
        );
        for writes in [false, true] {
            let outcome =
                run_one(console, &entry(&command, writes), here, deadline).expect("spawned");
            assert!(outcome.passed, "writes = {writes}");
        }
    }

    /// A job the shell leaves behind is killed with its group, even one that
    /// closed both streams. Its end of the FIFO closes when it dies, so no PID
    /// is looked up.
    #[test]
    fn a_background_job_does_not_outlive_its_entry() {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("script_check", "leftover");
        let deadline = std::time::Duration::from_secs(10);
        let made = entry("mkfifo alive ready && echo ok", true);
        assert!(
            run_one(console, &made, &dir, deadline)
                .expect("spawned")
                .passed
        );
        let mut alive = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(dir.join("alive"))
            .expect("alive");
        // The shell waits for the job to have its streams in place.
        let left = entry(
            "(exec > /dev/null 2>&1 3> alive; echo up >&3; echo > ready; sleep 60) & \
             read -r line < ready; echo ok",
            true,
        );
        assert!(
            run_one(console, &left, &dir, deadline)
                .expect("spawned")
                .passed
        );
        let started = std::time::Instant::now();
        let mut text = Vec::new();
        // End of file, not WouldBlock: no writer is left.
        while let Err(error) = alive.read_to_end(&mut text) {
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(text, b"up\n");
    }

    /// What a refused step of the restriction arrives as: its number, then the
    /// error.
    fn refused_step(step: u8) -> crate::error::DevError {
        let mut bytes = [step; crate::process::read_only::REFUSAL_BYTES];
        bytes[1..].copy_from_slice(&libc::EPERM.to_ne_bytes());
        crate::error::DevError::Spawn {
            program: "sh".into(),
            error: std::io::Error::other(super::ViewRefused::from_bytes(bytes)),
        }
    }

    const NAMESPACE: u8 = 0;
    const DESCRIPTORS: u8 = 5;
    const LANDLOCK: u8 = 6;

    #[test]
    fn only_a_refused_mount_view_tries_the_fallback() {
        let read_only = [FileAccess::ReadOnly, FileAccess::Landlocked];
        let tried = std::cell::RefCell::new(Vec::new());
        let run = |answers: [Option<u8>; 2]| {
            tried.borrow_mut().clear();
            super::first_allowed(&read_only, |access| {
                let at = tried.borrow().len();
                tried.borrow_mut().push(access);
                answers[at].map_or(Ok(()), |step| Err(refused_step(step)))
            })
        };
        assert!(matches!(
            run([None, None]),
            Ok(super::Launch::Started((), FileAccess::ReadOnly))
        ));
        assert!(matches!(
            run([Some(NAMESPACE), None]),
            Ok(super::Launch::Started((), FileAccess::Landlocked))
        ));
        let Ok(super::Launch::Refused(reasons)) = run([Some(NAMESPACE), Some(LANDLOCK)]) else {
            panic!("a launch");
        };
        assert!(reasons[0].contains("user and mount namespace"));
        assert!(reasons[1].contains("Landlock"));
        // Neither restriction would hold with a descriptor left open.
        assert!(matches!(
            run([Some(DESCRIPTORS), None]),
            Ok(super::Launch::Refused(reasons)) if reasons.len() == 1
        ));
        assert_eq!(tried.borrow().len(), 1);

        // Any other launch error can be the command's own.
        let broken = super::first_allowed(&read_only, |_| -> Result<(), _> {
            Err(crate::error::DevError::Spawn {
                program: "sh".into(),
                error: std::io::Error::from_raw_os_error(libc::EPERM),
            })
        });
        assert!(broken.is_err());
    }

    #[test]
    fn an_entry_no_restriction_is_allowed_for_never_starts() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("script_check", "refused");
        let deadline = std::time::Duration::from_secs(10);
        let check = entry("echo ran > ran", false);
        let run = super::run_with(console, &check, &dir, deadline, &[]).expect("an answer");
        assert!(matches!(run, super::Run::Refused(_)));
        assert!(!dir.join("ran").exists());
    }

    /// The fallback refuses what the mount view refuses, the changes Landlock
    /// alone would miss included, and says so in either of two errors.
    #[test]
    fn the_fallback_refuses_the_same_writes() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("script_check", "fallback");
        let victim = dir.join("victim");
        std::fs::write(&victim, "text").expect("victim");
        std::fs::create_dir(dir.join("empty")).expect("directory");
        let before = std::fs::metadata(&victim).expect("metadata");
        let deadline = std::time::Duration::from_secs(10);
        let run = |command: &str| {
            let command = format!("export LC_ALL=C; {command}");
            let fallback = [FileAccess::Landlocked];
            super::run_with(console, &entry(&command, false), &dir, deadline, &fallback)
                .map(judged)
                .expect("spawned")
        };
        for change in [
            "touch victim",
            "touch new",
            "chmod 600 victim",
            "chown \"$(id -u)\" victim",
            "echo x >> victim",
            "true > victim",
            "truncate -s 0 victim",
            "mv victim moved",
            "ln victim linked",
            "ln -s victim linked",
            "rm -f victim",
            "rmdir empty",
            "mkdir made",
            "mkfifo pipe",
            "sh -c 'echo x > victim'",
        ] {
            let outcome = run(&format!("{change} && echo changed; echo ok"));
            assert!(outcome.passed && outcome.fallback, "{change}");
            assert_eq!(outcome.stdout, b"ok\n", "{change}");
            let stderr = String::from_utf8_lossy(&outcome.stderr);
            assert!(
                stderr.contains("Permission denied") || stderr.contains("Read-only file system"),
                "{change}: {stderr}"
            );
        }
        let after = std::fs::metadata(&victim).expect("metadata");
        assert_eq!(
            before.modified().expect("mtime"),
            after.modified().expect("mtime")
        );
        assert_eq!(before.permissions(), after.permissions());
        assert_eq!(std::fs::read(&victim).expect("text"), b"text");
        assert_eq!(std::fs::read_dir(&dir).expect("scratch").count(), 2);

        for works in [
            "test ! -w victim && test -r victim && echo ok",
            "echo noise > /dev/null && printf 'b\\nok\\n' | sort | tail -n 1",
            "ls /missing 2> /dev/null; echo ok > /dev/stdout",
            "test -z \"$(cat)\" && echo ok",
            "test -O victim && echo ok",
            "grep -q 'NoNewPrivs:.1' /proc/self/status && echo ok",
            "test \"$(ls /proc/self/fd | wc -l)\" -le 4 && echo ok",
        ] {
            let outcome = run(works);
            assert!(
                outcome.passed,
                "{works}: {} {}",
                String::from_utf8_lossy(&outcome.stdout),
                String::from_utf8_lossy(&outcome.stderr)
            );
        }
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
            writes: false,
            needs_lock: None,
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
            writes: false,
            needs_lock: None,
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
            writes: false,
            needs_lock: None,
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
