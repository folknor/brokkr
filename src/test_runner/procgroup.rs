//! Process-group setup, output drains, and low-level pipe/process mechanics.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
#[cfg(test)]
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::ChildStderr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::{CargoLine, HungTest, RunContext, StreamEnd};
use crate::error::DevError;
use crate::process::pipe_capture::{self, PipeRead};

type SharedBuffer = Arc<Mutex<Vec<u8>>>;

/// Read `pipe` into a shared buffer on a new thread until EOF or `cancel`.
pub(super) fn drain_to_buffer<R>(
    mut pipe: R,
    cancel: Arc<AtomicBool>,
) -> io::Result<(SharedBuffer, thread::JoinHandle<io::Result<StreamEnd>>)>
where
    R: Read + std::os::fd::AsRawFd + Send + 'static,
{
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let buf_t = Arc::clone(&buf);
    let handle = crate::process::worker::start("listing drain", move || {
        let mut chunk = [0_u8; 8192];
        loop {
            let n = match pipe_capture::read(&mut pipe, &mut chunk, &cancel)? {
                PipeRead::Data(n) => n,
                PipeRead::Eof => return Ok(StreamEnd::Eof),
                PipeRead::Stopped => return Ok(StreamEnd::Cancelled),
            };
            let mut b = buf_t
                .lock()
                .map_err(|_| io::Error::other("listing buffer poisoned"))?;
            b.extend_from_slice(&chunk[..n]);
        }
    })?;
    Ok((buf, handle))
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
    mut on_build_finished: Option<G>,
) -> io::Result<StreamEnd>
where
    F: FnMut(String),
    G: FnOnce(Duration),
{
    let mut read_buf = [0_u8; 4096];
    let mut line = Vec::<u8>::new();

    let result = loop {
        let n = match pipe_capture::read(&mut pipe, &mut read_buf, cancel) {
            Ok(PipeRead::Data(n)) => n,
            Ok(PipeRead::Eof) => break Ok(StreamEnd::Eof),
            Ok(PipeRead::Stopped) => break Ok(StreamEnd::Cancelled),
            Err(error) => break Err(error),
        };
        let mut out = buf
            .lock()
            .map_err(|_| io::Error::other("stderr buffer poisoned"))?;
        out.extend_from_slice(&read_buf[..n]);
        drop(out);
        for &byte in &read_buf[..n] {
            if byte == b'\n' {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                let text = String::from_utf8_lossy(&line).into_owned();
                if on_build_finished.is_some()
                    && CargoLine::parse(&text) == CargoLine::Finished
                    && let Some(cb) = on_build_finished.take()
                {
                    cb(start.elapsed());
                }
                forward_line(text);
                line.clear();
            } else {
                line.push(byte);
            }
        }
    };

    if !line.is_empty() {
        let text = String::from_utf8_lossy(&line).into_owned();
        forward_line(text);
    }
    result
}

brokkr_policy::declare! {
    pub(crate) PROCGROUP_POLICIES in "src/test_runner/procgroup.rs" {
        /// Grace for the listing and test output drains to reach EOF after the child
        /// exits. It starts after the child clocks stop and reads do not refresh it.
        pub(super) const DRAIN_GRACE: Seconds = 2;
        "Test stream drain grace";
    }
}

pub(super) struct Drain<T> {
    pub(super) label: String,
    pub(super) thread: thread::JoinHandle<T>,
}

pub(super) enum DrainEnd<T> {
    Finished(T),
    Panicked,
    Unsettled,
}

impl<T> Drain<T> {
    pub(super) fn finish(self, console: &ConsoleSession) -> (String, DrainEnd<T>) {
        let end = if self.thread.is_finished() {
            match self.thread.join() {
                Ok(result) => DrainEnd::Finished(result),
                Err(_) => DrainEnd::Panicked,
            }
        } else {
            DrainEnd::Unsettled
        };
        match end {
            DrainEnd::Finished(_) => {}
            DrainEnd::Panicked => {
                console.detail(&format!("{}: output worker panicked", self.label));
            }
            DrainEnd::Unsettled => console.detail(&format!(
                "{}: output worker did not stop after cancellation",
                self.label
            )),
        }
        (self.label, end)
    }
}

/// Give both streams the same grace. A leaked writer gets EPIPE after its
/// reader closes. Test orphans carrying the run token are swept at the next
/// hold. A worker that cannot finish after cancellation cannot delay the run.
pub(super) fn settle_workers(cancel: &AtomicBool, finished: impl Fn() -> bool) {
    let grace = if cancel.load(Ordering::Acquire) {
        Duration::ZERO
    } else {
        DRAIN_GRACE
    };
    pipe_capture::settle(grace, finished, || cancel.store(true, Ordering::Release));
}

pub(super) fn join_drains<T>(
    console: &ConsoleSession,
    drains: Vec<Drain<T>>,
    cancel: &AtomicBool,
) -> Vec<(String, DrainEnd<T>)> {
    settle_workers(cancel, || {
        drains.iter().all(|drain| drain.thread.is_finished())
    });
    drains
        .into_iter()
        .map(|drain| drain.finish(console))
        .collect()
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
