//! Prefixed console output (`[build]`, `[bench]`, `[run]`, `[error]` and the
//! rest), run-log teeing and the status line. The channel contract is
//! `reference/output.md`.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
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

#[derive(Default)]
struct Renderer {
    status: Option<String>,
    drawn: bool,
    status_enabled: bool,
    stdout_reserved: bool,
    /// What this run prints, for the identical commands that wait for it.
    transcript: Option<crate::lockfile::share::Transcript>,
}

/// One invocation's console and run log. Workers and cleanup guards can
/// retain a handle to the same session.
#[derive(Clone)]
pub(crate) struct ConsoleSession {
    state: Arc<ConsoleState>,
}

#[derive(Default)]
struct ConsoleState {
    renderer: Mutex<Renderer>,
    log: Mutex<Option<LiveRunLog>>,
    /// The warning for a failed log write, until a writer that already holds
    /// the renderer prints it. Never held while taking another lock.
    log_failure: Mutex<Option<Vec<u8>>>,
    /// Carried here because every removal path already has the session.
    reclaimed: crate::removal::Tally,
}

impl std::fmt::Debug for ConsoleSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleSession").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ConsoleSession {
    /// Reserve stdout for a command's data. Send console lines to stderr and
    /// disable the status line. Set once at startup so a caller capturing stdout
    /// (`bin=$(brokkr build NAME)`) sees only the command data.
    pub fn reserve_stdout(&self) {
        let mut renderer = lock(&self.state.renderer);
        clear_status_line(&mut renderer);
        renderer.stdout_reserved = true;
    }

    /// A data line for callers that retain their exit status on stdout failure
    /// (`--version` and `install --names`). Data callers that require delivery
    /// use `try_data_stdout`.
    pub fn data_stdout(&self, line: &str) {
        if let Err(error) = self.try_data_stdout(line) {
            self.warn_forced(&format!("could not write stdout: {error}"));
        }
    }

    /// One line of a command's data on stdout, teed to the run log.
    pub fn try_data_stdout(&self, line: &str) -> std::io::Result<()> {
        self.write_data_record(line.as_bytes())
    }

    /// A single path record on stdout, ending with an LF. The reader consumes
    /// through EOF and removes the final byte, since a path can contain LF.
    pub(crate) fn try_path_stdout(&self, path: &std::path::Path) -> std::io::Result<()> {
        use std::os::unix::ffi::OsStrExt as _;
        self.write_data_record(path.as_os_str().as_bytes())
    }

    /// Write data verbatim and report errors from either the write or flush.
    pub fn write_stdout(&self, text: &str) -> std::io::Result<()> {
        self.write_stdout_bytes(text.as_bytes())
    }

    pub(crate) fn write_stdout_bytes(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut renderer = lock(&self.state.renderer);
        transcribe(&mut renderer, Stream::Out, bytes);
        write_data(bytes)
    }

    /// Record every message and data write from now on, but no status line.
    pub(crate) fn record_transcript(&self, transcript: crate::lockfile::share::Transcript) {
        lock(&self.state.renderer).transcript = Some(transcript);
    }

    pub(crate) fn take_transcript(&self) -> Option<crate::lockfile::share::Transcript> {
        lock(&self.state.renderer).transcript.take()
    }

    /// A lock line about this process alone, left out of the transcript.
    pub(crate) fn own_lock_msg(&self, msg: &str) {
        let text = Message::Tagged(Tag::Lock, msg).frame();
        let mut renderer = lock(&self.state.renderer);
        self.append_log(&text, LogPriority::Normal, MutexWait::Block);
        self.show_log_failure(&mut renderer);
        // Under one guard, so nobody else's line goes missing meanwhile.
        let transcript = renderer.transcript.take();
        render(&mut renderer, Stream::Out, &text);
        renderer.transcript = transcript;
    }

    /// An error message as [`Self::error`] would write it, and the stream.
    pub(crate) fn error_frame(&self, msg: &str) -> (Stream, Vec<u8>) {
        let stream = if lock(&self.state.renderer).stdout_reserved {
            Stream::Err
        } else {
            Stream::Out
        };
        (stream, Message::Tagged(Tag::Error, msg).frame())
    }

    /// Write what another run printed to the stream it printed it on. Unlike a
    /// notice, it is this command's result, so a failed write is an error.
    pub(crate) fn replay(&self, stream: Stream, text: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        let _renderer = lock(&self.state.renderer);
        match stream {
            Stream::Out => write_data(text),
            Stream::Err => {
                let mut err = std::io::stderr().lock();
                err.write_all(text)?;
                err.flush()
            }
        }
    }

    /// Start teeing output into a newly created read/write log file. Writes go
    /// straight to the file, with retention applied by the live writer.
    pub fn open_run_log(&self, file: std::fs::File) {
        *lock(&self.state.log) = Some(LiveRunLog::new(file));
    }

    /// Close the log, and print the warning for a failed write that no console
    /// line has carried yet.
    pub fn close_run_log(&self) {
        lock(&self.state.log).take();
        if lock(&self.state.log_failure).is_none() {
            return;
        }
        if let Some(mut renderer) = lock_patiently(&self.state.renderer) {
            self.show_log_failure(&mut renderer);
        } else if let Some(warning) = self.take_log_failure() {
            render_stderr(&warning);
        }
    }

    /// Turn the status line on when stdout is a terminal. Off otherwise: a pipe or
    /// a file (the LLM case) gets persistent lines only.
    pub fn enable_status_line(&self) {
        let mut renderer = lock(&self.state.renderer);
        renderer.status_enabled = !renderer.stdout_reserved && stdout_is_terminal();
    }

    /// Clear any drawn status line and stop drawing one.
    pub fn disable_status_line(&self) {
        clear_status_line(&mut lock(&self.state.renderer));
    }

    /// Show `msg` as the transient status line (a no-op off a terminal). Replaced
    /// by the next status, and cleared from under every persistent line.
    ///
    /// On or off a terminal, the text is also narration on the calling thread's
    /// innermost activity on the live hold (`lockfile::activity::narrate`), which
    /// is how `brokkr lock` from another shell sees the same line.
    pub fn status(&self, msg: &str) {
        self.emit(ConsoleEvent::Status(msg));
    }

    /// Narration for the run log only: what a passing run no longer prints but a
    /// reader investigating one (a slow build, a cross-host comparison) needs.
    /// Dropped when no log is open - so call it only from code that runs under a
    /// command that opens one (such as `check`, `test`, `bench` or `crit`); code
    /// shared with commands that do not must use [`Self::detail_or_console`].
    /// It never touches the console, even when the log write fails.
    pub fn detail(&self, msg: &str) {
        self.emit(ConsoleEvent::LogOnly(msg));
    }

    /// An error for the run log only, with an error's retention priority. It
    /// never touches the console, even when the log write fails, so a stalled
    /// terminal cannot hold up a thread that must keep going. Pair it with
    /// [`Self::error_on_screen`]: a log may be missing, and one at its cap
    /// drops its middle. Returns whether the log took it.
    pub(crate) fn error_in_log(&self, msg: &str) -> bool {
        let text = Message::Tagged(Tag::Error, msg).frame();
        self.append_log(&text, LogPriority::Error, MutexWait::Block)
    }

    /// An error for the console only: one whose text already went to the run log.
    pub(crate) fn error_on_screen(&self, msg: &str) {
        self.emit(ConsoleEvent::ScreenOnlyError(msg));
    }

    /// Use [`Self::detail`] with an open run log or a `[run]` console line otherwise.
    /// For narration from shared code (the lock's toolchain move, `--commit`
    /// worktrees) that also runs under commands with no run log, where a
    /// log-only line would vanish.
    pub fn detail_or_console(&self, msg: &str) {
        self.emit(ConsoleEvent::LogOrConsole(msg));
    }
}

