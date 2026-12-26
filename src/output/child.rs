//! The captured and passthrough child runners, the one supervisor they share,
//! and its `Ending` verdict.
//!
//! `Exits` is the one statement of which exit codes complete a run. It is the
//! full accepted set, with 0 not implied, so an answer command expected to
//! answer no can fail on 0. Between ticks the supervisor waits on the child's
//! pidfd, so the recorded elapsed is the exit, not the next tick; that wake
//! still observes once more as `Wake::Exit` before reaping, so a stop marker
//! still wins. Every spawn names its `SpawnProfile`: the plain runners use
//! `Plain`, `run_cargo` and the profile-taking passthrough, idle and sidecar
//! spawns `Cargo { phase }`. `supervise_group_leader` is the supervisor
//! without capture, for a served process-group leader.
//!
//! Cargo build runners check disk capacity after preparing the environment.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::boot_clock::{BootInstant, RunEnd};
pub use crate::cargo_env::SpawnProfile;
use crate::error::{DevError, Program, WaitFailure};
use crate::lockfile::{ChildRegistration, LockGuard};
use crate::process::{
    child_wait::{self, leader_exited},
    pipe_capture::{self, PipeRead},
};
use crate::shutdown::ChildIsolation;

brokkr_policy::declare! {
    pub(crate) CHILD_POLICIES in "src/output/child.rs" {
        const DEFAULT_CAPTURE_BYTES: Bytes(usize) = 16 * 1024 * 1024;
        "Plain child capture cap per stream";
        const CARGO_CAPTURE_BYTES: Bytes(usize) = 128 * 1024 * 1024;
        "Cargo child capture cap per stream";
        /// How often the shared supervisor polls a child with no sidecar observer.
        const DEADLINE_POLL_INTERVAL: Milliseconds = 50;
        "Child deadline poll";
        const DRAIN_SETTLE: Seconds = 2;
        "Child capture drain settle budget";
        /// Default time to give a captured child to honour SIGTERM after `brokkr kill`
        /// before escalating to SIGKILL. Project runners can pass their own budget
        /// through [`ChildOptions`].
        const SIGTERM_FORWARD_BUDGET: Milliseconds = 1500;
        "Child forwarded SIGTERM budget";
        const NO_WALL_DEADLINE: Unbounded = Duration::MAX;
        "Untimed captured child wall deadline";
        const COMMAND_OUTPUT_POLL: Milliseconds = 1;
        "Plain command output exit poll";
        const PROBE_DRAIN_GRACE: Milliseconds = 250;
        "Command probe stream drain grace";
    }
}

/// Why a child stopped. The supervisor assigns this once at the event that
/// ended the run, so callers do not reconstruct it from competing flags.
#[derive(Debug, Clone)]
pub enum Ending {
    Exited(i32),
    Signalled(i32),
    StopMarker(String),
    Deadline(Duration),
    Interrupted,
    WaitFailed(WaitFailure),
}

impl Ending {
    fn from_status(status: &ExitStatus) -> Option<Self> {
        use std::os::unix::process::ExitStatusExt;

        status
            .code()
            .map(Self::Exited)
            .or_else(|| status.signal().map(Self::Signalled))
    }

    /// The ending of a child reaped outside the supervisor (a plain
    /// `Command::output`): its exit code or killing signal.
    pub fn from_exit_status(status: &ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt;

        Self::from_status(status)
            .unwrap_or_else(|| Self::WaitFailed(WaitFailure::UnexpectedStatus(status.into_raw())))
    }

    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Exited(code) => Some(*code),
            Self::Signalled(_)
            | Self::StopMarker(_)
            | Self::Deadline(_)
            | Self::Interrupted
            | Self::WaitFailed(_) => None,
        }
    }

    pub fn signal(&self) -> Option<i32> {
        match self {
            Self::Signalled(signal) => Some(*signal),
            Self::Exited(_)
            | Self::StopMarker(_)
            | Self::Deadline(_)
            | Self::Interrupted
            | Self::WaitFailed(_) => None,
        }
    }

    pub fn is_deadline(&self) -> bool {
        matches!(self, Self::Deadline(_))
    }

    pub fn success(&self) -> bool {
        matches!(self, Self::Exited(0))
    }
}

/// The exit codes a run counts as completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exits {
    codes: &'static [i32],
}

impl Exits {
    /// Exit 0 only.
    pub const SUCCESS: Self = Self { codes: &[0] };

    pub fn accepts(self, code: i32) -> bool {
        self.codes.contains(&code)
    }
}

/// The common classification used by measurement loops and captured commands.
pub enum IterationVerdict {
    Counted,
    Failed(DevError),
    Interrupted,
}

/// Classify an ended child once, retaining its typed ending and captured
/// stderr in a subprocess failure.
pub fn verdict(ending: &Ending, program: &str, stderr: &[u8], exits: Exits) -> IterationVerdict {
    program_verdict(ending, program.into(), stderr, exits)
}

fn program_verdict(
    ending: &Ending,
    program: Program,
    stderr: &[u8],
    exits: Exits,
) -> IterationVerdict {
    match ending {
        Ending::Interrupted => IterationVerdict::Interrupted,
        Ending::WaitFailed(failure) => IterationVerdict::Failed(DevError::Wait {
            program,
            failure: failure.clone(),
        }),
        Ending::Deadline(limit) => IterationVerdict::Failed(DevError::ChildFailure {
            program,
            failure: crate::error::ChildFailureKind::Deadline(*limit),
        }),
        Ending::StopMarker(_) => IterationVerdict::Counted,
        Ending::Exited(code) if exits.accepts(*code) => IterationVerdict::Counted,
        Ending::Exited(code) => IterationVerdict::Failed(DevError::Subprocess {
            program,
            ending: crate::error::ProcessEnding::Code(*code),
            stderr: String::from_utf8_lossy(stderr).into_owned(),
        }),
        Ending::Signalled(signal) => IterationVerdict::Failed(DevError::Subprocess {
            program,
            ending: crate::error::ProcessEnding::Signal(*signal),
            stderr: String::from_utf8_lossy(stderr).into_owned(),
        }),
    }
}

// --- Subprocess types ---

/// Captured output from a subprocess.
pub struct CapturedOutput {
    pub ending: Ending,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub elapsed: Duration,
}

/// Exit code and elapsed time from a passthrough subprocess.
pub struct PassthroughOutput {
    pub ending: Ending,
    pub elapsed: Duration,
}

impl PassthroughOutput {
    /// The exit code of a child that exited with a code `exits` does not
    /// accept - 0 included, for an answer command expected to answer no.
    /// Every other ending a passthrough run returns `Ok` for counts as
    /// success (signal deaths and interrupts are errors already).
    pub fn failed_code(&self, exits: Exits) -> Option<i32> {
        match self.ending {
            Ending::Exited(code) if !exits.accepts(code) => Some(code),
            _ => None,
        }
    }
}

impl CapturedOutput {
    /// Whether the child exited by itself with code 0.
    pub fn success(&self) -> bool {
        self.ending.success()
    }

    /// The child's exit code, when it exited by itself.
    pub fn code(&self) -> Option<i32> {
        self.ending.exit_code()
    }

    /// Return `Ok(())` if the process exited successfully, a
    /// `DevError::Subprocess` for an unsuccessful exit, or `ChildFailure` for
    /// a supervised deadline.
    pub fn check_success(&self, program: &str) -> Result<(), DevError> {
        self.check_success_or(program, Exits::SUCCESS)
    }

    /// Like `check_success`, but completes on the exits `exits` accepts.
    /// For example, `diff` uses exit 1 to mean "differences found" (not an error).
    pub fn check_success_or(&self, program: &str, exits: Exits) -> Result<(), DevError> {
        match verdict(&self.ending, program, &self.stderr, exits) {
            IterationVerdict::Counted => Ok(()),
            IterationVerdict::Failed(error) => Err(error),
            IterationVerdict::Interrupted => Err(DevError::Interrupted),
        }
    }
}

/// Run a subprocess, capturing stdout and stderr.
///
/// Returns `CapturedOutput` on success (even if the process exited non-zero).
/// Returns `DevError::Spawn` on startup failure, `DevError::Wait` on a failed
/// wait, or `DevError::ChildFailure` if capture exceeded its bound or did not
/// close.
///
/// A plain child: `[cargo_env]` is never evaluated for it. A cargo launch goes
/// through [`run_cargo`], which says so explicitly.
pub fn run_captured(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
) -> Result<CapturedOutput, DevError> {
    run_captured_with_env(console, program, args, cwd, &[])
}

/// Run `cargo` with captured stdio. The spawn carries the cargo profile, so
/// `[cargo_env]` is evaluated for it; `phase` is the `check` phase a recorded
/// evaluation failure is attributed to, when there is one.
pub fn run_cargo(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    phase: Option<crate::cargo_env::Phase>,
) -> Result<CapturedOutput, DevError> {
    let dc = run_captured_limited(
        console,
        "cargo",
        args,
        cwd,
        env,
        ChildLimit::Wall(NO_WALL_DEADLINE),
        None,
        ChildIsolation::Inherit,
        SpawnProfile::Cargo { phase },
        ChildOptions::CARGO,
        false,
    )?;
    captured_without_incomplete_output(OsStr::new("cargo"), dc, ChildOptions::CARGO)
}

/// Capture a Cargo build and publish its child for the duration of supervision.
pub(crate) fn run_cargo_locked(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    hold: &LockGuard,
) -> Result<CapturedOutput, DevError> {
    use crate::process::spawn::{self, ChildPolicy};

    let isolation = ChildIsolation::Inherit;
    let mut command =
        ChildPolicy::cargo(None).command(console, "cargo", args, Some(cwd), env, isolation)?;
    crate::disk_gate::check_prepared_cargo(console, cwd, args, &command)?;
    let start = Instant::now();
    spawn::capture_stdio(&mut command);
    let (child, registration) = spawn_tracked(console, Some(hold), |notify| {
        spawn::spawn(console, command, notify)
    })?;
    let dc = collect_captured(
        console,
        child,
        OsStr::new("cargo"),
        start,
        ChildLimit::Wall(NO_WALL_DEADLINE),
        isolation,
        ChildOptions::CARGO,
        false,
    );
    drop(registration);
    captured_without_incomplete_output(OsStr::new("cargo"), dc?, ChildOptions::CARGO)
}

/// Capture Cargo clean with its destination claim inherited by Cargo.
pub(crate) fn capture_reserved_cargo_clean(
    console: &ConsoleSession,
    mut command: crate::process::spawn::PreparedCommand,
    claim: &crate::reservations::Mutation,
) -> Result<CapturedOutput, DevError> {
    use crate::process::spawn;

    let start = Instant::now();
    spawn::capture_stdio(&mut command);
    let child = spawn::spawn_borrowing(console, command, claim)?;
    let captured = collect_captured(
        console,
        child,
        OsStr::new("cargo"),
        start,
        ChildLimit::Wall(NO_WALL_DEADLINE),
        ChildIsolation::Inherit,
        ChildOptions::CARGO,
        false,
    )?;
    captured_without_incomplete_output(OsStr::new("cargo"), captured, ChildOptions::CARGO)
}

