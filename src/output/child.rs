//! The captured and passthrough child runners, the one supervisor they share,
//! and its `Ending` verdict.
//!
//! `Exits` is the one statement of which exit codes complete a run. It is the
//! full accepted set, with 0 not implied, so an answer command expected to
//! answer no can fail on 0. The child belongs to an `OwnedChild`, which says
//! whether it runs, has exited or can be reaped, and does every wait and kill.
//! What this file owns is the policy: when to observe, when to stop, how long
//! a stop may take and which ending that makes. An exit found while the
//! ending is still open is observed once as `Wake::Exit` before anything is
//! decided about it, so a stop marker the observer finds there still wins.
//! A measured child's observer can also be woken by its input, between ticks
//! (`InputWake`), so what ends a measurement is not found on the tick grid.
//! Every spawn
//! names its `SpawnProfile`: the plain runners use
//! `Plain`, `run_cargo` and the profile-taking passthrough, idle and sidecar
//! spawns `Cargo { phase }`. `supervise_group_leader` is the supervisor
//! without capture, for a served process-group leader.
//!
//! Cargo build runners check disk capacity after preparing the environment.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
use std::path::Path;
use std::process::ExitStatus;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::boot_clock::BootInstant;
pub use crate::cargo_env::SpawnProfile;
use crate::error::{DevError, Program, WaitFailure};
use crate::lockfile::{ChildRegistration, LockGuard};
use crate::process::{
    child_wait,
    owned_child::{OwnedChild, Phase},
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
    /// The leader's own status when it was already seen to have exited as the
    /// supervisor took a stop marker. `ending` is the marker then, and the
    /// marker may have come from a descendant after that exit.
    pub own_exit: Option<ExitStatus>,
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
    let read = move || {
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
    };
    // Publish the result only after the reader, including its sink, has
    // dropped. A panic disconnects the channel. Neither case needs a second
    // wait for JoinHandle::is_finished to catch up with the notification.
    let (send, done) = mpsc::channel();
    drop(crate::process::worker::start(stream, move || {
        drop(send.send(read()));
    })?);
    Ok(Drain {
        buf,
        cancel: CancelOnDrop(cancel),
        truncated,
        done,
        result: None,
    })
}

/// Stops the reader when dropped, so a supervisor that unwinds leaves no
/// thread on a pipe a descendant still holds.
struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct Drain {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    cancel: CancelOnDrop,
    truncated: std::sync::Arc<std::sync::atomic::AtomicBool>,
    done: mpsc::Receiver<std::io::Result<Option<DrainIssue>>>,
    result: Option<std::io::Result<Option<DrainIssue>>>,
}

impl Drain {
    fn wait(&mut self, budget: Duration) -> bool {
        if self.result.is_none() {
            self.result = match self.done.recv_timeout(budget) {
                Ok(result) => Some(result),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Some(Ok(Some(DrainIssue::ReaderPanicked)))
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return false,
            };
        }
        true
    }
}

fn wait_drains(drains: &mut [Option<Drain>], budget: Duration) -> bool {
    // Both streams share one budget even if a descendant holds both open.
    let start = Instant::now();
    drains
        .iter_mut()
        .flatten()
        .all(|drain| drain.wait(budget.saturating_sub(start.elapsed())))
}

#[derive(Default)]
struct DrainOutput {
    bytes: Vec<u8>,
    truncated: bool,
    issue: Option<DrainIssue>,
}

