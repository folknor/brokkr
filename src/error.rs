//! `DevError`, one variant per failure kind, its rendering policy, and the
//! process exit codes a handler result resolves to.

use crate::output::ConsoleSession;
use std::borrow::Cow;
use std::error::Error as StdError;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const EXIT_SUCCESS: i32 = 0;
pub(crate) const EXIT_FAILURE: i32 = 1;
pub(crate) const EXIT_INTERRUPTED: i32 = 130;

/// The verdict for a dispatched command, shared by history and process exit.
pub(crate) enum ProcessVerdict<'a> {
    Success,
    SilentExit(i32),
    Failure(&'a DevError),
}

impl<'a> ProcessVerdict<'a> {
    pub(crate) fn from_result(result: &'a Result<(), DevError>) -> Self {
        match result {
            Ok(()) => Self::Success,
            Err(error) => Self::from_error(error),
        }
    }

    pub(crate) fn from_error(error: &'a DevError) -> Self {
        match error.original() {
            DevError::ExitCode(code) => Self::SilentExit(*code),
            DevError::Interrupted => Self::SilentExit(EXIT_INTERRUPTED),
            _ if error.has_pending_diagnostic() => Self::Failure(error),
            _ => Self::SilentExit(EXIT_FAILURE),
        }
    }

    pub(crate) fn code(&self) -> i32 {
        match self {
            Self::Success => EXIT_SUCCESS,
            Self::SilentExit(code) => *code,
            Self::Failure(_) => EXIT_FAILURE,
        }
    }

    /// Finish both output destinations before process exit skips destructors.
    pub(crate) fn render(self, console: &ConsoleSession) -> RenderedVerdict {
        if let Self::Failure(error) = &self {
            console.error(&error.to_string());
        }
        console.close_run_log();
        RenderedVerdict((!matches!(self, Self::Success)).then(|| self.code()))
    }
}

pub(crate) struct RenderedVerdict(Option<i32>);

impl RenderedVerdict {
    pub(crate) fn exit(self) {
        if let Some(code) = self.0 {
            std::process::exit(code);
        }
    }
}

/// How a diagnostic should be rendered by `DevError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderingPolicy {
    /// The failure site printed the full diagnostic already; keep the stored
    /// label for callers that still need a concise summary.
    AlreadyPrinted,
    /// Render the message without a category prefix.
    Bare,
    /// Prefix the message with this category.
    Prefixed(&'static str),
}

/// A lock error outside acquisition, or a typed reason a fresh acquisition
/// refused to create a hold.
#[derive(Debug)]
pub enum LockError {
    Acquisition(AcquireRefusal),
    Other(String),
}

impl LockError {
    pub fn acquisition(refusal: AcquireRefusal) -> Self {
        Self::Acquisition(refusal)
    }
}

impl From<String> for LockError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for LockError {
    fn from(message: &str) -> Self {
        Self::Other(message.to_owned())
    }
}

