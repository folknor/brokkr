//! The shared libtest runner and the test-listing runner.

use crate::output::ConsoleSession;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::leader::TestLeader;
use super::procgroup::{Drain, DrainEnd, settle_workers};
use super::{
    Ceilings, Doorbell, ExecutionOutcome, HungTest, KillCause, ObsEvent, Observation,
    ObservationSink, RunContext, StderrCaptureLoss, StreamEnd, StreamSource, StreamTap,
    TestTracker, WATCHDOG_POLL, clone_buffer, clone_hung, drain_libtest_json, drain_stderr,
    drain_to_buffer, join_drains, spawn_direct_process_group, watchdog_loop,
};
use crate::error::{DevError, WaitFailure};
use crate::output::{CapturedOutput, Ending};
use crate::process::{owned_child::OwnedChild, pipe_capture, worker};

brokkr_policy::declare! {
    pub(crate) LISTING_POLICIES in "src/test_runner/run.rs" {
        const LISTING_POLL: Milliseconds = 10;
        "Direct harness listing exit poll interval";
        const PRESENTATION_QUEUE: Count(usize) = 4096;
        "Test stream presentation queue per stream";
    }
}

/// What a caller wants observed.
#[derive(Clone, Default)]
pub(crate) struct Observe {
    pub(crate) sink: Option<ObservationSink>,
}

/// What one libtest run spawns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Launch<'a> {
    Direct {
        program: &'a str,
    },
    /// A command from a build's outcome: a test program with the runner cargo
    /// would give it, or a library's `rustdoc --test`, which takes the
    /// harness's arguments as `--test-args` pairs.
    Command {
        argv: &'a [String],
        doctest: bool,
    },
}

/// The deciding plan index and cause survive even a failed cleanup.
/// The deciding child stays under its watchdog for evidence collection.
#[derive(Clone)]
pub(crate) struct ParallelAbort {
    pub(crate) first: Arc<std::sync::OnceLock<(usize, super::TimeoutReason)>>,
    pub(crate) index: usize,
}

impl ParallelAbort {
    pub(crate) fn publish(&self, reason: &super::TimeoutReason) {
        self.first.get_or_init(|| (self.index, reason.clone()));
    }

    pub(super) fn sibling_expired(&self) -> bool {
        self.first
            .get()
            .is_some_and(|(index, _)| *index != self.index)
    }
}

/// Per-invocation process inputs shared by all libtest lanes.
pub(crate) struct LibtestInvocation<'a> {
    pub(crate) args: super::LibtestArgs,
    pub(crate) cwd: &'a Path,
    pub(crate) state_root: &'a Path,
    /// On top of brokkr's own.
    pub(crate) env: &'a [(&'a str, &'a std::ffi::OsStr)],
    pub(crate) context: RunContext,
    /// Shared by direct parallel runs from admission through the final wait.
    pub(crate) abort: Option<&'a ParallelAbort>,
}

pub(crate) struct LibtestRun {
    pub(crate) captured: CapturedOutput,
    pub(crate) outcome: ExecutionOutcome,
    pub(crate) hung: Option<HungTest>,
    /// Tests the tracker observed running to completion.
    pub(crate) completed: Vec<(String, Duration)>,
    /// Tests whose start was observed but whose result was not.
    pub(crate) in_flight: Vec<String>,
    /// A failed test's record carried no captured output, so whatever it said
    /// is on this run's stderr.
    pub(crate) uncaptured_failure: bool,
}

#[cfg(test)]
thread_local! {
    static SETUP_PID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The leader while its workers start and it runs. Startup errors propagate
/// cleanup failures, and unwinding still attempts the reap, both after the
/// workers were told to stop.
struct PendingGroup<'a> {
    console: &'a ConsoleSession,
    leader: TestLeader,
    cancel: &'a AtomicBool,
    presentation: &'a AtomicBool,
    armed: bool,
}

