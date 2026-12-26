//! The shared cargo/direct libtest runner and the test-listing runner.

use crate::output::ConsoleSession;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use brokkr_child_env::{HARNESS_GATED_ENV, HARNESS_SOCKET_ENV, HARNESS_STRICT_ENV, RUSTDOC_ENV};

use super::harness_shim;
use super::procgroup::{Drain, DrainEnd, settle_workers};
use super::{
    BuildGate, Ceilings, Doorbell, ExecutionOutcome, HungTest, KillCause, LeaderHandle, LibtestEnv,
    ObsEvent, Observation, ObservationSink, RunContext, StderrCaptureLoss, StreamEnd, StreamSource,
    StreamTap, StrictPlan, TestTracker, WATCHDOG_POLL, clone_buffer, clone_hung,
    drain_libtest_json, drain_stderr, drain_to_buffer, join_drains, spawn_cargo_process_group,
    spawn_direct_process_group, watchdog_loop,
};
use crate::error::{DevError, WaitFailure};
use crate::output::{CapturedOutput, Ending};
use crate::process::{child_wait, pipe_capture, worker};

brokkr_policy::declare! {
    pub(crate) LISTING_POLICIES in "src/test_runner/run.rs" {
        const LISTING_POLL: Milliseconds = 10;
        "Direct harness listing exit poll interval";
        const PRESENTATION_QUEUE: Count(usize) = 4096;
        "Test stream presentation queue per stream";
    }
}

/// Whether, and how strictly, a cargo-launched run isolates its harnesses.
#[derive(Clone, Default)]
pub(crate) enum ShimMode {
    /// One shared stream.
    #[default]
    Off,
    /// Isolate what can be isolated; a harness that cannot be runs on the
    /// shared stream, as it always has.
    Permissive,
    /// Fail closed when the run cannot attribute a cargo-launched harness.
    Strict(StrictPlan),
}

/// What a caller wants observed: the journal sink, the isolation policy, and
/// the verification barrier the shim holds every connection on.
#[derive(Clone, Default)]
pub(crate) struct Observe {
    pub(crate) sink: Option<ObservationSink>,
    pub(crate) shim: ShimMode,
    /// Set by a caller that compares the run's own build against a plan
    /// (`BuildGate`); meaningful only with the shim on.
    pub(crate) gate: Option<Arc<BuildGate>>,
    /// The host triple the shim's runner key is installed under: the one the
    /// caller's launch config approved the shim for, never probed again here.
    pub(crate) shim_host: Option<String>,
}

/// What the process a run launched is, which decides where a hang snapshot is
/// taken from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Leader {
    Cargo,
    TestBinary,
}

/// What one libtest run spawns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Launch<'a> {
    Cargo,
    Direct { program: &'a str },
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
    pub(crate) env: LibtestEnv<'a>,
    pub(crate) context: RunContext,
    /// Shared by direct parallel runs from admission through the final wait.
    pub(crate) abort: Option<&'a ParallelAbort>,
}

pub(crate) struct LibtestRun {
    pub(crate) captured: CapturedOutput,
    pub(crate) outcome: ExecutionOutcome,
    pub(crate) hung: Option<HungTest>,
    /// Time from cargo spawn to its `Finished` stderr line.
    pub(crate) build_elapsed: Option<Duration>,
    /// Tests the tracker observed running to completion.
    pub(crate) completed: Vec<(String, Duration)>,
    /// Tests whose start was observed but whose result was not.
    pub(crate) in_flight: Vec<String>,
    /// The stdout drain returned on its own at EOF with no unframed tail:
    /// every line the run wrote was forwarded.
    pub(crate) stdout_clean_eof: bool,
}

/// What a run's stdout drain hands its caller.
pub(crate) enum StdoutEvent<'a, T: ?Sized = str> {
    /// One forwarded line.
    Line(&'a T),
    /// The build stream is complete: a shim arrived on the run's gate and
    /// the pipe was then found empty, so every line cargo wrote before
    /// spawning it came first. Delivered at most once, only with a gate.
    /// `partial` is set when bytes after the last line feed were unframed.
    Drained { partial: bool },
}