fn transcribe(renderer: &mut Renderer, stream: Stream, text: &[u8]) {
    if let Some(transcript) = &mut renderer.transcript {
        transcript.record(stream, text);
    }
}

fn write_data(bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

brokkr_policy::declare! {
    pub(crate) CONSOLE_POLICIES in "src/output/console.rs" {
        /// Maximum display cells including the status tag.
        const STATUS_WIDTH: Count(usize) = 100;
        "Console status width";
        /// Columns assumed when the terminal does not say how wide it is, as
        /// some serial and container terminals do not.
        const FALLBACK_COLUMNS: Count(usize) = 80;
        "Console status columns when the terminal reports none";
    }
}

pub(crate) fn stdout_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

/// The columns left for a message after its tag, or `None` when stdout is not
/// a terminal or does not say how wide it is.
pub(crate) fn message_columns() -> Option<usize> {
    terminal_columns().map(|cols| cols.saturating_sub(tag_prefix("").len()))
}

fn terminal_columns() -> Option<usize> {
    if !stdout_is_terminal() {
        return None;
    }
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes one winsize through a pointer valid for it.
    let read = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &raw mut size) };
    (read == 0 && size.ws_col > 0).then(|| usize::from(size.ws_col))
}

// Refit the original on every redraw. Leave the last cell free even on
// terminals that wrap immediately when the cursor reaches the margin. Only a
// terminal has a status line, so no width means one that does not report it.
fn status_row(status: &str, columns: Option<usize>) -> Option<String> {
    use unicode_width::UnicodeWidthChar;

    let columns = columns.unwrap_or(FALLBACK_COLUMNS);
    let mut left = STATUS_WIDTH.min(columns.saturating_sub(1));
    let mut row = String::new();
    for ch in status.chars() {
        let ch = if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            '?'
        } else {
            ch
        };
        let width = ch.width().unwrap_or(1);
        if width > left {
            break;
        }
        left -= width;
        row.push(ch);
    }
    (!row.is_empty()).then_some(row)
}

