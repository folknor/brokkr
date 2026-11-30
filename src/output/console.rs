//! Prefixed console output (`[build]`, `[bench]`, `[run]`, `[error]` and the
//! rest), run-log teeing and the status line. The channel contract is
//! `reference/output.md`.

use std::io;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use crate::run_log::LiveRunLog;

// --- Prefixed output ---
// The printers submit events to the session. It selects the destinations and
// frames a message once for delivery to the log and console. Prefixed output
// defaults to stdout. Sidecar narration and late bookkeeping use stderr to
// preserve stdout data. Shutdown delivery uses bounded mutex waits.
//
// The prefix is "[tag]" padded to 10 columns, so messages align for the usual
// short tags; a longer tag ("[download]") is followed by one space and
// overflows the column rather than being cut.

// --- Run log and status line ---
// `brokkr check` tees every line it prints - plus the narration it no longer
// prints (`detail`) - into a per-run log file, and on a terminal keeps one
// transient status line under the output. Both live here because every
// prefixed printer has to go through them: a persistent line written past a
// drawn status line without clearing it first garbles both.
//
// Teed console events take the renderer first, then the log, so their order
// agrees in both sinks. The log has its own mutex so the watchdog can still
// append when a console write is blocked. File and stream writes can block,
// so watchdog timers run separately from output.

struct Renderer {
    status: Option<String>,
    drawn: bool,
    status_enabled: bool,
    stdout_reserved: bool,
}

struct ConsoleSession {
    renderer: Mutex<Renderer>,
    log: Mutex<Option<LiveRunLog>>,
}