/// Capture a command with an already prepared, complete environment.
pub(crate) fn run_captured_full_env(
    console: &ConsoleSession,
    mut command: crate::process::spawn::FullEnvCommand,
    hold: Option<&LockGuard>,
    isolation: ChildIsolation<'_>,
    options: ChildOptions,
) -> Result<CapturedOutput, DevError> {
    let program = command.inner.get_program().to_owned();
    let start = Instant::now();
    crate::process::spawn::capture_stdio(&mut command.inner);
    let (child, registration) = spawn_tracked(console, hold, |notify| {
        crate::process::spawn::spawn_full_env(console, command, notify)
    })?;
    let dc = collect_captured(
        console,
        child,
        &program,
        start,
        ChildLimit::Wall(NO_WALL_DEADLINE),
        isolation,
        options,
        false,
    );
    drop(registration);
    captured_without_incomplete_output(&program, dc?, options)
}

/// Run a subprocess with extra environment variables, capturing stdout and stderr.
///
/// Variables are added on top of the inherited environment. A plain child;
/// see [`run_cargo`] for cargo.
pub fn run_captured_with_env(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
) -> Result<CapturedOutput, DevError> {
    // Route through the deadline+observed runner so the shutdown-flag
    // poll covers every captured child too. `Duration::MAX`
    // disables the deadline branch in practice (kernel pid lifetime is
    // measured in hours, this in eons).
    let dc = run_captured_with_env_and_deadline(
        console,
        program,
        args,
        cwd,
        env,
        NO_WALL_DEADLINE,
        None,
        ChildIsolation::Inherit,
    )?;
    captured_without_incomplete_output(OsStr::new(program), dc, ChildOptions::DEFAULT)
}

/// Capture a bounded command in its own process group. Keep a shutdown guard
/// in scope so terminal interrupts still reach the group. At the wall limit
/// the supervisor stops the leader and any descendants that share its group.
/// The wall runner rejects incomplete drains before returning either stream.
pub(crate) fn run_captured_in_group(
    console: &ConsoleSession,
    program: impl AsRef<OsStr>,
    args: &[impl AsRef<OsStr>],
    cwd: &Path,
    env: &[(&str, &str)],
    deadline: Duration,
) -> Result<CapturedOutput, DevError> {
    run_captured_in_group_unsetting(
        console,
        program,
        args,
        cwd,
        (env, &[]),
        deadline,
        ChildOptions::DEFAULT,
    )
}

/// Capture a native child while removing inherited overrides it must not use.
pub(crate) fn run_captured_in_group_unsetting(
    console: &ConsoleSession,
    program: impl AsRef<OsStr>,
    args: &[impl AsRef<OsStr>],
    cwd: &Path,
    (env, unset): (&[(&str, impl AsRef<OsStr>)], &[&str]),
    deadline: Duration,
    options: ChildOptions,
) -> Result<CapturedOutput, DevError> {
    use crate::process::spawn::{self, ChildPolicy};

    let program = program.as_ref();
    let guard = crate::shutdown::SigtermGuard::install(console);
    let isolation = ChildIsolation::ProcessGroup(&guard);
    let run = (|| {
        let start = Instant::now();
        // Only the Cargo policy needs to interpret argv before spawn.
        let mut command = ChildPolicy::plain().command_unsetting(
            console,
            program,
            &[],
            Some(cwd),
            &[],
            unset,
            isolation,
        )?;
        command.args(args);
        command.envs(env.iter().map(|(name, value)| (*name, value.as_ref())));
        spawn::capture_stdio(&mut command);
        let child = spawn::spawn(console, command, None)?;
        collect_captured(
            console,
            child,
            program,
            start,
            ChildLimit::Wall(deadline),
            isolation,
            options,
            false,
        )
    })();
    if guard.leave() {
        return Err(DevError::Interrupted);
    }
    captured_without_incomplete_output(program, run?, options)
}

/// [`run_captured_with_env_and_deadline`] keeping at most `cap` bytes of each
/// stream, for a caller whose own contract bounds the output it accepts.
/// A runaway child costs that much memory and no more. Plain profile.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_captured_bounded(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    deadline: Duration,
    on_spawn: Option<&dyn Fn(u32)>,
    isolation: ChildIsolation<'_>,
    cap: CaptureCap,
) -> Result<DeadlineCapture, DevError> {
    run_captured_limited(
        console,
        program,
        args,
        cwd,
        env,
        ChildLimit::Wall(deadline),
        on_spawn,
        isolation,
        SpawnProfile::Plain,
        ChildOptions {
            capture_cap: cap,
            ..ChildOptions::DEFAULT
        },
        true,
    )
}

/// Capture a cargo-env evaluator with its configured names removed and kill
/// any surviving members of its group before reaping the evaluator itself.
#[allow(
    clippy::too_many_arguments,
    reason = "The evaluator supplies explicit capture limits and a group-isolation guard."
)]
pub(crate) fn capture_cargo_env(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    unset: &[&str],
    deadline: Duration,
    guard: &crate::shutdown::SigtermGuard,
    cap: CaptureCap,
) -> Result<DeadlineCapture, DevError> {
    let options = ChildOptions {
        capture_cap: cap,
        cleanup_group_on_exit: true,
        ..ChildOptions::DEFAULT
    };
    run_captured_limited_unsetting(
        console,
        "sh",
        args,
        cwd,
        env,
        unset,
        ChildLimit::Wall(deadline),
        None,
        ChildIsolation::ProcessGroup(guard),
        SpawnProfile::Plain,
        options,
        true,
    )
}

/// Captured output plus whether output was truncated after process exit.
///
/// Returned by the wall-time and idle-time captured runners. Regular captured
/// output paths cannot trigger a deadline and keep their plain return type.
pub struct DeadlineCapture {
    pub captured: CapturedOutput,
    /// Whether either stream failed to reach EOF. Retained for callers
    /// that need both streams to be complete.
    pub output_cut: bool,
    pub stdout_drain_issue: Option<DrainIssue>,
    pub stderr_drain_issue: Option<DrainIssue>,
}

/// Why a captured stream could not be read through EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainIssue {
    GraceExpired,
    ReadFailed,
    ReaderPanicked,
}

impl DrainIssue {
    pub fn description(self) -> &'static str {
        match self {
            Self::GraceExpired => "pipe stayed open past the drain grace",
            Self::ReadFailed => "pipe read or poll failed",
            Self::ReaderPanicked => "pipe reader panicked",
        }
    }
}

impl DeadlineCapture {
    /// Whether the supervisor killed the child at its wall or idle limit.
    pub fn killed_on_deadline(&self) -> bool {
        self.captured.ending.is_deadline()
    }
}

/// A limit applied by the shared child supervisor.
#[derive(Clone, Copy)]
pub(crate) enum ChildLimit {
    None,
    /// Time from the caller's launch instant.
    Wall(Duration),
    /// Time from launch or the latest read from either captured pipe.
    Idle(Duration),
}

/// Output and termination data produced by the one child supervisor.
pub(crate) struct SupervisedChild {
    pub ending: Ending,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub elapsed: Duration,
    /// The boot clock read at the same end observation as `elapsed`, for a
    /// caller whose child clock is the boot clock; the read's error when it
    /// failed, kept so the caller can say why.
    pub ended_boot: Result<BootInstant, DevError>,
    pub output_cut: bool,
    pub stdout_drain_issue: Option<DrainIssue>,
    pub stderr_drain_issue: Option<DrainIssue>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Spawn a subprocess with captured stdio and a wall-clock deadline.
///
/// The shared supervisor owns polling, signal forwarding, deadline kills,
/// bounded stdout/stderr drains, and their settle period. An over-limit
/// stream or a pipe that stays open past the grace returns `ChildFailure`.
#[allow(
    clippy::too_many_arguments,
    reason = "Keep the child launch and deadline policy explicit at the call sites."
)]
pub fn run_captured_with_env_and_deadline(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    deadline: Duration,
    on_spawn: Option<&dyn Fn(u32)>,
    isolation: ChildIsolation<'_>,
) -> Result<DeadlineCapture, DevError> {
    run_captured_with_env_and_deadline_with_options(
        console,
        program,
        args,
        cwd,
        env,
        deadline,
        on_spawn,
        isolation,
        ChildOptions::DEFAULT,
    )
}

/// As [`run_captured_with_env_and_deadline`], with an explicit capture bound
/// and supervision grace periods for callers with a different output or
/// shutdown contract.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_captured_with_env_and_deadline_with_options(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    deadline: Duration,
    on_spawn: Option<&dyn Fn(u32)>,
    isolation: ChildIsolation<'_>,
    options: ChildOptions,
) -> Result<DeadlineCapture, DevError> {
    let capture = run_captured_limited(
        console,
        program,
        args,
        cwd,
        env,
        ChildLimit::Wall(deadline),
        on_spawn,
        isolation,
        SpawnProfile::Plain,
        options,
        false,
    )?;
    deadline_capture_without_incomplete_output(OsStr::new(program), capture, options)
}

/// As run_captured_with_env_and_deadline, but the limit is on inactivity, and
/// the caller names the spawn profile (a cargo launch passes the cargo one).
#[allow(
    clippy::too_many_arguments,
    reason = "Keep the child launch and idle timeout policy explicit at the call sites."
)]
pub fn run_captured_with_idle_deadline(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    idle: Duration,
    isolation: ChildIsolation<'_>,
    profile: SpawnProfile,
) -> Result<DeadlineCapture, DevError> {
    run_captured_limited(
        console,
        program,
        args,
        cwd,
        env,
        ChildLimit::Idle(idle),
        None,
        isolation,
        profile,
        ChildOptions::CARGO,
        false,
    )
}

/// A consumer of raw stdout chunks on the pipe reader thread. Keep it free
/// of blocking I/O so the supervisor can settle and join the reader.
pub(crate) type StdoutSink = Box<dyn FnMut(&[u8]) + Send>;

/// Read a pipe on a cancellable thread, stamping output time for idle limits.
///
/// A sink receives each chunk in place of capture. The capture path keeps
/// up to `cap` bytes and continues reading after that bound.
fn drain_stamped<R>(
    stream: &'static str,
    pipe: R,
    start: Instant,
    last_output_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    cap: usize,
    mut sink: Option<StdoutSink>,
) -> std::io::Result<Drain>
where
    R: std::io::Read + std::os::fd::AsRawFd + Send + 'static,
{
    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let truncated = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (buf_t, cancel_t, truncated_t) = (
        std::sync::Arc::clone(&buf),
        std::sync::Arc::clone(&cancel),
        std::sync::Arc::clone(&truncated),
    );
    let handle = crate::process::worker::start(stream, move || {
        let mut reader = pipe;
        let mut chunk = [0u8; 8192];
        loop {
            let n = match pipe_capture::read(&mut reader, &mut chunk, &cancel_t) {
                Ok(PipeRead::Eof) => return Ok(None),
                Ok(PipeRead::Data(n)) => n,
                Ok(PipeRead::Stopped) => return Ok(Some(DrainIssue::GraceExpired)),
                Err(error) => return Err(error),
            };
            if let Some(sink) = &mut sink {
                sink(&chunk[..n]);
            } else {
                let Ok(mut b) = buf_t.lock() else {
                    return Ok(Some(DrainIssue::ReaderPanicked));
                };
                let room = cap.saturating_sub(b.len());
                let take = n.min(room);
                b.extend_from_slice(chunk.get(..take).unwrap_or_default());
                if take < n {
                    truncated_t.store(true, Ordering::Release);
                }
            }
            let now = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            // Either drain may publish after the other has sampled a later time.
            last_output_ms.fetch_max(now, Ordering::Relaxed);
        }
    })?;
    Ok(Drain {
        buf,
        cancel,
        truncated,
        handle,
    })
}