fn settle_drains(
    console: &ConsoleSession,
    mut drains: [Option<Drain>; 2],
    label: &str,
    drain_grace: Duration,
) -> [DrainOutput; 2] {
    let _timer = crate::recording::span("output");
    if !wait_drains(&mut drains, drain_grace) {
        for drain in drains.iter().flatten() {
            drain.cancel.0.store(true, Ordering::Release);
        }
        wait_drains(&mut drains, pipe_capture::STOP_GRACE);
    }
    let outputs = drains.map(|drain| {
        let Some(mut drain) = drain else {
            return DrainOutput::default();
        };
        // The other stream may have consumed the entire cancellation grace.
        drain.wait(Duration::ZERO);
        let issue = match drain.result {
            Some(Ok(issue)) => issue,
            Some(Err(error)) => {
                console.detail(&format!("{label}: pipe capture failed: {error}"));
                Some(DrainIssue::ReadFailed)
            }
            None => Some(DrainIssue::GraceExpired),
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

/// Supervise a spawned child. The observer runs after each look at the child
/// (see [`Wake`]) and may request an intentional stop-marker ending. All other
/// endings, kills, waiting, and pipe draining stay here.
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
    child: &mut OwnedChild,
    start: Instant,
    options: ChildOptions,
    last_output_ms: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    stdout_sink: Option<StdoutSink>,
    drains: &mut [Option<Drain>; 2],
) -> std::io::Result<()> {
    // Publish each drain before attempting the next spawn.
    let (stdout, stderr) = child.take_pipes();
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

/// Why the supervisor is observing. An observer that measures the child is
/// done after `Exit`; one that watches for an outside request (a stack's
/// cancel) answers on every wake until supervision ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Wake {
    /// The child was running when the supervisor looked.
    Tick,
    /// The child has exited. Given at most once, before the supervisor
    /// settles on how it ended. A child already being ended, by a marker or a
    /// stop, exits without it.
    Exit,
    /// The exit was observed, but the kernel holds the status back, as it
    /// does while a tracer has it.
    Withheld,
    /// Between ticks, because the watched input has something to read or the
    /// last look left some of it unread. Only [`supervise_measured`] gives
    /// it, and only with an [`InputWake`].
    Input,
    /// The child is being stopped and winds down. Its input is read so that
    /// it can't block on a full pipe, and the answer can't stop it again.
    /// Given only as [`Wake::Input`] is.
    Grace,
}

/// What an observer of a measured child answers a [`Wake`] with.
pub(crate) enum Observed {
    Nothing,
    /// Input is left that no further wake announces. Look again at once,
    /// after the checks every round makes.
    More,
    /// End the child at this marker.
    Stop(String),
    /// What the measurement ends on can't be read any more.
    Failed(std::io::Error),
}

/// Wakes a supervisor when a measured child's input can be read, or when the
/// child exits, without waiting for its next tick.
///
/// Both are edge-triggered. A FIFO whose writers have all closed stays
/// readable for good, and would otherwise wake its reader without end. So a
/// reader that leaves input unread, or holds some in a buffer of its own,
/// has to say so ([`Observed::More`]).
pub(crate) struct InputWake {
    epoll: OwnedFd,
    /// The child's pidfd. Closing it would end its registration.
    _exit: Option<OwnedFd>,
    exited: bool,
}

impl InputWake {
    const INPUT: u64 = 0;
    const EXIT: u64 = 1;

    /// Watch `input`, which must stay open. Made before the spawn, so that a
    /// refusal costs no child.
    pub(crate) fn watch(input: BorrowedFd<'_>) -> std::io::Result<Self> {
        // SAFETY: a plain syscall with no pointer arguments.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let wake = Self {
            // SAFETY: a successful epoll_create1 returns a fresh fd we own.
            epoll: unsafe { OwnedFd::from_raw_fd(fd) },
            _exit: None,
            exited: false,
        };
        wake.register(input.as_raw_fd(), Self::INPUT)?;
        Ok(wake)
    }

    /// Watch for the child's exit too. Without a pidfd the exit is found on
    /// a tick, as it is by a supervisor with no input to watch.
    fn watch_exit(&mut self, console: &ConsoleSession, owned: &OwnedChild, label: &str) {
        let watched = crate::process::pidfd::open_own(owned.id()).and_then(|exit| {
            self.register(exit.as_raw_fd(), Self::EXIT)?;
            Ok(exit)
        });
        match watched {
            Ok(exit) => self._exit = Some(exit),
            Err(error) => console.detail(&format!(
                "{label}: cannot wake at the exit of PID {}: {error}",
                owned.id()
            )),
        }
    }

    fn register(&self, fd: RawFd, token: u64) -> std::io::Result<()> {
        let mut event = libc::epoll_event {
            events: (libc::EPOLLIN | libc::EPOLLET).cast_unsigned(),
            u64: token,
        };
        // SAFETY: `event` is valid for the call, which copies it.
        let ret = unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                fd,
                &raw mut event,
            )
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Wait up to `wait` for input or the exit, which `owned` then observes.
    /// `false` when a signal cut the wait short. Once the exit was seen this
    /// is the owner's own wait. The timeout is `ppoll`'s, at full precision:
    /// `epoll_wait` rounds it to milliseconds.
    fn wait(&mut self, owned: &mut OwnedChild, wait: Duration) -> std::io::Result<bool> {
        if self.exited {
            return Ok(owned.wait(wait));
        }
        let mut ready = libc::pollfd {
            fd: self.epoll.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = libc::timespec {
            tv_sec: libc::time_t::try_from(wait.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(wait.subsec_nanos().cast_signed()),
        };
        // SAFETY: one valid pollfd and a valid timespec; no signal mask change.
        let polled =
            unsafe { libc::ppoll(&raw mut ready, 1, &raw const timeout, std::ptr::null()) };
        let failed = || {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            }
        };
        if polled < 0 {
            return failed();
        }
        if polled == 0 {
            return Ok(true);
        }
        if ready.revents & libc::POLLIN == 0 {
            return Err(std::io::Error::other(format!(
                "epoll poll returned events {:#x} without POLLIN",
                ready.revents
            )));
        }
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 2];
        // SAFETY: `events` holds the two entries the call may write. It takes
        // what is ready and never sleeps.
        let taken = unsafe { libc::epoll_wait(self.epoll.as_raw_fd(), events.as_mut_ptr(), 2, 0) };
        let Ok(taken) = usize::try_from(taken) else {
            return failed();
        };
        let exited = events.iter().take(taken).any(|event| {
            // The event is packed on some targets: copy, never borrow.
            let token = event.u64;
            token == Self::EXIT
        });
        if exited {
            self.exited = true;
            owned.wait(Duration::ZERO);
        }
        Ok(true)
    }
}

/// What a stop reads and obeys while the child winds down.
struct WindDown<'a> {
    options: &'a ChildOptions,
    /// `None` for a caller with nothing to read, which only waits.
    input: Option<&'a mut InputWake>,
    observe: &'a mut dyn FnMut(Wake) -> Observed,
}

impl WindDown<'_> {
    /// Read what the child has written, if anything here reads it, and
    /// answer whether more is left.
    fn read(&mut self) -> bool {
        self.input.is_some() && matches!((self.observe)(Wake::Grace), Observed::More)
    }

    /// Wait for the next thing to read, the exit, or a poll interval, and
    /// never longer than `left`. The measurement is over, so a failed wait
    /// only falls back to a timed one.
    fn wait(&mut self, owned: &mut OwnedChild, left: Duration) {
        let wait = self.options.poll_interval.min(left);
        let woken = self
            .input
            .as_mut()
            .is_some_and(|input| input.wait(owned, wait).is_ok());
        if !woken {
            owned.wait(wait);
        }
    }
}

/// The first tick after `now` on the grid `tick` is on. Ticks a long round
/// ran across are dropped, never made up for in a burst.
fn next_tick_after(tick: Instant, interval: Duration, now: Instant) -> Instant {
    let interval = interval.as_nanos().max(1);
    let into = now.saturating_duration_since(tick).as_nanos() % interval;
    now + Duration::from_nanos(u64::try_from(interval - into).unwrap_or(u64::MAX))
}

/// Supervise a measured child, as [`supervise_child`] does. With `input` the
/// observer is also woken as soon as there is something to read
/// ([`Wake::Input`]) and while the child winds down ([`Wake::Grace`]). Input
/// that can't be waited for ends the child as [`Ending::WaitFailed`]: ticks
/// alone would find its marker late and pass the wall off as exact.
#[allow(clippy::too_many_arguments)] // the supervisor's whole contract, one call
pub(crate) fn supervise_measured(
    console: &ConsoleSession,
    child: std::process::Child,
    label: &str,
    start: Instant,
    limit: ChildLimit,
    isolation: ChildIsolation<'_>,
    options: ChildOptions,
    input: Option<InputWake>,
    observe: impl FnMut(Wake) -> Observed,
) -> SupervisedChild {
    supervise(
        console, child, label, start, limit, isolation, options, input, observe, None,
    )
}

#[allow(clippy::too_many_arguments)] // the supervisor's whole contract, one call
pub(crate) fn supervise_child_with_stdout(
    console: &ConsoleSession,
    child: std::process::Child,
    label: &str,
    start: Instant,
    limit: ChildLimit,
    isolation: ChildIsolation<'_>,
    options: ChildOptions,
    mut observe: impl FnMut(Wake) -> Option<String>,
    stdout_sink: Option<StdoutSink>,
) -> SupervisedChild {
    supervise(
        console,
        child,
        label,
        start,
        limit,
        isolation,
        options,
        None,
        |wake| observe(wake).map_or(Observed::Nothing, Observed::Stop),
        stdout_sink,
    )
}

