//! The `brokkr serve` supervisor: the detached brokkr process that owns one
//! generation's server for its whole life.
//!
//! The launcher spawns the brokkr executable itself with [`SUPERVISOR_ARG`],
//! the entry's path and the inherited descriptor holding the entry's flock
//! (`process::spawn::spawn_detached`, which has already put it in its own
//! session and out of the hold's cgroup). `main` routes that invocation here
//! before detection, parsing, history or any lock: the supervisor is no
//! command and takes no hold.
//!
//! Its order is the protocol `super::registry` relies on:
//!
//! 1. Re-mark the flock descriptor close-on-exec, so the server never
//!    inherits it; a failure aborts before anything runs.
//! 2. Install the stop handling, in the mode where a repeated signal stays a
//!    request (`shutdown::never_escalate`), and only then publish its own
//!    identity: a stopper that read the identity always finds the handler.
//! 3. Spawn the server as its own process-group leader, dying with the
//!    supervisor (parent-death SIGKILL), with the stored launch environment
//!    and a merged output pipe drained into the generation log.
//! 4. Supervise it until it exits or a stop arrives. Send SIGKILL to the
//!    group before reaping the leader, using only the retained pidfd if
//!    waiting failed (`output::child::supervise_group_leader`).
//! 5. Sweep the generation's remaining carriers, finish the log, record
//!    the ending, and exit, freeing the flock.

use crate::output::ConsoleSession;
use std::ffi::OsString;
use std::io::{PipeWriter, Read as _};
use std::os::fd::{AsRawFd as _, RawFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::output::{self, Ending};

use super::log::Pump;
use super::registry::{self, Phase, State};

/// `argv[1]` of a supervisor invocation. Not a word any command takes.
pub(crate) const SUPERVISOR_ARG: &str = "--brokkr-serve-supervisor";
pub(super) const EXIT_FILE: &str = "exit.json";

/// A recognised supervisor marker owns its errors, including malformed
/// protocol arguments. Reserve stdout before validating the descriptor.
pub(crate) fn run_invocation(console: &ConsoleSession, args: &[OsString]) -> i32 {
    // Stdout is a one-byte notification pipe when readiness was requested.
    // The common output renderer sends all supervisor diagnostics, including
    // the server's ending notice, to stderr.
    console.reserve_stdout();
    let result = match args {
        [entry, fd] => fd
            .to_str()
            .and_then(|fd| fd.parse::<RawFd>().ok())
            .filter(|&fd| fd >= 0)
            .ok_or_else(|| "invalid serve supervisor flock descriptor".to_owned())
            .and_then(|fd| run(console, Path::new(entry), fd)),
        _ => Err("serve supervisor requires an entry path and flock descriptor".to_owned()),
    };
    match result {
        Ok(()) => 0,
        Err(message) => {
            console.error(&message);
            1
        }
    }
}

fn run(console: &ConsoleSession, entry: &Path, fd: RawFd) -> Result<(), String> {
    // 1. The flock stays with this process alone.
    // SAFETY: fcntl on a descriptor number this process was handed; it
    // touches only descriptor flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(format!(
            "cannot keep the serve flock from the server: {}",
            std::io::Error::last_os_error()
        ));
    }
    let dir = entry
        .parent()
        .ok_or_else(|| "the serve entry has no directory".to_owned())?;
    let token = entry
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(crate::lockfile::RunToken::parse)
        .ok_or_else(|| "the serve entry is not named by a token".to_owned())?;
    let found = registry::read_entry(dir, &token)
        .map_err(|e| format!("cannot read the serve entry: {e}"))?
        .ok_or_else(|| "the serve entry is gone".to_owned())?;
    let intent = found
        .intent
        .ok_or_else(|| "the serve entry holds no complete record".to_owned())?;

    // 2. Stop handling first, then the identity stoppers act on.
    crate::shutdown::never_escalate();
    let guard = crate::shutdown::SigtermGuard::install(console);
    let me = crate::process::ProcStat::read_self()
        .map_err(|e| format!("cannot read this process's identity: {e}"))?
        .identity();
    let mut state = State {
        supervisor: me,
        server: None,
        phase: Phase::Supervising,
    };
    registry::write_state(console, dir, &token, &state)
        .map_err(|e| format!("cannot publish the supervisor's state: {e}"))?;
    if crate::shutdown::should_unwind() {
        return Ok(());
    }

    // 3. The server.
    let mut ready = Vec::new();
    std::io::stdin()
        .read_to_end(&mut ready)
        .map_err(|e| format!("cannot read the serve readiness pattern: {e}"))?;
    // Keep output and the exit record in this generation if its root moves.
    let generation = std::fs::File::open(&intent.generation)
        .map_err(|e| format!("cannot open the serve generation: {e}"))?;
    let generation_path = PathBuf::from(format!("/proc/self/fd/{}", generation.as_raw_fd()));
    let (reader, writer) =
        std::io::pipe().map_err(|e| format!("cannot create the server's output pipe: {e}"))?;
    let pump = Pump::start(console, &generation_path, reader, &ready)
        .map_err(|e| format!("cannot start the serve log: {e}"))?;
    let child = match spawn_server(console, &intent, &guard, writer) {
        Ok(child) => child,
        Err(e) => {
            finish_log(console, pump);
            return Err(e.to_string());
        }
    };
    let server_pid = crate::process::Pid::new(child.id());
    state.server = server_pid
        .and_then(|pid| crate::process::ProcStat::read(pid).ok())
        .map(|stat| stat.identity());
    state.phase = Phase::Serving;
    let published = registry::write_state(console, dir, &token, &state);

    // 4. Supervise. A state that could not be published still leaves the
    // server supervised; a stop then finds the supervisor by its first state.
    let ending = crate::output::child::supervise_group_leader(
        console,
        child,
        crate::shutdown::ChildIsolation::ProcessGroup(&guard),
        intent.grace,
    );

    // 5. Mark the end before the carrier sweep and final pipe drain. Even
    // when publication fails, the readiness pipe carries only server matches.
    state.phase = Phase::Ended;
    let ended = registry::write_state(console, dir, &token, &state);
    let left =
        match super::carriers::sweep(console, token.as_str(), super::carriers::Exempt::Nothing) {
            super::carriers::Scan::Known(left) => left.len().to_string(),
            super::carriers::Scan::Unknown(why) => format!("unknown ({why})"),
        };
    finish_log(console, pump);
    if let Err(e) = write_ending(console, &generation_path, &ending) {
        console.warn(&format!("cannot record the server's ending: {e}"));
    }
    console.serve_msg(&format!(
        "server ended ({}); processes still carrying its token: {left}",
        describe(&ending)
    ));
    if let Err(e) = published {
        console.warn(&format!("cannot publish the server's state: {e}"));
    }
    if let Err(e) = ended {
        return Err(format!("cannot publish the server's ended state: {e}"));
    }
    Ok(())
}

