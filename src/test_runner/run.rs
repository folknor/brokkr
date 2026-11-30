//! The shared cargo/direct libtest runner and the test-listing runner.

use crate::output::ConsoleSession;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::child_env::{HARNESS_GATED_ENV, HARNESS_SOCKET_ENV, HARNESS_STRICT_ENV, RUSTDOC_ENV};

use super::harness_shim;
use super::procgroup::Drain;
use super::{
    BuildGate, Ceilings, Doorbell, ExecutionOutcome, HungTest, KillCause, LeaderHandle, LibtestEnv,
    ObsEvent, Observation, ObservationSink, RunContext, StderrCaptureLoss, StreamEnd, StreamSource,
    StreamTap, StrictPlan, TestTracker, WATCHDOG_POLL, clone_buffer, clone_hung,
    drain_libtest_json, drain_stderr, drain_to_buffer, join_drains, spawn_cargo_process_group,
    spawn_direct_process_group, watchdog_loop,
};
use crate::error::DevError;
use crate::output::{CapturedOutput, Ending};

crate::policy::declare! {
    LISTING_POLICIES in "src/test_runner/run.rs" {
        const LISTING_POLL: Milliseconds = 10;
            "Direct harness listing exit poll interval";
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

/// Per-invocation process inputs shared by all libtest lanes.
pub(crate) struct LibtestInvocation<'a> {
    pub(crate) args: super::LibtestArgs,
    pub(crate) cwd: &'a Path,
    pub(crate) state_root: &'a Path,
    pub(crate) env: LibtestEnv<'a>,
    pub(crate) context: RunContext,
    /// Set by the parallel lane when a sibling exceeds its budget.
    pub(crate) abort: Option<&'a AtomicBool>,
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
pub(crate) enum StdoutEvent<'a> {
    /// One forwarded line.
    Line(&'a str),
    /// The build stream is complete: a shim arrived on the run's gate and
    /// the pipe was then found empty, so every line cargo wrote before
    /// spawning it came first. Delivered at most once, only with a gate.
    /// `partial` is set when bytes after the last line feed were unframed.
    Drained { partial: bool },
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

/// Like `run_libtest`, with the drain's cancellation flag available to a
/// stdout callback that waits for work on another thread.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn run_libtest_with_stdout_cancel<Out, Err, Fin>(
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
    Out: FnMut(StdoutEvent<'_>, &AtomicBool) + Send + 'static,
    Err: FnMut(&str) + Send + 'static,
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
    let tracker = Arc::new(Mutex::new(TestTracker::default()));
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
    let session = shim
        .then(|| {
            harness_shim::Session::new(
                console,
                Arc::clone(&stdout_buf),
                Some(Arc::clone(&sink)),
                strict.clone(),
                observe.gate.clone(),
                context.clone(),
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
    let _signals = crate::shutdown::SigtermGuard::install(console);
    let (mut child, leader, program) = match (launch, env) {
        (Launch::Cargo, LibtestEnv::Cargo(_)) => (
            spawn_cargo_process_group(console, args, cwd, &cargo_env, &context)?,
            Leader::Cargo,
            "cargo",
        ),
        (Launch::Direct { program }, LibtestEnv::Direct(pairs)) => (
            spawn_direct_process_group(console, program, args, cwd, pairs, &context)?,
            Leader::TestBinary,
            program,
        ),
        _ => {
            return Err(DevError::Internal(
                "libtest launch and environment disagree".into(),
            ));
        }
    };
    let leader_pid = child.id();
    // Before any reap, so its pidfd names this leader.
    let handle = Arc::new(LeaderHandle::new(&child));
    let reaper = handle.register_reaper(console);
    // A setup failure from here on kills and reaps the spawned group
    // through its handle before returning, so nothing is left running.
    let abandon = |child: &mut std::process::Child| {
        handle.signal_group(libc::SIGKILL);
        handle.reap(console, child).ok();
    };
    if crate::shutdown::should_unwind() || context.stop.is_requested() {
        abandon(&mut child);
        return Err(DevError::Interrupted);
    }
    if let Some(session) = &session {
        session.set_cargo_pid(leader_pid);
    }
    let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        abandon(&mut child);
        return Err(DevError::Build(format!("{program} output was not piped")));
    };
    if let Some(session) = &session
        && let Err(error) = session.run_acceptor(console)
    {
        abandon(&mut child);
        return Err(error);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let stdout_buf_t = Arc::clone(&stdout_buf);
    let tracker_t = Arc::clone(&tracker);
    let cancel_t = Arc::clone(&cancel);
    let stdout_tap = Some(primary.clone());
    let clean_eof = Arc::new(AtomicBool::new(false));
    let clean_eof_t = Arc::clone(&clean_eof);
    let boundary = observe.gate.clone();
    let stdout_thread = thread::spawn(move || {
        let forward = std::cell::RefCell::new(&mut forward_stdout_line);
        let clean = drain_libtest_json(
            stdout_pipe,
            &stdout_buf_t,
            &tracker_t,
            &cancel_t,
            stdout_tap,
            boundary.as_deref(),
            |line| (forward.borrow_mut())(StdoutEvent::Line(line), &cancel_t),
            |partial| (forward.borrow_mut())(StdoutEvent::Drained { partial }, &cancel_t),
        );
        // Only on the drain's own return: a panic leaves the end unclean.
        clean_eof_t.store(clean, Ordering::Release);
    });

    let build_elapsed = Arc::new(Mutex::new(None::<Duration>));
    let build_elapsed_t = Arc::clone(&build_elapsed);
    let stderr_buf_t = Arc::clone(&stderr_buf);
    let cancel_t = Arc::clone(&cancel);
    let stderr_tap = primary.clone();
    let program_t = program.to_owned();
    let stderr_console = console.clone();
    let cargo_stderr = launch == Launch::Cargo;
    let stderr_thread = thread::spawn(move || {
        let capture = drain_stderr(
            stderr_pipe,
            &stderr_buf_t,
            &cancel_t,
            forward_stderr_line,
            start,
            cargo_stderr.then_some(move |elapsed| {
                if let Ok(mut slot) = build_elapsed_t.lock() {
                    *slot = Some(elapsed);
                }
                on_build_finished(elapsed);
            }),
        );
        if let Err(reason) = capture {
            stderr_console.detail(&format!("{program_t} stderr {reason}"));
            stderr_tap.emit(ObsEvent::StderrCaptureLost { reason });
        }
    });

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
        thread::spawn(move || {
            watchdog_loop(
                &console, state_root, handle, leader, tracker, done, hung, ceilings, start, tap,
            );
        })
    };

    let waited = wait_child(
        console,
        &mut child,
        &handle,
        program,
        abort,
        &context,
        |wait| {
            handle.wait_exit(console, wait);
        },
    );
    drop(reaper);
    if waited.is_err() {
        cancel.store(true, Ordering::Release);
    }
    if let Some(session) = &session {
        session.stop_watchdog();
    }
    if let Some(session) = &session {
        session.settle();
    }
    done.ring();
    if let Some(session) = &session {
        session.finish(console);
    }
    let stderr_label = format!("{program} stderr");
    let drains = join_drains(
        console,
        vec![
            Drain {
                label: format!("{program} stdout"),
                thread: stdout_thread,
            },
            Drain {
                label: stderr_label.clone(),
                thread: stderr_thread,
            },
        ],
        &cancel,
    );
    if drains
        .into_iter()
        .any(|(label, result)| label == stderr_label && result.is_err())
    {
        primary.emit(ObsEvent::StderrCaptureLost {
            reason: StderrCaptureLoss::DrainPanicked,
        });
    }
    watchdog_thread.join().ok();

    let (status, stopped, cancelled) = waited?;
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
    if stopped || context.stop.is_requested() {
        if !stopped {
            primary.emit(ObsEvent::Killed {
                cause: KillCause::Stopped,
                test: None,
            });
        }
        return Err(DevError::Interrupted);
    }

    let elapsed = start.elapsed();
    let stdout = clone_buffer(&stdout_buf, "stdout")?;
    let stderr = clone_buffer(&stderr_buf, "stderr")?;
    let hung = clone_hung(&hung)?;
    let build_elapsed = build_elapsed
        .lock()
        .map_err(|_| DevError::Build("build_elapsed mutex poisoned".into()))?
        .take();
    let (mut completed, mut in_flight) = tracker
        .lock()
        .map(|mut tracker| {
            let mut in_flight: Vec<String> = tracker.current.keys().cloned().collect();
            in_flight.sort();
            (std::mem::take(&mut tracker.completed), in_flight)
        })
        .map_err(|_| DevError::Build("test tracker mutex poisoned".into()))?;
    if let Some(session) = &session {
        let (harness_completed, harness_in_flight) = session.totals();
        completed.extend(harness_completed);
        in_flight.extend(harness_in_flight);
    }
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
        stdout_clean_eof: clean_eof.load(Ordering::Acquire),
    })
}

/// Every reap and every runner-side group signal of this leader goes through
/// `handle`, so a watchdog on the numeric fallback never signals a reaped
/// leader's number.
fn wait_child(
    console: &ConsoleSession,
    child: &mut std::process::Child,
    handle: &LeaderHandle,
    program: &str,
    abort: Option<&AtomicBool>,
    context: &RunContext,
    wait_exit: impl Fn(Duration),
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
                let cancelled = abort.is_some_and(|flag| flag.load(Ordering::SeqCst));
                if stopped || cancelled {
                    handle.signal_group(libc::SIGKILL);
                    return handle
                        .reap(console, child)
                        .map(|status| (status, stopped, cancelled && !stopped))
                        .map_err(|error| {
                            cleanup_failed_wait(
                                console,
                                child,
                                handle,
                                program,
                                observed_child,
                                error,
                            )
                        });
                }
                wait_exit(WATCHDOG_POLL);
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
    program: &str,
    observed_child: bool,
    error: std::io::Error,
) -> DevError {
    // ECHILD ends ownership of the number. For other faults, get a fresh
    // ownership observation before using the handle's numeric fallback.
    let retried = (error.raw_os_error() != Some(libc::ECHILD)).then(|| handle.try_reap(child));
    match retried {
        Some(Ok(None)) => {
            handle.signal_group(libc::SIGKILL);
            if child.kill().is_ok() {
                handle.reap(console, child).ok();
            }
        }
        Some(Ok(Some(_))) => handle.signal_group_after_wait_error(libc::SIGKILL),
        _ if observed_child => handle.signal_group_after_wait_error(libc::SIGKILL),
        _ => {
            // No wait established ownership after pidfd_open. The orphan
            // sweep can still find any survivors through the run token.
        }
    }
    DevError::Spawn {
        program: program.into(),
        error,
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
        if now().saturating_duration_since(started) >= wall {
            return Ok(ListingExit::TimedOut);
        }
        sleep(LISTING_POLL);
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
    let result = poll_listing(start, wall, || Ok(None), || false, || now.get(), |wait| {
        assert_eq!(wait, LISTING_POLL);
        now.set(now.get() + wait);
    })?;
    assert_eq!(result, ListingExit::TimedOut);
    assert_eq!(now.get(), start + wall);

    let status = std::process::ExitStatus::from_raw(0);
    let result = poll_listing(start, wall, || Ok(Some(status)), || true, || now.get(), |_| {
        unreachable!("the child has already exited");
    })?;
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
    let pgid = child.id();
    let pidfd = crate::process::pidfd::open_own(pgid).ok().map(Arc::new);
    let reaper =
        crate::shutdown::GroupReaper::register(console, pgid, pidfd.as_ref().map(Arc::clone));
    let kill_group = || {
        crate::process::pidfd::signal_owned_group(pgid, pidfd.as_deref(), libc::SIGKILL).ok();
    };
    if crate::shutdown::should_unwind() || context.stop.is_requested() {
        kill_group();
        child.wait().ok();
        return Err(DevError::Interrupted);
    }
    let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        kill_group();
        child.wait().ok();
        return Err(DevError::Build(format!("{program} output was not piped")));
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let (out_buf, out_thread) = drain_to_buffer(stdout_pipe, Arc::clone(&cancel));
    let (err_buf, err_thread) = drain_to_buffer(stderr_pipe, Arc::clone(&cancel));
    let spawn_err = |error| DevError::Spawn {
        program: program.into(),
        error,
    };
    let polled = poll_listing(
        start,
        wall,
        || child.try_wait(),
        || context.stop.is_requested(),
        Instant::now,
        thread::sleep,
    );
    let timed_out = matches!(polled, Ok(ListingExit::TimedOut));
    let waited = match polled {
        Ok(ListingExit::Reaped(status)) => Ok(status),
        Ok(ListingExit::Interrupted) => {
            kill_group();
            child.wait().ok();
            Err(DevError::Interrupted)
        }
        Ok(ListingExit::TimedOut) => {
            kill_group();
            child.wait().map_err(spawn_err)
        }
        Err(error) => {
            // ECHILD says the PID is no longer ours to signal by number.
            if error.raw_os_error() != Some(libc::ECHILD) {
                kill_group();
                child.wait().ok();
            }
            Err(spawn_err(error))
        }
    };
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
            Ok(StreamEnd::Eof) => {}
            Ok(StreamEnd::Cancelled) => unsettled = true,
            Ok(StreamEnd::ReadError) => {
                faults.push(format!("{label}: could not read complete output"));
            }
            Err(_) => {
                faults.push(format!("{label}: output drain panicked"));
            }
        }
    }
    if !faults.is_empty() {
        return Err(DevError::Build(faults.join("\n")));
    }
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
    use super::cargo_target;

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
