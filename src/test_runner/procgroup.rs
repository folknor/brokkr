//! Process-group setup, output drains, and low-level pipe/process mechanics.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
#[cfg(test)]
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::ChildStderr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::{HungTest, RunContext, StderrCaptureLoss, StreamEnd};
use crate::error::DevError;

/// Read `pipe` into a shared buffer on a new thread until EOF or `cancel`.
pub(super) fn drain_to_buffer<R>(
    mut pipe: R,
    cancel: Arc<AtomicBool>,
) -> (Arc<Mutex<Vec<u8>>>, thread::JoinHandle<StreamEnd>)
where
    R: Read + std::os::fd::AsRawFd + Send + 'static,
{
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let buf_t = Arc::clone(&buf);
    let handle = thread::spawn(move || {
        let mut chunk = [0_u8; 8192];
        loop {
            let n = match read_chunk(&mut pipe, &mut chunk, &cancel) {
                Chunk::Data(n) => n,
                Chunk::Eof => return StreamEnd::Eof,
                Chunk::Error => return StreamEnd::ReadError,
                Chunk::Cancelled => return StreamEnd::Cancelled,
            };
            let Ok(mut b) = buf_t.lock() else {
                return StreamEnd::ReadError;
            };
            b.extend_from_slice(&chunk[..n]);
        }
    });
    (buf, handle)
}

pub(super) fn spawn_cargo_process_group(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    context: &RunContext,
) -> Result<std::process::Child, DevError> {
    // The cargo spawn profile, naming the check phase in flight (if any) so a
    // `[cargo_env]` failure is attributed to it.
    ensure_group_can_start(context)?;
    let policy = crate::process::spawn::ChildPolicy::cargo_test(crate::cargo_env::current_phase());
    let cmd = policy.command(
        console,
        "cargo",
        args,
        Some(cwd),
        env,
        crate::shutdown::ChildIsolation::Inherit,
    )?;
    crate::disk_gate::check_prepared_cargo(console, cwd, args, &cmd)?;
    spawn_group(console, cmd)
}

/// Spawn a prebuilt harness with native environment values.
pub(super) fn spawn_direct_process_group(
    console: &ConsoleSession,
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &OsStr)],
    context: &RunContext,
) -> Result<std::process::Child, DevError> {
    ensure_group_can_start(context)?;
    let mut cmd = crate::process::spawn::ChildPolicy::plain_command(program);
    cmd.args(args).current_dir(cwd).envs(env.iter().copied());
    crate::process::spawn::ChildPolicy::test_process().apply_runtime_policy(console, &mut cmd);
    spawn_group(console, cmd.into())
}

fn ensure_group_can_start(context: &RunContext) -> Result<(), DevError> {
    // A queued binary or sweep must not start a group after its stop request.
    if context.stop.is_requested() {
        return Err(DevError::Interrupted);
    }
    Ok(())
}

fn spawn_group(
    console: &ConsoleSession,
    mut cmd: crate::process::spawn::PreparedCommand,
) -> Result<std::process::Child, DevError> {
    use std::os::unix::process::CommandExt as _;

    // Both runners register and reap this group from the spawning thread.
    crate::process::spawn::capture_stdio(&mut cmd);
    cmd.process_group(0);
    crate::process::spawn::spawn(console, cmd, None)
}

pub(super) fn clone_buffer(buf: &Arc<Mutex<Vec<u8>>>, label: &str) -> Result<Vec<u8>, DevError> {
    buf.lock()
        .map(|v| v.clone())
        .map_err(|_| DevError::Build(format!("{label} buffer poisoned")))
}

pub(super) fn clone_hung(
    hung: &Arc<Mutex<Option<HungTest>>>,
) -> Result<Option<HungTest>, DevError> {
    hung.lock()
        .map(|h| h.clone())
        .map_err(|_| DevError::Build("hung-test state poisoned".into()))
}

pub(super) fn drain_stderr<F, G>(
    mut pipe: ChildStderr,
    buf: &Mutex<Vec<u8>>,
    cancel: &AtomicBool,
    mut forward_line: F,
    start: Instant,
    on_build_finished: G,
) -> Result<(), StderrCaptureLoss>
where
    F: FnMut(&str),
    G: FnOnce(Duration),
{
    let mut on_build_finished = Some(on_build_finished);
    let mut read_buf = [0_u8; 4096];
    let mut line = Vec::<u8>::new();

    let result = loop {
        let n = match read_chunk(&mut pipe, &mut read_buf, cancel) {
            Chunk::Data(n) => n,
            Chunk::Eof => break Ok(()),
            Chunk::Error => break Err(StderrCaptureLoss::ReadError),
            Chunk::Cancelled => break Err(StderrCaptureLoss::Cancelled),
        };
        let Ok(mut out) = buf.lock() else {
            return Err(StderrCaptureLoss::ReadError);
        };
        out.extend_from_slice(&read_buf[..n]);
        drop(out);
        for &byte in &read_buf[..n] {
            if byte == b'\n' {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                let text = String::from_utf8_lossy(&line).into_owned();
                if on_build_finished.is_some()
                    && is_cargo_finished_line(&text)
                    && let Some(cb) = on_build_finished.take()
                {
                    cb(start.elapsed());
                }
                forward_line(&text);
                line.clear();
            } else {
                line.push(byte);
            }
        }
    };

    if !line.is_empty() {
        let text = String::from_utf8_lossy(&line).into_owned();
        forward_line(&text);
    }
    result
}