#[cfg(test)]
thread_local! {
    static SETUP_PID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Keep the group registered until the wait owner has finished. Startup
/// errors propagate cleanup failures, and unwinding still attempts the reap.
struct PendingGroup<'a> {
    console: &'a ConsoleSession,
    child: &'a mut std::process::Child,
    handle: &'a LeaderHandle,
    cancel: &'a AtomicBool,
    presentation: &'a AtomicBool,
    session: Option<&'a harness_shim::Session>,
    armed: bool,
}

impl PendingGroup<'_> {
    fn setup<T>(
        &mut self,
        program: &crate::error::Program,
        setup: impl FnOnce(&mut std::process::Child) -> Result<T, DevError>,
    ) -> Result<T, DevError> {
        #[cfg(test)]
        SETUP_PID.set(self.child.id());
        let result = setup(self.child);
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
        if let Some(session) = self.session {
            session.cancel_drains();
        }
        self.handle
            .kill_and_reap(self.console, self.child)
            .map(|_| ())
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

enum StdoutPresentation {
    Line(Vec<u8>),
    Drained { partial: bool },
}

enum StderrPresentation {
    Line(Vec<u8>),
    Built(Duration),
}

/// The `--target` triple on a cargo argv, before the `--` that hands the rest
/// to libtest. A forwarded `--target` disables the shim, so only the sweep's
/// single generated target reaches this scan.
fn cargo_target<'a>(args: &[&'a str]) -> Option<&'a str> {
    let cargo_side = args
        .iter()
        .position(|a| *a == "--")
        .map_or(args, |end| &args[..end]);
    cargo_side
        .iter()
        .enumerate()
        .find_map(|(i, arg)| match arg.strip_prefix("--target") {
            Some("") => cargo_side.get(i + 1).copied(),
            Some(rest) => rest.strip_prefix('='),
            None => None,
        })
}

/// Run one libtest invocation. Cargo and direct launches share process
/// lifecycle, JSON observation, the watchdog, drains, cancellation and
/// outcome reduction. Reconstructed human text is captured for display only.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_libtest<Out, Err, Fin>(
    console: &ConsoleSession,
    launch: Launch<'_>,
    invocation: LibtestInvocation<'_>,
    ceilings: Ceilings,
    observe: &Observe,
    mut forward_stdout_line: Out,
    forward_stderr_line: Err,
    on_build_finished: Fin,
) -> Result<LibtestRun, DevError>
where
    Out: FnMut(&str) + Send + 'static,
    Err: FnMut(&str) + Send + 'static,
    Fin: FnOnce(Duration) + Send + 'static,
{
    run_libtest_with_stdout_cancel(
        console,
        launch,
        invocation,
        ceilings,
        observe,
        move |event, _| {
            if let StdoutEvent::Line(line) = event {
                forward_stdout_line(line);
            }
        },
        forward_stderr_line,
        on_build_finished,
    )
}