impl PendingGroup<'_> {
    fn setup<T>(
        &mut self,
        program: &crate::error::Program,
        setup: impl FnOnce(&mut TestLeader) -> Result<T, DevError>,
    ) -> Result<T, DevError> {
        #[cfg(test)]
        SETUP_PID.set(self.leader.id());
        let result = setup(&mut self.leader);
        if result.is_err() {
            self.abandon()
                .map_err(|failure| wait_error(program, failure))?;
        }
        result
    }

    fn abandon(&mut self) -> Result<(), WaitFailure> {
        self.armed = false;
        self.cancel.store(true, Ordering::Release);
        self.presentation.store(true, Ordering::Release);
        self.leader.kill_and_reap().map(|_| ())
    }
}

impl Drop for PendingGroup<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Err(failure) = self.abandon()
        {
            self.console
                .warn(&wait_error(&"test runner".into(), failure).to_string());
        }
    }
}

/// Forward presentation in stream order without waiting on its callbacks
/// from a pipe reader. A stalled callback can fill at most this queue.
fn present<T, F>(
    label: String,
    cancel: &Arc<AtomicBool>,
    overflow: &Arc<AtomicBool>,
    mut callback: F,
) -> std::io::Result<(impl Fn(T) + use<T, F>, Drain<()>)>
where
    T: Send + 'static,
    F: FnMut(T, &AtomicBool) + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel(PRESENTATION_QUEUE);
    let cancelled = Arc::clone(cancel);
    let thread = worker::start("presenter", move || {
        while !cancelled.load(Ordering::Acquire) {
            match rx.recv_timeout(pipe_capture::CANCEL_POLL) {
                Ok(event) if !cancelled.load(Ordering::Acquire) => callback(event, &cancelled),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    })?;
    let overflow = Arc::clone(overflow);
    let send = move |event| {
        if !overflow.load(Ordering::Acquire)
            && matches!(tx.try_send(event), Err(mpsc::TrySendError::Full(_)))
        {
            overflow.store(true, Ordering::Release);
        }
    };
    Ok((send, Drain { label, thread }))
}

/// Run one libtest invocation: process lifecycle, JSON observation, the
/// watchdog, drains, cancellation and outcome reduction. Reconstructed human
/// text is captured for display only.
pub(crate) fn run_libtest<Out, Err>(
    console: &ConsoleSession,
    launch: Launch<'_>,
    invocation: LibtestInvocation<'_>,
    ceilings: Ceilings,
    observe: &Observe,
    mut forward_stdout_line: Out,
    mut forward_stderr_line: Err,
) -> Result<LibtestRun, DevError>
where
    Out: FnMut(&str) + Send + 'static,
    Err: FnMut(&str) + Send + 'static,
{
    observe.run_observed(
        console,
        launch,
        invocation,
        ceilings,
        move |line| forward_stdout_line(&super::line_text(line)),
        move |line| forward_stderr_line(&super::line_text(line)),
        |_| {},
    )
}

impl Observe {
    /// Deliver completed tracker rows after the drains settle, even when
    /// interruption takes precedence over returning the invocation verdict.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_observed<Out, Err>(
        &self,
        console: &ConsoleSession,
        launch: Launch<'_>,
        invocation: LibtestInvocation<'_>,
        ceilings: Ceilings,
        forward_stdout_line: Out,
        forward_stderr_line: Err,
        on_completed: impl FnOnce(&[(String, Duration)]),
    ) -> Result<LibtestRun, DevError>
    where
        Out: FnMut(&[u8]) + Send + 'static,
        Err: FnMut(&[u8]) + Send + 'static,
    {
        run_with_completion(
            console,
            launch,
            invocation,
            ceilings,
            self,
            forward_stdout_line,
            forward_stderr_line,
            on_completed,
        )
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_with_completion<Out, Err>(
    console: &ConsoleSession,
    launch: Launch<'_>,
    invocation: LibtestInvocation<'_>,
    ceilings: Ceilings,
    observe: &Observe,
    mut forward_stdout_line: Out,
    mut forward_stderr_line: Err,
    on_completed: impl FnOnce(&[(String, Duration)]),
) -> Result<LibtestRun, DevError>
where
    Out: FnMut(&[u8]) + Send + 'static,
    Err: FnMut(&[u8]) + Send + 'static,
{
    let _test = crate::recording::span("tests");
    let LibtestInvocation {
        args,
        cwd,
        state_root,
        env,
        context,
        abort,
    } = invocation;
    let rendered_args = args.render();
    let args: Vec<&str> = rendered_args.iter().map(String::as_str).collect();
    let args = args.as_slice();
    let start = Instant::now();
    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let activity = super::deadline::Activity::shared(start, ceilings.per_test);
    let tracker = Arc::new(Mutex::new(TestTracker::tracking(Arc::clone(&activity))));
    let done = Arc::new(Doorbell::default());
    let hung = Arc::new(Mutex::new(None::<HungTest>));
    let outcome = Arc::new(Mutex::new(ExecutionOutcome::default()));
    let uncaptured_failure = Arc::new(AtomicBool::new(false));
    let uncaptured_sink = Arc::clone(&uncaptured_failure);
    let downstream = observe.sink.clone();
    let outcome_sink = Arc::clone(&outcome);
    let sink: ObservationSink = Arc::new(move |observation: Observation| {
        if let Ok(mut reduced) = outcome_sink.lock() {
            reduced.observe(&observation);
        }
        if observation.failure.as_ref().is_some_and(|f| !f.captured) {
            uncaptured_sink.store(true, Ordering::Release);
        }
        downstream
            .as_ref()
            .is_some_and(|downstream| downstream(observation))
    });
    let primary_source = match launch {
        Launch::Command { doctest: true, .. } => StreamSource::Rustdoc,
        Launch::Direct { .. } | Launch::Command { .. } => StreamSource::Process,
    };
    let primary = StreamTap::new(&sink, primary_source);
    // Command::spawn returns the PID only after exec. Catch a stop before
    // starting the fork, then check it as soon as the group is registered.
    if abort.is_some_and(ParallelAbort::sibling_expired) {
        return Err(DevError::Interrupted);
    }
    let signals = crate::shutdown::SigtermGuard::install(console);
    let (program, full): (&str, Vec<&str>) = match launch {
        Launch::Direct { program } => (program, args.to_vec()),
        Launch::Command { argv, doctest } => {
            let Some((program, leading)) = argv.split_first() else {
                return Err(DevError::Internal("a launch without a program".into()));
            };
            let mut full: Vec<&str> = leading.iter().map(String::as_str).collect();
            for arg in args {
                if doctest {
                    full.push("--test-args");
                }
                full.push(arg);
            }
            (program, full)
        }
    };
    let child = spawn_direct_process_group(console, program, &full, cwd, env, &context)?;
    let program = harness_program(program);
    let owner = TestLeader::register(console, child, &signals, start);
    let handle = Arc::clone(owner.handle());
    let cancel = Arc::new(AtomicBool::new(false));
    let presentation_cancel = Arc::new(AtomicBool::new(false));
    let mut pending = PendingGroup {
        console,
        leader: owner,
        cancel: &cancel,
        presentation: &presentation_cancel,
        armed: true,
    };
    let (
        stdout_presenter,
        stderr_presenter,
        stdout_thread,
        stderr_thread,
        watchdog_thread,
        presentation_overflow,
    ) = pending.setup(&program, |owner| {
        if crate::shutdown::should_unwind() || context.stop.is_requested() {
            return Err(DevError::Interrupted);
        }
        let (Some(stdout_pipe), Some(stderr_pipe)) = owner.take_pipes() else {
            return Err(DevError::Build(format!("{program} output was not piped")));
        };
        let presentation_overflow = Arc::new(AtomicBool::new(false));
        let (stdout_forward, stdout_presenter) = present(
            format!("{program} stdout presentation"),
            &presentation_cancel,
            &presentation_overflow,
            move |line: Vec<u8>, _| forward_stdout_line(&line),
        )?;
        let (stderr_forward, stderr_presenter) = present(
            format!("{program} stderr presentation"),
            &presentation_cancel,
            &presentation_overflow,
            move |line: Vec<u8>, _| forward_stderr_line(&line),
        )?;

        let stdout_buf_t = Arc::clone(&stdout_buf);
        let tracker_t = Arc::clone(&tracker);
        let cancel_t = Arc::clone(&cancel);
        let stdout_tap = Some(primary.clone());
        let stdout_thread = worker::start("stdout", move || {
            drain_libtest_json(
                stdout_pipe,
                &stdout_buf_t,
                &tracker_t,
                &cancel_t,
                stdout_tap,
                |line| stdout_forward(line.to_owned()),
            )
        })?;

        let stderr_buf_t = Arc::clone(&stderr_buf);
        let cancel_t = Arc::clone(&cancel);
        let stderr_thread = worker::start("stderr", move || {
            drain_stderr(stderr_pipe, &stderr_buf_t, &cancel_t, stderr_forward)
        })?;

        let watchdog_thread = {
            let tap = Some(primary.clone());
            let state_root = state_root.to_path_buf();
            let tracker = Arc::clone(&tracker);
            let done = Arc::clone(&done);
            let hung = Arc::clone(&hung);
            let handle = Arc::clone(&handle);
            let console = console.clone();
            let abort = abort.cloned();
            worker::start("watchdog", move || {
                watchdog_loop(
                    &console, state_root, handle, tracker, done, hung, ceilings, start, tap, abort,
                );
            })?
        };

        Ok((
            stdout_presenter,
            stderr_presenter,
            stdout_thread,
            stderr_thread,
            watchdog_thread,
            presentation_overflow,
        ))
    })?;

    // The run ends for its clocks when the exit is found, before the reap and
    // the teardown can take time a watchdog would still charge to it.
    let publish_exit = || done.finish(&activity);
    let waited = wait_child(&mut pending.leader, &program, abort, &context, publish_exit);
    pending.armed = false;
    drop(pending);
    // A kill or a failed wait ends the run too. The first call stands.
    publish_exit();
    if waited.is_err() {
        cancel.store(true, Ordering::Release);
        presentation_cancel.store(true, Ordering::Release);
    }
    let settled_at = Instant::now();
    let output_wait = crate::recording::span("output");
    settle_workers(&cancel, || {
        stdout_thread.is_finished() && stderr_thread.is_finished()
    });
    let (_, stdout_result) = Drain {
        label: format!("{program} stdout"),
        thread: stdout_thread,
    }
    .finish(console);
    let (stderr_label, stderr_result) = Drain {
        label: format!("{program} stderr"),
        thread: stderr_thread,
    }
    .finish(console);
    let presentation = join_drains(
        console,
        vec![stdout_presenter, stderr_presenter],
        &presentation_cancel,
    );
    drop(output_wait);
    let (status, stopped, cancelled) = waited?;
    // A watchdog files its evidence after SIGKILL. Keep the event before
    // Exited, but bound the join if the evidence sink stops responding.
    pipe_capture::settle(
        super::procgroup::DRAIN_GRACE.saturating_sub(settled_at.elapsed()),
        || watchdog_thread.is_finished(),
        || {},
    );
    if !watchdog_thread.is_finished() || watchdog_thread.join().is_err() {
        return Err(DevError::Build(format!(
            "{program} timeout monitoring did not finish"
        )));
    }
    if matches!(stdout_result, DrainEnd::Unsettled) || matches!(stderr_result, DrainEnd::Unsettled)
    {
        return Err(DevError::Build(format!(
            "{program} output capture did not stop"
        )));
    }
    let stderr_reason = match &stderr_result {
        DrainEnd::Finished(Ok(StreamEnd::Eof)) => None,
        DrainEnd::Finished(Ok(StreamEnd::Cancelled)) | DrainEnd::Unsettled => {
            Some(StderrCaptureLoss::Cancelled)
        }
        DrainEnd::Finished(Err(error)) => {
            console.detail(&format!("{stderr_label} read failed: {error}"));
            Some(StderrCaptureLoss::ReadError)
        }
        DrainEnd::Finished(Ok(StreamEnd::ReadError)) => Some(StderrCaptureLoss::ReadError),
        DrainEnd::Panicked => Some(StderrCaptureLoss::DrainPanicked),
    };
    if let Some(reason) = stderr_reason {
        console.detail(&format!("{stderr_label} {reason}"));
        primary.emit(ObsEvent::StderrCaptureLost { reason });
    }
    if stopped {
        primary.emit(ObsEvent::Killed {
            cause: KillCause::Stopped,
            test: None,
        });
    } else if cancelled {
        primary.emit(ObsEvent::Killed {
            cause: KillCause::Cancelled,
            test: None,
        });
    }
    let ending = Ending::from_exit_status(&status);
    primary.emit(ObsEvent::Exited {
        code: ending.exit_code(),
        signal: ending.signal(),
    });
    let snapshot = tracker
        .lock()
        .map(|mut tracker| {
            let mut in_flight: Vec<String> = tracker.current.keys().cloned().collect();
            in_flight.sort();
            (std::mem::take(&mut tracker.completed), in_flight)
        })
        .map_err(|_| DevError::Build("test tracker mutex poisoned".into()));
    let snapshot = snapshot.inspect(|(completed, _)| on_completed(completed));
    if stopped || context.stop.is_requested() {
        if !stopped {
            primary.emit(ObsEvent::Killed {
                cause: KillCause::Stopped,
                test: None,
            });
        }
        return Err(DevError::Interrupted);
    }

    let (completed, in_flight) = snapshot?;
    match stdout_result {
        DrainEnd::Finished(Ok(())) => {}
        DrainEnd::Finished(Err(error)) => {
            console.detail(&format!("{program} stdout read failed: {error}"));
        }
        _ => {
            return Err(DevError::Build(format!(
                "{program} stdout capture did not finish"
            )));
        }
    }
    if presentation_cancel.load(Ordering::Acquire)
        || presentation_overflow.load(Ordering::Acquire)
        || presentation
            .into_iter()
            .any(|(_, end)| !matches!(end, DrainEnd::Finished(())))
    {
        return Err(DevError::Build(format!(
            "{program} output presentation did not finish"
        )));
    }

    let elapsed = start.elapsed();
    let stdout = clone_buffer(&stdout_buf, "stdout")?;
    let stderr = clone_buffer(&stderr_buf, "stderr")?;
    let hung = clone_hung(&hung)?;
    let outcome = outcome
        .lock()
        .map(|outcome| outcome.clone())
        .map_err(|_| DevError::Build("execution outcome mutex poisoned".into()))?;

    Ok(LibtestRun {
        captured: CapturedOutput {
            ending,
            stdout,
            stderr,
            elapsed,
        },
        outcome,
        hung,
        completed,
        in_flight,
        uncaptured_failure: uncaptured_failure.load(Ordering::Acquire),
    })
}

/// Wait for the leader to end, for a stop or for a sibling's abort. `exited`
/// runs as soon as its status is found to be available, before the reap where
/// the host can tell without one. While a tracer holds the status back it does
/// not run, so the watchdog keeps its hold on the run.
///
/// The exit wakes the wait through the leader's pidfd; the poll interval only
/// bounds how late a stop or a sibling's abort is noticed.
fn wait_child(
    leader: &mut OwnedChild,
    program: &crate::error::Program,
    abort: Option<&ParallelAbort>,
    context: &RunContext,
    exited: impl Fn(),
) -> Result<(std::process::ExitStatus, bool, bool), DevError> {
    let failed = |failure| wait_error(program, failure);
    loop {
        if leader.ended().map_err(failed)? {
            exited();
            let status = leader.reap().map_err(failed)?;
            return Ok((status, context.stop.is_requested(), false));
        }
        let stopped = context.stop.is_requested();
        let cancelled = abort.is_some_and(ParallelAbort::sibling_expired);
        if stopped || cancelled {
            let status = leader.kill_and_reap().map_err(failed)?;
            return Ok((status, stopped, cancelled && !stopped));
        }
        leader.wait(WATCHDOG_POLL);
    }
}

/// The program of a direct launch, rendered as a path. It is text already:
/// cargo reports a harness path as a JSON string, and a listing's wrapper
/// comes from config. So no invalid byte reaches here, but a control
/// character can, and must not split a diagnostic.
fn harness_program(program: &str) -> crate::error::Program {
    crate::error::Program::Executable(program.into())
}

#[test]
fn direct_wait_escapes_the_harness_path() {
    let failure =
        crate::process::child_wait::wait_error("try_wait", 42, std::io::Error::other("failed"));
    let error = wait_error(&harness_program("/target\n/test"), failure);
    assert!(error.to_string().contains(r"/target\n/test"), "{error}");
}

fn wait_error(program: &crate::error::Program, failure: WaitFailure) -> DevError {
    DevError::Wait {
        program: program.clone(),
        failure,
    }
}

/// One listing run of a prebuilt test binary: its exit status, its output, and
/// the two ways it can have failed to finish.
pub(crate) struct ListingRun {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) timed_out: bool,
    pub(crate) unsettled: bool,
}

fn check_listing_capture(
    timed_out: bool,
    wall: Duration,
    mut faults: Vec<String>,
) -> Result<(), DevError> {
    if faults.is_empty() {
        return Ok(());
    }
    if timed_out {
        faults.insert(0, super::discovery::listing_timeout(wall));
    }
    Err(DevError::Build(faults.join("\n")))
}

impl ListingRun {
    pub(crate) fn success(&self) -> bool {
        self.status.success()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ListingExit {
    Reaped(std::process::ExitStatus),
    Interrupted,
    TimedOut,
}

// Poll the exit first so an already reaped child wins the wall deadline.
// The start includes spawn and stream setup. Signal and reap stay with the caller.
fn poll_listing<C, E>(
    child: &mut C,
    started: Instant,
    wall: Duration,
    try_wait: impl Fn(&mut C) -> Result<Option<std::process::ExitStatus>, E>,
    stopped: impl Fn() -> bool,
    now: impl Fn() -> Instant,
    sleep: impl Fn(&mut C, Duration),
) -> Result<ListingExit, E> {
    loop {
        if let Some(status) = try_wait(child)? {
            return Ok(ListingExit::Reaped(status));
        }
        if stopped() {
            return Ok(ListingExit::Interrupted);
        }
        let left = wall.saturating_sub(now().saturating_duration_since(started));
        if left.is_zero() {
            return Ok(ListingExit::TimedOut);
        }
        sleep(child, LISTING_POLL.min(left));
    }
}

#[cfg(test)]
#[test]
fn listing_polls_until_its_wall_and_prefers_a_ready_exit() -> std::io::Result<()> {
    use std::cell::Cell;
    use std::os::unix::process::ExitStatusExt;

    let start = Instant::now();
    let now = Cell::new(start + LISTING_POLL);
    let wall = LISTING_POLL * 2;
    let result = poll_listing(
        &mut (),
        start,
        wall,
        |()| Ok::<_, std::io::Error>(None),
        || false,
        || now.get(),
        |(), wait| {
            assert_eq!(wait, LISTING_POLL);
            now.set(now.get() + wait);
        },
    )?;
    assert_eq!(result, ListingExit::TimedOut);
    assert_eq!(now.get(), start + wall);

    let status = std::process::ExitStatus::from_raw(0);
    let result = poll_listing(
        &mut (),
        start,
        wall,
        |()| Ok::<_, std::io::Error>(Some(status)),
        || true,
        || now.get(),
        |(), _| {
            unreachable!("the child has already exited");
        },
    )?;
    assert_eq!(result, ListingExit::Reaped(status));
    Ok(())
}

/// Run a prebuilt test binary to list its tests, under a wall deadline.
#[allow(clippy::too_many_lines)] // One listing run: spawn, drain, deadline, ending.
pub(crate) fn run_listing(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &std::ffi::OsStr)],
    wall: Duration,
    context: &RunContext,
) -> Result<ListingRun, DevError> {
    let _listing = crate::recording::span("listing");
    let start = Instant::now();
    // As in run_libtest, keep a request that lands before registration.
    let signals = crate::shutdown::SigtermGuard::install(console);
    let child = spawn_direct_process_group(console, program, args, cwd, env, context)?;
    let program = harness_program(program);
    let failed = |failure| wait_error(&program, failure);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut pending = PendingGroup {
        console,
        leader: TestLeader::register(console, child, &signals, start),
        cancel: &cancel,
        presentation: &cancel,
        armed: true,
    };
    let (out_buf, out_thread, err_buf, err_thread) = pending.setup(&program, |owner| {
        if crate::shutdown::should_unwind() || context.stop.is_requested() {
            return Err(DevError::Interrupted);
        }
        let (Some(stdout_pipe), Some(stderr_pipe)) = owner.take_pipes() else {
            return Err(DevError::Build(format!("{program} output was not piped")));
        };
        let (out_buf, out_thread) = drain_to_buffer(stdout_pipe, Arc::clone(&cancel))?;
        let (err_buf, err_thread) = drain_to_buffer(stderr_pipe, Arc::clone(&cancel))?;
        Ok((out_buf, out_thread, err_buf, err_thread))
    })?;
    let leader: &mut OwnedChild = &mut pending.leader;
    let polled = poll_listing(
        leader,
        start,
        wall,
        |leader| {
            if leader.ended()? {
                leader.reap().map(Some)
            } else {
                Ok(None)
            }
        },
        || context.stop.is_requested(),
        Instant::now,
        |leader, wait| {
            leader.wait(wait);
        },
    );
    let timed_out = matches!(polled, Ok(ListingExit::TimedOut));
    let waited = match polled {
        Ok(ListingExit::Reaped(status)) => Ok(status),
        Ok(ListingExit::Interrupted) => leader
            .kill_and_reap()
            .map_err(failed)
            .and(Err(DevError::Interrupted)),
        Ok(ListingExit::TimedOut) => leader.kill_and_reap().map_err(failed),
        Err(failure) => Err(failed(failure)),
    };
    pending.armed = false;
    drop(pending);
    if waited.is_err() {
        cancel.store(true, Ordering::Release);
    }
    let output_wait = crate::recording::span("output");
    let drains = join_drains(
        console,
        vec![
            Drain {
                label: format!("{program} listing stdout"),
                thread: out_thread,
            },
            Drain {
                label: format!("{program} listing stderr"),
                thread: err_thread,
            },
        ],
        &cancel,
    );
    drop(output_wait);
    let status = waited?;
    if context.stop.is_requested() {
        return Err(DevError::Interrupted);
    }
    let mut unsettled = false;
    let mut faults = Vec::new();
    for (label, end) in drains {
        match end {
            DrainEnd::Finished(Ok(StreamEnd::Eof)) => {}
            DrainEnd::Finished(Ok(StreamEnd::Cancelled)) => unsettled = true,
            DrainEnd::Finished(Ok(StreamEnd::ReadError)) => {
                faults.push(format!("{label}: could not read complete output"));
            }
            DrainEnd::Finished(Err(error)) => faults.push(format!("{label}: {error}")),
            DrainEnd::Panicked => faults.push(format!("{label}: output drain panicked")),
            DrainEnd::Unsettled => faults.push(format!("{label}: output drain did not stop")),
        }
    }
    check_listing_capture(timed_out, wall, faults)?;
    Ok(ListingRun {
        status,
        stdout: clone_buffer(&out_buf, "listing stdout")?,
        stderr: clone_buffer(&err_buf, "listing stderr")?,
        timed_out,
        unsettled,
    })
}

pub(crate) fn effective_test_threads(args: &[String]) -> Result<Option<u32>, DevError> {
    super::invocation::effective_test_threads(args)
}

#[cfg(test)]
mod tests {
    use super::{DrainEnd, present};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    #[test]
    fn listing_timeout_precedes_drain_faults() {
        let wall = Duration::from_secs(7);
        let faults = vec![
            "stdout: read failed".into(),
            "stderr: output drain panicked".into(),
        ];
        let result = super::check_listing_capture(true, wall, faults);
        assert!(matches!(
            result,
            Err(super::DevError::Build(message))
                if message == concat!(
                    "the listing ran past 7s and was killed\n",
                    "stdout: read failed\nstderr: output drain panicked"
                )
        ));
    }

    #[test]
    fn the_exit_is_published_while_the_leader_is_unreaped() {
        use crate::process::{child_wait::leader_exited, owned_child::OwnedChild};
        let console = crate::output::ConsoleSession::new();
        let child = std::process::Command::new("true").spawn().expect("child");
        let pid = child.id();
        let mut owner = OwnedChild::adopt(
            &console,
            child,
            "true",
            crate::shutdown::ChildIsolation::Inherit,
            std::time::Instant::now(),
        );
        let context = super::super::RunContext::new(super::super::StopSignal::new(|| false));
        let published = std::cell::Cell::new(0);
        let waited = super::wait_child(&mut owner, &"true".into(), None, &context, || {
            assert!(leader_exited(pid).expect("still ours"));
            published.set(published.get() + 1);
        });
        assert!(waited.expect("waited").0.success());
        assert_eq!(published.get(), 1);
        assert!(leader_exited(pid).is_err());
    }

    #[cfg(target_os = "linux")]
    fn expect_setup_failure(index: usize, run: impl FnOnce() -> bool) {
        use crate::process::worker::REFUSE_AFTER;
        super::SETUP_PID.set(0);
        REFUSE_AFTER.set(Some(index));
        let failed = run();
        let pid = super::SETUP_PID.get();
        assert_eq!(REFUSE_AFTER.take(), None, "missed worker {index}");
        assert!(failed && pid != 0, "worker {index} must fail after spawn");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "worker {index} left a live or zombie leader {pid}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_reaps_at_each_presenter_reader_and_monitor_failure() {
        use super::super::{
            Ceilings, Launch, LibtestArgs, LibtestInvocation, Observe, RunContext, StopSignal,
            run_libtest, run_listing,
        };
        let console = crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("test-runner", "worker_failure");
        let context = RunContext::new(StopSignal::new(|| false));
        for index in 0..5 {
            expect_setup_failure(index, || {
                run_libtest(
                    &console,
                    Launch::Direct {
                        program: "/bin/true",
                    },
                    LibtestInvocation {
                        args: LibtestArgs::default(),
                        cwd: &root,
                        state_root: &root,
                        env: &[],
                        context: context.clone(),
                        abort: None,
                    },
                    Ceilings::shared_harness(),
                    &Observe::default(),
                    |_| {},
                    |_| {},
                )
                .is_err()
            });
        }
        for index in 0..2 {
            expect_setup_failure(index, || {
                run_listing(
                    &console,
                    "/bin/sleep",
                    &["30"],
                    &root,
                    &[],
                    Duration::from_secs(1),
                    &context,
                )
                .is_err()
            });
        }
    }

    #[test]
    fn a_blocked_presenter_does_not_hold_up_the_reader_or_its_join()
    -> Result<(), Box<dyn std::error::Error>> {
        let cancel = Arc::new(AtomicBool::new(false));
        let overflow = Arc::new(AtomicBool::new(false));
        let (entered, started) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (send, presenter) = present(
            "test presentation".into(),
            &cancel,
            &overflow,
            move |(), _| {
                entered.send(()).ok();
                blocked.recv().ok();
            },
        )?;
        send(());
        started.recv_timeout(Duration::from_secs(5))?;
        // The reader can keep enqueueing, even once the presentation queue fills.
        for _ in 0..=super::PRESENTATION_QUEUE {
            send(());
        }
        assert!(overflow.load(Ordering::Acquire));
        crate::process::pipe_capture::settle(
            Duration::ZERO,
            || presenter.thread.is_finished(),
            || cancel.store(true, Ordering::Release),
        );
        let (_, end) = presenter.finish(&crate::output::ConsoleSession::new());
        assert!(matches!(end, DrainEnd::Unsettled));
        release.send(())?;
        Ok(())
    }
}