struct Drain {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    truncated: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: std::thread::JoinHandle<std::io::Result<Option<DrainIssue>>>,
}

#[derive(Default)]
struct DrainOutput {
    bytes: Vec<u8>,
    truncated: bool,
    issue: Option<DrainIssue>,
}

fn settle_drains(
    console: &ConsoleSession,
    drains: [Option<Drain>; 2],
    label: &str,
    drain_grace: Duration,
) -> [DrainOutput; 2] {
    pipe_capture::settle(
        drain_grace,
        || {
            drains
                .iter()
                .flatten()
                .all(|drain| drain.handle.is_finished())
        },
        || {
            for drain in drains.iter().flatten() {
                drain.cancel.store(true, Ordering::Release);
            }
        },
    );
    let outputs = drains.map(|drain| {
        let Some(drain) = drain else {
            return DrainOutput::default();
        };
        let issue = if drain.handle.is_finished() {
            match drain.handle.join() {
                Ok(Ok(issue)) => issue,
                Ok(Err(error)) => {
                    console.detail(&format!("{label}: pipe capture failed: {error}"));
                    Some(DrainIssue::ReadFailed)
                }
                Err(_) => Some(DrainIssue::ReaderPanicked),
            }
        } else {
            Some(DrainIssue::GraceExpired)
        };
        let bytes = match drain.buf.try_lock() {
            Ok(mut buf) => std::mem::take(&mut *buf),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                std::mem::take(&mut *poisoned.into_inner())
            }
            Err(std::sync::TryLockError::WouldBlock) => Vec::new(),
        };
        DrainOutput {
            bytes,
            truncated: drain.truncated.load(Ordering::Acquire),
            issue,
        }
    });
    if !drain_grace.is_zero()
        && outputs
            .iter()
            .any(|out| out.issue == Some(DrainIssue::GraceExpired))
    {
        console.warn(&format!(
            "{label} exited but its output did not close within {} - something it started \
             still holds the pipe; capture stopped there",
            super::console::format_duration(drain_grace)
        ));
    }
    outputs
}

/// Supervise a spawned child. The observer runs once before each child poll and
/// may request an intentional stop-marker ending. All other endings, kills,
/// waiting, and pipe draining stay here.
#[allow(
    clippy::too_many_arguments,
    reason = "The caller supplies the launch time, child policy and optional marker observer."
)]
pub(crate) fn supervise_child(
    console: &ConsoleSession,
    child: std::process::Child,
    label: &str,
    start: Instant,
    limit: ChildLimit,
    isolation: ChildIsolation<'_>,
    options: ChildOptions,
    observe: impl FnMut(Wake) -> Option<String>,
) -> SupervisedChild {
    supervise_child_with_stdout(
        console, child, label, start, limit, isolation, options, observe, None,
    )
}

/// How many bytes of each stream a captured run keeps.
#[derive(Clone, Copy)]
pub(crate) struct CaptureCap {
    pub stdout: usize,
    pub stderr: usize,
}

impl CaptureCap {
    pub(crate) const DEFAULT: Self = Self {
        stdout: DEFAULT_CAPTURE_BYTES,
        stderr: DEFAULT_CAPTURE_BYTES,
    };

    pub(crate) const CARGO: Self = Self {
        stdout: CARGO_CAPTURE_BYTES,
        stderr: CARGO_CAPTURE_BYTES,
    };

    pub(crate) const MEASUREMENT: Self = Self {
        stdout: DEFAULT_CAPTURE_BYTES,
        stderr: DEFAULT_CAPTURE_BYTES,
    };
}

/// Per-run capture and shutdown policy for the shared child supervisor.
/// Callers that own a separate child-lifecycle budget can override the grace
/// periods here instead of inheriting the shared defaults.
#[derive(Clone, Copy)]
pub(crate) struct ChildOptions {
    pub capture_cap: CaptureCap,
    pub poll_interval: Duration,
    pub sigterm_grace: Duration,
    pub drain_grace: Duration,
    /// How a stop marker ends the child: `None` SIGKILLs its group at once;
    /// `Some(grace)` sends one SIGTERM first and waits up to `grace` for it
    /// to exit, so a child that cancels on SIGTERM unwinds and writes what
    /// it writes on the way out (a hotpath report) before the SIGKILL. A
    /// wall limit cuts the grace short, and a leader still running when it
    /// does ends as `Ending::Deadline`, not at the marker.
    pub stop_grace: Option<Duration>,
    /// Send the stop's SIGTERM to a group leader alone, not its group
    /// (`brokkr serve --kill-mode mixed`). The SIGKILL after is unchanged.
    pub sigterm_leader_only: bool,
    /// Keep the exited leader unreaped through drain settling so the group
    /// can still be killed safely afterwards, even without group pidfds.
    pub cleanup_group_on_exit: bool,
    /// On a stop, send SIGTERM once and keep waiting without a deadline. The
    /// ending is then the child's own, never [`Ending::Interrupted`]
    /// (`brokkr lock run`, whose command decides what a stop may cut short).
    pub stop_waits: bool,
}

impl ChildOptions {
    pub(crate) const DEFAULT: Self = Self {
        capture_cap: CaptureCap::DEFAULT,
        poll_interval: DEADLINE_POLL_INTERVAL,
        sigterm_grace: SIGTERM_FORWARD_BUDGET,
        drain_grace: DRAIN_SETTLE,
        stop_grace: None,
        sigterm_leader_only: false,
        cleanup_group_on_exit: false,
        stop_waits: false,
    };

    pub(crate) const CARGO: Self = Self {
        capture_cap: CaptureCap::CARGO,
        ..Self::DEFAULT
    };

    pub(crate) const MEASUREMENT: Self = Self {
        capture_cap: CaptureCap::MEASUREMENT,
        ..Self::DEFAULT
    };
}

/// Start the two captured pipe readers under one capture policy.
fn start_drains(
    child: &mut std::process::Child,
    start: Instant,
    options: ChildOptions,
    last_output_ms: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    stdout_sink: Option<StdoutSink>,
    drains: &mut [Option<Drain>; 2],
) -> std::io::Result<()> {
    // Publish each handle before attempting the next spawn.
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    if let Some(pipe) = stdout {
        drains[0] = Some(drain_stamped(
            "stdout",
            pipe,
            start,
            std::sync::Arc::clone(last_output_ms),
            options.capture_cap.stdout,
            stdout_sink,
        )?);
    }
    if let Some(pipe) = stderr {
        drains[1] = Some(drain_stamped(
            "stderr",
            pipe,
            start,
            std::sync::Arc::clone(last_output_ms),
            options.capture_cap.stderr,
            None,
        )?);
    }
    Ok(())
}

/// Why the supervisor is observing: its scheduled tick, or the child's exit
/// reported between ticks. An observer that samples on cadence (the sidecar)
/// skips its sample on `Exit` and only checks for a stop marker.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Wake {
    Tick,
    Exit,
}

/// Wait until `next_tick`, waking early if the pidfd reports the exit, and
/// return the exit observation ([`RunEnd::now`]) when it does. A wait already
/// past its tick still checks the pidfd once. A pidfd that fails is dropped
/// from waiting, and the rest of the wait, and every later one, is a plain
/// sleep. The caller keeps the descriptor itself for group signals.
fn wait_for_tick(
    console: &ConsoleSession,
    pidfd: &mut Option<&std::os::fd::OwnedFd>,
    who: (&str, u32),
    next_tick: Instant,
    start: Instant,
) -> Option<RunEnd> {
    use crate::process::pidfd::{PidfdWait, wait};
    while let Some(fd) = *pidfd {
        match wait(fd, next_tick.saturating_duration_since(Instant::now())) {
            PidfdWait::Exited => return Some(RunEnd::now(start)),
            PidfdWait::TimedOut => return None,
            PidfdWait::Interrupted => {}
            PidfdWait::Failed(error) => {
                let (label, pid) = who;
                console.warn(&format!(
                    "pidfd wait failed for {label} (PID {pid}): {error}; checking exit on the \
                     next tick"
                ));
                *pidfd = None;
            }
        }
    }
    std::thread::sleep(next_tick.saturating_duration_since(Instant::now()));
    None
}