#[cfg(test)]
#[test]
fn status_refits_the_whole_row_on_redraw() {
    let line = "[status]  \u{754c}\r\n\x1b[2K";
    assert_eq!(status_row(line, Some(12)).as_deref(), Some("[status]  "));
    assert_eq!(
        status_row(line, Some(16)).as_deref(),
        Some("[status]  \u{754c}???")
    );
    assert_eq!(status_row(line, Some(4)).as_deref(), Some("[st"));
    assert_eq!(status_row(line, Some(1)), None);
    let long = "x".repeat(200);
    let width = |columns| status_row(&long, columns).map(|row| row.len());
    assert_eq!(width(None), Some(FALLBACK_COLUMNS - 1));
    assert_eq!(width(Some(300)), Some(STATUS_WIDTH));
}

fn clear_status_line(renderer: &mut Renderer) {
    renderer.status_enabled = false;
    renderer.status = None;
    if renderer.drawn {
        render(renderer, Stream::Out, b"");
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
    transcribe(r, stream, text);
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
        && let Some(status) = &r.status
        && let Some(s) = status_row(status, terminal_columns())
    {
        out.write_all(s.as_bytes()).ok();
        r.drawn = true;
    }
    out.flush().ok();
}

#[cfg(not(test))]
fn render_stderr(text: &[u8]) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    err.write_all(text).ok();
    err.flush().ok();
}

/// libtest captures only the print macros, not raw stream handles, so a unit
/// test that provokes a warning would leak it into the suite's output. Under
/// `--nocapture` the macro still reaches the real stderr.
#[cfg(test)]
#[allow(clippy::print_stderr)]
fn render_stderr(text: &[u8]) {
    eprint!("{}", String::from_utf8_lossy(text));
}