/// Like `run_libtest`, with the presentation cancellation flag available to a
/// stdout callback that waits for work on another thread.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_libtest_with_stdout_cancel<Out, Err, Fin>(
    console: &ConsoleSession,
    launch: Launch<'_>,
    invocation: LibtestInvocation<'_>,
    ceilings: Ceilings,
    observe: &Observe,
    mut forward_stdout_line: Out,
    mut forward_stderr_line: Err,
    on_build_finished: Fin,
) -> Result<LibtestRun, DevError>
where
    Out: FnMut(StdoutEvent<'_>, &AtomicBool) + Send + 'static,
    Err: FnMut(&str) + Send + 'static,
    Fin: FnOnce(Duration) + Send + 'static,
{
    observe.run_observed(
        console,
        launch,
        invocation,
        ceilings,
        move |event, cancel| match event {
            StdoutEvent::Line(line) => {
                forward_stdout_line(StdoutEvent::Line(&super::line_text(line)), cancel);
            }
            StdoutEvent::Drained { partial } => {
                forward_stdout_line(StdoutEvent::Drained { partial }, cancel);
            }
        },
        move |line| forward_stderr_line(&super::line_text(line)),
        on_build_finished,
        |_| {},
    )
}

impl Observe {
    /// Deliver completed tracker rows after the drains settle, even when
    /// interruption takes precedence over returning the invocation verdict.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_observed<Out, Err, Fin>(
        &self,
        console: &ConsoleSession,
        launch: Launch<'_>,
        invocation: LibtestInvocation<'_>,
        ceilings: Ceilings,
        forward_stdout_line: Out,
        forward_stderr_line: Err,
        on_build_finished: Fin,
        on_completed: impl FnOnce(&[(String, Duration)]),
    ) -> Result<LibtestRun, DevError>
    where
        Out: FnMut(StdoutEvent<'_, [u8]>, &AtomicBool) + Send + 'static,
        Err: FnMut(&[u8]) + Send + 'static,
        Fin: FnOnce(Duration) + Send + 'static,
    {
        run_with_completion(
            console,
            launch,
            invocation,
            ceilings,
            self,
            forward_stdout_line,
            forward_stderr_line,
            on_build_finished,
            on_completed,
        )
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_with_completion<Out, Err, Fin>(
    console: &ConsoleSession,
    launch: Launch<'_>,
    invocation: LibtestInvocation<'_>,
    ceilings: Ceilings,
    observe: &Observe,
    mut forward_stdout_line: Out,
    mut forward_stderr_line: Err,
    on_build_finished: Fin,
    on_completed: impl FnOnce(&[(String, Duration)]),
) -> Result<LibtestRun, DevError>
where
    Out: FnMut(StdoutEvent<'_, [u8]>, &AtomicBool) + Send + 'static,
    Err: FnMut(&[u8]) + Send + 'static,
    Fin: FnOnce(Duration) + Send + 'static,
{
    let LibtestInvocation {
        args,
        cwd,
        state_root,
        env,
        context,
        abort,
    } = invocation;
    let rendered_args = args.render(launch);
    let args: Vec<&str> = rendered_args.iter().map(String::as_str).collect();
    let args = args.as_slice();
    let shim = !matches!(observe.shim, ShimMode::Off);
    if shim && launch != Launch::Cargo {
        return Err(DevError::Build(
            "the harness shim is a cargo runner and cannot isolate a directly executed binary"
                .into(),
        ));
    }
    let strict = match &observe.shim {
        ShimMode::Strict(plan) => Some(plan.clone()),
        _ => None,
    };

    let start = Instant::now();
    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let activity = super::deadline::Activity::shared(start, ceilings.per_test);
    let tracker = Arc::new(Mutex::new(TestTracker::tracking(Arc::clone(&activity))));
    let done = Arc::new(Doorbell::default());
    let hung = Arc::new(Mutex::new(None::<HungTest>));
    let outcome = Arc::new(Mutex::new(ExecutionOutcome::default()));
    let downstream = observe.sink.clone();
    let outcome_sink = Arc::clone(&outcome);
    let sink: ObservationSink = Arc::new(move |observation: Observation| {
        if let Ok(mut reduced) = outcome_sink.lock() {
            reduced.observe(&observation);
        }
        downstream
            .as_ref()
            .is_some_and(|downstream| downstream(observation))
    });
    let primary_source = if launch == Launch::Cargo {
        StreamSource::Cargo
    } else {
        StreamSource::Process
    };
    let primary = StreamTap::new(&sink, primary_source);
    // Create the socket and runner environment before there is a child.
    // The acceptor starts only after the spawned group's registration.
    let session = shim
        .then(|| {
            harness_shim::Session::new(
                console,
                Arc::clone(&stdout_buf),
                Some(Arc::clone(&sink)),
                strict.clone(),
                observe.gate.clone(),
                context.clone(),
                Arc::clone(&activity),
            )
        })
        .transpose()?;

    let runner_env;
    let target_runner_env;
    let socket_env;
    let rustdoc_env;
    let mut cargo_env: Vec<(&str, &str)> = match env {
        LibtestEnv::Cargo(pairs) => pairs.to_vec(),
        LibtestEnv::Direct(_) => Vec::new(),
    };
    if strict.is_some() {
        cargo_env.push((HARNESS_STRICT_ENV, "1"));
    }
    if let Some(session) = &session {
        let host = observe.shim_host.as_deref().ok_or_else(|| {
            DevError::Internal("the shim was requested without an approved host triple".into())
        })?;
        let runner = format!(
            "{} {}",
            harness_shim::own_exe().display(), // display-contract: Cargo runner environment value
            harness_shim::RUNNER_ARG
        );
        // Under `--target` cargo runs the target's test binaries through the
        // triple's runner and host units (a proc-macro's test harness)
        // through the host's, so the shim stands in for both.
        target_runner_env = cargo_target(args)
            .filter(|triple| *triple != host)
            .map(|triple| (crate::rustflags::runner_env_var(triple), runner.clone()));
        runner_env = (crate::rustflags::runner_env_var(host), runner);
        socket_env = session.socket();
        rustdoc_env = session.rustdoc();
        cargo_env.push((&runner_env.0, &runner_env.1));
        if let Some((key, value)) = &target_runner_env {
            cargo_env.push((key, value));
        }
        cargo_env.push((HARNESS_SOCKET_ENV, &socket_env));
        if observe.gate.is_some() {
            // A shim that cannot get a verdict from a gated session must not
            // run ahead of the build comparison, in either mode.
            cargo_env.push((HARNESS_GATED_ENV, "1"));
        }
        cargo_env.push((RUSTDOC_ENV, &rustdoc_env));
    }

    // Command::spawn returns the PID only after exec. Catch a stop before
    // starting the fork, then check it as soon as the group is registered.
    if abort.is_some_and(ParallelAbort::sibling_expired) {
        return Err(DevError::Interrupted);
    }
    let _signals = crate::shutdown::SigtermGuard::install(console);
    let (mut child, leader, program) = match (launch, env) {
        (Launch::Cargo, LibtestEnv::Cargo(_)) => (
            spawn_cargo_process_group(console, args, cwd, &cargo_env, &context)?,
            Leader::Cargo,
            "cargo".into(),
        ),
        (Launch::Direct { program }, LibtestEnv::Direct(pairs)) => (
            spawn_direct_process_group(console, program, args, cwd, pairs, &context)?,
            Leader::TestBinary,
            harness_program(program),
        ),
        _ => {
            return Err(DevError::Internal(
                "libtest launch and environment disagree".into(),
            ));
        }
    };
    let (handle, reaper) = LeaderHandle::register(console, &child);
    let handle = Arc::new(handle);
    let cancel = Arc::new(AtomicBool::new(false));
    let presentation_cancel = Arc::new(AtomicBool::new(false));
    let mut pending = PendingGroup {
        console,
        child: &mut child,
        handle: &handle,
        cancel: &cancel,
        presentation: &presentation_cancel,
        session: session.as_ref(),
        armed: true,
    };
    let (
        stdout_presenter,
        stderr_presenter,
        stdout_thread,
        stderr_thread,
        watchdog_thread,
        presentation_overflow,
        build_elapsed,
    ) = pending.setup(&program, |child| {
        if crate::shutdown::should_unwind() || context.stop.is_requested() {
            return Err(DevError::Interrupted);
        }
        if let Some(session) = &session {
            session.set_cargo_pid(child.id());
        }
        let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err(DevError::Build(format!("{program} output was not piped")));
        };
        if let Some(session) = &session {
            session.run_acceptor(console)?;
        }
        let presentation_overflow = Arc::new(AtomicBool::new(false));
        let (stdout_forward, stdout_presenter) = present(
            format!("{program} stdout presentation"),
            &presentation_cancel,
            &presentation_overflow,
            move |event, cancel| match event {
                StdoutPresentation::Line(line) => {
                    forward_stdout_line(StdoutEvent::Line(&line), cancel);
                }
                StdoutPresentation::Drained { partial } => {
                    forward_stdout_line(StdoutEvent::Drained { partial }, cancel);
                }
            },
        )?;
        let mut on_build_finished = Some(on_build_finished);
        let (stderr_forward, stderr_presenter) = present(
            format!("{program} stderr presentation"),
            &presentation_cancel,
            &presentation_overflow,
            move |event, _| match event {
                StderrPresentation::Line(line) => forward_stderr_line(&line),
                StderrPresentation::Built(elapsed) => {
                    if let Some(callback) = on_build_finished.take() {
                        callback(elapsed);
                    }
                }
            },
        )?;

        let stdout_buf_t = Arc::clone(&stdout_buf);
        let tracker_t = Arc::clone(&tracker);
        let cancel_t = Arc::clone(&cancel);
        let stdout_tap = Some(primary.clone());
        let boundary = observe.gate.clone();
        let stdout_thread = worker::start("stdout", move || {
            drain_libtest_json(
                stdout_pipe,
                &stdout_buf_t,
                &tracker_t,
                &cancel_t,
                stdout_tap,
                boundary.as_deref(),
                |line| stdout_forward(StdoutPresentation::Line(line.to_owned())),
                |partial| stdout_forward(StdoutPresentation::Drained { partial }),
            )
        })?;

        let build_elapsed = Arc::new(Mutex::new(None::<Duration>));
        let build_elapsed_t = Arc::clone(&build_elapsed);
        let stderr_buf_t = Arc::clone(&stderr_buf);
        let cancel_t = Arc::clone(&cancel);
        let cargo_stderr = launch == Launch::Cargo;
        let stderr_thread = worker::start("stderr", move || {
            drain_stderr(
                stderr_pipe,
                &stderr_buf_t,
                &cancel_t,
                |line| stderr_forward(StderrPresentation::Line(line)),
                start,
                cargo_stderr.then_some(|elapsed| {
                    if let Ok(mut slot) = build_elapsed_t.lock() {
                        *slot = Some(elapsed);
                    }
                    stderr_forward(StderrPresentation::Built(elapsed));
                }),
            )
        })?;

        let watchdog_thread = if let Some(session) = &session {
            session.watchdog(
                console,
                state_root.to_path_buf(),
                Arc::clone(&handle),
                Arc::clone(&tracker),
                Arc::clone(&hung),
                &ceilings,
                start,
                Some(primary.clone()),
            )
        } else {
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
                    &console, state_root, handle, leader, tracker, done, hung, ceilings, start,
                    tap, abort,
                );
            })
        }?;

        Ok((
            stdout_presenter,
            stderr_presenter,
            stdout_thread,
            stderr_thread,
            watchdog_thread,
            presentation_overflow,
            build_elapsed,
        ))
    })?;

    let waited = wait_child(console, pending.child, &handle, &program, abort, &context);
    pending.armed = false;
    drop(pending);
    drop(reaper);
    if let Some(session) = &session {
        session.stop_watchdog();
    } else {
        done.finish(&activity);
    }
    if waited.is_err() {
        cancel.store(true, Ordering::Release);
        presentation_cancel.store(true, Ordering::Release);
    }
    let settled_at = Instant::now();
    let shim_result = session.as_ref().map_or(Ok(()), |session| {
        if waited.is_ok() {
            session.settle();
        } else {
            session.cancel_drains();
        }
        session.finish(console)
    });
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
    let (status, stopped, cancelled) = waited?;
    shim_result?;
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
    let snapshot = snapshot.map(|(mut completed, mut in_flight)| {
        if let Some(session) = &session {
            let (harness_completed, harness_in_flight) = session.totals();
            completed.extend(harness_completed);
            in_flight.extend(harness_in_flight);
        }
        on_completed(&completed);
        (completed, in_flight)
    });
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
    let stdout_clean_eof = match stdout_result {
        DrainEnd::Finished(Ok(clean)) => clean,
        DrainEnd::Finished(Err(error)) => {
            console.detail(&format!("{program} stdout read failed: {error}"));
            false
        }
        _ => {
            return Err(DevError::Build(format!(
                "{program} stdout capture did not finish"
            )));
        }
    };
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
    let build_elapsed = build_elapsed
        .lock()
        .map_err(|_| DevError::Build("build_elapsed mutex poisoned".into()))?
        .take();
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
        build_elapsed,
        completed,
        in_flight,
        stdout_clean_eof,
    })
}