#[allow(clippy::too_many_arguments)] // the supervisor's whole contract, one call
#[allow(clippy::too_many_lines)] // one tick loop; its endings share the loop's locals
pub(crate) fn supervise_child_with_stdout(
    console: &ConsoleSession,
    mut child: std::process::Child,
    label: &str,
    start: Instant,
    limit: ChildLimit,
    isolation: ChildIsolation<'_>,
    options: ChildOptions,
    mut observe: impl FnMut(Wake) -> Option<String>,
    stdout_sink: Option<StdoutSink>,
) -> SupervisedChild {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    let last_output_ms = Arc::new(AtomicU64::new(0));

    // An unrepresentable deadline includes the Duration::MAX sentinel used
    // by callers that leave the wall bound to an outer watchdog.
    let wall_deadline = match limit {
        ChildLimit::Wall(duration) => start.checked_add(duration),
        ChildLimit::None | ChildLimit::Idle(_) => None,
    };
    let limit_deadline = || match limit {
        ChildLimit::None => None,
        ChildLimit::Wall(_) => wall_deadline,
        ChildLimit::Idle(idle) => {
            let last = Duration::from_millis(last_output_ms.load(Ordering::Relaxed));
            start.checked_add(last.saturating_add(idle))
        }
    };
    let expired = || match limit {
        ChildLimit::Wall(duration) | ChildLimit::Idle(duration)
            if limit_deadline().is_some_and(|deadline| Instant::now() >= deadline) =>
        {
            Some(duration)
        }
        _ => None,
    };

    // Our own unreaped child, so its pid cannot be recycled under the open.
    // Without a pidfd, exit is found on the tick, as before. The owned
    // descriptor outlives a failed wait so group signals can still use it.
    let child_pid = child.id();
    let group_fd = crate::process::pidfd::open_own(child_pid)
        .inspect_err(|error| {
            console.detail(&format!(
                "could not open a pidfd for {label} (PID {child_pid}): {error}"
            ));
        })
        .ok();
    let mut pidfd = group_fd.as_ref();
    // When the pidfd reported the exit: the wall, rather than the tick that
    // reaps it.
    let mut exit_at = None;
    let mut observed_child = false;
    let mut keep_group_leader = options.cleanup_group_on_exit;
    let mut stop_forwarded = false;

    let child_elapsed;
    let mut next_tick = Instant::now();
    let mut drains = [None, None];
    let mut setup_error = start_drains(
        &mut child,
        start,
        options,
        &last_output_ms,
        stdout_sink,
        &mut drains,
    )
    .err();
    let ending = loop {
        if let Some(error) = setup_error.take() {
            let failure = child_wait::wait_error("start pipe reader", child_pid, error);
            let ending = kill_and_reap(
                console,
                &mut child,
                (isolation, group_fd.as_ref()),
                Ending::WaitFailed(failure),
            );
            child_elapsed = RunEnd::now(start);
            break Some(ending);
        }
        let wake = if exit_at.is_some() {
            Wake::Exit
        } else {
            Wake::Tick
        };
        if let Some(marker) = observe(wake) {
            let ending = stop_at_marker(
                console,
                &mut child,
                (isolation, group_fd.as_ref()),
                &options,
                wall_deadline.zip(match limit {
                    ChildLimit::Wall(duration) => Some(duration),
                    ChildLimit::None | ChildLimit::Idle(_) => None,
                }),
                expired(),
                marker,
            );
            child_elapsed = RunEnd::now(start);
            break Some(ending);
        }

        if options.stop_waits {
            if !stop_forwarded && crate::shutdown::should_unwind() {
                stop_forwarded = true;
                forward_stop(console, child_pid, label, (isolation, group_fd.as_ref()));
            }
        } else if crate::shutdown::should_unwind() {
            let ending = terminate_and_wait(
                console,
                &mut child,
                (isolation, group_fd.as_ref()),
                wall_deadline,
                &options,
                Ending::Interrupted,
            );
            child_elapsed = RunEnd::now(start);
            break Some(ending);
        }

        // Exit is checked before the expiry test on purpose: a wall limit is
        // a kill ceiling, and a child found exited after the limit (brokkr
        // descheduled across it) may well have exited before it, which no
        // later reading can rule out. Its own ending stands.
        let (operation, waited) = if keep_group_leader {
            match leader_exited(child_pid) {
                Ok(true) => {
                    child_elapsed = RunEnd::now(start);
                    break None;
                }
                Ok(false) => ("waitid", Ok(None)),
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ENOSYS | libc::EINVAL | libc::EPERM | libc::EACCES)
                    ) =>
                {
                    // Some syscall filters allow a normal wait but reject
                    // WNOWAIT. Keep evaluating and only use a pidfd to
                    // reach the group after the normal reap.
                    console.detail(&format!(
                        "waitid failed for {label} (PID {child_pid}): {error}"
                    ));
                    keep_group_leader = false;
                    ("try_wait", child.try_wait())
                }
                Err(error) => ("waitid", Err(error)),
            }
        } else {
            ("try_wait", child.try_wait())
        };
        match waited {
            Ok(Some(status)) => {
                child_elapsed = RunEnd::now(start);
                break Some(Ending::from_exit_status(&status));
            }
            Ok(None) => {
                observed_child = true;
                if let Some(duration) = expired() {
                    let ending = kill_and_reap(
                        console,
                        &mut child,
                        (isolation, group_fd.as_ref()),
                        Ending::Deadline(duration),
                    );
                    child_elapsed = RunEnd::now(start);
                    break Some(ending);
                }
            }
            Err(error) => {
                let ending = finish_wait_failure(
                    console,
                    &mut child,
                    (isolation, group_fd.as_ref()),
                    observed_child,
                    operation,
                    error,
                );
                child_elapsed = RunEnd::now(start);
                break Some(ending);
            }
        }

        if exit_at.is_some() {
            // Exited yet not reaped is not expected; fall back to the ticks
            // rather than spin on a readable pidfd.
            pidfd = None;
        }
        if Instant::now() >= next_tick {
            next_tick += options.poll_interval;
        }
        let wake_at = limit_deadline().map_or(next_tick, |limit| next_tick.min(limit));
        exit_at = wait_for_tick(console, &mut pidfd, (label, child_pid), wake_at, start);
    };

    let drain_grace = if matches!(ending, Some(Ending::WaitFailed(_))) {
        Duration::ZERO
    } else {
        options.drain_grace
    };
    let [stdout, stderr] = settle_drains(console, drains, label, drain_grace);
    let ending = ending.unwrap_or_else(|| {
        // Preserve the evaluator's drain grace and incomplete-output verdict.
        // Killing pipe holders first could make an incomplete value look valid.
        let kill_at = Instant::now();
        signal_owned_group(console, child_pid, group_fd.as_ref(), libc::SIGKILL);
        reap_with_ending(&mut child, group_fd.as_ref(), kill_at, None)
    });
    if options.cleanup_group_on_exit
        && !keep_group_leader
        && matches!(ending, Ending::Exited(_) | Ending::Signalled(_))
    {
        child_wait::kill_reaped_group(console, child_pid, group_fd.as_ref());
    }
    // The observer can change the ending, but the exit wake already fixed both clocks.
    let end = exit_at.unwrap_or(child_elapsed);
    SupervisedChild {
        ending,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
        elapsed: end.elapsed,
        ended_boot: end.boot,
        output_cut: stdout.issue.is_some() || stderr.issue.is_some(),
        stdout_drain_issue: stdout.issue,
        stderr_drain_issue: stderr.issue,
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
    }
}

/// [`run_cargo`], with `unset` removed from the inherited environment - for a
/// caller whose question is what cargo does when a variable is ABSENT, which
/// an empty value does not answer. `[cargo_env]` still applies.
pub(crate) fn run_cargo_unsetting(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    unset: &[&str],
    phase: Option<crate::cargo_env::Phase>,
) -> Result<CapturedOutput, DevError> {
    let dc = run_captured_limited_unsetting(
        console,
        "cargo",
        args,
        cwd,
        env,
        unset,
        ChildLimit::Wall(NO_WALL_DEADLINE),
        None,
        ChildIsolation::Inherit,
        SpawnProfile::Cargo { phase },
        ChildOptions::CARGO,
        false,
    )?;
    captured_without_incomplete_output(OsStr::new("cargo"), dc, ChildOptions::CARGO)
}