/// What one read from a child's output pipe produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chunk {
    Data(usize),
    /// The writer closed the pipe: everything it wrote was read.
    Eof,
    /// The read (or the poll before it) failed.
    Error,
    /// The caller told the reader to stop, so whatever was still unwritten or
    /// unread is lost - the one end after which a stream may be truncated.
    Cancelled,
}

/// One read from a child's output pipe. Waits in `poll` with a short timeout
/// rather than in a blocking `read`, so cancellation is observed within one
/// interval whether the pipe is idle or streaming.
pub(crate) fn read_chunk<R: Read + std::os::fd::AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> Chunk {
    loop {
        if let Some(chunk) = read_chunk_or_idle(pipe, buf, cancel) {
            return chunk;
        }
    }
}

/// [`read_chunk`], returning `None` when one poll interval passed with
/// nothing to read, so a reader can act on an idle pipe.
pub(crate) fn read_chunk_or_idle<R: Read + std::os::fd::AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> Option<Chunk> {
    loop {
        if cancel.load(Ordering::Acquire) {
            return Some(Chunk::Cancelled);
        }
        let mut pfd = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for an fd we own, for the call's duration.
        let ready = unsafe { libc::poll(&mut pfd, 1, PIPE_CANCEL_POLL_MS) };
        if ready == 0 {
            return None;
        }
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Some(Chunk::Error);
        }
        return Some(match pipe.read(buf) {
            Ok(0) => Chunk::Eof,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => Chunk::Error,
            Ok(n) => Chunk::Data(n),
        });
    }
}

/// Whether a pipe holds nothing to read right now: a fresh zero-timeout
/// poll, so it covers every byte written before the call. Readable data,
/// a hangup or a poll error all answer `false`.
pub(crate) fn pipe_is_empty(fd: std::os::fd::RawFd) -> bool {
    loop {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for an fd the caller owns.
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return ready == 0;
    }
}

crate::policy::declare! {
    PROCGROUP_POLICIES in "src/test_runner/procgroup.rs" {
        /// Grace for the listing and test output drains to reach EOF after the child
        /// exits. It starts after the child clocks stop and reads do not refresh it.
        pub(super) const DRAIN_GRACE: Seconds = 2;
        "Test stream drain grace";
        const DRAIN_JOIN_TICK: Milliseconds = 10;
        "Test stream drain join tick";
        const PIPE_CANCEL_POLL_MS: Milliseconds(libc::c_int) = 100;
        "Test stream cancellation poll";
    }
}

pub(super) struct Drain<T> {
    pub(super) label: String,
    pub(super) thread: thread::JoinHandle<T>,
}

/// Join a run's output drains after its child exited. They normally reach EOF
/// at once; a process that inherited the child's stdout or stderr (a daemon a
/// test leaked) keeps them open forever, and an unbounded join then hangs
/// brokkr with the lock held. So after [`DRAIN_GRACE`] the drains are told to
/// stop and joined - always joined, so no thread outlives the run to append to
/// its buffers or print into the next one. No signal is sent: the run's
/// process group may be gone and its id reused. A leaked process that keeps
/// writing gets `EPIPE`; one carrying the run token is reaped at the next hold
/// (`crate::test_orphans`).
pub(super) fn join_drains<T>(
    console: &ConsoleSession,
    drains: Vec<Drain<T>>,
    cancel: &AtomicBool,
) -> Vec<(String, thread::Result<T>)> {
    let until = Instant::now() + DRAIN_GRACE;
    while Instant::now() < until && drains.iter().any(|drain| !drain.thread.is_finished()) {
        thread::sleep(DRAIN_JOIN_TICK);
    }
    let open: Vec<_> = drains
        .iter()
        .filter(|drain| !drain.thread.is_finished())
        .collect();
    if !open.is_empty() {
        cancel.store(true, Ordering::Release);
        for drain in open {
            console.detail(&format!(
                "{}: output drain did not finish within {}s; capture cancelled",
                drain.label,
                DRAIN_GRACE.as_secs()
            ));
        }
    }
    drains
        .into_iter()
        .map(|drain| {
            let joined = drain.thread.join();
            if joined.is_err() {
                console.detail(&format!("{}: output drain panicked", drain.label));
            }
            (drain.label, joined)
        })
        .collect()
}

fn is_cargo_finished_line(line: &str) -> bool {
    line.trim_start().starts_with("Finished ")
}

/// A process's direct children, for tests that wait on a spawned tree.
#[cfg(test)]
pub(super) fn direct_child_pids(parent: u32) -> Vec<u32> {
    let task_children = Path::new("/proc")
        .join(parent.to_string())
        .join("task")
        .join(parent.to_string())
        .join("children");
    let mut out = fs::read_to_string(task_children)
        .ok()
        .map(|s| parse_pid_list(&s))
        .unwrap_or_default();
    if out.is_empty() {
        out = scan_proc_children(parent);
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
fn parse_pid_list(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .filter_map(|s| s.parse::<u32>().ok())
        .collect()
}

#[cfg(test)]
fn scan_proc_children(parent: u32) -> Vec<u32> {
    // Some kernels/configurations do not expose task/<tid>/children.
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let pid = name.to_str()?.parse::<u32>().ok()?;
            let status = fs::read_to_string(entry.path().join("status")).ok()?;
            (status_ppid(&status) == Some(parent)).then_some(pid)
        })
        .collect()
}

#[cfg(test)]
fn status_ppid(status: &str) -> Option<u32> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("PPid:")?;
        rest.trim().parse::<u32>().ok()
    })
}