static CONSOLE: ConsoleSession = ConsoleSession {
    renderer: Mutex::new(Renderer {
        status: None,
        drawn: false,
        status_enabled: false,
        stdout_reserved: false,
    }),
    log: Mutex::new(None),
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reserve stdout for a command's data. Send console lines to stderr and
/// disable the status line. Set once at startup so a caller capturing stdout
/// (`bin=$(brokkr build NAME)`) sees only the command data.
pub fn reserve_stdout() {
    let mut renderer = lock(&CONSOLE.renderer);
    clear_status_line(&mut renderer);
    renderer.stdout_reserved = true;
}

/// A data line for callers that retain their exit status on stdout failure
/// (`--version` and `install --names`). Data callers that require delivery
/// use `try_data_stdout`.
pub fn data_stdout(line: &str) {
    if let Err(error) = try_data_stdout(line) {
        warn_forced(&format!("could not write stdout: {error}"));
    }
}

/// One line of a command's data on stdout, teed to the run log.
pub fn try_data_stdout(line: &str) -> std::io::Result<()> {
    CONSOLE.write_data_record(line.as_bytes())
}

/// A single path record on stdout, ending with an LF. The reader consumes
/// through EOF and removes the final byte, since a path can contain LF.
pub(crate) fn try_path_stdout(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    CONSOLE.write_data_record(path.as_os_str().as_bytes())
}

/// Write data verbatim and report errors from either the write or flush.
pub fn write_stdout(text: &str) -> std::io::Result<()> {
    write_stdout_bytes(text.as_bytes())
}

pub(crate) fn write_stdout_bytes(bytes: &[u8]) -> std::io::Result<()> {
    let _renderer = lock(&CONSOLE.renderer);
    write_data(bytes)
}

fn write_data(bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

crate::policy::declare! {
    CONSOLE_POLICIES in "src/output/console.rs" {
        /// The longest status line drawn, in chars. The line is transient and is
        /// never read back, so a fixed cap is enough to keep it from wrapping on an
        /// ordinary terminal (a wrapped line cannot be cleared with one `\r`).
        const STATUS_WIDTH: Chars(usize) = 100;
        "Console status width";
    }
}

/// Start teeing output into a newly created read/write log file. Writes go
/// straight to the file, with retention applied by the live writer.
pub fn open_run_log(file: std::fs::File) {
    *lock(&CONSOLE.log) = Some(LiveRunLog::new(file));
}

pub fn close_run_log() {
    lock(&CONSOLE.log).take();
}

/// Turn the status line on when stdout is a terminal. Off otherwise: a pipe or
/// a file (the LLM case) gets persistent lines only.
pub fn enable_status_line() {
    let mut renderer = lock(&CONSOLE.renderer);
    renderer.status_enabled = !renderer.stdout_reserved && stdout_is_terminal();
}

pub(crate) fn stdout_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

/// Clear any drawn status line and stop drawing one.
pub fn disable_status_line() {
    clear_status_line(&mut lock(&CONSOLE.renderer));
}

fn clear_status_line(renderer: &mut Renderer) {
    renderer.status_enabled = false;
    renderer.status = None;
    if renderer.drawn {
        render(renderer, Stream::Out, b"");
    }
}

/// Show `msg` as the transient status line (a no-op off a terminal). Replaced
/// by the next status, and cleared from under every persistent line.
///
/// On or off a terminal, the text is also narration on the calling thread's
/// innermost activity on the live hold (`lockfile::activity::narrate`), which
/// is how `brokkr lock` from another shell sees the same line.
pub fn status(msg: &str) {
    CONSOLE.emit(ConsoleEvent::Status(msg));
}

/// Narration for the run log only: what a passing run no longer prints but a
/// reader investigating one (a slow build, a cross-host comparison) needs.
/// Dropped when no log is open - so call it only from code that runs under a
/// command that opens one (such as `check`, `test`, `bench` or `crit`); code
/// shared with commands that do not must use [`detail_or_console`].
pub fn detail(msg: &str) {
    CONSOLE.emit(ConsoleEvent::LogOnly(msg));
}

/// Use [`detail`] with an open run log or a `[run]` console line otherwise.
/// For narration from shared code (the lock's toolchain move, `--commit`
/// worktrees) that also runs under commands with no run log, where a
/// log-only line would vanish.
pub fn detail_or_console(msg: &str) {
    CONSOLE.emit(ConsoleEvent::LogOrConsole(msg));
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

/// Try a console or log mutex for about a second, then give up.
fn lock_patiently<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
    Out,
    Err,
}

/// Write `text` (whole lines) to `stream` under the renderer: clear a drawn
/// status line, write, redraw it. Operator notices are best-effort so a
/// closed console pipe cannot interrupt the command or its run-log tee.
fn render(r: &mut Renderer, stream: Stream, text: &[u8]) {
    use std::io::Write;
    let stream = if r.stdout_reserved {
        Stream::Err
    } else {
        stream
    };
    // A stderr-only write needs stdout only to clear or draw a status line.
    if matches!(stream, Stream::Err) && !r.drawn && (!r.status_enabled || r.status.is_none()) {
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
    if r.status_enabled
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

#[derive(Clone, Copy)]
enum Message<'a> {
    Tagged(Tag, &'a str),
    Plain(&'a str),
    ChildLine(&'a str),
}

impl Message<'_> {
    fn frame(&self) -> String {
        match self {
            Self::Tagged(tag, msg) => prefixed(&tag.prefix(), msg),
            Self::Plain(msg) => prefixed("", msg),
            // Child callbacks supply a single line. Keep its bytes, including
            // any trailing CR, and append the line terminator.
            Self::ChildLine(line) => format!("{line}\n"),
        }
    }
}

#[derive(Clone, Copy)]
enum LogPriority {
    Normal,
    Error,
}

#[derive(Clone, Copy)]
enum MutexWait {
    Block,
    Bounded,
}

#[derive(Clone, Copy)]
enum ConsoleEvent<'a> {
    Tee {
        message: Message<'a>,
        stream: Stream,
        priority: LogPriority,
    },
    LogOnly(&'a str),
    LogOrConsole(&'a str),
    ShutdownWarning(&'a str),
    ShutdownError(&'a str),
    Status(&'a str),
}

impl ConsoleSession {
    fn write_data_record(&self, bytes: &[u8]) -> io::Result<()> {
        let mut record = Vec::with_capacity(bytes.len() + 1);
        record.extend_from_slice(bytes);
        record.push(b'\n');
        let mut renderer = lock(&self.renderer);
        let logged = self.append_log(&record, LogPriority::Normal, MutexWait::Block);
        self.report_log_failure(Some(&mut renderer), logged);
        write_data(&record)
    }

    fn emit(&self, event: ConsoleEvent<'_>) {
        match event {
            ConsoleEvent::Tee {
                message,
                stream,
                priority,
            } => {
                let text = message.frame();
                let mut renderer = lock(&self.renderer);
                let logged = self.append_log(text.as_bytes(), priority, MutexWait::Block);
                self.report_log_failure(Some(&mut renderer), logged);
                render(&mut renderer, stream, text.as_bytes());
            }
            ConsoleEvent::LogOnly(msg) => {
                let text = Message::Tagged(Tag::Run, msg).frame();
                let logged =
                    self.append_log(text.as_bytes(), LogPriority::Normal, MutexWait::Block);
                self.report_log_failure(None, logged);
            }
            ConsoleEvent::LogOrConsole(msg) => {
                let text = Message::Tagged(Tag::Run, msg).frame();
                let mut renderer = lock(&self.renderer);
                let logged =
                    self.append_log(text.as_bytes(), LogPriority::Normal, MutexWait::Block);
                if !matches!(logged, Ok(true)) {
                    self.report_log_failure(Some(&mut renderer), logged);
                    render(&mut renderer, Stream::Out, text.as_bytes());
                }
            }
            ConsoleEvent::ShutdownWarning(msg) => {
                self.emit_shutdown(Message::Tagged(Tag::Warn, msg), LogPriority::Normal);
            }
            ConsoleEvent::ShutdownError(msg) => {
                self.emit_shutdown(Message::Tagged(Tag::Error, msg), LogPriority::Error);
            }
            ConsoleEvent::Status(msg) => self.show_status(msg),
        }
    }

    fn show_status(&self, msg: &str) {
        crate::lockfile::activity::narrate(msg);
        let mut renderer = lock(&self.renderer);
        if !renderer.status_enabled {
            return;
        }
        let line = format!("{}{msg}", Tag::Status.prefix())
            .chars()
            .take(STATUS_WIDTH)
            .collect();
        renderer.status = Some(line);
        render(&mut renderer, Stream::Out, b"");
    }

    /// Append under one log guard. A missing or busy log returns `Ok(false)`.
    fn append_log(&self, text: &[u8], priority: LogPriority, wait: MutexWait) -> io::Result<bool> {
        let mut guard = match wait {
            MutexWait::Block => lock(&self.log),
            MutexWait::Bounded => {
                let Some(guard) = lock_patiently(&self.log) else {
                    return Ok(false);
                };
                guard
            }
        };
        let Some(log) = guard.as_mut() else {
            return Ok(false);
        };
        if let Err(error) = log.append(text, matches!(priority, LogPriority::Error)) {
            guard.take();
            return Err(error);
        }
        Ok(true)
    }

    /// A failed write closed the log. Report once, directly to the console.
    fn report_log_failure(&self, renderer: Option<&mut Renderer>, logged: io::Result<bool>) {
        if let Err(error) = logged {
            let warning = format!("could not write run log: {error}. Continuing without a run log");
            let text = Message::Tagged(Tag::Warn, &warning).frame();
            if let Some(renderer) = renderer {
                render(renderer, Stream::Err, text.as_bytes());
            } else {
                self.render_shutdown_warning(text.as_bytes());
            }
        }
    }

    fn emit_shutdown(&self, message: Message<'_>, priority: LogPriority) {
        let text = message.frame();
        let mut renderer = lock_patiently(&self.renderer);
        let logged = self.append_log(text.as_bytes(), priority, MutexWait::Bounded);
        self.report_log_failure(renderer.as_deref_mut(), logged);
        match renderer {
            Some(mut renderer) => render(&mut renderer, Stream::Err, text.as_bytes()),
            None if matches!(priority, LogPriority::Normal) => render_stderr(text.as_bytes()),
            None => {}
        }
    }

    fn render_shutdown_warning(&self, text: &[u8]) {
        if let Some(mut renderer) = lock_patiently(&self.renderer) {
            render(&mut renderer, Stream::Err, text);
        } else {
            render_stderr(text);
        }
    }
}

fn tee(stream: Stream, message: Message<'_>, priority: LogPriority) {
    CONSOLE.emit(ConsoleEvent::Tee {
        message,
        stream,
        priority,
    });
}

#[derive(Clone, Copy)]
enum Tag {
    Status,
    Run,
    Warn,
    Error,
    Test,
    Build,
    Result,
    Bench,
    DryRun,
    Lock,
    Serve,
    Strays,
    Guard,
    Sidecar,
    Litehtml,
    Sluggrs,
    Install,
    Deps,
    Wc,
}

impl Tag {
    fn prefix(self) -> String {
        tag_prefix(match self {
            Self::Status => "[....]",
            Self::Run => "[run]",
            Self::Warn => "[warn]",
            Self::Error => "[error]",
            Self::Test => "[test]",
            Self::Build => "[build]",
            Self::Result => "[result]",
            Self::Bench => "[bench]",
            Self::DryRun => "[dry-run]",
            Self::Lock => "[lock]",
            Self::Serve => "[serve]",
            Self::Strays => "[strays]",
            Self::Guard => "[guard]",
            Self::Sidecar => "[sidecar]",
            Self::Litehtml => "[litehtml]",
            Self::Sluggrs => "[sluggrs]",
            Self::Install => "[install]",
            Self::Deps => "[deps]",
            Self::Wc => "[wc]",
        })
    }
}

/// The prefix for `tag` (brackets included): padded to the 10-column prefix
/// field, and always followed by a space even when the tag is wider.
fn tag_prefix(tag: &str) -> String {
    format!("{tag:<9} ")
}

fn emit_tag(tag: Tag, msg: &str) {
    tee(Stream::Out, Message::Tagged(tag, msg), LogPriority::Normal);
}

/// A shutdown error on stderr, so a late message leaves the JSON trailer
/// intact. The waits for the log and renderer mutexes are bounded, but the
/// writes can still block. Skip a busy renderer.
pub fn error_forced(msg: &str) {
    CONSOLE.emit(ConsoleEvent::ShutdownError(msg));
}

/// Print `msg` with no tag, through the renderer and into the run log - for
/// machine-readable lines such as `check --json`'s trailer.
pub fn plain(msg: &str) {
    tee(Stream::Out, Message::Plain(msg), LogPriority::Normal);
}

/// Narration for the test command, including its verdicts.
pub fn test_msg(msg: &str) {
    emit_tag(Tag::Test, msg);
}

/// Forward one displayed child line with its stream and without a prefix.
pub(crate) fn child_line(stream: Stream, line: &str) {
    tee(stream, Message::ChildLine(line), LogPriority::Normal);
}

pub fn build_msg(msg: &str) {
    emit_tag(Tag::Build, msg);
}

pub fn run_msg(msg: &str) {
    emit_tag(Tag::Run, msg);
}

pub fn result_msg(msg: &str) {
    emit_tag(Tag::Result, msg);
}

/// Result narration for callers reporting a result that cannot be retrieved.
pub use result_msg as result_forced;

pub fn bench_msg(msg: &str) {
    emit_tag(Tag::Bench, msg);
}

/// A planned action under `--dry-run`, tagged `[dry-run]`.
pub fn dry_run_msg(msg: &str) {
    emit_tag(Tag::DryRun, msg);
}

/// Lock events: acquisition, the wait, `brokkr lock`, `brokkr kill`.
pub fn lock_msg(msg: &str) {
    emit_tag(Tag::Lock, msg);
}

/// `brokkr serve`: starting, listing and stopping served programs.
pub fn serve_msg(msg: &str) {
    emit_tag(Tag::Serve, msg);
}

/// The stray-process reaps and `brokkr strays`.
pub fn strays_msg(msg: &str) {
    emit_tag(Tag::Strays, msg);
}

/// `brokkr guard`: the rustc-wrapper fence.
pub fn guard_msg(msg: &str) {
    emit_tag(Tag::Guard, msg);
}

/// Sidecar narration stays off its query data stream on stdout.
pub fn sidecar_msg(msg: &str) {
    tee(
        Stream::Err,
        Message::Tagged(Tag::Sidecar, msg),
        LogPriority::Normal,
    );
}

/// Sidecar narration for requested provenance.
pub use sidecar_msg as sidecar_info;

/// A warning about a query's data, kept off the query's stdout stream.
pub fn query_warn(msg: &str) {
    tee(
        Stream::Err,
        Message::Tagged(Tag::Warn, msg),
        LogPriority::Normal,
    );
}

pub use query_warn as sidecar_warn;

/// An error in sidecar provenance, kept off the query data stream.
pub fn sidecar_error(msg: &str) {
    tee(
        Stream::Err,
        Message::Tagged(Tag::Error, msg),
        LogPriority::Error,
    );
}

pub fn litehtml_msg(msg: &str) {
    VisualConsole::Litehtml.message(msg);
}

pub fn sluggrs_msg(msg: &str) {
    VisualConsole::Sluggrs.message(msg);
}

/// Both visual backends keep their tagged progress visible. Display a
/// failure with log error priority while retaining the same project tag.
pub(crate) enum VisualConsole {
    Litehtml,
    Sluggrs,
}

impl VisualConsole {
    fn tag(&self) -> Tag {
        match self {
            Self::Litehtml => Tag::Litehtml,
            Self::Sluggrs => Tag::Sluggrs,
        }
    }

    fn message(&self, msg: &str) {
        emit_tag(self.tag(), msg);
    }

    pub(crate) fn note(&self, msg: &str) {
        self.message(&format!("  note: {msg}"));
    }

    pub(crate) fn failure(&self, item: &str, failure: &crate::visual::failure::VisualFailure) {
        let path = super::path(std::path::Path::new(&failure.path));
        let reason = &failure.reason;
        let line = format!(
            "  ERROR {item} ({} at {path}): {reason}",
            failure.phase.label()
        );
        tee(
            Stream::Out,
            Message::Tagged(self.tag(), &line),
            LogPriority::Error,
        );
    }
}

/// `brokkr install`'s `[[install]]` steps, announced like its cargo runs.
pub fn install_msg(msg: &str) {
    emit_tag(Tag::Install, msg);
}

pub fn deps_msg(msg: &str) {
    emit_tag(Tag::Deps, msg);
}

pub fn wc_msg(msg: &str) {
    emit_tag(Tag::Wc, msg);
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
pub fn error(msg: &str) {
    submit_error(msg);
}

/// A report retains the diagnostic even if lane-local capture held it back.
#[derive(Debug)]
pub(crate) struct ErrorReport {
    message: String,
    rendered: bool,
}

impl ErrorReport {
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn rendered(&self) -> bool {
        self.rendered
    }
}

/// Submit a failure report and record whether it reached the renderer.
pub(crate) fn report_error(message: String) -> ErrorReport {
    let rendered = submit_error(&message);
    ErrorReport { message, rendered }
}

/// Submit the lines of one report in order and keep the full diagnostic.
pub(crate) fn report_errors(messages: impl IntoIterator<Item = String>) -> ErrorReport {
    let mut report = String::new();
    for message in messages {
        if message.is_empty() {
            continue;
        }
        if !report.is_empty() && !report.ends_with('\n') {
            report.push('\n');
        }
        report.push_str(&message);
    }
    report_error(report)
}

fn submit_error(msg: &str) -> bool {
    if msg.is_empty() {
        return false;
    }
    let held = HELD_ERRORS.with(|h| {
        h.borrow_mut()
            .as_mut()
            .map(|v| v.push(msg.to_owned()))
            .is_some()
    });
    if !held {
        error_now(msg);
    }
    !held
}

/// Render an invocation-wide error even during a lane-local capture.
pub(crate) fn error_now(msg: &str) {
    tee(
        Stream::Out,
        Message::Tagged(Tag::Error, msg),
        LogPriority::Error,
    );
}

/// Print a warning message. Multi-line messages get each line prefixed.
/// `check --json` keeps ordinary warnings on stdout before its JSON summary.
pub fn warn(msg: &str) {
    if !msg.is_empty() {
        emit_tag(Tag::Warn, msg);
    }
}

/// Startup diagnostics use stderr even for invocations with no stream policy.
pub(crate) fn startup_warn(msg: &str) {
    tee(
        Stream::Err,
        Message::Tagged(Tag::Warn, msg),
        LogPriority::Normal,
    );
}

/// A late bookkeeping warning on stderr, with bounded log and renderer waits.
/// For lock metadata and late history writes, when stdout may already end in
/// JSON. A busy renderer can be bypassed through stderr.
/// This is ordinary thread code, never an async signal handler.
pub fn warn_forced(msg: &str) {
    if !msg.is_empty() {
        CONSOLE.emit(ConsoleEvent::ShutdownWarning(msg));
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

/// Whole milliseconds for a recorded field, saturating, with any positive
/// sub-millisecond duration counted as 1 so it never reads as no time.
pub(crate) fn duration_ms(duration: Duration) -> u64 {
    let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    if ms == 0 && !duration.is_zero() {
        1
    } else {
        ms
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

/// Human-facing duration from an integer millisecond field. Preserve a
/// negative value from a legacy record so it remains visible to the reader.
pub(crate) fn format_duration_ms(ms: i64) -> String {
    u64::try_from(ms).map_or_else(
        |_| format!("{ms}ms"),
        |ms| format_duration(Duration::from_millis(ms)),
    )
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
            super::Message::Tagged(super::Tag::Lock, "a\nb").frame(),
            "[lock]    a\n[lock]    b\n"
        );
        assert_eq!(
            super::Message::Tagged(super::Tag::Sidecar, "a\nb").frame(),
            "[sidecar] a\n[sidecar] b\n"
        );
        assert_eq!(
            super::Message::Tagged(super::Tag::Error, "").frame(),
            "[error]\n"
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
            assert!(lock(&CONSOLE.log).is_none());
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
    /// process, so parallel unit tests cannot mutate the renderer.
    #[test]
    fn messages_reach_console_and_run_log() {
        const CHILD_LOG: &str = "BROKKR_OUTPUT_CHANNEL_TEST_LOG";
        if let Some(path) = std::env::var_os(CHILD_LOG) {
            open_run_log(std::fs::File::create(path).unwrap());
            result_forced("unretrievable result");
            detail_or_console("available only in the log");
            warn("visible warning");
            for printer in [
                build_msg,
                bench_msg,
                lock_msg,
                strays_msg,
                guard_msg,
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
            lock(&CONSOLE.renderer).drawn = true;
            child_line(Stream::Out, "child stdout");
            child_line(Stream::Err, "child stderr");
            test_msg("test footer");
            run_msg("tagged one\r\ntagged two");
            plain("plain one\r\nplain two");
            child_line(Stream::Out, "child with CR\r");
            sidecar_info("query provenance");
            warn_forced("late bookkeeping");
            {
                let _busy = lock(&CONSOLE.renderer);
                warn_forced("renderer busy during shutdown");
            }
            close_run_log();
            detail_or_console("visible after closing the log");
            return;
        }
        let path = crate::test_scratch::scratch_path("output", "channel-log");
        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "output::console::channel_tests::messages_reach_console_and_run_log",
                "--nocapture",
            ])
            .env(CHILD_LOG, &path)
            .output()
            .unwrap();
        assert!(captured.status.success());
        let stdout = String::from_utf8(captured.stdout).unwrap();
        let stderr = String::from_utf8(captured.stderr).unwrap();
        let log = std::fs::read_to_string(path).unwrap();
        assert!(stdout.contains("[result]  unretrievable result\n"));
        assert!(stdout.contains("[warn]    visible warning\n"));
        assert!(stdout.contains("\r\x1b[2Kchild stdout\n[test]    test footer\n"));
        assert!(!stdout.contains("child stderr"));
        assert!(stderr.contains("child stderr\n"));
        assert!(!stderr.contains("child stdout"));
        assert!(log.contains("child stdout\nchild stderr\n[test]    test footer\n"));
        let framing =
            "[run]     tagged one\n[run]     tagged two\nplain one\nplain two\nchild with CR\r\n";
        assert!(stdout.contains(framing));
        assert!(log.contains(framing));
        assert_eq!(log.matches("logged action").count(), 12);
        assert!(!log.contains('\x1b'));
        assert!(stderr.contains("[sidecar] query provenance\n"));
        assert!(log.contains("[sidecar] query provenance\n"));
        assert!(stderr.contains("[warn]    late bookkeeping\n"));
        assert!(log.contains("[warn]    late bookkeeping\n"));
        assert!(log.contains("[warn]    renderer busy during shutdown\n"));
        assert!(!stdout.contains("renderer busy during shutdown"));
        assert!(stderr.contains("[warn]    renderer busy during shutdown\n"));
        assert!(log.contains("available only in the log"));
        assert!(!stdout.contains("available only in the log"));
        assert!(stdout.contains("visible after closing the log"));
    }

    #[test]
    fn concurrent_console_and_data_records_keep_the_same_order_in_the_log() {
        const CHILD_LOG: &str = "BROKKR_OUTPUT_TEE_ORDER_TEST_LOG";
        if let Some(path) = std::env::var_os(CHILD_LOG) {
            open_run_log(std::fs::File::create(path).unwrap());
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for thread in 0..8 {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        for index in 0..32 {
                            run_msg(&format!("tee console {thread}-{index}"));
                            try_data_stdout(&format!("tee data {thread}-{index}")).unwrap();
                        }
                    });
                }
            });
            close_run_log();
            return;
        }
        let path = crate::test_scratch::scratch_path("output", "tee-order");
        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "output::console::channel_tests::concurrent_console_and_data_records_keep_the_same_order_in_the_log",
                "--nocapture",
            ])
            .env(CHILD_LOG, &path)
            .output()
            .unwrap();
        assert!(captured.status.success());
        let stdout = String::from_utf8(captured.stdout).unwrap();
        let log = std::fs::read_to_string(path).unwrap();
        let records: Vec<_> = stdout
            .lines()
            .filter(|line| line.contains("tee "))
            .collect();
        assert_eq!(records.len(), 8 * 32 * 2);
        assert!(records.into_iter().eq(log.lines()));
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