/// Shared body of the captured runners.
#[allow(clippy::too_many_arguments)]
fn run_captured_limited(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    limit: ChildLimit,
    on_spawn: Option<&dyn Fn(u32)>,
    isolation: ChildIsolation<'_>,
    profile: SpawnProfile,
    options: ChildOptions,
    allow_capture_truncation: bool,
) -> Result<DeadlineCapture, DevError> {
    run_captured_limited_unsetting(
        console,
        program,
        args,
        cwd,
        env,
        &[],
        limit,
        on_spawn,
        isolation,
        profile,
        options,
        allow_capture_truncation,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_captured_limited_unsetting(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    unset: &[&str],
    limit: ChildLimit,
    on_spawn: Option<&dyn Fn(u32)>,
    isolation: ChildIsolation<'_>,
    profile: SpawnProfile,
    options: ChildOptions,
    allow_capture_truncation: bool,
) -> Result<DeadlineCapture, DevError> {
    let policy = crate::process::spawn::ChildPolicy::from_cargo_profile(profile);
    let mut cmd =
        policy.command_unsetting(console, program, args, Some(cwd), env, unset, isolation)?;
    if program == "cargo" && matches!(profile, SpawnProfile::Cargo { .. }) {
        crate::disk_gate::check_prepared_cargo(console, cwd, args, &cmd)?;
    }
    let start = Instant::now();
    crate::process::spawn::capture_stdio(&mut cmd);
    let child = crate::process::spawn::spawn(console, cmd, on_spawn)?;
    collect_captured(
        console,
        child,
        OsStr::new(program),
        start,
        limit,
        isolation,
        options,
        allow_capture_truncation,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "The launch, stop and capture policies are supplied by the caller."
)]
fn collect_captured(
    console: &ConsoleSession,
    child: std::process::Child,
    program: &OsStr,
    start: Instant,
    limit: ChildLimit,
    isolation: ChildIsolation<'_>,
    options: ChildOptions,
    allow_capture_truncation: bool,
) -> Result<DeadlineCapture, DevError> {
    let run = supervise_child(
        console,
        child,
        &crate::output::program(program).to_string(),
        start,
        limit,
        isolation,
        options,
        |_| None,
    );
    match &run.ending {
        Ending::Interrupted => return Err(DevError::Interrupted),
        Ending::WaitFailed(failure) => {
            return Err(DevError::Wait {
                program: Program::Executable(program.into()),
                failure: failure.clone(),
            });
        }
        _ => {}
    }
    if !allow_capture_truncation {
        let failure = if run.stdout_truncated {
            Some(crate::error::ChildFailureKind::CaptureLimit {
                stream: "stdout",
                limit: options.capture_cap.stdout,
            })
        } else if run.stderr_truncated {
            Some(crate::error::ChildFailureKind::CaptureLimit {
                stream: "stderr",
                limit: options.capture_cap.stderr,
            })
        } else {
            None
        };
        if let Some(failure) = failure {
            return Err(DevError::ChildFailure {
                program: Program::Executable(program.into()),
                failure,
            });
        }
    }
    Ok(DeadlineCapture {
        captured: CapturedOutput {
            ending: run.ending,
            stdout: run.stdout,
            stderr: run.stderr,
            elapsed: run.elapsed,
        },
        output_cut: run.output_cut,
        stdout_drain_issue: run.stdout_drain_issue,
        stderr_drain_issue: run.stderr_drain_issue,
    })
}

fn captured_without_incomplete_output(
    program: &OsStr,
    capture: DeadlineCapture,
    options: ChildOptions,
) -> Result<CapturedOutput, DevError> {
    Ok(deadline_capture_without_incomplete_output(program, capture, options)?.captured)
}

fn deadline_capture_without_incomplete_output(
    program: &OsStr,
    capture: DeadlineCapture,
    options: ChildOptions,
) -> Result<DeadlineCapture, DevError> {
    for (stream, issue) in [
        ("stdout", capture.stdout_drain_issue),
        ("stderr", capture.stderr_drain_issue),
    ] {
        if let Some(issue @ (DrainIssue::ReadFailed | DrainIssue::ReaderPanicked)) = issue {
            return Err(DevError::Io(std::io::Error::other(format!(
                "{}: {stream} capture incomplete ({})",
                crate::output::program(program),
                issue.description()
            ))));
        }
    }
    if capture.output_cut {
        return Err(DevError::ChildFailure {
            program: Program::Executable(program.into()),
            failure: crate::error::ChildFailureKind::OutputDrain {
                grace: options.drain_grace,
            },
        });
    }
    Ok(capture)
}

/// A queued marker keeps its ending after the deadline only if the leader
/// has already exited. Otherwise the wall limit cuts the marker's SIGTERM
/// grace short and a still-running leader is overdue.
fn stop_at_marker(
    console: &ConsoleSession,
    child: &mut std::process::Child,
    isolation: Signalling<'_>,
    options: &ChildOptions,
    wall: Option<(Instant, Duration)>,
    expired: Option<Duration>,
    marker: String,
) -> Ending {
    if let Some(duration) = expired {
        match leader_exited(child.id()) {
            Ok(true) => {}
            Ok(false) => {
                return kill_and_reap(console, child, isolation, Ending::Deadline(duration));
            }
            Err(error) => {
                return finish_wait_failure(console, child, isolation, false, "waitid", error);
            }
        }
    }
    let Some(grace) = options.stop_grace else {
        return kill_and_reap(console, child, isolation, Ending::StopMarker(marker));
    };
    let grace_ended = forward_sigterm(
        console,
        child.id(),
        isolation,
        false,
        grace,
        options.poll_interval,
        wall.map(|(deadline, _)| deadline),
    );
    let ending = match (grace_ended, wall) {
        (Grace::Ceiling, Some((_, duration))) => Ending::Deadline(duration),
        (
            Grace::WaitFailed {
                error,
                observed_child,
            },
            _,
        ) => {
            return finish_wait_failure(console, child, isolation, observed_child, "waitid", error);
        }
        _ => Ending::StopMarker(marker),
    };
    kill_and_reap(console, child, isolation, ending)
}

/// Terminate the child, wait for it, and report `ending` unless the wait
/// itself failed.
fn terminate_and_wait(
    console: &ConsoleSession,
    child: &mut std::process::Child,
    isolation: Signalling<'_>,
    ceiling: Option<Instant>,
    options: &ChildOptions,
    ending: Ending,
) -> Ending {
    if let Grace::WaitFailed {
        error,
        observed_child,
    } = forward_sigterm(
        console,
        child.id(),
        isolation,
        options.sigterm_leader_only,
        options.sigterm_grace,
        options.poll_interval,
        ceiling,
    ) {
        return finish_wait_failure(console, child, isolation, observed_child, "waitid", error);
    }
    kill_and_reap(console, child, isolation, ending)
}

fn kill_and_reap(
    console: &ConsoleSession,
    child: &mut std::process::Child,
    (isolation, pidfd): Signalling<'_>,
    ending: Ending,
) -> Ending {
    let pid = child.id();
    let kill_at = Instant::now();
    let group = isolation
        .is_process_group()
        .then(|| crate::process::pidfd::signal_owned_group(pid, pidfd, libc::SIGKILL));
    // Also target the leader in case it left the group or group delivery failed.
    let leader = child.kill().map(|()| true);
    let ending = reap_with_ending(child, pidfd, kill_at, Some(ending));
    if let Some(result) = group {
        child_wait::report_signal(console, "process group", pid, libc::SIGKILL, result);
    }
    child_wait::report_signal(console, "PID", pid, libc::SIGKILL, leader);
    ending
}

fn reap_with_ending(
    child: &mut std::process::Child,
    pidfd: Option<&std::os::fd::OwnedFd>,
    kill_at: Instant,
    ending: Option<Ending>,
) -> Ending {
    match child_wait::reap_child(child, pidfd, kill_at) {
        Ok(status) => ending.unwrap_or_else(|| Ending::from_exit_status(&status)),
        Err(failure) => Ending::WaitFailed(failure),
    }
}

/// Keep the first wait error even if cleanup reaps the leader successfully.
/// A wait failure invalidates numeric group signalling. A fresh successful
/// nonblocking wait can establish that leader-only cleanup is still safe.
fn finish_wait_failure(
    console: &ConsoleSession,
    child: &mut std::process::Child,
    (isolation, pidfd): Signalling<'_>,
    observed_child: bool,
    operation: &'static str,
    error: std::io::Error,
) -> Ending {
    let pid = child.id();
    let retried = (error.raw_os_error() != Some(libc::ECHILD)).then(|| child.try_wait());
    let original = child_wait::wait_error(operation, pid, error);
    if matches!(retried, Some(Ok(None))) {
        let cleaned = kill_and_reap(console, child, (isolation, pidfd), Ending::Interrupted);
        if let Ending::WaitFailed(failure) = cleaned {
            console.detail(&format!("previous child wait failed: {original}"));
            return Ending::WaitFailed(failure);
        }
    } else if isolation.is_process_group()
        && (observed_child || retried.as_ref().is_some_and(Result::is_ok))
    {
        // A successful child wait after pidfd_open establishes ownership.
        // With no such evidence, an inherited auto-reap disposition could
        // have recycled the PID before the open, even to another own child.
        child_wait::kill_reaped_group(console, pid, pidfd);
    }
    Ending::WaitFailed(original)
}

/// Forward SIGTERM and wait within its allowance. Observe exit without
/// reaping so the lifecycle owner can still signal the group afterwards.
/// A wall deadline shortens the allowance. `leader_only` sends it to the
/// leader alone even when it leads a group; the caller's SIGKILL after still
/// takes the group.
fn forward_sigterm(
    console: &ConsoleSession,
    pid: u32,
    (isolation, pidfd): Signalling<'_>,
    leader_only: bool,
    grace: Duration,
    poll_interval: Duration,
    ceiling: Option<Instant>,
) -> Grace {
    match leader_exited(pid) {
        Ok(true) => return Grace::Exited,
        Ok(false) => {}
        Err(error) => {
            return Grace::WaitFailed {
                error,
                observed_child: false,
            };
        }
    }
    let term_at = Instant::now();
    // The leader is unreaped (checked just above without reaping), so its
    // PID cannot have been reused.
    if isolation.is_process_group() && !leader_only {
        signal_owned_group(console, pid, pidfd, libc::SIGTERM);
    } else {
        child_wait::report_signal(
            console,
            "PID",
            pid,
            libc::SIGTERM,
            crate::process::signal_pid(pid, libc::SIGTERM),
        );
    }
    let room = ceiling.map_or(Duration::MAX, |deadline| {
        deadline.saturating_duration_since(term_at)
    });
    loop {
        match leader_exited(pid) {
            Ok(true) => return Grace::Exited,
            Ok(false) => {}
            Err(error) => {
                return Grace::WaitFailed {
                    error,
                    observed_child: true,
                };
            }
        }
        let left = grace.min(room).saturating_sub(term_at.elapsed());
        if left.is_zero() {
            return if room <= grace {
                Grace::Ceiling
            } else {
                Grace::Elapsed
            };
        }
        std::thread::sleep(poll_interval.min(left));
    }
}

/// Pass a stop on to a child that decides for itself when to end. The caller
/// has not reaped it, so its PID is still its own. SIGCONT follows, since a
/// group stopped by a terminal read would never act on the SIGTERM.
fn forward_stop(
    console: &ConsoleSession,
    pid: u32,
    label: &str,
    (isolation, pidfd): Signalling<'_>,
) {
    for signal in [libc::SIGTERM, libc::SIGCONT] {
        if isolation.is_process_group() {
            signal_owned_group(console, pid, pidfd, signal);
        } else {
            let sent = crate::process::signal_pid(pid, signal);
            child_wait::report_signal(console, "PID", pid, signal, sent);
        }
    }
    console.lock_msg(&format!(
        "stop requested: sent SIGTERM to {label} and waiting for it to exit"
    ));
}

fn signal_owned_group(
    console: &ConsoleSession,
    pid: u32,
    pidfd: Option<&std::os::fd::OwnedFd>,
    signal: libc::c_int,
) {
    child_wait::report_signal(
        console,
        "process group",
        pid,
        signal,
        crate::process::pidfd::signal_owned_group(pid, pidfd, signal),
    );
}

/// How a supervisor reaches its child's group: the isolation it was spawned
/// under, and the leader's pidfd when one could be opened.
type Signalling<'a> = (ChildIsolation<'a>, Option<&'a std::os::fd::OwnedFd>);

/// Supervise the serve leader with its output already directed to a log.
/// Its group is killed before the leader is reaped.
pub(crate) fn supervise_group_leader(
    console: &ConsoleSession,
    child: std::process::Child,
    isolation: ChildIsolation<'_>,
    grace: Duration,
    sigterm_leader_only: bool,
) -> Ending {
    supervise_child(
        console,
        child,
        "serve group leader",
        Instant::now(),
        ChildLimit::None,
        isolation,
        ChildOptions {
            sigterm_grace: grace,
            sigterm_leader_only,
            cleanup_group_on_exit: isolation.is_process_group(),
            ..ChildOptions::DEFAULT
        },
        |_| None,
    )
    .ending
}

/// How a stop's SIGTERM grace ended (`forward_sigterm`).
enum Grace {
    /// The leader exited inside it.
    Exited,
    /// It ran out, or there was none.
    Elapsed,
    /// The wall limit cut it short with the leader still running.
    Ceiling,
    WaitFailed {
        error: std::io::Error,
        observed_child: bool,
    },
}

/// Spawn a subprocess with captured stdio, returning the `Child` handle.
///
/// The caller is responsible for waiting on the child and collecting output.
/// Used by the sidecar to run sampling alongside the child process.
#[cfg(test)]
pub fn spawn_captured(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    isolation: ChildIsolation<'_>,
    profile: SpawnProfile,
) -> Result<std::process::Child, DevError> {
    spawn_captured_unsetting(console, program, args, cwd, env, &[], isolation, profile)
}

/// [`spawn_captured`] with `unset` removed from the inherited environment
/// (applied before `env`, so a name in both is set).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn spawn_captured_unsetting(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    unset: &[&str],
    isolation: ChildIsolation<'_>,
    profile: SpawnProfile,
) -> Result<std::process::Child, DevError> {
    let policy = crate::process::spawn::ChildPolicy::from_cargo_profile(profile);
    let unset: Vec<_> = unset
        .iter()
        .copied()
        .filter(|name| !env.iter().any(|(set, _)| set == name))
        .collect();
    let mut cmd =
        policy.command_unsetting(console, program, args, Some(cwd), env, &unset, isolation)?;
    crate::process::spawn::capture_stdio(&mut cmd);
    crate::process::spawn::spawn(console, cmd, None)
}

/// Run a subprocess with inherited stdio and report its elapsed time.
///
/// If the process is killed by a signal (e.g. OOM killer SIGKILL), returns a
/// `DevError::Subprocess` with the signal number instead of silently mapping
/// to exit code 1.
///
/// Same lifecycle guarantees - that is the point of having it. A caller needing
/// to set `cwd` or an env var previously had to reach for a bare
/// `Command::status()`, which silently gave up the `SigtermGuard`, the OOM
/// marking and the lockfile PID publication. The criterion runner (`brokkr
/// crit`) did exactly that.
pub fn run_passthrough_in(
    console: &ConsoleSession,
    program: impl AsRef<std::ffi::OsStr>,
    args: &[&str],
    dir: Option<&std::path::Path>,
    env: &[(&str, &str)],
    profile: SpawnProfile,
    lock: Option<&crate::lockfile::LockGuard>,
) -> Result<PassthroughOutput, DevError> {
    let program = program.as_ref();
    // Install before the `[cargo_env]` evaluation, which polls the flag too.
    let _guard = crate::shutdown::SigtermGuard::install(console);
    let policy = crate::process::spawn::ChildPolicy::from_cargo_profile(profile);
    let cmd = policy.command(console, program, args, dir, env, ChildIsolation::Inherit)?;
    passthrough(console, program, lock, ChildIsolation::Inherit, |notify| {
        crate::process::spawn::spawn(console, cmd, notify)
    })
}

/// A locked project command with inherited streams and a supervised group.
pub(crate) fn run_passthrough_group(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    dir: &Path,
    lock: &LockGuard,
) -> Result<PassthroughOutput, DevError> {
    use crate::process::spawn::{self, ChildPolicy};

    let guard = crate::shutdown::SigtermGuard::install(console);
    let isolation = ChildIsolation::ProcessGroup(&guard);
    let cmd = ChildPolicy::plain().command(console, program, args, Some(dir), &[], isolation)?;
    passthrough(
        console,
        OsStr::new(program),
        Some(lock),
        isolation,
        |notify| spawn::spawn(console, cmd, notify),
    )
}

pub(crate) fn run_passthrough_full_env(
    console: &ConsoleSession,
    program: &Path,
    args: &[&str],
    dir: &Path,
    env: &crate::process::spawn::FullEnv,
    lock: &crate::lockfile::LockGuard,
) -> Result<PassthroughOutput, DevError> {
    let _guard = crate::shutdown::SigtermGuard::install(console);
    if program == Path::new("cargo") {
        crate::disk_gate::check_cargo(console, dir, args, env)?;
    }
    let cmd = crate::process::spawn::ChildPolicy::full_env(
        program,
        args,
        Some(dir),
        env,
        ChildIsolation::Inherit,
    );
    passthrough(
        console,
        program.as_os_str(),
        Some(lock),
        ChildIsolation::Inherit,
        |notify| crate::process::spawn::spawn_full_env(console, cmd, notify),
    )
}

/// A locked child with inherited streams in its own process group, killed
/// with its parent, under a caller observer that may stop it: a stack's
/// once step. A stop sends the group one SIGTERM and SIGKILLs it after
/// `stop_grace`; whatever is left of the group when the leader exits is
/// killed too. Arguments and the program keep their OS bytes.
#[allow(
    clippy::too_many_arguments,
    reason = "the launch inputs, the hold and the stop policy of one supervised child"
)]
pub(crate) fn run_passthrough_observed(
    console: &ConsoleSession,
    program: &Path,
    args: &[std::ffi::OsString],
    dir: &Path,
    env: &crate::process::spawn::FullEnv,
    lock: &LockGuard,
    stop_grace: Duration,
    observe: impl FnMut(Wake) -> Option<String>,
) -> Result<(Ending, Duration), DevError> {
    let guard = crate::shutdown::SigtermGuard::install(console);
    let isolation = ChildIsolation::ProcessGroup(&guard);
    let mut cmd =
        crate::process::spawn::ChildPolicy::full_env(program, &[], Some(dir), env, isolation);
    cmd.inner.args(args);
    crate::shutdown::die_with_parent(&mut cmd.inner);
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    let start = Instant::now();
    let (child, registration) = spawn_tracked(console, Some(lock), |notify| {
        crate::process::spawn::spawn_full_env(console, cmd, notify)
    })?;
    let run = supervise_child(
        console,
        child,
        &crate::output::program(program.as_os_str()).to_string(),
        start,
        ChildLimit::None,
        isolation,
        ChildOptions {
            cleanup_group_on_exit: true,
            stop_grace: Some(stop_grace),
            ..ChildOptions::DEFAULT
        },
        observe,
    );
    drop(registration);
    Ok((run.ending, run.elapsed))
}

