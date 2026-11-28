//! Prefixed console output (`[build]`, `[bench]`, `[run]`, `[error]` and the
//! rest), the quiet switch, run-log teeing and the status line. The channel
//! contract is `reference/output.md`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::run_log::LiveRunLog;

// --- Quiet mode ---

static QUIET: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
pub fn set_quiet(q: bool) {
    QUIET.store(q, Ordering::Relaxed);
}

pub fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

// --- Prefixed output ---
// Every prefixed printer goes through `emit_text`, so each line reaches the run
// log and the renderer (which keeps a drawn status line intact) - none writes
// to the console directly. Prefixed output defaults to stdout; `sidecar_msg`
// narration is stderr. Late bookkeeping warnings also use stderr to preserve
// a final JSON trailer; their bounded path still attempts both log and renderer.
// Other stderr users are free-standing output (a subcommand's own report, the
// man pager), not prefixed lines.
//
// The prefix is "[tag]" padded to 10 columns, so messages align for the usual
// short tags; a longer tag ("[download]") is followed by one space and
// overflows the column rather than being cut.
//
// Quiet mode split: `run_msg`, `download_msg` and the lock, strays and guard
// printers always print because they represent user-facing actions that should
// be visible even in non-verbose mode. The others (`build_msg`, `bench_msg`,
// `result_msg`) are suppressed in quiet mode because they are
// internal progress messages. `verify_msg` prints live. Hotpath
// interpretation notes, errors and warnings are never suppressed.

// --- Run log and status line ---
// `brokkr check` tees every line it prints - plus the narration it no longer
// prints (`detail`) - into a per-run log file, and on a terminal keeps one
// transient status line under the output. Both live here because every
// prefixed printer has to go through them: a persistent line written past a
// drawn status line without clearing it first garbles both.
//
// Two locks, never nested: the log writer and the renderer. Forced output
// bounds acquisition of those mutexes. File writes, stream locks and stream
// writes can still block, so watchdog timers run separately from output.

struct Renderer {
    status: Option<String>,
    drawn: bool,
}

static RENDER: Mutex<Renderer> = Mutex::new(Renderer {
    status: None,
    drawn: false,
});
static RUN_LOG: Mutex<Option<LiveRunLog>> = Mutex::new(None);
static STATUS_ENABLED: AtomicBool = AtomicBool::new(false);
/// Set by [`reserve_stdout`]: every console line goes to stderr, and stdout
/// carries only command data or inherited program output.
static STDOUT_RESERVED: AtomicBool = AtomicBool::new(false);

/// Reserve stdout for a command's data. Send prefixed lines and raw replay
/// to stderr and disable the status line. Set once at startup so a caller
/// capturing stdout (`bin=$(brokkr build NAME)`) sees only the command data.
pub fn reserve_stdout() {
    STDOUT_RESERVED.store(true, Ordering::Relaxed);
    STATUS_ENABLED.store(false, Ordering::Relaxed);
}

/// A data line for callers whose output is best-effort.
pub fn data_stdout(line: &str) {
    if let Err(error) = try_data_stdout(line) {
        warn_forced(&format!("could not write stdout: {error}"));
    }
}

/// One line of a command's data on stdout, teed to the run log.
pub fn try_data_stdout(line: &str) -> std::io::Result<()> {
    let text = format!("{line}\n");
    log_write(&text, false);
    write_stdout(&text)
}