/// Machine-readable reasons why a fresh global hold could not be established.
#[derive(Debug)]
pub enum AcquireRefusal {
    NestedDescendant {
        command: String,
    },
    /// A non-blocking acquisition found the lock held. `holder` is the
    /// holder's recorded command, when its record could be read.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "only the test-only non-blocking acquire builds it"
        )
    )]
    Busy {
        holder: Option<String>,
    },
    /// A non-blocking acquisition found a queued waiter ahead of it, or
    /// admission busy, so taking the lock would pass a waiter.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "only the test-only non-blocking acquire builds it"
        )
    )]
    QueueBusy,
    InsideCompilation {
        marker: &'static str,
    },
    InsideScriptCheck,
    InsideLockRun,
    DrainTimeout {
        waited: Duration,
    },
    LockFileOpen {
        path: PathBuf,
        source: io::Error,
    },
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "only the test-only non-blocking acquire builds it"
        )
    )]
    LockFlock {
        source: io::Error,
    },
    CompileLeaseOpen {
        path: PathBuf,
        source: io::Error,
    },
    CompileLeaseFlock {
        path: PathBuf,
        source: io::Error,
    },
    MetadataPublish {
        stage: MetadataStage,
        source: io::Error,
    },
    Entropy {
        purpose: EntropyPurpose,
    },
    SocketBind {
        path: PathBuf,
        source: io::Error,
    },
    SocketDirectory {
        reason: String,
    },
    ServiceThread {
        source: io::Error,
    },
    /// A waiter could not publish its queue record, so `brokkr kill` could
    /// neither see nor cancel it: it refuses to wait unrecorded.
    QueueJoin {
        source: io::Error,
    },
    /// A waiter that won the flock could not establish whether its queue
    /// record was cancelled (an error other than "no such file").
    QueueClaim {
        source: io::Error,
    },
    /// A waiter could not read or update the admission index, so it cannot
    /// tell whether its turn has come.
    QueueAdmit {
        source: io::Error,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum MetadataStage {
    Draining,
    Capability,
}

#[derive(Debug, Clone, Copy)]
pub enum EntropyPurpose {
    AcquisitionId,
    Capability,
}

impl fmt::Display for AcquireRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NestedDescendant { command } => write!(
                f,
                "cannot take the brokkr lock independently while the hold you were started under is \
                 active - it is held by your own ancestor (`brokkr {command}`), which waiting here would never \
                 let go of. Run the inner command outside the outer one: run the built binary directly \
                 (for brokkr itself, build it and invoke `target/debug/brokkr ...`, or `brokkr install` \
                 and invoke the installed one), or run it before or after the outer command, not \
                 beneath it."
            ),
            Self::Busy { holder: Some(command) } => write!(
                f,
                "the brokkr lock is held (by `brokkr {command}`) and this command does not wait for it"
            ),
            Self::Busy { holder: None } => {
                f.write_str("the brokkr lock is held and this command does not wait for it")
            }
            Self::QueueBusy => f.write_str(
                "commands are queued for the brokkr lock and this command does not wait for it",
            ),
            Self::InsideCompilation { marker } => write!(
                f,
                "refusing to take the brokkr lock from inside a compilation brokkr admitted \
                 ({marker} is set). Taking it here would deadlock: this compiler holds a share of the \
                 compile lease that a new hold must drain. Run the brokkr command outside the \
                 build - a build script or proc macro cannot drive brokkr."
            ),
            Self::InsideScriptCheck => f.write_str(
                "refusing to take the brokkr lock from inside a script check. A script check \
                 has to stay cheap and may not wait for the lock. Run the brokkr command by \
                 itself.",
            ),
            Self::InsideLockRun => f.write_str(
                "refusing to take the brokkr lock beneath `brokkr lock run`, which holds it until \
                 its command ends. Run the brokkr command before or after it.",
            ),
            Self::DrainTimeout { waited } => write!(
                f,
                "compilation leases did not drain within {}s. A compiler started before this \
                 hold is still holding its lease, or a process that inherited its \
                 descriptor is. This is not a transient busy signal - an unchanged blocker \
                 will fail every retry. `brokkr strays` shows what is running; \
                 `brokkr lock` shows the holder.",
                waited.as_secs()
            ),
            Self::LockFileOpen { path, source } => {
                write!(f, "failed to open lock file {}: {source}", crate::output::path(path))
            }
            Self::LockFlock { source } => write!(f, "flock failed: {source}"),
            Self::CompileLeaseOpen { path, source } => write!(
                f,
                "failed to open the compile lease lock {}: {source}",
                crate::output::path(path)
            ),
            Self::CompileLeaseFlock { path, source } => write!(
                f,
                "could not take the compile lease lock at {}: {source}",
                crate::output::path(path)
            ),
            Self::MetadataPublish {
                stage: MetadataStage::Draining,
                source,
            } => write!(f, "failed to publish lock metadata: {source}"),
            Self::MetadataPublish {
                stage: MetadataStage::Capability,
                source,
            } => write!(f, "failed to publish the compilation capability: {source}"),
            Self::Entropy { purpose } => match purpose {
                EntropyPurpose::AcquisitionId => {
                    f.write_str("could not read /dev/urandom to mint a lock acquisition id")
                }
                EntropyPurpose::Capability => f.write_str(
                    "could not read /dev/urandom to mint a compilation capability; a hold that cannot \
                     mint one would have every one of its own compiles refused",
                ),
            },
            Self::SocketBind { path, source } => {
                write!(f, "cannot bind lock socket {}: {source}", crate::output::path(path))
            }
            Self::SocketDirectory { reason } => f.write_str(reason),
            Self::ServiceThread { source } => {
                write!(f, "cannot start the lock service thread: {source}")
            }
            Self::QueueJoin { source } => write!(
                f,
                "cannot record this command in the brokkr lock queue ({source}); it does not wait \
                 unrecorded, since `brokkr kill` could neither see nor cancel it"
            ),
            Self::QueueClaim { source } => write!(
                f,
                "cannot claim this command's place in the brokkr lock queue ({source}); it does not \
                 proceed without knowing whether `brokkr kill` cancelled it"
            ),
            Self::QueueAdmit { source } => write!(
                f,
                "cannot read or update the brokkr lock queue's admission order ({source}); it does \
                 not take the lock without knowing whether a waiter is ahead of it"
            ),
        }
    }
}