/// Run the command of `brokkr lock run` in its own group with inherited
/// streams, until it exits by itself. What is left of the group then is
/// killed before this returns, so while the caller still holds the lock.
pub(crate) fn run_lock_command(
    console: &ConsoleSession,
    program: &crate::process::spawn::AbsoluteExecutable,
    args: &[&str],
    dir: &Path,
    label: &str,
    lock: &LockGuard,
    signals: &crate::shutdown::CommandSignals,
) -> Result<Ending, crate::process::spawn::ExactSpawnError> {
    use crate::process::spawn::{self, ChildPolicy, ExactSpawnError, FullEnv};

    let isolation = ChildIsolation::ProcessGroup(signals.guard());
    let mut command = ChildPolicy::plain()
        .exact(
            console,
            program,
            args,
            Some(dir),
            &[],
            FullEnv::inherited(),
            isolation,
        )
        .map_err(ExactSpawnError::Setup)?;
    command.arg0(label);
    command.die_with_parent();
    signals.before_launch();
    let start = Instant::now();
    let child = spawn::spawn_lock_command(console, command)?;
    let registration = lock.register_child(console, child.id());
    let run = supervise_child(
        console,
        child,
        label,
        start,
        ChildLimit::None,
        isolation,
        ChildOptions {
            cleanup_group_on_exit: true,
            stop_waits: true,
            ..ChildOptions::DEFAULT
        },
        |_| None,
    );
    drop(registration);
    Ok(run.ending)
}

fn passthrough(
    console: &ConsoleSession,
    program: &OsStr,
    lock: Option<&LockGuard>,
    isolation: ChildIsolation<'_>,
    spawn: impl FnOnce(Option<&dyn Fn(u32)>) -> Result<std::process::Child, DevError>,
) -> Result<PassthroughOutput, DevError> {
    // A stop that landed while the command was prepared launches nothing: the
    // supervisor would kill the child at its first poll, but not before it
    // had started doing whatever it does.
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    // The elapsed time is the child's, from its launch: preparation, the
    // `[cargo_env]` evaluation included, is not counted.
    let start = Instant::now();
    // A passthrough child (a `brokkr run` program) can be a real, long-running
    // workload with no sidecar window around it. Historically
    // this used a bare `cmd.status()`, which left brokkr with the default
    // SIGTERM disposition: a `brokkr kill` (SIGTERM to brokkr's PID only) then
    // terminated brokkr and orphaned the child, which kept running. Install a
    // `SigtermGuard` and spawn+poll instead so a `brokkr kill` (or terminal
    // ctrl-C) reaches the child or its group.
    let (child, registration) = spawn_tracked(console, lock, spawn)?;
    let run = supervise_child(
        console,
        child,
        &crate::output::program(program).to_string(),
        start,
        ChildLimit::None,
        isolation,
        ChildOptions {
            cleanup_group_on_exit: isolation.is_process_group(),
            ..ChildOptions::DEFAULT
        },
        |_| None,
    );
    drop(registration);
    match run.ending {
        ending @ Ending::Exited(_) => Ok(PassthroughOutput {
            ending,
            elapsed: run.elapsed,
        }),
        Ending::Interrupted => Err(DevError::Interrupted),
        ending => match program_verdict(
            &ending,
            Program::Executable(program.into()),
            &run.stderr,
            Exits::SUCCESS,
        ) {
            IterationVerdict::Failed(error) => Err(error),
            IterationVerdict::Interrupted => Err(DevError::Interrupted),
            IterationVerdict::Counted => Ok(PassthroughOutput {
                ending,
                elapsed: run.elapsed,
            }),
        },
    }
}

/// Register at the successful spawn notification, before launch diagnostics,
/// and hand the registration to the code supervising that child.
fn spawn_tracked<'a>(
    console: &ConsoleSession,
    hold: Option<&'a LockGuard>,
    spawn: impl FnOnce(Option<&dyn Fn(u32)>) -> Result<std::process::Child, DevError>,
) -> Result<(std::process::Child, Option<ChildRegistration<'a>>), DevError> {
    let Some(hold) = hold else {
        return Ok((spawn(None)?, None));
    };
    let registration = std::cell::Cell::new(None);
    let child = spawn(Some(&|pid| {
        registration.set(hold.register_child(console, pid));
    }))?;
    Ok((child, registration.into_inner()))
}

/// Capture a caller-configured plain command under the shared supervisor.
/// Keep the std::process return shape for byte-oriented probes and git readers.
/// Diagnostic callers that need a wall deadline use [`run_probe`].
pub(crate) fn command_output(
    console: &ConsoleSession,
    command: &mut std::process::Command,
) -> std::io::Result<std::process::Output> {
    command.stdin(std::process::Stdio::null());
    crate::process::spawn::capture_stdio(command);
    // These include per-request HTTP probes. The workload runner's 50ms
    // cadence would add that delay to every short request in a tiles sample.
    run_prepared_plain(
        console,
        command,
        ChildOptions {
            poll_interval: COMMAND_OUTPUT_POLL,
            ..ChildOptions::DEFAULT
        },
    )
}

/// A successful probe must exit zero and capture both streams through EOF
/// within its byte limits.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProbeFailure {
    Missing,
    FailedToStart,
    Exit(i32),
    Signal(i32),
    WaitFailed,
    IncompleteReap(u32),
    TimedOut,
    IncompleteCapture,
    Interrupted,
}

impl ProbeFailure {
    fn from_launch(error: DevError) -> Self {
        match error {
            DevError::Spawn { error, .. } if error.kind() == std::io::ErrorKind::NotFound => {
                Self::Missing
            }
            DevError::Interrupted => Self::Interrupted,
            _ => Self::FailedToStart,
        }
    }
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("not found"),
            Self::FailedToStart => f.write_str("failed to start"),
            Self::Exit(code) => write!(f, "failed (exit {code})"),
            Self::Signal(signal) => write!(f, "failed (signal {signal})"),
            Self::WaitFailed => f.write_str("failed waiting for process"),
            Self::IncompleteReap(pid) => write!(f, "could not reap PID {pid} after SIGKILL"),
            Self::TimedOut => f.write_str("timed out"),
            Self::IncompleteCapture => f.write_str("incomplete output"),
            Self::Interrupted => f.write_str("interrupted"),
        }
    }
}

/// Run a diagnostic in its own process group so a timeout can stop the
/// wrapper and its children. Reuse the shared supervisor with a short drain
/// grace for a pipe that stays open after the leader exits.
#[allow(
    clippy::too_many_arguments,
    reason = "Probes supply both a deadline and a capture budget."
)]
pub(crate) fn run_probe(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    profile: SpawnProfile,
    deadline: Duration,
    capture_cap: CaptureCap,
) -> Result<CapturedOutput, ProbeFailure> {
    let guard = crate::shutdown::SigtermGuard::install(console);
    let isolation = ChildIsolation::ProcessGroup(&guard);
    let start = Instant::now();
    let mut command = crate::process::spawn::ChildPolicy::from_cargo_profile(profile)
        .command(console, program, args, Some(cwd), env, isolation)
        .map_err(ProbeFailure::from_launch)?;
    command.stdin(std::process::Stdio::null());
    crate::process::spawn::capture_stdio(&mut command);
    let child =
        crate::process::spawn::spawn(console, command, None).map_err(ProbeFailure::from_launch)?;
    finish_probe(
        console,
        child,
        program,
        start,
        deadline,
        isolation,
        capture_cap,
    )
}

/// Run a diagnostic with the same environment as a prepared Cargo command.
pub(crate) fn run_probe_full_env(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &crate::process::spawn::FullEnv,
    deadline: Duration,
    capture_cap: CaptureCap,
) -> Result<CapturedOutput, ProbeFailure> {
    use crate::process::spawn::{self, ChildPolicy};

    let guard = crate::shutdown::SigtermGuard::install(console);
    let isolation = ChildIsolation::ProcessGroup(&guard);
    let start = Instant::now();
    let mut command = ChildPolicy::full_env(program, args, Some(cwd), env, isolation);
    command.inner.stdin(std::process::Stdio::null());
    spawn::capture_stdio(&mut command.inner);
    let child = spawn::spawn_full_env(console, command, None).map_err(ProbeFailure::from_launch)?;
    finish_probe(
        console,
        child,
        program,
        start,
        deadline,
        isolation,
        capture_cap,
    )
}

fn finish_probe(
    console: &ConsoleSession,
    child: std::process::Child,
    program: &str,
    start: Instant,
    deadline: Duration,
    isolation: ChildIsolation<'_>,
    capture_cap: CaptureCap,
) -> Result<CapturedOutput, ProbeFailure> {
    let run = supervise_child(
        console,
        child,
        program,
        start,
        ChildLimit::Wall(deadline),
        isolation,
        ChildOptions {
            capture_cap,
            drain_grace: PROBE_DRAIN_GRACE,
            ..ChildOptions::DEFAULT
        },
        |_| None,
    );
    check_probe_capture(
        &run.ending,
        run.output_cut || run.stdout_truncated || run.stderr_truncated,
    )?;
    Ok(CapturedOutput {
        ending: run.ending,
        stdout: run.stdout,
        stderr: run.stderr,
        elapsed: run.elapsed,
    })
}