/// Every reap and every runner-side group signal of this leader goes through
/// `handle`, so a watchdog on the numeric fallback never signals a reaped
/// leader's number.
fn wait_child(
    console: &ConsoleSession,
    child: &mut std::process::Child,
    handle: &LeaderHandle,
    program: &crate::error::Program,
    abort: Option<&ParallelAbort>,
    context: &RunContext,
) -> Result<(std::process::ExitStatus, bool, bool), DevError> {
    // Exit wakes the wait through the leader's pidfd; the poll interval only
    // bounds how late a stop or a sibling's abort is noticed. Without a pidfd
    // (an old kernel) the wait falls back to sleeping the interval.
    let mut observed_child = false;
    loop {
        match handle.try_reap(child) {
            Ok(Some(status)) => return Ok((status, context.stop.is_requested(), false)),
            Ok(None) => {
                observed_child = true;
                let stopped = context.stop.is_requested();
                let cancelled = abort.is_some_and(ParallelAbort::sibling_expired);
                if stopped || cancelled {
                    return handle
                        .kill_and_reap(console, child)
                        .map(|status| (status, stopped, cancelled && !stopped))
                        .map_err(|failure| wait_error(program, failure));
                }
                let wait = handle
                    .reap_wait(WATCHDOG_POLL)
                    .map_err(|failure| wait_error(program, failure))?;
                handle.wait_exit(console, wait);
            }
            Err(error) => {
                return Err(cleanup_failed_wait(
                    console,
                    child,
                    handle,
                    program,
                    observed_child,
                    error,
                ));
            }
        }
    }
}