impl std::error::Error for AcquireRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::LockFlock { source }
            | Self::LockFileOpen { source, .. }
            | Self::CompileLeaseOpen { source, .. }
            | Self::CompileLeaseFlock { source, .. }
            | Self::MetadataPublish { source, .. }
            | Self::SocketBind { source, .. }
            | Self::ServiceThread { source }
            | Self::QueueJoin { source }
            | Self::QueueClaim { source }
            | Self::QueueAdmit { source } => Some(source),
            Self::NestedDescendant { .. }
            | Self::Busy { .. }
            | Self::QueueBusy
            | Self::InsideCompilation { .. }
            | Self::InsideScriptCheck
            | Self::InsideLockRun
            | Self::DrainTimeout { .. }
            | Self::Entropy { .. }
            | Self::SocketDirectory { .. } => None,
        }
    }
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Acquisition(refusal) => refusal.fmt(f),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl StdError for LockError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Acquisition(refusal) => Some(refusal),
            Self::Other(_) => None,
        }
    }
}

/// How a subprocess that ran ended. A terminal Unix wait reports either an
/// exit code or a killing signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessEnding {
    Code(i32),
    Signal(i32),
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "only the test decoder builds it")
    )]
    UnexpectedWaitStatus(i32),
}

impl ProcessEnding {
    /// Decode the wait status through the supervisor's decoder. Keep an
    /// unexpected raw status as diagnostic evidence.
    #[cfg(test)]
    pub fn from_status(status: &std::process::ExitStatus) -> Self {
        use crate::output::Ending;
        use std::os::unix::process::ExitStatusExt;
        match Ending::from_exit_status(status) {
            Ending::Exited(code) => Self::Code(code),
            Ending::Signalled(signal) => Self::Signal(signal),
            Ending::WaitFailed(_)
            | Ending::StopMarker(_)
            | Ending::Deadline(_)
            | Ending::Interrupted => Self::UnexpectedWaitStatus(status.into_raw()),
        }
    }
}

impl fmt::Display for ProcessEnding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code(code) => write!(f, "exited with code {code}"),
            Self::Signal(libc::SIGKILL) => {
                write!(
                    f,
                    "killed by signal {} (SIGKILL - possible OOM kill)",
                    libc::SIGKILL
                )
            }
            Self::Signal(signal) => write!(f, "killed by signal {signal}"),
            Self::UnexpectedWaitStatus(raw) => {
                write!(f, "returned unexpected wait status {raw:#x}")
            }
        }
    }
}

/// A supervised child produced an outcome brokkr could not accept as a
/// complete run result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildFailureKind {
    Deadline(Duration),
    CaptureLimit { stream: &'static str, limit: usize },
    OutputDrain { grace: Duration },
}

/// A live wait keeps the syscall and its source. History stores the
/// rendered reason, and readers can still distinguish it from a live error.
#[derive(Debug, Clone)]
pub enum WaitFailure {
    Syscall {
        operation: &'static str,
        pid: u32,
        source: Arc<io::Error>,
    },
    IncompleteReap {
        pid: u32,
        grace: Duration,
    },
    UnexpectedStatus(i32),
    Recorded(String),
}