fn check_probe_capture(ending: &Ending, incomplete: bool) -> Result<(), ProbeFailure> {
    match ending {
        Ending::Exited(0) if incomplete => Err(ProbeFailure::IncompleteCapture),
        Ending::Exited(0) => Ok(()),
        Ending::Exited(code) => Err(ProbeFailure::Exit(*code)),
        Ending::Signalled(signal) => Err(ProbeFailure::Signal(*signal)),
        Ending::Deadline(_) => Err(ProbeFailure::TimedOut),
        Ending::Interrupted => Err(ProbeFailure::Interrupted),
        Ending::WaitFailed(WaitFailure::IncompleteReap { pid, .. }) => {
            Err(ProbeFailure::IncompleteReap(*pid))
        }
        Ending::WaitFailed(_) | Ending::StopMarker(_) => Err(ProbeFailure::WaitFailed),
    }
}

/// Run the scope fixture's `git init` with its inherited streams.
#[cfg(test)]
pub(crate) fn command_status(
    console: &ConsoleSession,
    command: &mut std::process::Command,
) -> std::io::Result<ExitStatus> {
    run_prepared_plain(console, command, ChildOptions::DEFAULT).map(|output| output.status)
}

fn run_prepared_plain(
    console: &ConsoleSession,
    command: &mut std::process::Command,
    options: ChildOptions,
) -> std::io::Result<std::process::Output> {
    use std::os::unix::process::ExitStatusExt;
    let _guard = crate::shutdown::SigtermGuard::install(console);
    let start = Instant::now();
    let label = command.get_program().to_owned();
    crate::process::spawn::ChildPolicy::plain().apply_runtime_policy(console, command);
    // Move the configured command out: the spawn choke point owns it.
    let command = std::mem::replace(
        command,
        crate::process::spawn::ChildPolicy::plain_command(&label),
    );
    let child =
        crate::process::spawn::spawn(console, command, None).map_err(|error| match error {
            DevError::Spawn { error, .. } => error,
            // The launch gate refused it under a committed stop: the same kind
            // the supervisor reports for a child it ended on the stop.
            DevError::Interrupted => {
                std::io::Error::new(std::io::ErrorKind::Interrupted, "child interrupted")
            }
            error => std::io::Error::other(error.to_string()),
        })?;
    let label = crate::output::program(&label).to_string();
    let run = supervise_child(
        console,
        child,
        &label,
        start,
        ChildLimit::None,
        ChildIsolation::Inherit,
        options,
        |_| None,
    );
    let status = match run.ending {
        Ending::Exited(code) => ExitStatus::from_raw(code << 8),
        Ending::Signalled(signal) => ExitStatus::from_raw(signal),
        Ending::Interrupted => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "child interrupted",
            ));
        }
        Ending::WaitFailed(failure) => return Err(std::io::Error::other(failure)),
        ending => return Err(std::io::Error::other(format!("{label}: {ending:?}"))),
    };
    if run.output_cut || run.stdout_truncated || run.stderr_truncated {
        return Err(std::io::Error::other(format!(
            "{label}: captured output was incomplete"
        )));
    }
    Ok(std::process::Output {
        status,
        stdout: run.stdout,
        stderr: run.stderr,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::time::Duration;

    use super::*;

    fn cwd() -> &'static Path {
        Path::new(".")
    }

    #[test]
    fn native_spawn_and_wait_errors_keep_each_byte_until_display() {
        use std::os::unix::ffi::OsStrExt as _;

        let console = ConsoleSession::new();
        let program = OsStr::from_bytes(b"./missing\n\\\xfe\xff");
        let spawn = run_captured_in_group(
            &console,
            program,
            &[] as &[&str],
            cwd(),
            &[],
            Duration::from_secs(5),
        )
        .err()
        .unwrap();
        assert!(matches!(spawn, DevError::Spawn { .. }));
        let ending = Ending::WaitFailed(WaitFailure::Syscall {
            operation: "waitid",
            pid: 42,
            source: std::sync::Arc::new(std::io::Error::from_raw_os_error(libc::ECHILD)),
        });
        let IterationVerdict::Failed(wait) = program_verdict(
            &ending,
            Program::Executable(program.into()),
            b"",
            Exits::SUCCESS,
        ) else {
            panic!("expected a wait error");
        };
        for error in [spawn, wait] {
            let text = error.to_string();
            assert_eq!(text.lines().count(), 1);
            assert!(text.contains(r"missing\n\\\xfe\xff"), "{text}");
            let stored = crate::output::with_absolute_paths(|| error.to_string());
            let absolute = crate::output::with_absolute_paths(|| {
                crate::output::path(Path::new(program)).to_string()
            });
            assert!(Path::new(&absolute).is_absolute());
            assert!(stored.contains(&absolute));
        }
    }

    #[test]
    fn probe_launch_distinguishes_not_found_from_other_failures() {
        for (kind, failure) in [
            (std::io::ErrorKind::NotFound, ProbeFailure::Missing),
            (
                std::io::ErrorKind::PermissionDenied,
                ProbeFailure::FailedToStart,
            ),
        ] {
            let error = DevError::Spawn {
                program: "tool".into(),
                error: kind.into(),
            };
            assert_eq!(ProbeFailure::from_launch(error), failure);
        }
        assert_eq!(
            ProbeFailure::from_launch(DevError::Interrupted),
            ProbeFailure::Interrupted
        );
    }

    #[test]
    fn wait_verdict_preserves_the_operation_pid_and_os_error() {
        let ending = Ending::WaitFailed(WaitFailure::Syscall {
            operation: "waitid",
            pid: 42,
            source: std::sync::Arc::new(std::io::Error::from_raw_os_error(libc::ECHILD)),
        });

        assert!(matches!(
            verdict(&ending, "example", b"", Exits::SUCCESS),
            IterationVerdict::Failed(DevError::Wait {
                program,
                failure: WaitFailure::Syscall { operation: "waitid", pid: 42, source },
            }) if program.to_string() == "example" && source.raw_os_error() == Some(libc::ECHILD)
        ));
    }

    #[test]
    fn probe_distinguishes_exit_timeout_and_incomplete_capture() {
        assert_eq!(check_probe_capture(&Ending::Exited(0), false), Ok(()));
        assert_eq!(
            check_probe_capture(&Ending::Exited(0), true),
            Err(ProbeFailure::IncompleteCapture)
        );
        for (ending, failure) in [
            (Ending::Exited(7), ProbeFailure::Exit(7)),
            (
                Ending::Signalled(libc::SIGKILL),
                ProbeFailure::Signal(libc::SIGKILL),
            ),
            (
                Ending::Deadline(Duration::from_secs(3)),
                ProbeFailure::TimedOut,
            ),
            (Ending::Interrupted, ProbeFailure::Interrupted),
            (
                Ending::WaitFailed(WaitFailure::Recorded(String::new())),
                ProbeFailure::WaitFailed,
            ),
        ] {
            assert_eq!(check_probe_capture(&ending, true), Err(failure));
        }
    }

    #[test]
    fn probe_rejects_truncated_stdout_from_a_successful_child() {
        let console = &crate::output::ConsoleSession::new();
        let probe = run_probe(
            console,
            "/bin/echo",
            &["too long"],
            cwd(),
            &[],
            SpawnProfile::Plain,
            Duration::from_secs(5),
            CaptureCap {
                stdout: 3,
                stderr: 64,
            },
        );
        assert!(matches!(probe, Err(ProbeFailure::IncompleteCapture)));
    }

    #[test]
    fn a_full_environment_clears_inheritance_and_preserves_os_bytes() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::ffi::OsStrExt as _;

        let _serial = crate::test_scratch::process_global_lock();
        let env = crate::process::spawn::FullEnv::from([(
            "RECORDED".into(),
            std::ffi::OsStr::from_bytes(b"value\xff").to_owned(),
        )]);
        let isolation = ChildIsolation::Inherit;
        let command = crate::process::spawn::ChildPolicy::full_env(
            "/usr/bin/env",
            &["-0"],
            None,
            &env,
            isolation,
        );
        let captured =
            run_captured_full_env(console, command, None, isolation, ChildOptions::DEFAULT)
                .unwrap();
        assert!(captured.success());
        assert_eq!(captured.stdout, b"RECORDED=value\xff\0");
    }

    /// An unset name is removed from what the child inherits, unless the
    /// spawn sets it itself. `PATH` stands for any inherited variable: the
    /// test process always has it, and changing its own environment would
    /// race the other tests. The child is `env`, which prints exactly what it
    /// was given: a shell would make up a `PATH` of its own.
    #[test]
    fn spawn_captured_unsetting_removes_inherited_names_but_not_set_ones() {
        let console = &crate::output::ConsoleSession::new();
        assert!(std::env::var_os("PATH").is_some());
        let signal_guard = crate::shutdown::SigtermGuard::install(console);
        let run = |env: &[(&str, &str)]| -> Vec<String> {
            let child = spawn_captured_unsetting(
                console,
                "/usr/bin/env",
                &[],
                cwd(),
                env,
                &["PATH"],
                ChildIsolation::ProcessGroup(&signal_guard),
                SpawnProfile::Plain,
            )
            .unwrap();
            let out = child.wait_with_output().unwrap();
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .filter(|l| l.starts_with("PATH="))
                .map(str::to_owned)
                .collect()
        };
        assert!(
            run(&[]).is_empty(),
            "removed from the inherited environment"
        );
        assert_eq!(run(&[("PATH", "/x")]), ["PATH=/x"]);
    }

    /// A leader that dies of the forwarded SIGTERM does not end the stop:
    /// a group member that ignores SIGTERM is SIGKILLed before the leader is
    /// reaped, rather than left running.
    #[test]
    fn a_leader_exiting_in_the_grace_takes_its_group_with_it() {
        let console = &crate::output::ConsoleSession::new();
        let signal_guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&signal_guard);
        let mut child = spawn_captured_unsetting(
            console,
            "sh",
            &["-c", "(trap '' TERM; exec sleep 30) & wait"],
            cwd(),
            &[],
            &[],
            isolation,
            SpawnProfile::Plain,
        )
        .unwrap();
        let pgid = child.id();
        std::thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        let ending = terminate_and_wait(
            console,
            &mut child,
            (isolation, None),
            None,
            &ChildOptions {
                sigterm_grace: Duration::from_secs(20),
                ..ChildOptions::DEFAULT
            },
            Ending::Interrupted,
        );
        assert!(matches!(ending, Ending::Interrupted));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the leader's exit ends the grace"
        );
        let gone = Instant::now();
        while crate::process::signal_process_group(pgid, 0).unwrap_or(false) {
            assert!(
                gone.elapsed() < Duration::from_secs(5),
                "the member that ignored SIGTERM is still alive"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `sigterm_leader_only` (`kill_mode = "mixed"`): a leader that drains
    /// its child on SIGTERM lets it finish, where a group SIGTERM kills it
    /// mid-work; either way nothing of the group outlives the stop.
    #[test]
    fn a_leader_only_sigterm_lets_the_leader_drain_its_child() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("child", "leader_only_sigterm");
        for leader_only in [false, true] {
            // Handshakes, not timing: the leader marks itself ready once its
            // trap is in, and the child finishes only after the leader has
            // entered its drain, so a group SIGTERM always finds it working.
            let done = dir.join(format!("done-{leader_only}"));
            let ready = dir.join(format!("ready-{leader_only}"));
            let draining = dir.join(format!("draining-{leader_only}"));
            let script = format!(
                "(while [ ! -e '{draining}' ]; do sleep 0.02; done; echo done > '{done}') & \
                 c=$!; trap \"touch '{draining}'; wait $c; exit 0\" TERM; touch '{ready}'; \
                 while :; do sleep 0.05; done",
                draining = draining.display(),
                done = done.display(),
                ready = ready.display(),
            );
            let signal_guard = crate::shutdown::SigtermGuard::install(console);
            let isolation = ChildIsolation::ProcessGroup(&signal_guard);
            let mut child = spawn_captured_unsetting(
                console,
                "sh",
                &["-c", &script],
                cwd(),
                &[],
                &[],
                isolation,
                SpawnProfile::Plain,
            )
            .unwrap();
            let pgid = child.id();
            let started = Instant::now();
            while !ready.exists() {
                assert!(started.elapsed() < Duration::from_secs(10), "never ready");
                std::thread::sleep(Duration::from_millis(10));
            }
            terminate_and_wait(
                console,
                &mut child,
                (isolation, None),
                None,
                &ChildOptions {
                    sigterm_grace: Duration::from_secs(20),
                    sigterm_leader_only: leader_only,
                    ..ChildOptions::DEFAULT
                },
                Ending::Interrupted,
            );
            assert_eq!(done.exists(), leader_only, "leader_only = {leader_only}");
            let gone = Instant::now();
            while crate::process::signal_process_group(pgid, 0).unwrap_or(false) {
                assert!(
                    gone.elapsed() < Duration::from_secs(5),
                    "the group survived"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// A child that keeps printing outlives a wall time several idle windows
    /// long; one that goes quiet is killed one window after its last output.
    #[test]
    fn idle_deadline_resets_on_output_and_fires_on_silence() {
        let console = &crate::output::ConsoleSession::new();
        let idle = Duration::from_millis(600);
        let signal_guard = crate::shutdown::SigtermGuard::install(console);
        let chatty = run_captured_with_idle_deadline(
            console,
            "sh",
            &[
                "-c",
                "for i in 1 2 3 4 5 6 7 8; do echo $i; sleep 0.2; done",
            ],
            cwd(),
            &[],
            idle,
            ChildIsolation::ProcessGroup(&signal_guard),
            SpawnProfile::Plain,
        )
        .unwrap();
        assert!(
            !chatty.captured.ending.is_deadline(),
            "progress must keep resetting the clock"
        );
        assert!(matches!(chatty.captured.ending, Ending::Exited(0)));
        assert!(chatty.captured.elapsed > idle);

        let quiet = run_captured_with_idle_deadline(
            console,
            "sh",
            &["-c", "echo start; sleep 30"],
            cwd(),
            &[],
            idle,
            ChildIsolation::ProcessGroup(&signal_guard),
            SpawnProfile::Plain,
        )
        .unwrap();
        assert!(quiet.captured.ending.is_deadline());
        assert!(quiet.captured.elapsed < Duration::from_secs(10));
        assert_eq!(
            String::from_utf8_lossy(&quiet.captured.stdout).trim(),
            "start"
        );
    }

    #[test]
    fn deadline_lets_short_runs_finish_normally() {
        let console = &crate::output::ConsoleSession::new();
        let result = run_captured_with_env_and_deadline(
            console,
            "/bin/true",
            &[],
            cwd(),
            &[],
            Duration::from_secs(5),
            None,
            ChildIsolation::Inherit,
        )
        .unwrap();
        assert!(!result.captured.ending.is_deadline());
        assert!(matches!(result.captured.ending, Ending::Exited(0)));
    }

    #[test]
    fn reader_refusal_reaps_the_child_even_after_stdout_started() {
        let console = &crate::output::ConsoleSession::new();
        // Readers start stdout first: refuse the first, then the second.
        for started in [0, 1] {
            let child = spawn_captured_unsetting(
                console,
                "/bin/sleep",
                &["30"],
                cwd(),
                &[],
                &[],
                ChildIsolation::Inherit,
                SpawnProfile::Plain,
            )
            .expect("spawn sleep");
            let pid = child.id();
            crate::process::worker::REFUSE_AFTER.set(Some(started));
            let run = supervise_child(
                console,
                child,
                "sleep",
                Instant::now(),
                ChildLimit::None,
                ChildIsolation::Inherit,
                ChildOptions::DEFAULT,
                |_| panic!("observer ran after reader refusal"),
            );
            assert_eq!(crate::process::worker::REFUSE_AFTER.take(), None);
            assert!(matches!(
                run.ending,
                Ending::WaitFailed(WaitFailure::Syscall {
                    operation: "start pipe reader",
                    ..
                })
            ));
            assert_eq!(
                leader_exited(pid)
                    .expect_err("already reaped")
                    .raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    }

    #[test]
    fn exit_marker_keeps_the_time_before_the_observer() {
        let console = &crate::output::ConsoleSession::new();
        let mut command = crate::process::spawn::ChildPolicy::plain_command("/bin/sleep");
        command.arg("0.05");
        let child = crate::process::spawn::spawn(console, command, None).expect("spawn sleep");
        let start = Instant::now();
        let mut observed = None;
        let run = supervise_child(
            console,
            child,
            "sleep",
            start,
            ChildLimit::None,
            ChildIsolation::Inherit,
            ChildOptions::DEFAULT,
            |wake| {
                if wake == Wake::Exit {
                    observed = Some(start.elapsed());
                    std::thread::sleep(Duration::from_millis(20));
                    return Some("done".into());
                }
                None
            },
        );
        assert!(matches!(run.ending, Ending::StopMarker(_)));
        assert!(run.elapsed <= observed.expect("exit wake"));
    }

    #[test]
    fn the_wall_is_the_exit_not_the_tick_that_reaps_it() {
        let console = &crate::output::ConsoleSession::new();
        // A 60 s tick: on the old grid the wall would be 60 s; the pidfd
        // wakes the supervisor at the exit. The exit wake observes once,
        // marked as such, and nothing is observed after it.
        let mut command = crate::process::spawn::ChildPolicy::plain_command("/bin/sleep");
        command.arg("0.05");
        let child = crate::process::spawn::spawn(console, command, None).expect("spawn sleep");
        let start = Instant::now();
        let mut wakes = Vec::new();
        let run = supervise_child(
            console,
            child,
            "sleep",
            start,
            ChildLimit::None,
            ChildIsolation::Inherit,
            ChildOptions {
                poll_interval: Duration::from_secs(60),
                ..ChildOptions::DEFAULT
            },
            |wake| {
                wakes.push(wake);
                None
            },
        );
        assert!(matches!(run.ending, Ending::Exited(0)));
        assert!(
            run.elapsed >= Duration::from_millis(50),
            "{:?}",
            run.elapsed
        );
        assert!(run.elapsed < Duration::from_secs(10), "{:?}", run.elapsed);
        assert_eq!(wakes.last(), Some(&Wake::Exit));
        assert_eq!(wakes.iter().filter(|w| **w == Wake::Exit).count(), 1);
    }

    #[test]
    fn deadline_kills_runaway_child() {
        let console = &crate::output::ConsoleSession::new();
        // /bin/sleep 30 will outlive a 250 ms deadline by orders of
        // magnitude; brokkr should reap it quickly.
        let start = std::time::Instant::now();
        let result = run_captured_with_env_and_deadline(
            console,
            "/bin/sleep",
            &["30"],
            cwd(),
            &[],
            Duration::from_millis(250),
            None,
            ChildIsolation::Inherit,
        )
        .unwrap();
        let elapsed = start.elapsed();
        assert!(result.captured.ending.is_deadline());
        assert!(matches!(
            result.captured.ending,
            Ending::Deadline(limit) if limit == Duration::from_millis(250)
        ));
        // Should finish well inside one poll interval after the deadline,
        // plus a healthy slack budget for slow CI hardware.
        assert!(
            elapsed < Duration::from_secs(5),
            "deadline kill took too long: {elapsed:?}"
        );
    }

    /// A stop marker first recognised after the wall limit, with the child
    /// still running, does not discharge the limit: the child is overdue.
    #[test]
    fn a_marker_recognised_past_the_limit_leaves_a_live_child_overdue() {
        let console = &crate::output::ConsoleSession::new();
        let start = Instant::now();
        let child = spawn_captured(
            console,
            "/bin/sleep",
            &["30"],
            cwd(),
            &[],
            ChildIsolation::Inherit,
            SpawnProfile::Plain,
        )
        .unwrap();
        let limit = Duration::from_millis(200);
        let run = supervise_child(
            console,
            child,
            "sleep",
            start,
            ChildLimit::Wall(limit),
            ChildIsolation::Inherit,
            ChildOptions::DEFAULT,
            |_| {
                // Hold the tick past the limit, then hand over a marker, as
                // a late FIFO read would.
                std::thread::sleep(Duration::from_millis(300));
                Some("M".to_owned())
            },
        );
        assert!(matches!(run.ending, Ending::Deadline(actual) if actual == limit));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_read_error_keeps_the_prefix_and_marks_only_its_stream() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::fd::{AsRawFd, RawFd};
        use std::os::unix::net::UnixStream;

        struct FaultingReader(UnixStream, Option<&'static [u8]>);

        impl AsRawFd for FaultingReader {
            fn as_raw_fd(&self) -> RawFd {
                self.0.as_raw_fd()
            }
        }

        impl std::io::Read for FaultingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some(prefix) = self.1.take() else {
                    return Err(std::io::Error::other("injected read error"));
                };
                let dest = buf
                    .get_mut(..prefix.len())
                    .ok_or_else(|| std::io::Error::other("test buffer too small"))?;
                dest.copy_from_slice(prefix);
                Ok(prefix.len())
            }
        }

        // Closing the peer makes the descriptor poll-ready for both reads.
        let (faulty, peer) = UnixStream::pair().expect("socket pair");
        drop(peer);
        let drain = drain_stamped(
            "stderr",
            FaultingReader(faulty, Some(b"DONE\n")),
            Instant::now(),
            Default::default(),
            1024,
            None,
        )
        .expect("start reader");
        let drains = settle_drains(
            console,
            [None, Some(drain)],
            "reader test",
            Duration::from_secs(2),
        );
        let [stdout, stderr] = drains;
        assert_eq!(stdout.issue, None);
        assert_eq!(stderr.bytes, b"DONE\n");
        assert_eq!(stderr.issue, Some(DrainIssue::ReadFailed));
        assert!(!stderr.truncated);
    }

    #[test]
    fn deadline_captures_stdout_from_short_run() {
        let console = &crate::output::ConsoleSession::new();
        let result = run_captured_with_env_and_deadline(
            console,
            "/bin/echo",
            &["hello", "world"],
            cwd(),
            &[],
            Duration::from_secs(5),
            None,
            ChildIsolation::Inherit,
        )
        .unwrap();
        assert!(!result.captured.ending.is_deadline());
        assert_eq!(result.captured.stdout, b"hello world\n");
    }
}