#[derive(Clone, Copy)]
enum Message<'a> {
    Tagged(Tag, &'a str),
    Plain(&'a str),
    ChildLine(&'a [u8]),
}

impl Message<'_> {
    fn frame(&self) -> Vec<u8> {
        match self {
            Self::Tagged(tag, msg) => prefixed(&tag.prefix(), msg).into_bytes(),
            Self::Plain(msg) => prefixed("", msg).into_bytes(),
            // Child callbacks supply a single line. Keep its bytes, including
            // any trailing CR, and append the line terminator.
            Self::ChildLine(line) => [*line, b"\n"].concat(),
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
    ScreenOnlyError(&'a str),
    LogOrConsole(&'a str),
    ShutdownWarning(&'a str),
    ShutdownError(&'a str),
    Status(&'a str),
}

impl ConsoleSession {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::default(),
        }
    }

    /// What this invocation's removals freed.
    pub(crate) fn reclaimed(&self) -> &crate::removal::Tally {
        &self.state.reclaimed
    }

    fn write_data_record(&self, bytes: &[u8]) -> io::Result<()> {
        let mut record = Vec::with_capacity(bytes.len() + 1);
        record.extend_from_slice(bytes);
        record.push(b'\n');
        let mut renderer = lock(&self.state.renderer);
        self.append_log(&record, LogPriority::Normal, MutexWait::Block);
        self.show_log_failure(&mut renderer);
        transcribe(&mut renderer, Stream::Out, &record);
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
                let mut renderer = lock(&self.state.renderer);
                self.append_log(&text, priority, MutexWait::Block);
                self.show_log_failure(&mut renderer);
                render(&mut renderer, stream, &text);
            }
            ConsoleEvent::LogOnly(msg) => {
                let text = Message::Tagged(Tag::Run, msg).frame();
                self.append_log(&text, LogPriority::Normal, MutexWait::Block);
            }
            ConsoleEvent::ScreenOnlyError(msg) => {
                let text = Message::Tagged(Tag::Error, msg).frame();
                let mut renderer = lock(&self.state.renderer);
                self.show_log_failure(&mut renderer);
                render(&mut renderer, Stream::Out, &text);
            }
            ConsoleEvent::LogOrConsole(msg) => {
                let text = Message::Tagged(Tag::Run, msg).frame();
                let mut renderer = lock(&self.state.renderer);
                let logged = self.append_log(&text, LogPriority::Normal, MutexWait::Block);
                self.show_log_failure(&mut renderer);
                if !logged {
                    render(&mut renderer, Stream::Out, &text);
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
        let mut renderer = lock(&self.state.renderer);
        if !renderer.status_enabled {
            return;
        }
        self.show_log_failure(&mut renderer);
        renderer.status = Some(format!("{}{msg}", Tag::Status.prefix()));
        render(&mut renderer, Stream::Out, b"");
    }

    /// Append under one log guard, and return whether the log took it. A failed
    /// write closes the log and leaves its warning for [`Self::show_log_failure`]:
    /// a caller may be a thread that must not wait on the console.
    fn append_log(&self, text: &[u8], priority: LogPriority, wait: MutexWait) -> bool {
        let mut guard = match wait {
            MutexWait::Block => lock(&self.state.log),
            MutexWait::Bounded => {
                let Some(guard) = lock_patiently(&self.state.log) else {
                    return false;
                };
                guard
            }
        };
        let Some(log) = guard.as_mut() else {
            return false;
        };
        if let Err(error) = log.append(text, matches!(priority, LogPriority::Error)) {
            guard.take();
            let warning = format!("could not write run log: {error}. Continuing without a run log");
            *lock(&self.state.log_failure) = Some(Message::Tagged(Tag::Warn, &warning).frame());
            return false;
        }
        true
    }

    fn take_log_failure(&self) -> Option<Vec<u8>> {
        lock(&self.state.log_failure).take()
    }

    /// Print the warning a failed log write left, once, from a caller that
    /// holds the renderer anyway.
    fn show_log_failure(&self, renderer: &mut Renderer) {
        if let Some(warning) = self.take_log_failure() {
            render(renderer, Stream::Err, &warning);
        }
    }

    fn emit_shutdown(&self, message: Message<'_>, priority: LogPriority) {
        let text = message.frame();
        let mut renderer = lock_patiently(&self.state.renderer);
        self.append_log(&text, priority, MutexWait::Bounded);
        match &mut renderer {
            Some(renderer) => {
                self.show_log_failure(renderer);
                render(renderer, Stream::Err, &text);
            }
            None if matches!(priority, LogPriority::Normal) => {
                if let Some(warning) = self.take_log_failure() {
                    render_stderr(&warning);
                }
                render_stderr(&text);
            }
            None => {}
        }
    }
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
    Dir,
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
            Self::Dir => "[dir]",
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

impl ConsoleSession {
    fn tee(&self, stream: Stream, message: Message<'_>, priority: LogPriority) {
        self.emit(ConsoleEvent::Tee {
            message,
            stream,
            priority,
        });
    }

    fn emit_tag(&self, tag: Tag, msg: &str) {
        self.tee(Stream::Out, Message::Tagged(tag, msg), LogPriority::Normal);
    }

    /// A shutdown error on stderr, so a late message leaves the JSON trailer
    /// intact. The waits for the log and renderer mutexes are bounded, but the
    /// writes can still block. Skip a busy renderer.
    pub fn error_forced(&self, msg: &str) {
        self.emit(ConsoleEvent::ShutdownError(msg));
    }

    /// Print `msg` with no tag, through the renderer and into the run log - for
    /// machine-readable lines such as `check --json`'s trailer.
    pub fn plain(&self, msg: &str) {
        self.tee(Stream::Out, Message::Plain(msg), LogPriority::Normal);
    }

    /// Narration for the test command, including its verdicts.
    pub fn test_msg(&self, msg: &str) {
        self.emit_tag(Tag::Test, msg);
    }

    /// Forward one displayed child line with its stream and without a prefix.
    pub(crate) fn child_line(&self, stream: Stream, line: &[u8]) {
        self.tee(stream, Message::ChildLine(line), LogPriority::Normal);
    }

    pub fn build_msg(&self, msg: &str) {
        self.emit_tag(Tag::Build, msg);
    }

    pub fn run_msg(&self, msg: &str) {
        self.emit_tag(Tag::Run, msg);
    }

    pub fn result_msg(&self, msg: &str) {
        self.emit_tag(Tag::Result, msg);
    }

    pub fn bench_msg(&self, msg: &str) {
        self.emit_tag(Tag::Bench, msg);
    }

    /// A planned action under `--dry-run`, tagged `[dry-run]`.
    pub fn dry_run_msg(&self, msg: &str) {
        self.emit_tag(Tag::DryRun, msg);
    }

    /// The directory `-C` moved this invocation to. On stderr for every
    /// command, since it is printed before the command is known.
    pub(crate) fn directory_msg(&self, msg: &str) {
        self.tee(
            Stream::Err,
            Message::Tagged(Tag::Dir, msg),
            LogPriority::Normal,
        );
    }

    /// Lock events: acquisition, the wait, `brokkr lock`, `brokkr kill`.
    pub fn lock_msg(&self, msg: &str) {
        self.emit_tag(Tag::Lock, msg);
    }

    /// `brokkr serve`: starting, listing and stopping served programs.
    pub fn serve_msg(&self, msg: &str) {
        self.emit_tag(Tag::Serve, msg);
    }

    /// The stray-process reaps and `brokkr strays`.
    pub fn strays_msg(&self, msg: &str) {
        self.emit_tag(Tag::Strays, msg);
    }

    /// `brokkr guard`: the rustc-wrapper fence.
    pub fn guard_msg(&self, msg: &str) {
        self.emit_tag(Tag::Guard, msg);
    }

    /// Sidecar narration stays off its query data stream on stdout.
    pub fn sidecar_msg(&self, msg: &str) {
        self.tee(
            Stream::Err,
            Message::Tagged(Tag::Sidecar, msg),
            LogPriority::Normal,
        );
    }

    /// A warning about a query's data, kept off the query's stdout stream.
    pub fn query_warn(&self, msg: &str) {
        self.tee(
            Stream::Err,
            Message::Tagged(Tag::Warn, msg),
            LogPriority::Normal,
        );
    }

    /// An error in sidecar provenance, kept off the query data stream.
    pub fn sidecar_error(&self, msg: &str) {
        self.tee(
            Stream::Err,
            Message::Tagged(Tag::Error, msg),
            LogPriority::Error,
        );
    }

    pub fn litehtml_msg(&self, msg: &str) {
        VisualConsole::Litehtml.message(self, msg);
    }

    pub fn sluggrs_msg(&self, msg: &str) {
        VisualConsole::Sluggrs.message(self, msg);
    }

    /// `brokkr install`'s `[[install]]` steps, announced like its cargo runs.
    pub fn install_msg(&self, msg: &str) {
        self.emit_tag(Tag::Install, msg);
    }

    /// Deps owns stdout for its report and requires checked delivery, so
    /// this is its only printer.
    pub(crate) fn try_deps_msg(&self, msg: &str) -> io::Result<()> {
        let text = Message::Tagged(Tag::Deps, msg).frame();
        self.write_data_record(text.strip_suffix(b"\n").unwrap_or(&text))
    }

    pub fn wc_msg(&self, msg: &str) {
        self.emit_tag(Tag::Wc, msg);
    }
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

    fn message(&self, console: &ConsoleSession, msg: &str) {
        console.emit_tag(self.tag(), msg);
    }

    pub(crate) fn note(&self, console: &ConsoleSession, msg: &str) {
        self.message(console, &format!("  note: {msg}"));
    }

    pub(crate) fn failure(
        &self,
        console: &ConsoleSession,
        item: &str,
        failure: &crate::visual::failure::VisualFailure,
    ) {
        let path = super::path(std::path::Path::new(&failure.path));
        let reason = &failure.reason;
        let line = format!(
            "  ERROR {item} ({} at {path}): {reason}",
            failure.phase.label()
        );
        console.tee(
            Stream::Out,
            Message::Tagged(self.tag(), &line),
            LogPriority::Error,
        );
    }
}

struct CapturedErrors {
    session: *const ConsoleState,
    messages: Vec<String>,
}

thread_local! {
    static HELD_ERRORS: std::cell::RefCell<Vec<CapturedErrors>> = const { std::cell::RefCell::new(Vec::new()) };
}

struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        HELD_ERRORS.with(|held| drop(held.borrow_mut().pop()));
    }
}

impl ConsoleSession {
    /// Run `f` and return its value and any [`Self::error`] messages this
    /// session receives on the calling thread. The innermost capture for
    /// this session receives each error, including errors sent by clones.
    /// Use this for preparation that may be retried by the step that needs
    /// its result. Warnings print immediately.
    pub fn capture_errors<T>(&self, f: impl FnOnce() -> T) -> (T, Vec<String>) {
        HELD_ERRORS.with(|held| {
            held.borrow_mut().push(CapturedErrors {
                session: Arc::as_ptr(&self.state),
                messages: Vec::new(),
            });
        });
        let _capture = CaptureGuard;
        let out = f();
        let held = HELD_ERRORS.with(|held| {
            held.borrow_mut()
                .last_mut()
                .map(|scope| std::mem::take(&mut scope.messages))
                .unwrap_or_default()
        });
        (out, held)
    }

    /// Print an error message. Multi-line messages get each line prefixed.
    pub fn error(&self, msg: &str) {
        self.submit_error(msg);
    }

    /// Submit a failure report and record whether it reached the renderer.
    pub(crate) fn report_error(&self, message: String) -> ErrorReport {
        let rendered = self.submit_error(&message);
        ErrorReport { message, rendered }
    }

    /// Submit the lines of one report in order and keep the full diagnostic.
    pub(crate) fn report_errors(&self, messages: impl IntoIterator<Item = String>) -> ErrorReport {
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
        self.report_error(report)
    }

    fn submit_error(&self, msg: &str) -> bool {
        if msg.is_empty() {
            return false;
        }
        let held = HELD_ERRORS.with(|h| {
            h.borrow_mut()
                .iter_mut()
                .rev()
                .find(|scope| scope.session == Arc::as_ptr(&self.state))
                .map(|scope| scope.messages.push(msg.to_owned()))
                .is_some()
        });
        if !held {
            self.error_now(msg);
        }
        !held
    }

    /// Render an invocation-wide error even during a lane-local capture.
    pub(crate) fn error_now(&self, msg: &str) {
        self.tee(
            Stream::Out,
            Message::Tagged(Tag::Error, msg),
            LogPriority::Error,
        );
    }

    /// Print a warning message. Multi-line messages get each line prefixed.
    /// `check --json` keeps ordinary warnings on stdout before its JSON summary.
    pub fn warn(&self, msg: &str) {
        if !msg.is_empty() {
            self.emit_tag(Tag::Warn, msg);
        }
    }

    /// Startup diagnostics use stderr even for invocations with no stream policy.
    pub(crate) fn startup_warn(&self, msg: &str) {
        self.tee(
            Stream::Err,
            Message::Tagged(Tag::Warn, msg),
            LogPriority::Normal,
        );
    }

    /// A late bookkeeping warning on stderr, with bounded log and renderer waits.
    /// For lock metadata and late history writes, when stdout may already end in
    /// JSON. A busy renderer can be bypassed through stderr.
    /// This is ordinary thread code, never an async signal handler.
    pub fn warn_forced(&self, msg: &str) {
        if !msg.is_empty() {
            self.emit(ConsoleEvent::ShutdownWarning(msg));
        }
    }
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

/// A measured byte count in binary units, rounded to the nearest figure shown:
/// `512B`, `3.0K`, `14.6G`, `146G`. One decimal below 100 units.
pub fn format_bytes(b: u64) -> String {
    bytes_in_units(b, Rounding::Nearest)
}

/// `at least 1.9G`: a count known to be a lower bound. It rounds down, since
/// rounding up could state more than was counted.
pub(crate) fn format_at_least_bytes(b: u64) -> String {
    format!("at least {}", bytes_in_units(b, Rounding::Down))
}

#[derive(Clone, Copy)]
enum Rounding {
    Nearest,
    Down,
}

fn bytes_in_units(b: u64, rounding: Rounding) -> String {
    // Each figure divides the original count, so none is rounded twice.
    let divide = |n: u128, unit: u128| match rounding {
        Rounding::Nearest => (n + unit / 2) / unit,
        Rounding::Down => n / unit,
    };
    if b < 1024 {
        return format!("{b}B");
    }
    let b = u128::from(b);
    let (mut unit, mut suffix) = (1024, "K");
    for larger in ["M", "G", "T"] {
        if divide(b, unit) < 1024 {
            break;
        }
        (unit, suffix) = (unit * 1024, larger);
    }
    let tenths = divide(b * 10, unit);
    if tenths < 1000 {
        format!("{}.{}{suffix}", tenths / 10, tenths % 10)
    } else {
        format!("{}{suffix}", divide(b, unit))
    }
}

#[cfg(test)]
mod count_tests {
    #[test]
    fn byte_counts_round_to_nearest_and_lower_bounds_round_down() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        for (bytes, nearest, bound) in [
            (0, "0B", "0B"),
            (1023, "1023B", "1023B"),
            (1024, "1.0K", "1.0K"),
            (16 * MIB, "16.0M", "16.0M"),
            (256 * MIB, "256M", "256M"),
            (GIB * 199 / 100, "2.0G", "1.9G"),
            (GIB * 146 / 10, "14.6G", "14.5G"),
            // Just under 100 units, whole units take over from tenths.
            (GIB * 100 - 1, "100G", "99.9G"),
            // 1023.46 MiB: rounding its tenths again would reach 1024.
            (MIB * 102_346 / 100, "1023M", "1023M"),
            (MIB * 2047 / 2, "1.0G", "1023M"),
            (GIB * 1024 * 146 / 10, "14.6T", "14.5T"),
            (GIB * 2048 * 1024, "2048T", "2048T"),
            (u64::MAX, "16777216T", "16777215T"),
        ] {
            assert_eq!(super::format_bytes(bytes), nearest);
            assert_eq!(
                super::format_at_least_bytes(bytes),
                format!("at least {bound}")
            );
        }
    }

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
            b"[lock]    a\n[lock]    b\n"
        );
        assert_eq!(
            super::Message::Tagged(super::Tag::Sidecar, "a\nb").frame(),
            b"[sidecar] a\n[sidecar] b\n"
        );
        assert_eq!(
            super::Message::Tagged(super::Tag::Error, "").frame(),
            b"[error]\n"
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
        let console = ConsoleSession::new();
        let (value, held) = console.capture_errors(|| {
            console.error("outer one");
            let (inner, inner_held) = console.capture_errors(|| {
                console.error("inner");
                7
            });
            assert_eq!((inner, inner_held), (7, vec!["inner".to_owned()]));
            console.error("outer two");
            "done"
        });
        assert_eq!(value, "done");
        assert_eq!(held, vec!["outer one".to_owned(), "outer two".to_owned()]);
        // Outside any capture the thread holds nothing back.
        assert!(HELD_ERRORS.with(|h| h.borrow().is_empty()));
        let (_, nothing) = console.capture_errors(|| ());
        assert!(nothing.is_empty());
    }

    #[test]
    fn interleaved_captures_follow_the_receiving_session() {
        let first = ConsoleSession::new();
        let worker = first.clone();
        let second = ConsoleSession::new();
        let (((), inner), outer) = first.capture_errors(|| {
            second.capture_errors(|| {
                worker.error("first session");
                second.error("second session");
            })
        });
        assert_eq!(outer, ["first session"]);
        assert_eq!(inner, ["second session"]);
    }
}

#[cfg(test)]
mod channel_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn sessions_have_independent_logs_and_stream_reservations() {
        let first = ConsoleSession::new();
        let second = ConsoleSession::new();
        let path = crate::test_scratch::SCRATCH.path("output", "session-log");
        first.reserve_stdout();
        first.open_run_log(std::fs::File::create(&path).unwrap());
        second.detail("belongs to the second session");
        first.clone().detail("shared with the first session");
        first.close_run_log();

        assert!(lock(&first.state.renderer).stdout_reserved);
        assert!(!lock(&second.state.renderer).stdout_reserved);
        let log = std::fs::read_to_string(path).unwrap();
        assert_eq!(log, "[run]     shared with the first session\n");
    }

    #[test]
    fn reserving_stdout_keeps_operator_messages_out_of_jsonl() {
        let console = ConsoleSession::new();
        const CHILD: &str = "BROKKR_OUTPUT_RESERVED_TEST_CHILD";
        const RECORD: &str = r#"{"type":"summary"}"#;
        type Emit = fn(&ConsoleSession, &str);
        let messages: [(Emit, &str); 6] = [
            (ConsoleSession::startup_warn, "startup warning"),
            (ConsoleSession::lock_msg, "waiting for the lock"),
            (ConsoleSession::warn, "ordinary warning"),
            (ConsoleSession::query_warn, "sidecar capture warning"),
            (ConsoleSession::result_msg, "empty query notice"),
            (ConsoleSession::error, "command error"),
        ];
        if std::env::var_os(CHILD).is_some() {
            console.startup_warn(messages[0].1);
            console.reserve_stdout();
            for (emit, message) in &messages[1..] {
                emit(&console, message);
            }
            console.try_data_stdout(RECORD).unwrap();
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
        let console = ConsoleSession::new();
        const CHILD: &str = "BROKKR_OUTPUT_FORCED_ERROR_TEST_CHILD";
        const RECORD: &str = r#"{"type":"summary"}"#;
        const DEADLINE: &str = "late watchdog error";
        if std::env::var_os(CHILD).is_some() {
            console.try_data_stdout(RECORD).unwrap();
            let (locked, ready) = std::sync::mpsc::channel();
            let (release, finished) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                let _stdout = std::io::stdout().lock();
                locked.send(()).unwrap();
                finished.recv_timeout(Duration::from_secs(5)).is_ok()
            });
            ready.recv().unwrap();
            console.error_forced(DEADLINE);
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
        let console = ConsoleSession::new();
        const CHILD: &str = "BROKKR_OUTPUT_FULL_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            console.open_run_log(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap(),
            );
            for line in ["first", "second"] {
                console.try_data_stdout(line).unwrap();
            }
            assert!(lock(&console.state.log).is_none());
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

    /// A log-only write that fails leaves the console alone, busy or not. The
    /// next console line carries the warning, or the close when none follows.
    #[test]
    fn a_failed_log_only_write_leaves_its_warning_for_the_console() {
        let full = || {
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap()
        };
        let console = ConsoleSession::new();
        for log_only in [
            |console: &ConsoleSession| assert!(!console.error_in_log("lost")),
            |console: &ConsoleSession| console.detail("lost"),
        ] {
            console.open_run_log(full());
            {
                let _busy = lock(&console.state.renderer);
                log_only(&console);
                assert!(lock(&console.state.log_failure).is_some());
            }
            console.query_warn("the next line");
            assert!(lock(&console.state.log_failure).is_none());

            console.open_run_log(full());
            log_only(&console);
            console.close_run_log();
            assert!(lock(&console.state.log_failure).is_none());
        }
    }

    /// Exercise the real stdout/stderr and run-log boundary in an isolated
    /// process, so parallel unit tests cannot mutate the renderer.
    #[test]
    fn messages_reach_console_and_run_log() {
        let console = ConsoleSession::new();
        const CHILD_LOG: &str = "BROKKR_OUTPUT_CHANNEL_TEST_LOG";
        if let Some(path) = std::env::var_os(CHILD_LOG) {
            console.open_run_log(std::fs::File::create(path).unwrap());
            console.result_msg("unretrievable result");
            console.detail_or_console("available only in the log");
            console.warn("visible warning");
            for printer in [
                ConsoleSession::build_msg,
                ConsoleSession::bench_msg,
                ConsoleSession::lock_msg,
                ConsoleSession::strays_msg,
                ConsoleSession::guard_msg,
                ConsoleSession::litehtml_msg,
                ConsoleSession::sluggrs_msg,
                ConsoleSession::install_msg,
                ConsoleSession::wc_msg,
                ConsoleSession::run_msg,
                ConsoleSession::dry_run_msg,
            ] {
                printer(&console, "logged action");
            }
            console.try_deps_msg("logged action").unwrap();
            // Simulate a drawn terminal status line even though stdout is a pipe.
            lock(&console.state.renderer).drawn = true;
            console.child_line(Stream::Out, b"child stdout");
            console.child_line(Stream::Err, b"child stderr");
            console.test_msg("test footer");
            console.run_msg("tagged one\r\ntagged two");
            console.plain("plain one\r\nplain two");
            console.child_line(Stream::Out, b"child with CR\r");
            console.sidecar_msg("query provenance");
            console.warn_forced("late bookkeeping");
            {
                let _busy = lock(&console.state.renderer);
                console.warn_forced("renderer busy during shutdown");
            }
            console.close_run_log();
            console.detail_or_console("visible after closing the log");
            return;
        }
        let path = crate::test_scratch::SCRATCH.path("output", "channel-log");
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
        let console = ConsoleSession::new();
        const CHILD_LOG: &str = "BROKKR_OUTPUT_TEE_ORDER_TEST_LOG";
        if let Some(path) = std::env::var_os(CHILD_LOG) {
            console.open_run_log(std::fs::File::create(path).unwrap());
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for thread in 0..8 {
                    let start = &start;
                    let console = &console;
                    scope.spawn(move || {
                        start.wait();
                        for index in 0..32 {
                            console.run_msg(&format!("tee console {thread}-{index}"));
                            console
                                .try_data_stdout(&format!("tee data {thread}-{index}"))
                                .unwrap();
                        }
                    });
                }
            });
            console.close_run_log();
            return;
        }
        let path = crate::test_scratch::SCRATCH.path("output", "tee-order");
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