impl fmt::Display for WaitFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syscall {
                operation,
                pid,
                source,
            } => {
                write!(f, "{operation} for PID {pid}: {source}")
            }
            Self::IncompleteReap { pid, grace } => write!(
                f,
                "PID {pid} could not be reaped within {} after SIGKILL",
                crate::output::format_duration(*grace)
            ),
            Self::UnexpectedStatus(raw) => {
                write!(f, "wait returned no exit code or signal (status {raw:#x})")
            }
            Self::Recorded(reason) => f.write_str(reason),
        }
    }
}

impl StdError for WaitFailure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Syscall { source, .. } => Some(source.as_ref()),
            Self::IncompleteReap { .. } | Self::UnexpectedStatus(_) | Self::Recorded(_) => None,
        }
    }
}

/// Keep executable bytes until the destination chooses its path mode.
/// Descriptions such as a Git operation already have their own formatting.
#[derive(Clone, Debug)]
pub enum Program {
    /// The word the child was started with: a path, or a name found on `PATH`.
    Executable(OsString),
    Label(String),
    InDirectory(Box<Self>, PathBuf),
}

impl From<&str> for Program {
    fn from(label: &str) -> Self {
        Self::Label(label.to_owned())
    }
}

impl From<String> for Program {
    fn from(label: String) -> Self {
        Self::Label(label)
    }
}

impl fmt::Display for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Executable(program) => write!(f, "{}", crate::output::program(program)),
            Self::Label(label) => f.write_str(label),
            Self::InDirectory(program, root) => {
                write!(f, "{program} in {}", crate::output::path(root))
            }
        }
    }
}

/// A command failure. Cached failures can share their original error.
#[derive(Debug)]
pub enum DevError {
    /// An I/O cause from an interface that supplies its own context.
    /// At an operator boundary, prefer `io_at` or `io_during` when the
    /// operation is known here.
    Io(io::Error),
    /// An I/O failure with the operation and, when applicable, its path.
    IoContext {
        action: Cow<'static, str>,
        path: Option<PathBuf>,
        source: Arc<io::Error>,
    },
    /// Configuration file parse or validation error.
    Config(String),
    /// Invalid command usage discovered during dispatch, a command failure
    /// with exit 1. Clap owns usage errors during parsing.
    Usage(String),
    /// A valid command was run for the wrong detected project.
    WrongProject {
        command: String,
        expected: String,
        current: String,
    },
    /// An invariant or dispatch contract inside brokkr failed.
    Internal(String),
    /// Build failure (cargo returned non-zero, or compilation error).
    Build(String),
    /// Data supplied by an external process did not satisfy its documented
    /// output contract.
    ContractViolation(String),
    /// One or more preflight checks failed.
    Preflight(Vec<String>),
    /// A subprocess ran and ended unsuccessfully, with how it ended carried
    /// explicitly so rendering never has to guess from the captured stderr.
    Subprocess {
        program: Program,
        ending: ProcessEnding,
        stderr: String,
    },
    /// A child exceeded a runtime deadline, capture limit, or output-drain
    /// grace. These are execution failures, not configuration errors.
    ChildFailure {
        program: Program,
        failure: ChildFailureKind,
    },
    /// A subprocess could not be started - `program` is
    /// missing, not executable, or the OS refused. Distinct from
    /// [`DevError::Subprocess`] because a spawn failure also has no exit code,
    /// and rendering the two alike made a missing `curl` read as
    /// `curl killed by signal: No such file or directory`.
    Spawn { program: Program, error: io::Error },
    /// A child started, but brokkr could not confirm how it ended.
    Wait {
        program: Program,
        failure: WaitFailure,
    },
    /// A command diagnostic awaiting its first rendering.
    Diagnostic(String),
    /// A failure report with its evidence and delivery recorded by the
    /// console, including evidence that a lane-local capture held back.
    ReportedDiagnostic(crate::output::ErrorReport),
    /// A request refused before execution: an unknown or ambiguous selection,
    /// a missing baseline, or a modified worktree that cannot safely be reused.
    Refused(String),
    /// Lock file conflict (another dev instance is running).
    Lock(LockError),
    /// A database policy, data, or schema failure.
    Database(String),
    /// A failure returned by SQLite, including its result code.
    Sqlite(Arc<rusqlite::Error>),
    /// A verification check found a mismatch or unexpected result.
    Verify(String),
    /// Exit with this code without printing a diagnostic at the entry point.
    /// Passthrough commands forward child codes. Commands with their own
    /// summaries use this to return a verdict they have already shown.
    ExitCode(i32),
    /// The first `[cargo_env]` failure. Its record retains the diagnostic
    /// and is shared by all Cargo launches refused on its account.
    CargoEnv(Arc<crate::cargo_env::FailureRecord>),
    /// A cached failure shared with its original causes intact. Use
    /// [`DevError::from_shared`] so stops retain their own variants.
    Shared(Arc<DevError>),
    /// `brokkr kill` requested a cooperative shutdown (SIGTERM). The bench
    /// aborted mid-run, partial sidecar data was stored under the `dirty`
    /// alias, and `main` exits 130.
    Interrupted,
}