fn cleanup_failed_wait(
    console: &ConsoleSession,
    child: &mut std::process::Child,
    handle: &LeaderHandle,
    program: &crate::error::Program,
    observed_child: bool,
    error: std::io::Error,
) -> DevError {
    // ECHILD ends ownership of the number. For other faults, get a fresh
    // ownership observation before using the handle's numeric fallback.
    let retried = (error.raw_os_error() != Some(libc::ECHILD)).then(|| handle.try_reap(child));
    match retried {
        Some(Ok(None)) => {
            if let Err(failure) = handle.kill_and_reap(console, child) {
                console.detail(&format!("previous wait for {program} failed: {error}"));
                return wait_error(program, failure);
            }
        }
        Some(Ok(Some(_))) => handle.signal_group_after_wait_error(console),
        _ if observed_child => handle.signal_group_after_wait_error(console),
        _ => {
            // The orphan sweep can still find survivors through the run token.
        }
    }
    wait_error(
        program,
        child_wait::wait_error("try_wait", child.id(), error),
    )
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
    let failure = child_wait::wait_error("try_wait", 42, std::io::Error::other("failed"));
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
fn poll_listing(
    started: Instant,
    wall: Duration,
    mut try_wait: impl FnMut() -> std::io::Result<Option<std::process::ExitStatus>>,
    stopped: impl Fn() -> bool,
    now: impl Fn() -> Instant,
    sleep: impl Fn(Duration),
) -> std::io::Result<ListingExit> {
    loop {
        if let Some(status) = try_wait()? {
            return Ok(ListingExit::Reaped(status));
        }
        if stopped() {
            return Ok(ListingExit::Interrupted);
        }
        let left = wall.saturating_sub(now().saturating_duration_since(started));
        if left.is_zero() {
            return Ok(ListingExit::TimedOut);
        }
        sleep(LISTING_POLL.min(left));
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
        start,
        wall,
        || Ok(None),
        || false,
        || now.get(),
        |wait| {
            assert_eq!(wait, LISTING_POLL);
            now.set(now.get() + wait);
        },
    )?;
    assert_eq!(result, ListingExit::TimedOut);
    assert_eq!(now.get(), start + wall);

    let status = std::process::ExitStatus::from_raw(0);
    let result = poll_listing(
        start,
        wall,
        || Ok(Some(status)),
        || true,
        || now.get(),
        |_| {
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
    let start = Instant::now();
    // As in run_libtest, keep a request that lands before registration.
    let _signals = crate::shutdown::SigtermGuard::install(console);
    let mut child = spawn_direct_process_group(console, program, args, cwd, env, context)?;
    let program = harness_program(program);
    let (handle, reaper) = LeaderHandle::register(console, &child);
    let kill_and_reap = |child: &mut std::process::Child| {
        handle
            .kill_and_reap(console, child)
            .map_err(|failure| wait_error(&program, failure))
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let mut pending = PendingGroup {
        console,
        child: &mut child,
        handle: &handle,
        cancel: &cancel,
        presentation: &cancel,
        session: None,
        armed: true,
    };
    let (out_buf, out_thread, err_buf, err_thread) = pending.setup(&program, |child| {
        if crate::shutdown::should_unwind() || context.stop.is_requested() {
            return Err(DevError::Interrupted);
        }
        let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err(DevError::Build(format!("{program} output was not piped")));
        };
        let (out_buf, out_thread) = drain_to_buffer(stdout_pipe, Arc::clone(&cancel))?;
        let (err_buf, err_thread) = drain_to_buffer(stderr_pipe, Arc::clone(&cancel))?;
        Ok((out_buf, out_thread, err_buf, err_thread))
    })?;
    let mut observed_child = false;
    let polled = poll_listing(
        start,
        wall,
        || {
            let result = handle.try_reap(pending.child);
            observed_child |= matches!(result, Ok(None));
            result
        },
        || context.stop.is_requested(),
        Instant::now,
        |wait| handle.wait_exit(console, wait),
    );
    let timed_out = matches!(polled, Ok(ListingExit::TimedOut));
    let waited = match polled {
        Ok(ListingExit::Reaped(status)) => Ok(status),
        Ok(ListingExit::Interrupted) => {
            kill_and_reap(pending.child).and(Err(DevError::Interrupted))
        }
        Ok(ListingExit::TimedOut) => kill_and_reap(pending.child),
        Err(error) => Err(cleanup_failed_wait(
            console,
            pending.child,
            &handle,
            &program,
            observed_child,
            error,
        )),
    };
    pending.armed = false;
    drop(pending);
    drop(reaper);
    if waited.is_err() {
        cancel.store(true, Ordering::Release);
    }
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
    use super::{DrainEnd, cargo_target, present};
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
            Ceilings, Launch, LibtestArgs, LibtestEnv, LibtestInvocation, Observe, RunContext,
            StopSignal, run_libtest, run_listing,
        };
        let console = crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("test-runner", "worker_failure");
        let context = RunContext::new(StopSignal::new(|| false), |_| {});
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
                        env: LibtestEnv::Direct(&[]),
                        context: context.clone(),
                        abort: None,
                    },
                    Ceilings::shared_harness(),
                    &Observe::default(),
                    |_| {},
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

    #[test]
    fn cargo_target_reads_the_cargo_side_only() {
        assert_eq!(
            cargo_target(&[
                "test",
                "--target",
                "x86_64-unknown-linux-musl",
                "--",
                "--target",
                "x"
            ]),
            Some("x86_64-unknown-linux-musl")
        );
        assert_eq!(
            cargo_target(&["test", "--target=aarch64-apple-darwin"]),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(cargo_target(&["test", "--target-dir", "/t"]), None);
        assert_eq!(cargo_target(&["test", "--", "--target", "x"]), None);
    }
}