/// Write data verbatim and report errors from either the write or flush.
pub fn write_stdout(text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let _held = RENDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

/// The longest status line drawn, in chars. The line is transient and is
/// never read back, so a fixed cap is enough to keep it from wrapping on an
/// ordinary terminal (a wrapped line cannot be cleared with one `\r`).
const STATUS_WIDTH: usize = 100;

/// Start teeing output into a newly created read/write log file. Writes go
/// straight to the file, with retention applied by the live writer.
pub fn open_run_log(file: std::fs::File) {
    *RUN_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(LiveRunLog::new(file));
}

pub fn close_run_log() {
    RUN_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
}

/// Turn the status line on when stdout is a terminal. Off otherwise: a pipe or
/// a file (the LLM case) gets persistent lines only.
pub fn enable_status_line() {
    use std::io::IsTerminal;
    if STDOUT_RESERVED.load(Ordering::Relaxed) {
        return;
    }
    STATUS_ENABLED.store(std::io::stdout().is_terminal(), Ordering::Relaxed);
}

/// Clear any drawn status line and stop drawing one.
pub fn disable_status_line() {
    let mut r = RENDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    r.status = None;
    render(&mut r, Stream::Out, b"");
    STATUS_ENABLED.store(false, Ordering::Relaxed);
}

/// Show `msg` as the transient status line (a no-op off a terminal). Replaced
/// by the next status, and cleared from under every persistent line.
///
/// On or off a terminal, the text is also narration on the calling thread's
/// innermost activity on the live hold (`lockfile::activity::narrate`), which
/// is how `brokkr lock` from another shell sees the same line.
pub fn status(msg: &str) {
    crate::lockfile::activity::narrate(msg);
    if !STATUS_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let line: String = format!("[....]    {msg}")
        .chars()
        .take(STATUS_WIDTH)
        .collect();
    let mut r = RENDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    r.status = Some(line);
    render(&mut r, Stream::Out, b"");
}

/// Narration for the run log only: what a passing run no longer prints but a
/// reader investigating one (a slow build, a cross-host comparison) needs.
/// Dropped when no log is open - so call it only from code that runs under a
/// command that opens one (`check`, `test`, measured runs, `crit`); code
/// shared with commands that do not must use [`detail_or_console`].
pub fn detail(msg: &str) {
    log_write(&prefixed("[run]     ", msg), false);
}

/// [`detail`] when a run log is open; otherwise a quiet-gated `[run]` console
/// line. For narration from shared code (the lock's toolchain move, `--commit`
/// worktrees) that also runs under commands with no run log, where a
/// log-only line would vanish.
pub fn detail_or_console(msg: &str) {
    let open = RUN_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some();
    if open {
        detail(msg);
    } else if !is_quiet() {
        emit("[run]     ", msg);
    }
}

/// `prefix` on every line of `msg`, newline-terminated.
fn prefixed(prefix: &str, msg: &str) -> String {
    let mut out = String::new();
    for line in msg.lines() {
        out.push_str(prefix);
        out.push_str(line);
        out.push('\n');
    }
    if msg.is_empty() {
        out.push_str(prefix.trim_end());
        out.push('\n');
    }
    out
}

/// Append to the run log, if one is open. `forced` bounds the wait for the
/// mutex. The write itself can still block.
fn log_write(text: &str, forced: bool) {
    log_write_bytes(text.as_bytes(), forced, false);
}

fn log_write_bytes(text: &[u8], forced: bool, error: bool) {
    let guard = if forced {
        lock_patiently(&RUN_LOG)
    } else {
        Some(
            RUN_LOG
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    };
    if let Some(mut guard) = guard
        && let Some(log) = guard.as_mut()
        && let Err(error) = log.append(text, error)
    {
        guard.take();
        drop(guard);
        // The log may end in a partial line. Stop appending and report once.
        // Send the warning to stderr without attempting another log write.
        render_shutdown_warning(&prefixed(
            "[warn]    ",
            &format!("could not write run log: {error}; continuing without a run log"),
        ));
    }
}

/// Try a console or log mutex for about a second, then give up.
fn lock_patiently<T>(m: &Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    for _ in 0..100 {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    None
}

/// Which console stream a persistent line goes to. The status line lives on
/// stdout; a stderr line still clears and redraws it, since both share the
/// terminal.
#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

/// Write `text` (whole lines) to `stream` under the renderer: clear a drawn
/// status line, write, redraw it. Write errors are ignored - a reader that
/// closed the pipe must not turn into a panic that stops the run log.
fn render(r: &mut Renderer, stream: Stream, text: &[u8]) {
    use std::io::Write;
    let stream = if STDOUT_RESERVED.load(Ordering::Relaxed) {
        Stream::Err
    } else {
        stream
    };
    // A stderr-only write needs stdout only to clear or draw a status line.
    if matches!(stream, Stream::Err)
        && !r.drawn
        && (!STATUS_ENABLED.load(Ordering::Relaxed) || r.status.is_none())
    {
        render_stderr(text);
        return;
    }
    let mut out = std::io::stdout().lock();
    if r.drawn {
        out.write_all(b"\r\x1b[2K").ok();
        r.drawn = false;
    }
    match stream {
        Stream::Out => {
            out.write_all(text).ok();
        }
        Stream::Err => {
            // Order the clear before the stderr write on a shared terminal.
            out.flush().ok();
            render_stderr(text);
        }
    }
    if STATUS_ENABLED.load(Ordering::Relaxed)
        && let Some(s) = &r.status
    {
        out.write_all(s.as_bytes()).ok();
        r.drawn = true;
    }
    out.flush().ok();
}

fn render_stderr(text: &[u8]) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    err.write_all(text).ok();
    err.flush().ok();
}

/// Print an already-prefixed block to `stream` and tee it to the run log.
/// The whole block goes out under one renderer hold, so nothing can split it.
fn emit_text(stream: Stream, text: &str) {
    emit_text_with_priority(stream, text, false);
}

fn emit_text_with_priority(stream: Stream, text: &str, error: bool) {
    log_write_bytes(text.as_bytes(), false, error);
    let mut r = RENDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    render(&mut r, stream, text.as_bytes());
}

/// Print a persistent block (every line prefixed) and tee it to the run log.
fn emit(prefix: &str, msg: &str) {
    emit_text(Stream::Out, &prefixed(prefix, msg));
}

/// Quiet hides progress on the console, while retaining it in the run log.
fn emit_progress(prefix: &str, msg: &str) {
    let text = prefixed(prefix, msg);
    if is_quiet() {
        log_write(&text, false);
    } else {
        emit_text(Stream::Out, &text);
    }
}

/// The prefix for `tag` (brackets included): padded to the 10-column prefix
/// field, and always followed by a space even when the tag is wider.
fn tag_prefix(tag: &str) -> String {
    format!("{tag:<9} ")
}

/// [`emit`] for a bare tag such as `"[lock]"`.
fn emit_tag(tag: &str, msg: &str) {
    emit(&tag_prefix(tag), msg);
}

/// A shutdown error on stderr, so a late message leaves the JSON trailer
/// intact. The waits for the log and renderer mutexes are bounded, but the
/// writes can still block. Skip a busy renderer.
pub fn error_forced(msg: &str) {
    let text = prefixed("[error]   ", msg);
    log_write_bytes(text.as_bytes(), true, true);
    if let Some(mut r) = lock_patiently(&RENDER) {
        render(&mut r, Stream::Err, text.as_bytes());
    }
}

/// Print `msg` with no tag, through the renderer and into the run log - for
/// machine-readable lines such as `check --json`'s trailer.
pub fn plain(msg: &str) {
    emit("", msg);
}

/// Replay captured stdout without adding or removing bytes.
#[cfg(test)]
pub fn raw_stdout(text: &str) {
    raw_stdout_bytes(text.as_bytes());
}

/// Raw pipe chunks retain arbitrary bytes, including split UTF-8 sequences.
#[cfg(test)]
pub fn raw_stdout_bytes(bytes: &[u8]) {
    emit_bytes(Stream::Out, bytes);
}

#[cfg(test)]
fn emit_bytes(stream: Stream, bytes: &[u8]) {
    log_write_bytes(bytes, false, false);
    let mut r = RENDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    render(&mut r, stream, bytes);
}

/// Test narration is the requested command result, visible in quiet mode too.
pub fn test_msg(msg: &str) {
    emit_tag("[test]", msg);
}

pub fn build_msg(msg: &str) {
    emit_progress("[build]   ", msg);
}

pub fn run_msg(msg: &str) {
    emit("[run]     ", msg);
}

pub fn result_msg(msg: &str) {
    emit_result(msg, false);
}

/// A result which cannot be retrieved later must remain visible in quiet mode.
pub fn result_forced(msg: &str) {
    emit_result(msg, true);
}

fn emit_result(msg: &str, forced: bool) {
    let text = prefixed("[result]  ", msg);
    if !forced && is_quiet() {
        log_write(&text, false);
    } else {
        emit_text(Stream::Out, &text);
    }
}

pub fn bench_msg(msg: &str) {
    emit_progress(&tag_prefix("[bench]"), msg);
}

/// Interpretation notes must remain visible even on a quiet measured run.
#[cfg(test)]
pub fn hotpath_msg(msg: &str) {
    emit_tag("[hotpath]", msg);
}

/// A planned action under `--dry-run`, tagged `[dry-run]` rather than `[run]`
/// (it is not a run). Not quiet-gated, like [`run_msg`].
pub fn dry_run_msg(msg: &str) {
    emit_tag("[dry-run]", msg);
}

/// Lock events: acquisition, the wait, `brokkr lock`, `brokkr kill`.
pub fn lock_msg(msg: &str) {
    emit_tag("[lock]", msg);
}

/// `brokkr serve`: starting, listing and stopping served programs.
pub fn serve_msg(msg: &str) {
    emit_tag("[serve]", msg);
}

/// The stray-process reaps and `brokkr strays`.
pub fn strays_msg(msg: &str) {
    emit_tag("[strays]", msg);
}

/// `brokkr guard`: the rustc-wrapper fence.
pub fn guard_msg(msg: &str) {
    emit_tag("[guard]", msg);
}

/// Sidecar narration stays off its query data stream on stdout.
pub fn sidecar_msg(msg: &str) {
    let text = prefixed(&tag_prefix("[sidecar]"), msg);
    if is_quiet() {
        log_write(&text, false);
    } else {
        emit_text(Stream::Err, &text);
    }
}

/// The line that alone names a sidecar session with no results row, visible
/// in quiet mode: like an unretrievable [`result_forced`] result, nothing
/// else will show its id again. Measured runs are quiet by default.
#[cfg(test)]
pub fn sidecar_forced(msg: &str) {
    emit_text(Stream::Err, &prefixed(&tag_prefix("[sidecar]"), msg));
}

/// Requested sidecar provenance remains visible in quiet mode.
pub fn sidecar_info(msg: &str) {
    emit_text(Stream::Err, &prefixed(&tag_prefix("[sidecar]"), msg));
}

/// A warning in sidecar provenance, kept off the query data stream.
pub fn sidecar_warn(msg: &str) {
    emit_text(Stream::Err, &prefixed("[warn]    ", msg));
}

/// An error in sidecar provenance, kept off the query data stream.
pub fn sidecar_error(msg: &str) {
    emit_text_with_priority(Stream::Err, &prefixed("[error]   ", msg), true);
}

pub fn litehtml_msg(msg: &str) {
    emit_tag("[litehtml]", msg);
}

pub fn sluggrs_msg(msg: &str) {
    emit_tag("[sluggrs]", msg);
}

/// `brokkr install`'s `[[install]]` steps, announced like its cargo runs.
pub fn install_msg(msg: &str) {
    emit_tag("[install]", msg);
}

pub fn deps_msg(msg: &str) {
    emit_tag("[deps]", msg);
}

pub fn wc_msg(msg: &str) {
    emit_tag("[wc]", msg);
}

thread_local! {
    /// The errors this thread is holding back instead of printing, while a
    /// [`capture_errors`] call is in progress.
    static HELD_ERRORS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Run `f`, holding back every [`error`] it prints on this thread, and return
/// them beside its result. For work whose failure is not yet a failure of the
/// command: a preparation that may degrade to "no inventory" and then be
/// retried by the step that actually needs it, which prints its own error once.
/// Calls nest: an inner call's errors are returned to it and the outer call's
/// holding resumes where it was.
///
/// Only errors are held. A [`warn`] prints at once: the held vector replays as
/// errors, so holding a warning would either turn it into one or need a typed
/// replay at every caller, and a warning is true whether or not the held work
/// later fails.
pub fn capture_errors<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let outer = HELD_ERRORS.with(|h| h.borrow_mut().replace(Vec::new()));
    let out = f();
    let held = HELD_ERRORS
        .with(|h| std::mem::replace(&mut *h.borrow_mut(), outer))
        .unwrap_or_default();
    (out, held)
}

/// Print an error message. Multi-line messages get each line prefixed.
/// Errors are NEVER suppressed by quiet mode.
pub fn error(msg: &str) {
    if msg.is_empty() {
        return;
    }
    let held = HELD_ERRORS.with(|h| {
        h.borrow_mut()
            .as_mut()
            .map(|v| v.push(msg.to_owned()))
            .is_some()
    });
    if !held {
        emit_text_with_priority(Stream::Out, &prefixed("[error]   ", msg), true);
    }
}

/// Print a warning message. Multi-line messages get each line prefixed.
/// Warnings are NEVER suppressed by quiet mode. They stay on stdout during
/// `check --json` too: that flag appends its JSON summary as the last line; it
/// does not make stdout JSON-only.
pub fn warn(msg: &str) {
    if !msg.is_empty() {
        emit("[warn]    ", msg);
    }
}

/// Startup diagnostics precede CLI parsing and stdout reservation.
pub(crate) fn startup_warn(msg: &str) {
    emit_text(Stream::Err, &prefixed("[warn]    ", msg));
}

/// A late bookkeeping warning on stderr, with bounded log and renderer waits.
/// For lock metadata and late history writes, when stdout may already end in
/// JSON. A busy renderer can be bypassed through stderr.
/// This is ordinary thread code, never an async signal handler.
pub fn warn_forced(msg: &str) {
    if !msg.is_empty() {
        let text = prefixed("[warn]    ", msg);
        log_write(&text, true);
        render_shutdown_warning(&text);
    }
}

fn render_shutdown_warning(text: &str) {
    if let Some(mut r) = lock_patiently(&RENDER) {
        render(&mut r, Stream::Err, text.as_bytes());
    } else {
        // Give the warning a chance on stderr. Its lock and write can block.
        use std::io::Write;
        std::io::stderr().lock().write_all(text.as_bytes()).ok();
    }
}

/// `"1 rule"` / `"5 rules"` - a count with its noun, pluralized by the
/// count instead of the `(s)` hedge. Covers the regular plurals brokkr's
/// messages use: `+s`, `+es` after `s`, and consonant + `y` to `ies`
/// (`"capability"`, `"entry"`; `"key"` stays `"keys"`). A noun with an
/// irregular plural wants its own format string, not a smarter helper.
pub fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else if let Some(stem) = noun.strip_suffix('y')
        && stem
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphabetic() && !"aeiou".contains(c))
    {
        format!("{n} {stem}ies")
    } else if ["s", "x", "z", "ch", "sh"]
        .iter()
        .any(|end| noun.ends_with(end))
    {
        format!("{n} {noun}es")
    } else {
        format!("{n} {noun}s")
    }
}