impl fmt::Display for DevError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let policy = self.rendering_policy();
        match self {
            DevError::Io(err) => write_message(f, policy, &err.to_string()),
            DevError::IoContext {
                action,
                path,
                source,
            } => {
                write!(f, "{}: {action}", prefix(policy, "io"))?;
                if let Some(path) = path {
                    write!(f, " {}", crate::output::path(path))?;
                }
                write!(f, ": {source}")
            }
            DevError::Config(msg) => write_message(f, policy, msg),
            DevError::Usage(msg) => write_message(f, policy, msg),
            DevError::WrongProject {
                command,
                expected,
                current,
            } => write_message(
                f,
                policy,
                &format!(
                    "'brokkr {command}' is only available in {expected} projects (current: {current})"
                ),
            ),
            DevError::Internal(msg) => write_message(f, policy, msg),
            DevError::Build(msg) => write_message(f, policy, msg),
            DevError::ContractViolation(msg) => write_message(f, policy, msg),
            DevError::Preflight(failures) => {
                write!(f, "{}:", prefix(policy, "preflight failed"))?;
                for failure in failures {
                    write!(f, "\n  - {failure}")?;
                }
                Ok(())
            }
            DevError::Subprocess {
                program,
                ending,
                stderr,
            } => {
                write!(f, "{program} {ending}")?;
                if !stderr.is_empty() {
                    write!(f, ": {stderr}")?;
                }
                Ok(())
            }
            DevError::ChildFailure { program, failure } => match failure {
                ChildFailureKind::Deadline(limit) => write!(
                    f,
                    "{program} exceeded its {} deadline",
                    crate::output::format_duration(*limit)
                ),
                ChildFailureKind::CaptureLimit { stream, limit } => write!(
                    f,
                    "{program} exceeded the {stream} capture limit of {limit} bytes"
                ),
                ChildFailureKind::OutputDrain { grace } => write!(
                    f,
                    "{program} exited but its output stayed open beyond {}; capture may be incomplete",
                    crate::output::format_duration(*grace)
                ),
            },
            DevError::Spawn { program, error } => write!(f, "could not run {program}: {error}"),
            DevError::Wait { program, failure } => {
                write!(f, "could not wait for {program}: {failure}")
            }
            DevError::Diagnostic(label) | DevError::Refused(label) => write!(f, "{label}"),
            DevError::ReportedDiagnostic(report) => f.write_str(report.message()),
            DevError::Lock(msg) => write_message(f, policy, &msg.to_string()),
            DevError::Database(msg) => write_message(f, policy, msg),
            DevError::Sqlite(source) => write!(f, "{}: {source}", prefix(policy, "database")),
            DevError::Verify(msg) => write_message(f, policy, msg),
            DevError::CargoEnv(_) => f.write_str("cargo_env failed"),
            DevError::Shared(error) => error.fmt(f),
            DevError::ExitCode(_) => Ok(()),
            DevError::Interrupted => write!(f, "interrupted by shutdown request"),
        }
    }
}

impl DevError {
    pub(crate) fn from_shared(error: &Arc<Self>) -> Self {
        match error.as_ref() {
            Self::Interrupted => Self::Interrupted,
            Self::ExitCode(code) => Self::ExitCode(*code),
            Self::Shared(original) => Self::Shared(Arc::clone(original)),
            _ => Self::Shared(Arc::clone(error)),
        }
    }