fn finish_log(console: &ConsoleSession, pump: Pump) {
    if let Err(e) = pump.finish() {
        console.warn(&format!("cannot finish reading the server's output: {e}"));
    }
}

fn describe(ending: &Ending) -> String {
    match ending {
        Ending::Exited(code) => format!("exit code {code}"),
        Ending::Signalled(signal) => format!("signal {signal}"),
        Ending::Interrupted => "stopped".to_owned(),
        Ending::WaitFailed(why) => format!("wait failed: {why}"),
        Ending::StopMarker(marker) => format!("stop marker {marker}"),
        Ending::Deadline(limit) => format!("deadline after {}", output::format_duration(*limit)),
    }
}

fn write_ending(
    console: &ConsoleSession,
    generation: &Path,
    ending: &Ending,
) -> std::io::Result<()> {
    let record = match ending {
        Ending::Exited(code) => serde_json::json!({"kind": "exited", "code": code}),
        Ending::Signalled(signal) => serde_json::json!({"kind": "signalled", "signal": signal}),
        Ending::Interrupted => serde_json::json!({"kind": "interrupted"}),
        Ending::WaitFailed(why) => {
            serde_json::json!({"kind": "wait_failed", "reason": why.to_string()})
        }
        Ending::StopMarker(marker) => serde_json::json!({"kind": "stop_marker", "marker": marker}),
        Ending::Deadline(limit) => serde_json::json!({
            "kind": "deadline",
            "seconds": limit.as_secs(),
            "nanoseconds": limit.subsec_nanos()
        }),
    };
    let mut bytes = serde_json::to_vec(&record)?;
    bytes.push(b'\n');
    crate::atomic_write::replace_no_follow(console, &generation.join(EXIT_FILE), &bytes, None)
}

fn spawn_server(
    console: &ConsoleSession,
    intent: &registry::Intent,
    guard: &crate::shutdown::SigtermGuard,
    writer: PipeWriter,
) -> Result<std::process::Child, crate::error::DevError> {
    let env = crate::launch::probed::load_env(&intent.generation.join(super::LAUNCH_ENV_FILE))?;
    let err = writer
        .try_clone()
        .map_err(super::io("cannot share the server's output pipe"))?;
    let args: Vec<&str> = intent.args.iter().map(String::as_str).collect();
    let mut cmd = crate::process::spawn::ChildPolicy::full_env(
        &intent.program,
        &args,
        Some(&intent.cwd),
        &env,
        crate::shutdown::ChildIsolation::ProcessGroup(guard),
    );
    cmd.inner.stdin(Stdio::null()).stdout(writer).stderr(err);
    crate::shutdown::die_with_parent(&mut cmd.inner);
    crate::process::spawn::spawn_full_env(console, cmd, None)
}