/// Human-facing elapsed duration: milliseconds below one second, tenths of a
/// second until rounding reaches one minute, then whole minutes/seconds or
/// hours/minutes.
pub fn format_duration(duration: Duration) -> String {
    if duration < Duration::from_secs(1) {
        return format!("{}ms", duration.as_millis());
    }
    const ROUND_TO_MINUTE: Duration = Duration::from_millis(59_950);
    if duration < ROUND_TO_MINUTE {
        return format!("{:.1}s", duration.as_secs_f64());
    }
    let secs = duration.as_secs().max(60);
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod duration_tests {
    use super::*;

    #[test]
    fn rounded_minute_uses_minute_format() {
        assert_eq!(
            format_duration(Duration::from_nanos(59_949_999_999)),
            "59.9s"
        );
        assert_eq!(format_duration(Duration::from_millis(59_950)), "1m00s");
        assert_eq!(format_duration(Duration::from_secs(60)), "1m00s");
    }
}

/// A byte count in binary units, `df`-style: `512B`, `3K`, `14G`, `1.8T`.
/// Shared by `brokkr env`'s storage rows and the free-space gate.
#[allow(clippy::cast_precision_loss)] // a display figure
pub fn format_bytes(b: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    const TB: u64 = GB * 1024;
    if b >= TB {
        format!("{:.1}T", b as f64 / TB as f64)
    } else if b >= GB {
        format!("{}G", b / GB)
    } else if b >= MB {
        format!("{}M", b / MB)
    } else if b >= KB {
        format!("{}K", b / KB)
    } else {
        format!("{b}B")
    }
}

#[cfg(test)]
mod count_tests {
    // The whole point is the `1` case: `1 rules` (and the old `1 rule(s)`
    // hedge) is what the helper exists to remove.
    #[test]
    fn one_is_singular_everything_else_plural() {
        assert_eq!(super::count(1, "rule"), "1 rule");
        assert_eq!(super::count(0, "rule"), "0 rules");
        assert_eq!(super::count(5, "workspace package"), "5 workspace packages");
    }

    #[test]
    fn regular_plural_endings() {
        assert_eq!(super::count(1, "capability"), "1 capability");
        assert_eq!(
            super::count(16, "required capability"),
            "16 required capabilities"
        );
        assert_eq!(super::count(0, "entry"), "0 entries");
        assert_eq!(super::count(2, "key"), "2 keys");
        assert_eq!(super::count(2, "process"), "2 processes");
        assert_eq!(super::count(7, "bench"), "7 benches");
        assert_eq!(super::count(2, "box"), "2 boxes");
    }

    /// The prefix field is 10 columns; a wider tag overflows by one space
    /// instead of being cut or glued to its message.
    #[test]
    fn tag_prefix_pads_to_ten_and_never_truncates() {
        assert_eq!(super::tag_prefix("[build]"), "[build]   ");
        assert_eq!(super::tag_prefix("[download]"), "[download] ");
        assert_eq!(super::tag_prefix("[ratatoskr]"), "[ratatoskr] ");
        assert_eq!(super::tag_prefix("[dry-run]"), "[dry-run] ");
        assert_eq!(
            super::prefixed(&super::tag_prefix("[lock]"), "a\nb"),
            "[lock]    a\n[lock]    b\n"
        );
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    /// Errors printed inside a capture are returned, not printed; the capture
    /// nests (an inner call gets its own, the outer's resumes); and nothing is
    /// held after it ends.
    #[test]
    fn capture_errors_holds_back_and_nests() {
        let (value, held) = capture_errors(|| {
            error("outer one");
            let (inner, inner_held) = capture_errors(|| {
                error("inner");
                7
            });
            assert_eq!((inner, inner_held), (7, vec!["inner".to_owned()]));
            error("outer two");
            "done"
        });
        assert_eq!(value, "done");
        assert_eq!(held, vec!["outer one".to_owned(), "outer two".to_owned()]);
        // Outside any capture the thread holds nothing back.
        assert!(HELD_ERRORS.with(|h| h.borrow().is_none()));
        let (_, nothing) = capture_errors(|| ());
        assert!(nothing.is_empty());
    }
}

#[cfg(test)]
mod channel_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn reserving_stdout_keeps_operator_messages_out_of_jsonl() {
        const CHILD: &str = "BROKKR_OUTPUT_RESERVED_TEST_CHILD";
        const RECORD: &str = r#"{"type":"summary"}"#;
        type Emit = fn(&str);
        let messages: [(Emit, &str); 6] = [
            (startup_warn, "startup warning"),
            (lock_msg, "waiting for the lock"),
            (warn, "ordinary warning"),
            (sidecar_warn, "sidecar capture warning"),
            (result_msg, "empty query notice"),
            (error, "command error"),
        ];
        if std::env::var_os(CHILD).is_some() {
            startup_warn(messages[0].1);
            reserve_stdout();
            for (emit, message) in &messages[1..] {
                emit(message);
            }
            try_data_stdout(RECORD).unwrap();
            return;
        }
        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "output::console::channel_tests::reserving_stdout_keeps_operator_messages_out_of_jsonl",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(captured.status.success());
        let stdout = String::from_utf8(captured.stdout).unwrap();
        let stderr = String::from_utf8(captured.stderr).unwrap();
        assert!(stdout.lines().any(|line| line == RECORD));
        for (_, message) in messages {
            assert!(stderr.contains(message));
            assert!(!stdout.contains(message));
        }
    }

    #[test]
    fn forced_errors_use_stderr_while_stdout_is_locked() {
        const CHILD: &str = "BROKKR_OUTPUT_FORCED_ERROR_TEST_CHILD";
        const RECORD: &str = r#"{"type":"summary"}"#;
        const DEADLINE: &str = "late watchdog error";
        if std::env::var_os(CHILD).is_some() {
            try_data_stdout(RECORD).unwrap();
            let (locked, ready) = std::sync::mpsc::channel();
            let (release, finished) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                let _stdout = std::io::stdout().lock();
                locked.send(()).unwrap();
                finished.recv_timeout(Duration::from_secs(5)).is_ok()
            });
            ready.recv().unwrap();
            error_forced(DEADLINE);
            release.send(()).ok();
            assert!(holder.join().unwrap(), "stderr waited for the stdout lock");
            return;
        }
        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "output::console::channel_tests::forced_errors_use_stderr_while_stdout_is_locked",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(captured.status.success());
        let stdout = String::from_utf8(captured.stdout).unwrap();
        let stderr = String::from_utf8(captured.stderr).unwrap();
        // libtest also writes harness output to stdout.
        assert!(stdout.lines().any(|line| line == RECORD));
        assert!(!stdout.contains(DEADLINE));
        assert!(stderr.contains(DEADLINE));
    }

    #[test]
    fn full_run_log_warns_once_and_data_still_reaches_stdout() {
        const CHILD: &str = "BROKKR_OUTPUT_FULL_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            open_run_log(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap(),
            );
            for line in ["first", "second"] {
                try_data_stdout(line).unwrap();
            }
            assert!(RUN_LOG.lock().unwrap().is_none());
            return;
        }
        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "output::console::channel_tests::full_run_log_warns_once_and_data_still_reaches_stdout",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8(captured.stderr).unwrap();
        assert!(captured.status.success(), "{stderr}");
        assert_eq!(stderr.matches("could not write run log").count(), 1);
        let stdout = String::from_utf8(captured.stdout).unwrap();
        assert!(stdout.contains("first\nsecond\n"));
        assert!(!stdout.contains("could not write run log"));
    }

    /// Exercise the real stdout/stderr and run-log boundary in an isolated
    /// process, so parallel unit tests cannot mutate the renderer or quiet flag.
    #[test]
    fn messages_log_quiet_progress_and_preserve_raw_streams() {
        const CHILD_LOG: &str = "BROKKR_OUTPUT_CHANNEL_TEST_LOG";
        if let Some(path) = std::env::var_os(CHILD_LOG) {
            open_run_log(std::fs::File::create(path).unwrap());
            set_quiet(true);
            build_msg("hidden build");
            bench_msg("hidden bench");
            result_msg("hidden result");
            sidecar_msg("hidden sidecar");
            result_forced("unretrievable result");
            sidecar_forced("unstored session");
            warn("visible warning");
            set_quiet(false);
            for printer in [
                lock_msg,
                strays_msg,
                guard_msg,
                hotpath_msg,
                litehtml_msg,
                sluggrs_msg,
                deps_msg,
                install_msg,
                wc_msg,
                run_msg,
                dry_run_msg,
            ] {
                printer("logged action");
            }
            // Simulate a drawn terminal status line even though stdout is a pipe.
            RENDER.lock().unwrap().drawn = true;
            test_msg("clears status");
            sidecar_info("query provenance");
            warn_forced("late bookkeeping");
            {
                let _busy = RENDER.lock().unwrap();
                warn_forced("renderer busy during shutdown");
            }
            raw_stdout("raw stdout without newline");
            close_run_log();
            return;
        }
        let path = crate::test_scratch::scratch_path("output", "channel-log");
        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "output::console::channel_tests::messages_log_quiet_progress_and_preserve_raw_streams", "--nocapture"])
            .env(CHILD_LOG, &path)
            .output()
            .unwrap();
        assert!(captured.status.success());
        let stdout = String::from_utf8(captured.stdout).unwrap();
        let stderr = String::from_utf8(captured.stderr).unwrap();
        let log = std::fs::read_to_string(path).unwrap();
        for text in [
            "hidden build",
            "hidden bench",
            "hidden result",
            "hidden sidecar",
        ] {
            assert!(log.contains(text), "quiet lost from log: {text}");
            assert!(!stdout.contains(text) && !stderr.contains(text));
        }
        assert!(stdout.contains("[result]  unretrievable result\n"));
        assert!(stdout.contains("[warn]    visible warning\n"));
        assert!(stdout.contains("\r\x1b[2K[test]    clears status\n"));
        assert_eq!(log.matches("logged action").count(), 11);
        assert!(!log.contains('\x1b'));
        assert!(stderr.contains("[sidecar] query provenance\n"));
        assert!(stderr.contains("[sidecar] unstored session\n"));
        assert!(log.contains("[sidecar] unstored session\n"));
        assert!(stderr.contains("[warn]    late bookkeeping\n"));
        assert!(log.contains("[warn]    late bookkeeping\n"));
        assert!(log.contains("[warn]    renderer busy during shutdown\n"));
        assert!(!stdout.contains("renderer busy during shutdown"));
        assert!(stderr.contains("[warn]    renderer busy during shutdown\n"));
        assert!(stdout.contains("raw stdout without newline"));
        assert!(log.ends_with("raw stdout without newline"));
    }

    #[test]
    fn durations_share_precision_and_unit_boundaries() {
        for (duration, expected) in [
            (Duration::ZERO, "0ms"),
            (Duration::from_millis(412), "412ms"),
            (Duration::from_millis(1500), "1.5s"),
            (Duration::from_secs(60), "1m00s"),
            (Duration::from_secs(83), "1m23s"),
            (Duration::from_secs(3900), "1h05m"),
        ] {
            assert_eq!(format_duration(duration), expected);
        }
    }
}