    pub(crate) fn original(&self) -> &Self {
        match self {
            Self::Shared(error) => error.original(),
            error => error,
        }
    }

    pub(crate) fn io_at(
        action: impl Into<Cow<'static, str>>,
        path: &Path,
        source: io::Error,
    ) -> Self {
        Self::IoContext {
            action: action.into(),
            path: Some(path.to_owned()),
            source: Arc::new(source),
        }
    }

    pub(crate) fn io_during(action: impl Into<Cow<'static, str>>, source: io::Error) -> Self {
        Self::IoContext {
            action: action.into(),
            path: None,
            source: Arc::new(source),
        }
    }

    pub(crate) fn has_pending_diagnostic(&self) -> bool {
        !matches!(self.original(), Self::ExitCode(_) | Self::Interrupted)
            && self.rendering_policy() != RenderingPolicy::AlreadyPrinted
    }

    /// The single source of truth for category prefixes and whether the full
    /// diagnostic was already emitted.
    pub fn rendering_policy(&self) -> RenderingPolicy {
        match self {
            Self::CargoEnv(_) => RenderingPolicy::AlreadyPrinted,
            Self::ReportedDiagnostic(report) if report.rendered() => {
                RenderingPolicy::AlreadyPrinted
            }
            Self::Shared(error) => error.rendering_policy(),
            Self::ReportedDiagnostic(_)
            | Self::Diagnostic(_)
            | Self::Refused(_)
            | Self::Subprocess { .. }
            | Self::ChildFailure { .. }
            | Self::Spawn { .. }
            | Self::Wait { .. }
            | Self::ExitCode(_)
            | Self::Interrupted => RenderingPolicy::Bare,
            Self::Io(_) | Self::IoContext { .. } => RenderingPolicy::Prefixed("io"),
            Self::Config(_) => RenderingPolicy::Prefixed("config"),
            Self::Usage(_) => RenderingPolicy::Prefixed("usage"),
            Self::WrongProject { .. } => RenderingPolicy::Prefixed("wrong project"),
            Self::Internal(_) => RenderingPolicy::Prefixed("internal"),
            Self::Build(_) => RenderingPolicy::Prefixed("build"),
            Self::ContractViolation(_) => RenderingPolicy::Prefixed("contract violation"),
            Self::Preflight(_) => RenderingPolicy::Prefixed("preflight failed"),
            Self::Lock(_) => RenderingPolicy::Prefixed("lock"),
            Self::Database(_) | Self::Sqlite(_) => RenderingPolicy::Prefixed("database"),
            Self::Verify(_) => RenderingPolicy::Prefixed("verify"),
        }
    }
}

fn prefix(policy: RenderingPolicy, fallback: &'static str) -> &'static str {
    match policy {
        RenderingPolicy::Prefixed(category) => category,
        RenderingPolicy::AlreadyPrinted | RenderingPolicy::Bare => fallback,
    }
}

fn write_message(
    f: &mut fmt::Formatter<'_>,
    policy: RenderingPolicy,
    message: &str,
) -> fmt::Result {
    match policy {
        RenderingPolicy::Prefixed(category) => write!(f, "{category}: {message}"),
        RenderingPolicy::AlreadyPrinted | RenderingPolicy::Bare => f.write_str(message),
    }
}

impl StdError for DevError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            DevError::Io(err) | DevError::Spawn { error: err, .. } => Some(err),
            DevError::IoContext { source, .. } => Some(source.as_ref()),
            DevError::Sqlite(source) => Some(source.as_ref()),
            DevError::Wait { failure, .. } => Some(failure),
            DevError::Lock(err) => Some(err),
            DevError::CargoEnv(record) => Some(record.as_ref()),
            DevError::Shared(error) => error.source(),
            DevError::Config(_)
            | DevError::Usage(_)
            | DevError::WrongProject { .. }
            | DevError::Internal(_)
            | DevError::Build(_)
            | DevError::ContractViolation(_)
            | DevError::Preflight(_)
            | DevError::Subprocess { .. }
            | DevError::ChildFailure { .. }
            | DevError::Database(_)
            | DevError::Verify(_)
            | DevError::Diagnostic(_)
            | DevError::ReportedDiagnostic(_)
            | DevError::Refused(_)
            | DevError::ExitCode(_)
            | DevError::Interrupted => None,
        }
    }
}