#[allow(clippy::too_many_arguments)] // the supervisor's whole contract, one call
#[allow(clippy::too_many_lines)] // one tick loop; its endings share the loop's locals
#[allow(clippy::cognitive_complexity)] // the same loop
fn supervise(
    console: &ConsoleSession,
    child: std::process::Child,
    label: &str,
    start: Instant,
    limit: ChildLimit,
    isolation: ChildIsolation<'_>,
    options: ChildOptions,
    mut input: Option<InputWake>,
    mut observe: impl FnMut(Wake) -> Observed,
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

    // Dropped after the drains, so an unwind cancels the readers first.
    let mut owned = OwnedChild::adopt(console, child, label, isolation, start);
    let mut drains = [None, None];
    let setup = start_drains(
        &mut owned,
        start,
        options,
        &last_output_ms,
        stdout_sink,
        &mut drains,
    );
    if let Some(input) = &mut input {
        input.watch_exit(console, &owned, label);
    }

    let mut own_exit = None;
    let mut exit_observed = false;
    let mut stop_forwarded = false;
    let mut next_tick = Instant::now();
    // A look taken at the end of a round, so its answer is not lost.
    let mut seen = None;
    let ending = loop {
        if let Err(error) = setup {
            break Some(kill_for("start pipe reader", &mut owned, error));
        }
        let phase = match seen.take().map_or_else(|| owned.poll(), Ok) {
            Ok(phase) => phase,
            Err(failure) => break Some(Ending::WaitFailed(failure)),
        };
        // Once the exit is seen, however it was, only the owner waits. The
        // input is no longer read between ticks, so it must not wake.
        if phase != Phase::Running
            && let Some(input) = &mut input
        {
            input.exited = true;
        }
        // Decided before the observer runs: a round that began between ticks
        // and ran past one leaves that tick due.
        let between_ticks = input.is_some() && Instant::now() < next_tick;
        let wake = match phase {
            Phase::Running if between_ticks => Wake::Input,
            Phase::Running => Wake::Tick,
            Phase::Exited | Phase::Ended if exit_observed => Wake::Withheld,
            Phase::Exited | Phase::Ended => Wake::Exit,
        };
        exit_observed |= wake == Wake::Exit;
        let more = match observe(wake) {
            Observed::Nothing => false,
            Observed::More => true,
            Observed::Stop(marker) => {
                let wall = wall_deadline.zip(match limit {
                    ChildLimit::Wall(duration) => Some(duration),
                    ChildLimit::None | ChildLimit::Idle(_) => None,
                });
                let late = expired();
                let winding = WindDown {
                    options: &options,
                    input: input.as_mut(),
                    observe: &mut observe,
                };
                let (ending, exit) =
                    stop_at_marker(console, &mut owned, phase, winding, wall, late, marker);
                own_exit = exit;
                break Some(ending);
            }
            Observed::Failed(error) => {
                break Some(kill_for("read child input", &mut owned, error));
            }
        };

        if crate::shutdown::should_unwind() {
            if !options.stop_waits {
                let winding = WindDown {
                    options: &options,
                    input: input.as_mut(),
                    observe: &mut observe,
                };
                break Some(terminate_and_wait(
                    console,
                    &mut owned,
                    phase,
                    wall_deadline,
                    winding,
                    Ending::Interrupted,
                ));
            }
            if !stop_forwarded && phase != Phase::Ended {
                stop_forwarded = true;
                forward_stop(console, &owned, label);
            }
        }

        // The exit was observed and nothing claimed it: from here on the
        // status may be taken.
        let phase = if phase == Phase::Exited {
            match owned.poll() {
                Ok(phase) => phase,
                Err(failure) => break Some(Ending::WaitFailed(failure)),
            }
        } else {
            phase
        };
        // The limit is a kill ceiling, and a child found exited after it
        // (brokkr descheduled across it) may well have exited before it,
        // which no later reading can rule out. So its own ending stands.
        let overdue = expired();
        match (phase, overdue) {
            // With `cleanup_group_on_exit` the leader stays unreaped through
            // drain settling.
            (Phase::Ended, _) if options.cleanup_group_on_exit => break None,
            (Phase::Ended, _) => break Some(own_ending(owned.reap())),
            // The limit bounds the wait for a status held back, not the
            // ending.
            (Phase::Exited, Some(_)) => break Some(own_ending(owned.kill_and_reap())),
            (Phase::Running, Some(duration)) => match owned.poll() {
                Ok(Phase::Running) => {
                    break Some(ending_after(
                        owned.kill_and_reap(),
                        Ending::Deadline(duration),
                    ));
                }
                // Exited since the last look: it gets its exit observation.
                Ok(phase) => {
                    seen = Some(phase);
                    continue;
                }
                Err(failure) => break Some(Ending::WaitFailed(failure)),
            },
            (Phase::Running | Phase::Exited, None) => {}
        }

        let now = Instant::now();
        if !between_ticks && now >= next_tick {
            next_tick = next_tick_after(next_tick, options.poll_interval, now);
        }
        if more {
            continue;
        }
        let wake_at = limit_deadline().map_or(next_tick, |limit| next_tick.min(limit));
        // A signal cuts the wait short, but the tick keeps its cadence.
        let waited = loop {
            let left = wake_at.saturating_duration_since(Instant::now());
            let whole = match &mut input {
                Some(input) => input.wait(&mut owned, left),
                None => Ok(owned.wait(left)),
            };
            match whole {
                Ok(false) => {}
                Ok(true) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        if let Err(error) = waited {
            break Some(kill_for("wait for child input", &mut owned, error));
        }
    };

    let drain_grace = if matches!(ending, Some(Ending::WaitFailed(_))) {
        Duration::ZERO
    } else {
        options.drain_grace
    };
    let [stdout, stderr] = settle_drains(console, drains, label, drain_grace);
    // Preserve the evaluator's drain grace and incomplete-output verdict.
    // Killing pipe holders first could make an incomplete value look valid.
    let ending = ending.unwrap_or_else(|| own_ending(owned.kill_and_reap()));
    // The first observation of the exit fixed both clocks, whatever the
    // observer, a grace or the drains took after it.
    let end = owned.take_end();
    SupervisedChild {
        ending,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
        elapsed: end.elapsed,
        ended_boot: end.boot,
        own_exit,
        output_cut: stdout.issue.is_some() || stderr.issue.is_some(),
        stdout_drain_issue: stdout.issue,
        stderr_drain_issue: stderr.issue,
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
    }
}

/// The child's own ending, from the status its owner took.
fn own_ending(status: Result<ExitStatus, WaitFailure>) -> Ending {
    match status {
        Ok(status) => Ending::from_exit_status(&status),
        Err(failure) => Ending::WaitFailed(failure),
    }
}

/// Kill a child whose supervision can't go on. The failed operation is the
/// ending, unless the child could not be reaped either.
fn kill_for(operation: &'static str, owned: &mut OwnedChild, error: std::io::Error) -> Ending {
    let failure = child_wait::wait_error(operation, owned.id(), error);
    Ending::WaitFailed(owned.kill_and_reap().err().unwrap_or(failure))
}

/// The ending the supervisor chose, unless the child could not be reaped.
fn ending_after(status: Result<ExitStatus, WaitFailure>, chosen: Ending) -> Ending {
    status.map_or_else(Ending::WaitFailed, |_| chosen)
}

/// Evaluate cargo_env once so the store and the child see identical inputs.
pub(crate) fn prepare_front_end(
    console: &ConsoleSession,
    call: &crate::front::Call<'_>,
) -> Result<Option<crate::process::spawn::PreparedCommand>, DevError> {
    if call.prepared.is_some() {
        return Ok(None);
    }
    let isolation = call.idle.map_or(ChildIsolation::Inherit, |(_, guard)| {
        ChildIsolation::ProcessGroup(guard)
    });
    crate::process::spawn::ChildPolicy::cargo(call.phase)
        .command_unsetting(
            console,
            "cargo",
            call.args,
            Some(call.cwd),
            call.env,
            call.unset,
            isolation,
        )
        .map(Some)
}

/// Start brokkr's cargo front end on `request`, which is `call` in its own
/// terms. `[cargo_env]` uses the call's cargo arguments. Only compilation
/// has a destination to check.
pub(crate) fn run_front_end(
    console: &ConsoleSession,
    program: &Path,
    request: &Path,
    call: &crate::front::Call<'_>,
    prepared: Option<crate::process::spawn::PreparedCommand>,
    destination: Option<(&Path, &Path)>,
) -> Result<CapturedOutput, DevError> {
    use crate::process::spawn::{self, ChildPolicy};

    if let Some(env) = call.prepared {
        if let Some((store, dir)) = destination {
            crate::disk_gate::check_front_end(console, call.cwd, env, store, dir, request)?;
        }
        let request = crate::utf8_path::path_str(request)?;
        let isolation = ChildIsolation::Inherit;
        let command = ChildPolicy::full_env(program, &[request], Some(call.cwd), env, isolation);
        let start = Instant::now();
        let output =
            run_captured_full_env(console, command, call.hold, isolation, ChildOptions::CARGO)?;
        record_front_end(start, destination.is_some());
        return Ok(output);
    }
    // Its own group, so that a limit reaches the compilers too.
    let (isolation, limit) = match &call.idle {
        Some((idle, signals)) => (
            ChildIsolation::ProcessGroup(signals),
            ChildLimit::Idle(*idle),
        ),
        None => (ChildIsolation::Inherit, ChildLimit::Wall(NO_WALL_DEADLINE)),
    };
    let prepared =
        prepared.ok_or_else(|| DevError::Internal("missing cargo environment".into()))?;
    if let Some((store, dir)) = destination {
        let env = spawn::FullEnv::from_snapshot_command(&prepared);
        crate::disk_gate::check_front_end(console, call.cwd, &env, store, dir, request)?;
    }
    let mut command = prepared.redirected(program, request, isolation);
    let start = Instant::now();
    spawn::capture_stdio(&mut command);
    let (child, registration) = spawn_tracked(console, call.hold, |notify| {
        spawn::spawn(console, command, notify)
    })?;
    let captured = collect_captured(
        console,
        child,
        program.as_os_str(),
        start,
        limit,
        isolation,
        ChildOptions::CARGO,
        false,
    );
    drop(registration);
    let captured = captured?;
    record_front_end(start, destination.is_some());
    if captured.killed_on_deadline() {
        return Ok(captured.captured);
    }
    captured_without_incomplete_output(program.as_os_str(), captured, ChildOptions::CARGO)
}

fn record_front_end(start: Instant, build: bool) {
    let kind = if build { "cargo" } else { "planning" };
    crate::recording::interval(kind, start, start.elapsed(), || serde_json::Value::Null);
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

/// End the child at a marker. `phase` is what the supervisor saw before it
/// asked the observer, and `late` whether the limit had passed when it
/// answered.
///
/// A queued marker keeps its ending after the deadline only if the leader
/// has already exited. Otherwise the wall limit cuts the marker's SIGTERM
/// grace short and a still-running leader is overdue. The second value is the
/// status of a leader that had already exited.
fn stop_at_marker(
    console: &ConsoleSession,
    owned: &mut OwnedChild,
    phase: Phase,
    winding: WindDown<'_>,
    wall: Option<(Instant, Duration)>,
    late: Option<Duration>,
    marker: String,
) -> (Ending, Option<ExitStatus>) {
    let phase = match look_again(owned, phase) {
        Ok(phase) => phase,
        Err(failure) => return (Ending::WaitFailed(failure), None),
    };
    if phase != Phase::Running {
        return match owned.kill_and_reap() {
            Ok(status) => (Ending::StopMarker(marker), Some(status)),
            Err(failure) => (Ending::WaitFailed(failure), None),
        };
    }
    let ending = match (late, winding.options.stop_grace) {
        (Some(duration), _) => Ending::Deadline(duration),
        (None, None) => Ending::StopMarker(marker),
        (None, Some(grace)) => {
            let ceiling = wall.map(|(deadline, _)| deadline);
            let ended = forward_sigterm(console, owned, false, grace, ceiling, winding);
            match (ended, wall) {
                (Grace::WaitFailed(failure), _) => return (Ending::WaitFailed(failure), None),
                (Grace::Ceiling, Some((_, duration))) => Ending::Deadline(duration),
                _ => Ending::StopMarker(marker),
            }
        }
    };
    (ending_after(owned.kill_and_reap(), ending), None)
}

/// Look at a child last seen running once more before signalling it. An exit
/// already seen is not looked at again: that can take the status, and with it
/// the group's number.
fn look_again(owned: &mut OwnedChild, phase: Phase) -> Result<Phase, WaitFailure> {
    match phase {
        Phase::Running => owned.poll(),
        Phase::Exited | Phase::Ended => Ok(phase),
    }
}

/// Terminate the child, wait for it, and report `ending` unless the wait
/// itself failed. A child that has exited gets no grace.
fn terminate_and_wait(
    console: &ConsoleSession,
    owned: &mut OwnedChild,
    phase: Phase,
    ceiling: Option<Instant>,
    winding: WindDown<'_>,
    ending: Ending,
) -> Ending {
    let phase = match look_again(owned, phase) {
        Ok(phase) => phase,
        Err(failure) => return Ending::WaitFailed(failure),
    };
    if phase == Phase::Running
        && let Grace::WaitFailed(failure) = forward_sigterm(
            console,
            owned,
            winding.options.sigterm_leader_only,
            winding.options.sigterm_grace,
            ceiling,
            winding,
        )
    {
        return Ending::WaitFailed(failure);
    }
    ending_after(owned.kill_and_reap(), ending)
}

/// Forward SIGTERM and wait within its allowance. The exit is observed
/// without reaping where the host allows it, so the group can still be
/// signalled afterwards. A wall deadline shortens the allowance.
/// `leader_only` sends it to the leader alone even when it leads a group; the
/// caller's SIGKILL after still takes the group.
///
/// Watched input is read throughout. A child that writes more than a pipe
/// holds while it unwinds would otherwise block and lose its whole grace.
/// One that never stops writing still ends when the allowance does.
fn forward_sigterm(
    console: &ConsoleSession,
    owned: &mut OwnedChild,
    leader_only: bool,
    grace: Duration,
    ceiling: Option<Instant>,
    mut winding: WindDown<'_>,
) -> Grace {
    let term_at = Instant::now();
    owned.handle().send(console, libc::SIGTERM, leader_only);
    let room = ceiling.map_or(Duration::MAX, |deadline| {
        deadline.saturating_duration_since(term_at)
    });
    loop {
        match owned.poll() {
            Ok(Phase::Running) => {}
            Ok(Phase::Exited | Phase::Ended) => return Grace::Exited,
            Err(failure) => return Grace::WaitFailed(failure),
        }
        // Straight after the look at the child, never after a read, so that a
        // child that exited while its input was read is not called overdue.
        let left = || grace.min(room).saturating_sub(term_at.elapsed());
        if left().is_zero() {
            return if room <= grace {
                Grace::Ceiling
            } else {
                Grace::Elapsed
            };
        }
        if !winding.read() {
            winding.wait(owned, left());
        }
    }
}

/// Pass a stop on to a child that decides for itself when to end. SIGCONT
/// follows, since a group stopped by a terminal read would never act on the
/// SIGTERM.
fn forward_stop(console: &ConsoleSession, owned: &OwnedChild, label: &str) {
    for signal in [libc::SIGTERM, libc::SIGCONT] {
        owned.handle().send(console, signal, false);
    }
    console.lock_msg(&format!(
        "stop requested: sent SIGTERM to {label} and waiting for it to exit"
    ));
}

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
    WaitFailed(WaitFailure),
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
    use crate::process::owned_child::fault;

    fn cwd() -> &'static Path {
        Path::new(".")
    }

    /// A shell with piped streams, and an owner's view of when it exited that
    /// does not go through the supervisor.
    fn shell(isolation: ChildIsolation<'_>, script: &str) -> std::process::Child {
        spawn_captured(
            &ConsoleSession::new(),
            "sh",
            &["-c", script],
            cwd(),
            &[],
            isolation,
            SpawnProfile::Plain,
        )
        .expect("spawn sh")
    }

    fn await_zombie(pid: u32) {
        let started = Instant::now();
        while !child_wait::leader_exited(pid).expect("probe") {
            assert!(started.elapsed() < Duration::from_secs(10), "never exited");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The observer's tick finds nothing, then the child writes its marker
    /// and exits before the supervisor looks again. Every way the host can
    /// report that exit gives it one observation before the reap.
    #[test]
    fn a_child_that_exits_after_the_tick_is_observed_before_the_reap() {
        let console = &ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("child", "exit_after_tick");
        for (index, (no_probe, no_pidfd, overdue)) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, false),
            // The limit passes in the same tick: the exit still counts.
            (false, false, true),
            (true, false, true),
        ]
        .into_iter()
        .enumerate()
        {
            fault::NO_PROBE.set(no_probe);
            fault::NO_PIDFD.set(no_pidfd);
            let _reset = fault::Reset;
            let go = dir.join(format!("go-{index}"));
            let marker = dir.join(format!("marker-{index}"));
            let child = shell(
                ChildIsolation::Inherit,
                &format!(
                    "while [ ! -e '{}' ]; do sleep 0.01; done; echo M > '{}'; exit 7",
                    go.display(),
                    marker.display()
                ),
            );
            let pid = child.id();
            let wall = Duration::from_millis(1);
            let limit = if overdue {
                ChildLimit::Wall(wall)
            } else {
                ChildLimit::None
            };
            let start = Instant::now();
            // With neither probe nor pidfd, only taking the status shows the
            // exit.
            let unreaped = !(no_probe && no_pidfd);
            let mut wakes = Vec::new();
            let run = supervise_child(
                console,
                child,
                "sh",
                start,
                limit,
                ChildIsolation::Inherit,
                ChildOptions::DEFAULT,
                |wake| {
                    wakes.push(wake);
                    if wake == Wake::Tick {
                        assert!(!marker.exists());
                        std::fs::write(&go, "").expect("release the child");
                        await_zombie(pid);
                        while start.elapsed() <= wall {
                            std::thread::yield_now();
                        }
                        return None;
                    }
                    assert_eq!(child_wait::leader_exited(pid).is_ok(), unreaped);
                    marker.exists().then(|| "M".to_owned())
                },
            );
            let case = format!("case {index}: {wakes:?}");
            assert_eq!(wakes, [Wake::Tick, Wake::Exit], "{case}");
            assert!(
                matches!(&run.ending, Ending::StopMarker(m) if m == "M"),
                "{case}"
            );
            assert_eq!(run.own_exit.and_then(|s| s.code()), Some(7), "{case}");
        }
    }

    /// A marker read while the child ran was written before any exit, so
    /// there is no earlier exit to report.
    #[test]
    fn a_running_child_stopped_at_a_marker_has_no_exit_of_its_own() {
        let console = &ConsoleSession::new();
        let run = supervise_child(
            console,
            shell(ChildIsolation::Inherit, "exec sleep 30"),
            "sh",
            Instant::now(),
            ChildLimit::None,
            ChildIsolation::Inherit,
            ChildOptions::DEFAULT,
            |_| Some("M".into()),
        );
        assert!(matches!(run.ending, Ending::StopMarker(_)));
        assert!(run.own_exit.is_none());
    }

    /// The host refuses the exit-only wait: a marker found at the exit still
    /// kills the group by number, before the status is taken.
    #[test]
    fn a_marker_at_the_exit_kills_the_group_before_the_reap() {
        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        fault::NO_PROBE.set(true);
        // Only the number can reach the group, so only before the reap.
        fault::NO_GROUP_PIDFD.set(true);
        let _reset = fault::Reset;
        let child = shell(isolation, "sleep 30 >/dev/null 2>&1 & exit 0");
        let pgid = child.id();
        let run = supervise_child(
            console,
            child,
            "sh",
            Instant::now(),
            ChildLimit::None,
            isolation,
            ChildOptions::DEFAULT,
            |wake| (wake == Wake::Exit).then(|| "M".to_owned()),
        );
        assert!(matches!(run.ending, Ending::StopMarker(_)));
        let started = Instant::now();
        while crate::process::signal_process_group(pgid, 0).unwrap_or(false) {
            assert!(started.elapsed() < Duration::from_secs(5), "group survived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A tracer can hold the status back after the exit. The measurement ends
    /// at the exit, and an outside request is still answered.
    #[test]
    fn a_withheld_status_ends_the_measurement_but_not_the_watch() {
        let console = &ConsoleSession::new();
        fault::WITHHOLD.set(true);
        let _reset = fault::Reset;
        let mut wakes = Vec::new();
        let run = supervise_child(
            console,
            shell(ChildIsolation::Inherit, "exit 0"),
            "sh",
            Instant::now(),
            ChildLimit::None,
            ChildIsolation::Inherit,
            ChildOptions {
                poll_interval: Duration::from_millis(5),
                ..ChildOptions::DEFAULT
            },
            |wake| {
                wakes.push(wake);
                assert!(wakes.len() < 2000, "the exit was never seen");
                let withheld = wakes.iter().filter(|w| **w == Wake::Withheld).count();
                if withheld < 3 {
                    return None;
                }
                fault::WITHHOLD.set(false);
                Some("cancelled".into())
            },
        );
        assert!(matches!(run.ending, Ending::StopMarker(_)));
        let exit = wakes.iter().position(|w| *w == Wake::Exit).expect("exit");
        assert!(wakes[..exit].iter().all(|w| *w == Wake::Tick));
        assert!(wakes[exit + 1..].iter().all(|w| *w == Wake::Withheld));
    }

    /// A panic in the observer reaps the child and stops the readers, though
    /// something outside the group still holds the pipes.
    #[test]
    fn an_unwinding_supervisor_leaves_no_child_and_no_reader() {
        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        let child = shell(isolation, "exec sleep 30");
        let pid = child.id();
        let (watch, held) = std::sync::mpsc::channel::<()>();
        // The sink lives on the reader thread, so its drop is the thread's
        // end. This process keeps a writer of the same pipe open.
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(format!("/proc/{pid}/fd/1"))
            .expect("hold the stdout pipe");
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            supervise_child_with_stdout(
                console,
                child,
                "sh",
                Instant::now(),
                ChildLimit::None,
                isolation,
                ChildOptions::DEFAULT,
                |_| panic!("observer failed"),
                Some(Box::new(move |_| watch.send(()).unwrap())),
            )
        }));
        assert!(unwound.is_err());
        assert!(
            child_wait::leader_exited(pid).is_err(),
            "the child was reaped"
        );
        assert!(matches!(
            held.recv_timeout(Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
        drop(writer);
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
        let child = spawn_captured_unsetting(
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
        // The numeric path, as on a host without pidfds.
        fault::NO_PIDFD.set(true);
        let _reset = fault::Reset;
        let mut child = OwnedChild::adopt(console, child, "sh", isolation, Instant::now());
        let pgid = child.id();
        std::thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        let ending = terminate_and_wait(
            console,
            &mut child,
            Phase::Running,
            None,
            WindDown {
                options: &ChildOptions {
                    sigterm_grace: Duration::from_secs(20),
                    ..ChildOptions::DEFAULT
                },
                input: None,
                observe: &mut |_| Observed::Nothing,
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
            let child = spawn_captured_unsetting(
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
            let mut child = OwnedChild::adopt(console, child, "sh", isolation, Instant::now());
            let pgid = child.id();
            let started = Instant::now();
            while !ready.exists() {
                assert!(started.elapsed() < Duration::from_secs(10), "never ready");
                std::thread::sleep(Duration::from_millis(10));
            }
            terminate_and_wait(
                console,
                &mut child,
                Phase::Running,
                None,
                WindDown {
                    options: &ChildOptions {
                        sigterm_grace: Duration::from_secs(20),
                        sigterm_leader_only: leader_only,
                        ..ChildOptions::DEFAULT
                    },
                    input: None,
                    observe: &mut |_| Observed::Nothing,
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
        let chatty = run_captured_limited(
            console,
            "sh",
            &[
                "-c",
                "for i in 1 2 3 4 5 6 7 8; do echo $i; sleep 0.2; done",
            ],
            cwd(),
            &[],
            ChildLimit::Idle(idle),
            None,
            ChildIsolation::ProcessGroup(&signal_guard),
            SpawnProfile::Plain,
            ChildOptions::DEFAULT,
            false,
        )
        .unwrap();
        assert!(
            !chatty.captured.ending.is_deadline(),
            "progress must keep resetting the clock"
        );
        assert!(matches!(chatty.captured.ending, Ending::Exited(0)));
        assert!(chatty.captured.elapsed > idle);

        let quiet = run_captured_limited(
            console,
            "sh",
            &["-c", "echo start; sleep 30"],
            cwd(),
            &[],
            ChildLimit::Idle(idle),
            None,
            ChildIsolation::ProcessGroup(&signal_guard),
            SpawnProfile::Plain,
            ChildOptions::DEFAULT,
            false,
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
                child_wait::leader_exited(pid)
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

    /// A pipe's read end that never blocks, with what waits on it. The read
    /// end closes last, so a writer never meets a pipe without a reader.
    fn watched_pipe() -> (std::fs::File, std::io::PipeWriter, InputWake) {
        use std::os::fd::AsFd as _;

        let (reader, writer) = std::io::pipe().expect("pipe");
        let reader = std::fs::File::from(OwnedFd::from(reader));
        // SAFETY: a flag change on a descriptor this test owns.
        let set = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        assert_eq!(set, 0);
        let input = InputWake::watch(reader.as_fd()).expect("watch the pipe");
        (reader, writer, input)
    }

    /// The most [`read_some`] takes: a writer that never stops must not hold
    /// the observer.
    const READ_CAP: usize = 64 * 1024;

    /// What the pipe holds, up to [`READ_CAP`].
    fn read_some(mut pipe: &std::fs::File) -> Vec<u8> {
        use std::io::Read as _;

        let mut read = Vec::new();
        let mut chunk = [0u8; 4096];
        while read.len() < READ_CAP
            && let Ok(n @ 1..) = pipe.read(&mut chunk)
        {
            read.extend_from_slice(&chunk[..n]);
        }
        read
    }

    /// `script` in a group of its own, its stdout the pipe.
    fn piped_shell(
        console: &ConsoleSession,
        isolation: ChildIsolation<'_>,
        script: &str,
        stdout: std::io::PipeWriter,
    ) -> std::process::Child {
        let mut command = crate::process::spawn::ChildPolicy::plain()
            .command(console, "/bin/sh", &["-c", script], None, &[], isolation)
            .expect("command");
        command.stdout(stdout);
        crate::process::spawn::spawn(console, command, None).expect("spawn sh")
    }

    /// Input wakes a supervisor whose next tick is a minute away, and the
    /// exit does too when nothing claims the input. Ticks come on the grid
    /// alone, so the input adds none.
    #[test]
    fn input_and_exit_wake_a_supervisor_between_ticks() {
        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        let dir = crate::test_scratch::SCRATCH.dir("child", "between_ticks");
        for stops in [true, false] {
            let (reader, writer, input) = watched_pipe();
            let start = Instant::now();
            // Written only once the first tick is over.
            let go = dir.join(format!("go-{stops}"));
            let after = if stops { "30" } else { "0.1" };
            let script = format!(
                "while [ ! -e '{}' ]; do sleep 0.01; done; echo M; exec sleep {after}",
                go.display()
            );
            let child = piped_shell(console, isolation, &script, writer);
            let mut wakes = Vec::new();
            let run = supervise_measured(
                console,
                child,
                "sh",
                start,
                ChildLimit::None,
                isolation,
                ChildOptions {
                    poll_interval: Duration::from_secs(60),
                    ..ChildOptions::DEFAULT
                },
                Some(input),
                |wake| {
                    wakes.push(wake);
                    if wake == Wake::Tick {
                        std::fs::write(&go, "").expect("release the child");
                    } else if stops && read_some(&reader).ends_with(b"M\n") {
                        return Observed::Stop("M".into());
                    }
                    Observed::Nothing
                },
            );
            assert!(start.elapsed() < Duration::from_secs(20), "{wakes:?}");
            let ticks = wakes.iter().filter(|w| **w == Wake::Tick).count();
            assert_eq!(ticks, 1, "{wakes:?}");
            if stops {
                assert!(matches!(run.ending, Ending::StopMarker(_)));
                assert_eq!(wakes.last(), Some(&Wake::Input));
            } else {
                assert!(matches!(run.ending, Ending::Exited(0)));
                assert_eq!(wakes.last(), Some(&Wake::Exit));
                // Unread input wakes once, not over and over.
                assert!(wakes.len() < 10, "{wakes:?}");
            }
        }
    }

    /// A writer that opened, wrote and closed leaves the pipe readable for
    /// good. Nothing more happens, so nothing more wakes.
    #[test]
    fn a_closed_writer_does_not_wake_again() {
        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        let (reader, writer, input) = watched_pipe();
        let child = piped_shell(
            console,
            isolation,
            "echo A; exec >/dev/null; exec sleep 0.3",
            writer,
        );
        let mut wakes = 0;
        let run = supervise_measured(
            console,
            child,
            "sh",
            Instant::now(),
            ChildLimit::None,
            isolation,
            ChildOptions {
                poll_interval: Duration::from_secs(60),
                ..ChildOptions::DEFAULT
            },
            Some(input),
            |_| {
                read_some(&reader);
                wakes += 1;
                Observed::Nothing
            },
        );
        assert!(matches!(run.ending, Ending::Exited(0)));
        assert!(wakes < 10, "{wakes} wakes");
    }

    /// An observer that says more is left looks again at once, though no
    /// wake is due, and neither a due tick nor the limit waits for it.
    #[test]
    fn unread_input_is_looked_at_again_without_holding_off_ticks_or_the_limit() {
        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        let limit = Duration::from_millis(300);
        for endless in [false, true] {
            let (_reader, writer, input) = watched_pipe();
            let start = Instant::now();
            let child = piped_shell(console, isolation, "exec sleep 30", writer);
            let mut wakes = Vec::new();
            let run = supervise_measured(
                console,
                child,
                "sh",
                start,
                ChildLimit::Wall(limit),
                isolation,
                ChildOptions {
                    poll_interval: Duration::from_millis(20),
                    ..ChildOptions::DEFAULT
                },
                Some(input),
                |wake| {
                    std::thread::sleep(Duration::from_millis(1));
                    wakes.push(wake);
                    if !endless && wakes.len() == 5 {
                        return Observed::Stop("M".into());
                    }
                    Observed::More
                },
            );
            assert!(wakes.contains(&Wake::Input), "{wakes:?}");
            if endless {
                assert!(matches!(run.ending, Ending::Deadline(_)));
                assert!(start.elapsed() < Duration::from_secs(10));
                assert!(wakes.iter().filter(|w| **w == Wake::Tick).count() > 1);
            } else {
                assert!(matches!(run.ending, Ending::StopMarker(_)));
            }
        }
    }

    /// Input that can't be read ends the measurement: ticks would find its
    /// marker late.
    #[test]
    fn unreadable_input_fails_the_measurement_and_reaps_the_child() {
        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        let (_reader, writer, input) = watched_pipe();
        let child = piped_shell(console, isolation, "exec sleep 30", writer);
        let pid = child.id();
        let run = supervise_measured(
            console,
            child,
            "sh",
            Instant::now(),
            ChildLimit::None,
            isolation,
            ChildOptions::DEFAULT,
            Some(input),
            |_| Observed::Failed(std::io::Error::from_raw_os_error(libc::EIO)),
        );
        assert!(matches!(
            run.ending,
            Ending::WaitFailed(WaitFailure::Syscall {
                operation: "read child input",
                ..
            })
        ));
        assert!(child_wait::leader_exited(pid).is_err(), "it was reaped");
    }

    /// A child that writes several pipes' worth as it unwinds is read while
    /// it does, so it finishes inside its grace. One that never stops
    /// writing is killed when the grace is over.
    #[test]
    fn a_stopped_child_is_read_while_it_winds_down() {
        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        let dir = crate::test_scratch::SCRATCH.dir("child", "wind_down");
        for endless in [false, true] {
            let done = dir.join(format!("done-{endless}"));
            let write = if endless {
                "while :; do echo xxxxxxxxxxxxxxxx; done".to_owned()
            } else {
                format!(
                    "head -c 1000000 /dev/zero; : > '{}'; exit 0",
                    done.display()
                )
            };
            let script = format!("trap \"{write}\" TERM; echo M; while :; do sleep 0.01; done");
            let grace = if endless {
                Duration::from_millis(300)
            } else {
                Duration::from_secs(20)
            };
            let (reader, writer, input) = watched_pipe();
            let start = Instant::now();
            let child = piped_shell(console, isolation, &script, writer);
            let mut stopped = None;
            let mut unwound = 0;
            let run = supervise_measured(
                console,
                child,
                "sh",
                start,
                ChildLimit::None,
                isolation,
                ChildOptions {
                    poll_interval: Duration::from_secs(60),
                    stop_grace: Some(grace),
                    ..ChildOptions::DEFAULT
                },
                Some(input),
                |wake| {
                    let read = read_some(&reader);
                    assert_eq!(wake == Wake::Grace, stopped.is_some());
                    if stopped.is_some() {
                        unwound += read.len();
                        return if read.len() < READ_CAP {
                            Observed::Nothing
                        } else {
                            Observed::More
                        };
                    }
                    if !read.ends_with(b"M\n") {
                        return Observed::Nothing;
                    }
                    stopped = Some(Instant::now());
                    Observed::Stop("M".into())
                },
            );
            assert!(matches!(run.ending, Ending::StopMarker(_)));
            assert!(unwound > 0, "it was read while it unwound");
            assert_eq!(done.exists(), !endless);
            assert!(start.elapsed() < Duration::from_secs(15));
            if endless {
                assert!(stopped.expect("a stop").elapsed() >= grace);
            }
        }
    }

    /// The leader exits while its input is read, and the read outlasts the
    /// limit. The child is looked at again before anything calls it overdue.
    #[test]
    fn an_exit_during_a_read_that_outlasts_the_limit_is_not_overdue() {
        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        let (reader, writer, input) = watched_pipe();
        let limit = Duration::from_secs(2);
        let start = Instant::now();
        let child = piped_shell(
            console,
            isolation,
            "trap 'exit 0' TERM; echo M; while :; do sleep 0.01; done",
            writer,
        );
        let pid = child.id();
        let run = supervise_measured(
            console,
            child,
            "sh",
            start,
            ChildLimit::Wall(limit),
            isolation,
            ChildOptions {
                stop_grace: Some(Duration::from_secs(20)),
                ..ChildOptions::DEFAULT
            },
            Some(input),
            |wake| {
                if wake == Wake::Grace {
                    await_zombie(pid);
                    std::thread::sleep((start + limit).saturating_duration_since(Instant::now()));
                } else if read_some(&reader).ends_with(b"M\n") {
                    return Observed::Stop("M".into());
                }
                Observed::Nothing
            },
        );
        assert!(
            matches!(run.ending, Ending::StopMarker(_)),
            "{:?}",
            run.ending
        );
    }

    /// The owner saw the exit and the status is held back. Something still
    /// writes, and only the ticks wake the supervisor.
    #[test]
    fn input_after_the_exit_wakes_nothing() {
        use std::io::Write as _;

        let console = &ConsoleSession::new();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let isolation = ChildIsolation::ProcessGroup(&guard);
        let (_reader, writer, input) = watched_pipe();
        let mut late = writer.try_clone().expect("a second writer");
        fault::WITHHOLD.set(true);
        let _reset = fault::Reset;
        let child = piped_shell(console, isolation, "exit 0", writer);
        let interval = Duration::from_millis(20);
        let mut first = None;
        let mut withheld = 0;
        let run = supervise_measured(
            console,
            child,
            "sh",
            Instant::now(),
            ChildLimit::None,
            isolation,
            ChildOptions {
                poll_interval: interval,
                ..ChildOptions::DEFAULT
            },
            Some(input),
            |wake| {
                if wake == Wake::Withheld {
                    late.write_all(b"x").expect("write on");
                    first.get_or_insert_with(Instant::now);
                    withheld += 1;
                    if withheld == 6 {
                        fault::WITHHOLD.set(false);
                    }
                }
                Observed::Nothing
            },
        );
        assert!(matches!(run.ending, Ending::Exited(0)));
        let waited = first.expect("a withheld status").elapsed();
        assert!(waited >= interval * 4, "{withheld} looks in {waited:?}");
    }

    #[test]
    fn a_late_round_drops_the_ticks_it_ran_across() {
        let tick = Instant::now();
        let interval = Duration::from_millis(100);
        for (late, next) in [(0, 100), (1, 100), (99, 100), (100, 200), (350, 400)] {
            assert_eq!(
                next_tick_after(tick, interval, tick + Duration::from_millis(late)),
                tick + Duration::from_millis(next),
                "{late} ms late"
            );
        }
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
    fn output_after_leader_exit_is_still_captured() {
        use std::io::Write as _;

        // Stand in for a descendant with a writer we can close at the exit wake.
        let (reader, writer) = std::io::pipe().expect("pipe");
        let mut child = shell(ChildIsolation::Inherit, "exit 0");
        child.stdout = Some(OwnedFd::from(reader).into());
        let mut writer = Some(writer);
        let run = supervise_child(
            &ConsoleSession::new(),
            child,
            "late output",
            Instant::now(),
            ChildLimit::None,
            ChildIsolation::Inherit,
            ChildOptions::DEFAULT,
            |wake| {
                if wake == Wake::Exit {
                    writer
                        .take()
                        .expect("one exit")
                        .write_all(b"late")
                        .expect("write");
                }
                None
            },
        );
        assert!(matches!(run.ending, Ending::Exited(0)));
        assert_eq!(run.stdout, b"late");
        assert!(!run.output_cut);
    }

    #[test]
    fn a_held_writer_cannot_hide_the_other_streams_completed_capture() {
        use std::io::Write as _;

        let (stdout, _held) = std::io::pipe().expect("stdout");
        let (stderr, mut writer) = std::io::pipe().expect("stderr");
        let start = Instant::now();
        let drains = [stdout, stderr].map(|pipe| {
            Some(drain_stamped("test", pipe, start, Default::default(), 4, None).expect("drain"))
        });
        writer.write_all(&[42; 256 * 1024]).expect("large write");
        drop(writer);
        let [out, err] = settle_drains(
            &ConsoleSession::new(),
            drains,
            "held pipe",
            Duration::from_millis(500),
        );
        assert_eq!(out.issue, Some(DrainIssue::GraceExpired));
        assert_eq!(err.issue, None);
        assert_eq!(err.bytes, [42; 4]);
        assert!(err.truncated);
    }

    #[test]
    fn a_panicking_sink_reports_reader_failure() {
        use std::io::Write as _;

        let (reader, mut writer) = std::io::pipe().expect("pipe");
        writer.write_all(b"x").expect("write");
        let drain = drain_stamped(
            "test",
            reader,
            Instant::now(),
            Default::default(),
            4,
            Some(Box::new(|_| panic!("sink failed"))),
        )
        .expect("drain");
        let [out, _] = settle_drains(
            &ConsoleSession::new(),
            [Some(drain), None],
            "sink",
            Duration::from_secs(2),
        );
        assert_eq!(out.issue, Some(DrainIssue::ReaderPanicked));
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