impl From<io::Error> for DevError {
    fn from(err: io::Error) -> DevError {
        DevError::Io(err)
    }
}

impl From<toml::de::Error> for DevError {
    fn from(err: toml::de::Error) -> DevError {
        DevError::Config(err.to_string())
    }
}

impl From<serde_json::Error> for DevError {
    fn from(err: serde_json::Error) -> DevError {
        // A bare serde error does not identify who supplied the JSON. Keep
        // the default for brokkr-owned data; external-contract readers must
        // classify failures at their parsing boundary.
        DevError::Internal(format!("json: {err}"))
    }
}

impl From<rusqlite::Error> for DevError {
    fn from(err: rusqlite::Error) -> DevError {
        DevError::Sqlite(Arc::new(err))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::{ChildFailureKind, DevError, ProcessEnding, ProcessVerdict};
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::time::Duration;

    #[test]
    fn verdict_tees_only_pending_errors_and_closes_the_log() {
        const CHILD: &str = "BROKKR_VERDICT_LOG_CHILD";
        if let Some(path) = std::env::var_os(CHILD) {
            let console = crate::output::ConsoleSession::new();
            console.reserve_stdout();
            console.open_run_log(std::fs::File::create(&path).unwrap());
            let error = match std::env::var("BROKKR_VERDICT_CASE").unwrap().as_str() {
                "forwarded" => DevError::ExitCode(42),
                "reported" => {
                    DevError::ReportedDiagnostic(console.report_error("already shown".into()))
                }
                _ => DevError::Usage("pending detail".into()),
            };
            let rendered = ProcessVerdict::from_error(&error).render(&console);
            console.detail("after log close");
            rendered.exit();
            return;
        }

        for (case, code, expected) in [
            ("pending", 1, "pending detail"),
            ("reported", 1, "already shown"),
            ("forwarded", 42, ""),
        ] {
            let path = crate::test_scratch::SCRATCH.path("output", case);
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "error::tests::verdict_tees_only_pending_errors_and_closes_the_log",
                    "--nocapture",
                ])
                .env(CHILD, &path)
                .env("BROKKR_VERDICT_CASE", case)
                .output()
                .unwrap();
            assert_eq!(child.status.code(), Some(code));
            let stderr = String::from_utf8(child.stderr).unwrap();
            let log = std::fs::read_to_string(path).unwrap();
            assert_eq!(stderr, log);
            if expected.is_empty() {
                assert!(log.is_empty());
            } else {
                assert_eq!(log.matches(expected).count(), 1);
            }
        }
    }

    #[test]
    fn process_verdict_preserves_codes_and_diagnostics() {
        let result = Ok(());
        let success = ProcessVerdict::from_result(&result);
        assert!(matches!(success, ProcessVerdict::Success));
        assert_eq!(success.code(), 0);

        for code in [0, 1, 10, 42, 101, 124, 127, 130, 255] {
            let result = Err(DevError::ExitCode(code));
            let verdict = ProcessVerdict::from_result(&result);
            assert!(matches!(verdict, ProcessVerdict::SilentExit(_)));
            assert_eq!(verdict.code(), code);
        }

        let result = Err(DevError::Interrupted);
        let interrupted = ProcessVerdict::from_result(&result);
        assert!(matches!(interrupted, ProcessVerdict::SilentExit(130)));
        assert_eq!(interrupted.code(), 130);

        for error in [
            DevError::Usage("invalid command selection".into()),
            DevError::ChildFailure {
                program: "example".into(),
                failure: ChildFailureKind::Deadline(Duration::from_secs(1)),
            },
            DevError::Subprocess {
                program: "example".into(),
                ending: ProcessEnding::Signal(libc::SIGINT),
                stderr: String::new(),
            },
        ] {
            let expected = error.to_string();
            let result = Err(error);
            let verdict = ProcessVerdict::from_result(&result);
            assert!(matches!(
                verdict,
                ProcessVerdict::Failure(diagnostic) if diagnostic.to_string() == expected
            ));
            assert_eq!(verdict.code(), 1);
        }
    }

    #[test]
    fn a_captured_report_keeps_its_evidence_for_the_final_diagnostic() {
        let console = &crate::output::ConsoleSession::new();
        let (report, held) = console.capture_errors(|| {
            console.report_errors(["gate: summary\n".into(), "gate: evidence".into()])
        });
        assert_eq!(held, ["gate: summary\ngate: evidence"]);
        let result = Err(DevError::ReportedDiagnostic(report));
        assert!(matches!(
            ProcessVerdict::from_result(&result),
            ProcessVerdict::Failure(error) if error.to_string() == "gate: summary\ngate: evidence"
        ));

        let replayed = console.report_error(held.join("\n"));
        let result = Err(DevError::ReportedDiagnostic(replayed));
        assert!(matches!(
            ProcessVerdict::from_result(&result),
            ProcessVerdict::SilentExit(1)
        ));
    }

    #[test]
    fn terminal_wait_statuses_keep_exit_codes_and_signals_distinct() {
        for (raw, ending) in [
            (0, ProcessEnding::Code(0)),
            (130 << 8, ProcessEnding::Code(130)),
            (libc::SIGINT, ProcessEnding::Signal(libc::SIGINT)),
            (libc::SIGABRT | 0x80, ProcessEnding::Signal(libc::SIGABRT)),
        ] {
            assert_eq!(
                ProcessEnding::from_status(&ExitStatus::from_raw(raw)),
                ending
            );
        }
    }

    #[test]
    fn nonterminal_wait_statuses_are_neither_codes_nor_signals() {
        for raw in [(libc::SIGSTOP << 8) | 0x7f, 0xffff] {
            let ending = ProcessEnding::from_status(&ExitStatus::from_raw(raw));
            assert_eq!(ending, ProcessEnding::UnexpectedWaitStatus(raw));
            assert_eq!(
                ending.to_string(),
                format!("returned unexpected wait status {raw:#x}")
            );
        }
    }

    #[test]
    fn a_spawn_failure_does_not_read_as_a_signal_death() {
        let e = DevError::Spawn {
            program: "curl".into(),
            error: io::Error::from(io::ErrorKind::NotFound),
        };
        let msg = e.to_string();
        assert!(msg.starts_with("could not run curl: "), "{msg}");
        assert!(!msg.contains("signal"), "{msg}");
    }

    #[test]
    fn a_signal_death_is_said_once_from_the_ending() {
        let e = DevError::Subprocess {
            program: "cargo fmt".into(),
            ending: ProcessEnding::Signal(15),
            stderr: String::new(),
        };
        let msg = e.to_string();
        assert_eq!(msg.matches("signal").count(), 1, "{msg}");
        assert_eq!(msg, "cargo fmt killed by signal 15");
    }

    #[test]
    fn a_signal_death_with_output_keeps_the_output_after_the_sentence() {
        let e = DevError::Subprocess {
            program: "x".into(),
            ending: ProcessEnding::Signal(9),
            stderr: "boom".into(),
        };
        assert_eq!(
            e.to_string(),
            "x killed by signal 9 (SIGKILL - possible OOM kill): boom"
        );
    }

    #[test]
    fn stderr_that_looks_like_a_signal_does_not_change_the_rendering() {
        let e = DevError::Subprocess {
            program: "x".into(),
            ending: ProcessEnding::Code(2),
            stderr: "killed by signal 9".into(),
        };
        assert_eq!(e.to_string(), "x exited with code 2: killed by signal 9");
    }

    #[test]
    fn refused_renders_its_message_alone() {
        assert_eq!(
            DevError::Refused("no bench targets".into()).to_string(),
            "no bench targets"
        );
    }

    #[test]
    fn a_pending_diagnostic_renders_at_the_entry_point() {
        let error = DevError::Diagnostic("cargo build failed".into());
        assert!(matches!(
            ProcessVerdict::from_error(&error),
            ProcessVerdict::Failure(error) if error.to_string() == "cargo build failed"
        ));
    }
}
