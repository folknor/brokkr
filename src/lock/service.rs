//! The lock holder's control socket: how another brokkr asks the holder about
//! itself, and asks it to stop, without interpreting a single PID.
//!
//! Every PID in the lock file is namespace-local. A holder running in a
//! sandbox that gives each command its own PID namespace (codex does) records
//! `pid=2`, and no reader outside that namespace - a sibling sandbox or the
//! host - can verify or signal it. Translating the number from the reader's
//! side does not work in general: `/proc` starttimes are offset by the
//! *reader's* time namespace, a procfs mount may number processes for a
//! namespace other than the caller's, and a namespace inode is not a lasting
//! identity. So the holder answers for itself instead.
//!
//! Each fresh acquisition binds a pathname socket named by its public
//! acquisition ID. The host runtime directory is preferred. A private,
//! descriptor-relative directory under the lock's state root is the fallback.
//! The compilation capability remains private. Peer PIDs are not meaningful
//! across PID namespaces, so private directory and socket permissions gate
//! access and the acquisition ID identifies the request target.
//!
//! Three requests, one line each:
//!
//! - `held <id>` returns whole seconds for JSON without scheduling a report.
//! - `status <id>` answers from `/proc/self` and the same acquisition snapshot
//!   used by file readers. If the acquisition no longer has a readable
//!   owner record, the reply is `busy`. Only the flock proves a live hold.
//! - `stop <id>` commits the process to stopping: under the service's `live`
//!   mutex it sets the sticky stop flag (`crate::shutdown::commit_stop`, which
//!   no guard clears and which every acquisition and admission path checks),
//!   releases the mutex, writes `accepted`, and then sends this process a
//!   `SIGTERM` for the handler's immediate effects. Repeated requests return
//!   that commitment without another signal. `accepted` means it was made
//!   while this acquisition was live. It is not a promise of termination: a
//!   phase that neither polls the flag nor has a handler installed takes
//!   `SIGTERM`'s default action, exactly as a numeric `brokkr kill` always did
//!   there - which is why the answer is written before the signal.
//!
//! The service thread owns the listener and holds no reference to the lock
//! guard. A separate worker writes status replies, leaving the listener free
//! to commit stops. Each request and reply has an absolute deadline. Release
//! retires the termination file, then flips `live` and unlinks the socket.

use std::io::{self, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{AcquireRefusal, DevError, LockError};
use crate::lockfile::LockInfo;
use crate::lockfile::collector::Collector;
use crate::lockfile::observe::Observed;
use crate::lockfile::report::Extension;
use crate::lockfile::schema::{
    Fields, Identity, optional, parse_bool, write_acq, write_progress, write_version,
};
use crate::output::ConsoleSession;
use brokkr_lock::AcqId;
use brokkr_lock::{LockLayout, PrivateDir};

use super::termination;

brokkr_policy::declare! {
    pub(crate) SERVICE_POLICIES in "src/lock/service.rs" {
        /// Longest request line accepted. `stop <32 hex>` is 37 bytes.
        const MAX_REQUEST: Bytes(usize) = 256;
        "Lock control socket request cap";
        /// Accept other commands while a peer is sending an incomplete request.
        const MAX_PENDING_REQUESTS: Count(usize) = 16;
        "Lock control socket pending client cap";
        /// Whole-request and whole-reply budgets for one connection.
        const IO_DEADLINE: Seconds = 1;
        "Lock server socket I/O deadline";
        /// How often the service rechecks `live` while idle.
        const POLL: Milliseconds = 50;
        "Lock service poll";
        /// A client's budget for one exchange.
        const CLIENT_DEADLINE: Seconds = 2;
        "Lock client socket I/O deadline";
        /// Vendored clients use this fixed receive limit. Stop fits inside it. New
        /// status readers also budget space for the holder's full legacy identity.
        const REPLY_ALLOWANCE: Bytes(usize) = 64 * 1024;
        "Lock reply allowance";
        const EXEC_TEXT_ALLOWANCE: Bytes(usize) = 4 * 6 * 1024 * 1024;
        "Lock executable text allowance";
    }
}

#[cfg(test)]
pub(crate) const CONTROL: [&str; 8] = [HELD, STATUS, STOP, OK, ACCEPTED, GONE, BUSY, SIGNAL_ERROR];

const HELD: &str = "held";
const STATUS: &str = "status";
const STOP: &str = "stop";
const OK: &str = "ok";
const ACCEPTED: &str = "accepted";
const GONE: &str = "gone";
const BUSY: &str = "busy";
const SIGNAL_ERROR: &str = "signal_error=";

#[derive(Clone, Copy)]
enum Verb {
    Held,
    Status,
    Stop,
}

impl Verb {
    fn parse(wire: &str) -> Option<Self> {
        match wire {
            HELD => Some(Self::Held),
            STATUS => Some(Self::Status),
            STOP => Some(Self::Stop),
            _ => None,
        }
    }

    fn wire(self) -> &'static str {
        match self {
            Self::Held => HELD,
            Self::Status => STATUS,
            Self::Stop => STOP,
        }
    }
}

/// The part of the canonical holder snapshot carried in a status reply.
#[derive(Clone, Copy, Default)]
pub struct Snapshot {
    pub draining: bool,
    pub progress: Option<(u32, u32)>,
    pub has_child: bool,
    /// Older status decoders require a count. Keep accepting reported counts
    /// and send zero for new holds.
    pub mocks: usize,
}

struct Shared {
    id: AcqId,
    live: Mutex<bool>,
    /// Only the control thread handles stops. It records the result before
    /// accepting another request, so a retry never delivers a second signal.
    stop_result: OnceLock<Option<String>>,
    identity: Identity,
    snapshot: Box<dyn Fn() -> Option<Snapshot> + Send + Sync>,
    started: Instant,
    /// The hold's activities, launch cohorts and marker.
    observed: Arc<Observed>,
    /// The process sampler; status replies serve its cache and kick it.
    collector: Arc<Collector>,
}

/// A running control socket, owned by one acquisition. Dropping it ends the
/// acquisition's service: no stop is accepted afterwards.
pub struct Service {
    console: ConsoleSession,
    shared: Arc<Shared>,
    path: PathBuf,
    termination: Option<termination::Owner>,
    // Keep the directory descriptor alive through Drop's unlink.
    directory: PrivateDir,
}

/// A fresh public acquisition id. A separate draw from the capability nonce.
pub fn mint_id() -> Option<AcqId> {
    AcqId::mint()
}

fn socket_path(dir: &PrivateDir, id: &AcqId) -> PathBuf {
    dir.fd_path().join(format!("{}.sock", id.as_str()))
}

/// A concurrent removal already achieved the desired state. Return the
/// diagnostic so retirement can finish before writing to the console.
pub(super) fn removal_warning(path: &Path) -> Option<String> {
    let error = std::fs::remove_file(path).err()?;
    if error.kind() == io::ErrorKind::NotFound {
        return None;
    }
    // The descriptor-relative name expires with the directory handle.
    let location = path
        .parent()
        .and_then(|dir| Some(std::fs::read_link(dir).ok()?.join(path.file_name()?)));
    Some(format!(
        "cannot remove lock service file {}: {error}",
        crate::output::path(location.as_deref().unwrap_or(path))
    ))
}

pub(super) fn remove_file(console: &ConsoleSession, path: &Path) {
    if let Some(warning) = removal_warning(path) {
        console.warn(&warning);
    }
}

/// The caller holds this layout's flock, so it can retire sockets left by
/// previous acquisitions. Only validated socket and termination names are removed.
fn sweep_leftovers(console: &ConsoleSession, dir: &PrivateDir, current: &Path) {
    use std::os::unix::fs::FileTypeExt as _;
    let Ok(entries) = std::fs::read_dir(dir.fd_path()) else {
        return;
    };
    for entry in entries.take(4096).flatten() {
        let filename = entry.file_name();
        let Some(name) = filename.to_str() else {
            continue;
        };
        let valid = name.strip_suffix(".sock").and_then(AcqId::parse).is_some();
        if valid && entry.path() != current && entry.file_type().is_ok_and(|kind| kind.is_socket())
        {
            remove_file(console, &entry.path());
        } else {
            termination::sweep(console, &entry, name);
        }
    }
}

fn bind(
    console: &ConsoleSession,
    id: &AcqId,
    dir: PrivateDir,
) -> Result<(UnixListener, PathBuf, PrivateDir), DevError> {
    let path = socket_path(&dir, id);
    let error = |source| {
        DevError::Lock(LockError::acquisition(AcquireRefusal::SocketBind {
            path: path.clone(),
            source,
        }))
    };
    let listener = UnixListener::bind(&path).map_err(error)?;
    if let Err(source) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .and_then(|()| listener.set_nonblocking(true))
    {
        remove_file(console, &path);
        return Err(error(source));
    }
    Ok((listener, path, dir))
}

impl Service {
    /// Bind and start serving. The socket is only reachable once this returns,
    /// so it is never published before it can answer.
    pub fn start(
        console: &ConsoleSession,
        id: &AcqId,
        identity: Identity,
        state: &PrivateDir,
        snapshot: impl Fn() -> Option<Snapshot> + Send + Sync + 'static,
    ) -> Result<Self, DevError> {
        // Map the launch gate before any stop can be accepted, so committing
        // one never waits on a launcher mapping it first.
        crate::shutdown::launch_gate();
        let runtime = LockLayout::runtime(state, true)
            .map_err(DevError::from)
            .and_then(|dir| bind(console, id, dir));
        let (listener, path, directory) = match runtime {
            Ok(bound) => bound,
            Err(runtime_error) => {
                let dir = LockLayout::socket_fallback(state, true).map_err(|source| {
                    DevError::Lock(LockError::acquisition(AcquireRefusal::SocketDirectory {
                        reason: format!(
                            "{source}. Host runtime directory also failed: {runtime_error}"
                        ),
                    }))
                })?;
                bind(console, id, dir)?
            }
        };
        let observed = Arc::new(Observed::new(id.clone()));
        let shared = Arc::new(Shared {
            id: id.clone(),
            live: Mutex::new(true),
            stop_result: OnceLock::new(),
            identity,
            snapshot: Box::new(snapshot),
            started: Instant::now(),
            collector: Arc::new(Collector::new(Arc::clone(&observed))),
            observed,
        });
        // Keep at most one report queued behind the one in progress. A
        // stalled procfs read or report peer cannot consume more workers.
        let (reports, pending) = mpsc::sync_channel(1);
        let serving = Arc::clone(&shared);
        let spawned = thread::Builder::new()
            .name("brokkr-lock-service".into())
            .spawn(move || serve(&listener, &serving, &reports));
        if let Err(e) = spawned {
            remove_file(console, &path);
            return Err(DevError::Lock(LockError::acquisition(
                AcquireRefusal::ServiceThread { source: e },
            )));
        }
        // The control thread gets the first slot. If reporting cannot start,
        // its receiver closes and status answers busy while stop still works.
        let reporting = Arc::clone(&shared);
        thread::Builder::new()
            .name("brokkr-lock-status".into())
            .spawn(move || serve_status(&pending, &reporting))
            .ok();
        Ok(Self {
            console: console.clone(),
            shared,
            path,
            // The socket still works on filesystems without OFD locks.
            // A direct signal needs positive proof from this file.
            termination: termination::Owner::start(console, &directory, id).ok(),
            directory,
        })
    }

    /// The acquisition's observation table, shared with the `LockInner`.
    pub(crate) fn observed(&self) -> Arc<Observed> {
        Arc::clone(&self.shared.observed)
    }

    /// Run after publishing the control address so a directory scan cannot
    /// delay addressing a draining holder.
    pub(crate) fn sweep_leftovers(&self) {
        sweep_leftovers(&self.console, &self.directory, &self.path);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let termination_warning = self.termination.take().and_then(|owner| {
            let (excluded, warning) = owner.retire();
            if excluded.is_err() {
                // A failed kernel interlock cannot certify that a direct stop
                // is finished. Refuse new work or a later acquisition here.
                crate::shutdown::commit_stop();
            }
            warning
        });
        // Ordered against a concurrent stop by the `live` mutex: either the
        // stop committed first, or it finds the service dead and refuses.
        *self
            .shared
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        let socket_warning = removal_warning(&self.path);
        for message in [termination_warning, socket_warning].into_iter().flatten() {
            self.console.warn_forced(&message);
        }
    }
}

fn is_live(shared: &Shared) -> bool {
    *shared
        .live
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The service loop. Exits as soon as `live` is false; owns the listener, so
/// the socket closes with it.
fn serve(listener: &UnixListener, shared: &Shared, reports: &SyncSender<StatusJob>) {
    unblock_sigterm();
    let mut pending = Vec::with_capacity(MAX_PENDING_REQUESTS);
    while is_live(shared) {
        for _ in pending.len()..MAX_PENDING_REQUESTS {
            match listener.accept() {
                Ok((stream, _)) => {
                    if stream.set_nonblocking(true).is_ok() {
                        pending.push(PendingRequest::new(stream));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let mut next = 0;
        while next < pending.len() {
            match pending[next].read_line() {
                Ok(None) => next += 1,
                Ok(Some(line)) => {
                    let request = pending.remove(next);
                    if request.stream.set_nonblocking(false).is_ok() {
                        handle(request.stream, &line, shared, reports);
                    }
                }
                Err(_) => drop(pending.remove(next)),
            }
        }
        thread::sleep(POLL);
    }
}

/// This thread must be able to take the `SIGTERM` it sends, whatever mask it
/// inherited from the thread that started it.
fn unblock_sigterm() {
    // SAFETY: a zeroed sigset initialised by sigemptyset, used for one call.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

fn handle(stream: UnixStream, line: &str, shared: &Shared, reports: &SyncSender<StatusJob>) {
    let deadline = Instant::now() + IO_DEADLINE;
    let (verb, id) = line.split_once(' ').unwrap_or((line, ""));
    if AcqId::parse(id).as_ref() != Some(&shared.id) || !is_live(shared) {
        reply_line(&stream, GONE, deadline);
        return;
    }
    match Verb::parse(verb) {
        Some(Verb::Held) => {
            let answer = format!("{STATUS_HELD_SECS}={}", shared.started.elapsed().as_secs());
            reply_line(&stream, &answer, deadline);
        }
        Some(Verb::Status) => {
            if let Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) =
                reports.try_send(StatusJob { stream, deadline })
            {
                reply_line(&job.stream, BUSY, deadline);
            }
        }
        Some(Verb::Stop) => stop(&stream, shared, deadline),
        None => {
            reply_line(&stream, "error unknown request", deadline);
        }
    }
}

struct StatusJob {
    stream: UnixStream,
    deadline: Instant,
}

fn serve_status(pending: &Receiver<StatusJob>, shared: &Shared) {
    while let Ok(job) = pending.recv() {
        if !is_live(shared) {
            reply_line(&job.stream, GONE, job.deadline);
            break;
        }
        if job.deadline > Instant::now() {
            let mut out = BufWriter::new(DeadlineWriter {
                stream: &job.stream,
                deadline: job.deadline,
            });
            write_status(shared, &mut out)
                .and_then(|()| out.flush())
                .ok();
        }
    }
}

/// Commit the stop, answer `accepted`, then signal this process.
///
/// The answer goes out BEFORE the `SIGTERM`: where no `SigtermGuard` is in
/// scope the signal takes its default action and the process is gone before
/// any later write, which left the client reading an empty reply and
/// reporting that nothing was stopped. Bytes already written stay readable
/// after the process dies. A failed self-signal is reported on a second
/// `signal_error=` line.
fn stop(stream: &UnixStream, shared: &Shared, deadline: Instant) {
    stop_with(
        stream,
        shared,
        deadline,
        crate::shutdown::commit_stop,
        || match crate::process::signal_pid(std::process::id(), libc::SIGTERM) {
            Ok(true) => None,
            Ok(false) => Some(io::Error::from_raw_os_error(libc::ESRCH)),
            Err(error) => Some(error),
        },
    );
}

/// [`stop`] with the commit and the self-signal supplied, so the ordering can
/// be tested without stopping the test process.
fn stop_with(
    stream: &UnixStream,
    shared: &Shared,
    deadline: Instant,
    commit: impl FnOnce(),
    signal_self: impl FnOnce() -> Option<io::Error>,
) {
    let live = shared
        .live
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !*live {
        drop(live);
        reply_line(stream, GONE, deadline);
        return;
    }
    if let Some(result) = shared.stop_result.get() {
        drop(live);
        reply_line(stream, ACCEPTED, deadline);
        write_signal_error(stream, result.as_deref(), deadline);
        return;
    }
    // Serialize the commitment with release. It is process-wide and survives
    // release, so replies and the signal need no acquisition mutex.
    commit();
    drop(live);
    reply_line(stream, ACCEPTED, deadline);
    let result = shared
        .stop_result
        .get_or_init(|| signal_self().map(|e| e.to_string()));
    write_signal_error(stream, result.as_deref(), deadline);
}

fn write_signal_error(stream: &UnixStream, error: Option<&str>, deadline: Instant) {
    if let Some(error) = error {
        let error = crate::lockfile::escape_value(error);
        reply_line(stream, format_args!("{SIGNAL_ERROR}{error}"), deadline);
    }
}

// Vendored clients require mocks, codex_session and threads in status replies.
// Keep emitting these keys until those clients accept their absence.
fn write_status(shared: &Shared, out: &mut impl Write) -> io::Result<()> {
    let Some(snapshot) = (shared.snapshot)() else {
        return writeln!(out, "{BUSY}");
    };
    let own_cpu = self_cpu();
    let own_rss = self_rss_kb();
    writeln!(out, "{OK}")?;
    write_version(out)?;
    write_acq(out, Some(&shared.id))?;
    shared.identity.write_process(out)?;
    shared.identity.write_invocation(out)?;
    writeln!(
        out,
        "{STATUS_HELD_SECS}={}",
        shared.started.elapsed().as_secs()
    )?;
    write_number_field(out, STATUS_CPU_SECS, own_cpu.map(|cpu| cpu.as_secs()))?;
    write_number_field(out, STATUS_RSS_KB, own_rss)?;
    writeln!(out, "{STATUS_THREADS}=")?;
    writeln!(out, "{STATUS_DRAINING}={}", u8::from(snapshot.draining))?;
    write_progress(out, snapshot.progress)?;
    writeln!(out, "{STATUS_CHILD}={}", u8::from(snapshot.has_child))?;
    writeln!(out, "{STATUS_MOCKS}={}", snapshot.mocks)?;
    write_number_field(out, STATUS_OWN_CPU_MS, own_cpu.map(|cpu| cpu.as_millis()))?;
    out.write_all(extension(shared).encode().as_bytes())
}

fn write_number_field<T: std::fmt::Display>(
    out: &mut impl Write,
    key: &str,
    value: Option<T>,
) -> io::Result<()> {
    match value {
        Some(value) => writeln!(out, "{key}={value}"),
        None => writeln!(out, "{key}="),
    }
}

/// The report extension: activities and marker from memory, the cached
/// process sample (a fresh one is kicked off, never waited for).
fn extension(shared: &Shared) -> Extension {
    let snap = shared.observed.snapshot();
    let ms = |at: Instant| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let activities = snap.activities.map(|open| {
        open.into_iter()
            .map(|a| crate::lockfile::report::ActivityRow {
                id: a.id,
                parent: a.parent,
                elapsed_ms: ms(a.started),
                progress: a.progress,
                label: a.label,
                narration: a.narration,
            })
            .collect()
    });
    shared.collector.kick();
    Extension {
        activities,
        activities_omitted: snap.activities_omitted,
        narration: snap.narration.map(|(text, at)| (text, ms(at))),
        marker: snap.marker.map(|(name, at)| (name, ms(at))),
        sample: shared.collector.cached(),
        collecting: shared.collector.collecting(),
    }
}

/// `VmRSS` (kB) of this process.
fn self_rss_kb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    let value = text.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    value.trim().trim_end_matches(" kB").trim().parse().ok()
}

/// User plus system CPU of this process (`utime` + `stime`), at tick
/// resolution.
fn self_cpu() -> Option<Duration> {
    let stat = crate::process::ProcStat::read_self().ok()?;
    let ticks = stat.user_ticks().checked_add(stat.system_ticks())?;
    let tick_rate = crate::process::clock_ticks_per_second()?;
    Some(crate::process::ticks_duration(ticks, tick_rate))
}

fn time_left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(left)
    }
}

fn timed_read(mut stream: &UnixStream, buf: &mut [u8], deadline: Instant) -> io::Result<usize> {
    loop {
        stream.set_read_timeout(Some(time_left(deadline)?))?;
        match stream.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::ErrorKind::TimedOut.into());
            }
            result => return result,
        }
    }
}

struct PendingRequest {
    stream: UnixStream,
    deadline: Instant,
    buf: [u8; MAX_REQUEST],
    used: usize,
}

impl PendingRequest {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            deadline: Instant::now() + IO_DEADLINE,
            buf: [0; MAX_REQUEST],
            used: 0,
        }
    }

    /// Keep only the first, LF-terminated request, including under fragmentation.
    fn read_line(&mut self) -> io::Result<Option<String>> {
        while self.used < self.buf.len() {
            time_left(self.deadline)?;
            let n = match self.stream.read(&mut self.buf[self.used..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            let end = self.used + n;
            if let Some(lf) = self.buf[self.used..end]
                .iter()
                .position(|&byte| byte == b'\n')
            {
                let line =
                    std::str::from_utf8(&self.buf[..self.used + lf]).map_err(io::Error::other)?;
                return Ok(Some(line.trim().to_owned()));
            }
            self.used = end;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request is too large",
        ))
    }
}

/// Write everything under an absolute deadline.
fn write_all(stream: &UnixStream, bytes: &[u8], deadline: Instant) -> io::Result<()> {
    DeadlineWriter { stream, deadline }.write_all(bytes)
}

struct DeadlineWriter<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl Write for DeadlineWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(time_left(self.deadline)?))?;
        match self.stream.write(bytes) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(io::ErrorKind::TimedOut.into()),
            result => result,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A peer can disconnect or time out. In particular, failure to deliver
/// `accepted` must never prevent a committed stop from sending its signal.
fn reply_line(stream: &UnixStream, line: impl std::fmt::Display, deadline: Instant) {
    write_all(stream, format!("{line}\n").as_bytes(), deadline).ok();
}

// ---------------------------------------------------------------------------
// Client side.
// ---------------------------------------------------------------------------

const STATUS_HELD_SECS: &str = "held_secs";
const STATUS_CPU_SECS: &str = "cpu_secs";
const STATUS_RSS_KB: &str = "rss_kb";
const STATUS_THREADS: &str = "threads";
const STATUS_DRAINING: &str = "draining";
const STATUS_CHILD: &str = "child";
const STATUS_MOCKS: &str = "mocks";
const STATUS_OWN_CPU_MS: &str = "own_cpu_ms";
/// The typed answer the holder returns to `status`.
pub struct HolderStatus {
    pub identity: Identity,
    acquisition: Option<AcqId>,
    pub snapshot: Snapshot,
    pub held: Duration,
    /// The holder's own CPU and RSS, which `brokkr lock` does not print:
    /// brokkr mostly waits on its children.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "legacy status field, validated on decode")
    )]
    pub cpu: Option<Duration>,
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "legacy status field, validated on decode")
    )]
    pub rss_kb: Option<u64>,
    /// Status decoders expect the key. An empty value means unavailable.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "legacy status field, validated on decode")
    )]
    pub threads: Option<u64>,
    /// The holder's own CPU at millisecond resolution (`own_cpu_ms`, absent
    /// from older holders, which send whole seconds only).
    #[cfg_attr(not(test), allow(dead_code, reason = "status field no reader prints"))]
    pub own_cpu: Option<Duration>,
    /// The report extension (`crate::lockfile::report`), absent from older
    /// holders or dropped when malformed.
    pub(crate) ext: Option<Extension>,
}

impl HolderStatus {
    fn decode(text: &str) -> Option<Self> {
        let fields = Fields::new(text)?;
        let value = |key: &str| fields.raw(key);
        let draining = parse_bool(value(STATUS_DRAINING)?)?;
        let has_child = parse_bool(value(STATUS_CHILD)?)?;
        let progress = fields.progress()?;
        let cpu = optional(value(STATUS_CPU_SECS)?, |raw| {
            raw.parse::<u64>().ok().map(Duration::from_secs)
        })?;
        let rss_kb = optional(value(STATUS_RSS_KB)?, |raw| raw.parse::<u64>().ok())?;
        let threads = optional(value(STATUS_THREADS)?, |raw| raw.parse::<u64>().ok())?;
        let held = Duration::from_secs(value(STATUS_HELD_SECS)?.parse().ok()?);
        let mocks = value(STATUS_MOCKS)?.parse().ok()?;
        // Optional: an older holder sends neither.
        let own_cpu = value(STATUS_OWN_CPU_MS)
            .and_then(|raw| raw.parse::<u64>().ok())
            .map(Duration::from_millis);
        let ext = Extension::decode(text.lines());
        Some(Self {
            identity: Identity::read(&fields)?,
            acquisition: fields.acquisition()?,
            snapshot: Snapshot {
                draining,
                progress,
                has_child,
                mocks,
            },
            held,
            cpu,
            rss_kb,
            threads,
            own_cpu,
            ext,
        })
    }
}

/// What came back from the holder.
pub enum Reply {
    Status(Box<HolderStatus>),
    /// A stop was committed. `signal_error` is set when the holder's
    /// self-`SIGTERM` failed; the sticky stop flag is set regardless.
    Accepted {
        signal_error: Option<String>,
    },
    /// The id is not this holder's live acquisition (it released, or the
    /// metadata is stale).
    Gone,
    /// The holder was mid-update; ask again.
    Busy,
    /// The holder answered `status`, but its fields did not match the status
    /// schema this client understands.
    InvalidStatus(String),
    /// The request was never sent in full, because connect or write failed.
    /// The flock remains the authority on the holder's liveness.
    NoAnswer(String),
    /// The request was delivered, but no well-formed answer came back: the
    /// connection closed empty, the reply timed out (a SIGSTOPped holder,
    /// say) or was not one this client knows. For a `stop` the outcome is
    /// unknown - the holder may have committed it and died before answering.
    Unconfirmed(String),
}

/// Ask the holder named by a record to report what it is doing.
pub(crate) fn request_status(info: &LockInfo) -> Reply {
    // The project key has no config size limit. The socket publishes the
    // same immutable identity as the record, so budget from the identity we
    // already read. Leave room for argv and environment at the Linux exec
    // limit even if the trailing args field was read mid-publication.
    let scope = &info.identity.scope;
    let limit = (REPLY_ALLOWANCE + EXEC_TEXT_ALLOWANCE)
        .saturating_add(info.identity.command.len().saturating_mul(3))
        .saturating_add(
            scope
                .project
                .as_ref()
                .map_or(0, String::len)
                .saturating_mul(3),
        )
        .saturating_add(scope.root.as_os_str().as_bytes().len().saturating_mul(3));
    let Some(id) = &info.acq_id else {
        return Reply::NoAnswer("the lock file names no acquisition id".into());
    };
    match request(id, Verb::Status, limit) {
        Reply::Status(status) if status.acquisition.as_ref().is_some_and(|reply| reply != id) => {
            Reply::InvalidStatus("the holder replied for a different acquisition".into())
        }
        reply => reply,
    }
}

/// Ask the named holder to commit to stopping.
pub(crate) fn request_stop(id: &AcqId) -> Reply {
    request(id, Verb::Stop, REPLY_ALLOWANCE)
}

fn request(id: &AcqId, verb: Verb, limit: usize) -> Reply {
    match state_directory() {
        Ok(state) => request_in(&state, id, verb, limit),
        Err(error) => error,
    }
}

fn state_directory() -> Result<PrivateDir, Reply> {
    crate::lockfile::layout()
        .and_then(|layout| Ok(layout.directory(false)?))
        .map_err(|error| {
            Reply::NoAnswer(format!("cannot open the holder's state directory: {error}"))
        })
}

pub(crate) fn request_held(info: &LockInfo) -> Option<Duration> {
    let id = info.acq_id.as_ref()?;
    held_in(&state_directory().ok()?, id)
}

fn held_in(state: &PrivateDir, id: &AcqId) -> Option<Duration> {
    let text = exchange(state, id, Verb::Held, REPLY_ALLOWANCE).ok()?;
    let (key, seconds) = text.strip_suffix('\n')?.split_once('=')?;
    if key != STATUS_HELD_SECS {
        return None;
    }
    Some(Duration::from_secs(seconds.parse().ok()?))
}

fn request_in(state: &PrivateDir, id: &AcqId, verb: Verb, limit: usize) -> Reply {
    let text = match exchange(state, id, verb, limit) {
        Ok(text) => text,
        Err(error) => return error,
    };
    match (verb, parse_reply(&text)) {
        (Verb::Stop, Reply::Status(_) | Reply::InvalidStatus(_) | Reply::Busy) => {
            Reply::Unconfirmed("the holder returned status to a stop request".into())
        }
        (_, reply) => reply,
    }
}

fn exchange(state: &PrivateDir, id: &AcqId, verb: Verb, limit: usize) -> Result<String, Reply> {
    let deadline = Instant::now() + CLIENT_DEADLINE;
    let connect_in = |directory: PrivateDir| connect(&socket_path(&directory, id), deadline);
    let stream = LockLayout::runtime(state, false)
        .and_then(connect_in)
        .or_else(|_| LockLayout::socket_fallback(state, false).and_then(connect_in));
    let stream = match stream {
        Ok(stream) => stream,
        Err(error) => {
            return Err(Reply::NoAnswer(format!(
                "cannot reach the holder's socket: {error}"
            )));
        }
    };
    let line = format!("{} {}\n", verb.wire(), id.as_str());
    if let Err(e) = write_all(&stream, line.as_bytes(), deadline) {
        return Err(Reply::NoAnswer(format!(
            "cannot send the holder's request: {e}"
        )));
    }
    // For a stop, a lost reply means the outcome is unknown, not refused.
    read_reply(&stream, deadline, limit)
        .map_err(|e| Reply::Unconfirmed(format!("cannot read the holder's reply: {e}")))
}

/// Linux pathname sockets return EAGAIN when a nonblocking connect finds a
/// full listener backlog. Retry until the same deadline used by the exchange.
/// Socket paths are resolved through pinned directories.
fn connect(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zero is a valid initial value, including the terminating NUL.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Unix socket path",
        ));
    }
    address.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).map_err(io::Error::other)?;
    // SAFETY: the paths do not overlap and the size check leaves a NUL byte.
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            address.sun_path.as_mut_ptr().cast(),
            bytes.len(),
        );
    }
    let addr_len = libc::socklen_t::try_from(
        std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1,
    )
    .map_err(io::Error::other)?;
    // SAFETY: fixed socket domain/type with the default protocol.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned an owned descriptor above.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    loop {
        time_left(deadline)?;
        // SAFETY: fd is owned and address is a valid, sized sockaddr_un.
        let result =
            unsafe { libc::connect(fd.as_raw_fd(), (&raw const address).cast(), addr_len) };
        if result == 0 {
            let stream = UnixStream::from(fd);
            stream.set_nonblocking(false)?;
            return Ok(stream);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => thread::sleep(POLL.min(time_left(deadline)?)),
            _ => return Err(error),
        }
    }
}

fn read_reply(stream: &UnixStream, deadline: Instant, limit: usize) -> io::Result<String> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let n = timed_read(stream, &mut chunk, deadline)?;
        if n == 0 {
            break;
        }
        if n > limit - buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reply is too large",
            ));
        }
        let needed = buf.len() + n;
        if needed > buf.capacity() {
            let capacity = buf.capacity().saturating_mul(2).min(limit).max(needed);
            buf.reserve_exact(capacity - buf.len());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8(buf).map_err(io::Error::other)
}

fn parse_reply(text: &str) -> Reply {
    let (head, body) = text.split_once('\n').unwrap_or((text, ""));
    let head = head.trim_end_matches('\r');
    match head.split_once(' ').map_or(head, |(h, _)| h) {
        OK => match HolderStatus::decode(body) {
            Some(status) => Reply::Status(Box::new(status)),
            None => {
                Reply::InvalidStatus("the holder returned a missing or invalid status field".into())
            }
        },
        // A current holder reports a failed self-signal on its own line, after
        // `accepted`; an older one appended it to the head.
        ACCEPTED => Reply::Accepted {
            signal_error: std::iter::once(head)
                .chain(body.lines())
                .find_map(|line| line.split_once(SIGNAL_ERROR))
                .map(|(_, e)| crate::lockfile::unescape_value(e)),
        },
        GONE => Reply::Gone,
        BUSY => Reply::Busy,
        "" => Reply::Unconfirmed("the holder closed the connection without replying".into()),
        other => Reply::Unconfirmed(format!("unexpected reply from the holder: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn ids_are_validated_strictly() {
        assert!(AcqId::parse(mint_id().unwrap().as_str()).is_some());
        assert!(AcqId::parse("").is_none());
        assert!(AcqId::parse("../../etc/passwd").is_none());
        assert!(AcqId::parse(&"A".repeat(32)).is_none());
        assert!(AcqId::parse(&"a".repeat(31)).is_none());
    }

    #[test]
    fn replies_round_trip() {
        let Reply::Status(s) = parse_reply(
            "ok\nproject=p\ncommand=run\nargs=a%0Ab%25\nroot=/r\npid_ns=1\ntime_ns=2\n\
             codex_thread=t\ncodex_session=s\nheld_secs=3\ncpu_secs=4\nrss_kb=5\nthreads=6\n\
             draining=1\nprogress=2/5\nchild=1\nmocks=2\n",
        ) else {
            panic!("status");
        };
        assert_eq!(s.identity.args, "a\nb%");
        assert_eq!(s.identity.scope.project.as_deref(), Some("p"));
        assert_eq!(s.held, Duration::from_secs(3));
        assert_eq!(s.cpu, Some(Duration::from_secs(4)));
        assert_eq!(s.rss_kb, Some(5));
        assert_eq!(s.threads, Some(6));
        assert!(s.snapshot.draining);
        assert_eq!(s.snapshot.progress, Some((2, 5)));
        assert!(s.snapshot.has_child);
        assert_eq!(s.snapshot.mocks, 2);
        assert!(matches!(
            parse_reply("ok\nproject=p\n"),
            Reply::InvalidStatus(_)
        ));
        assert!(matches!(
            parse_reply("accepted\n"),
            Reply::Accepted { signal_error: None }
        ));
        assert!(matches!(
            parse_reply("accepted signal_error=EPERM\n"),
            Reply::Accepted { signal_error: Some(e) } if e == "EPERM"
        ));
        assert!(matches!(parse_reply("gone\n"), Reply::Gone));
        assert!(matches!(parse_reply("busy\n"), Reply::Busy));
    }

    #[test]
    fn stop_replies_carry_signal_errors_and_unknowns_are_unconfirmed() {
        assert!(matches!(
            parse_reply("accepted\nsignal_error=EPERM\n"),
            Reply::Accepted { signal_error: Some(e) } if e == "EPERM"
        ));
        assert!(matches!(parse_reply("nonsense\n"), Reply::Unconfirmed(_)));
        // The bug: a holder killed by its own SIGTERM before answering left
        // an empty reply, which read as "no answer" and "nothing was stopped".
        assert!(matches!(parse_reply(""), Reply::Unconfirmed(_)));
    }

    fn shared() -> Shared {
        let id = mint_id().unwrap();
        let observed = Arc::new(Observed::new(id.clone()));
        Shared {
            id,
            live: Mutex::new(true),
            stop_result: OnceLock::new(),
            identity: Identity::capture(Default::default(), String::new(), String::new()),
            snapshot: Box::new(|| Some(Snapshot::default())),
            started: Instant::now(),
            collector: Arc::new(Collector::new(Arc::clone(&observed))),
            observed,
        }
    }

    /// A reply from a holder older than the report extension still decodes,
    /// with no extension; a newer holder's extension rides the same reply,
    /// and the legacy keys an older client requires are all still present.
    #[test]
    fn the_extension_is_optional_and_additive() {
        let Reply::Status(old) = parse_reply(
            "ok\nproject=p\ncommand=run\nargs=\nroot=/r\npid_ns=1\ntime_ns=2\ncodex_thread=\n\
             codex_session=\nheld_secs=3\ncpu_secs=4\nrss_kb=5\nthreads=6\ndraining=0\n\
             progress=\nchild=0\nmocks=0\n",
        ) else {
            panic!("status");
        };
        assert!(old.ext.is_none() && old.own_cpu.is_none());

        let shared = shared();
        let activity = shared.observed.open(None, "verify merge").unwrap();
        shared.observed.set_progress(activity, 2, 9);
        let mut bytes = Vec::new();
        write_status(&shared, &mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let Reply::Status(new) = parse_reply(&text) else {
            panic!("status");
        };
        let ext = new.ext.unwrap();
        let rows = ext.activities.unwrap();
        assert_eq!(rows[0].label, "verify merge");
        assert_eq!(rows[0].progress, Some((2, 9)));
        assert!(new.own_cpu.is_some());
        for key in [
            "project=",
            "command=",
            "args=",
            "root=",
            "pid_ns=",
            "time_ns=",
            "codex_thread=",
            "codex_session=",
            "held_secs=",
            "cpu_secs=",
            "rss_kb=",
            "threads=",
            "draining=",
            "progress=",
            "child=",
            "mocks=",
        ] {
            assert!(
                text.contains(&format!("\n{key}")),
                "legacy key {key} missing"
            );
        }
    }

    /// `accepted` is on the wire before the self-signal, so a holder that the
    /// signal kills outright has still answered: at the moment of the signal
    /// the client can already read it.
    #[test]
    fn stop_answers_before_signalling() {
        let shared = shared();
        let (server, client) = UnixStream::pair().unwrap();
        let mut committed = false;
        stop_with(
            &server,
            &shared,
            Instant::now() + IO_DEADLINE,
            || committed = true,
            || {
                let mut buf = [0_u8; 16];
                client.set_nonblocking(true).unwrap();
                let n = (&client).read(&mut buf).unwrap();
                assert_eq!(
                    &buf[..n],
                    b"accepted\n",
                    "the answer must precede the signal"
                );
                client.set_nonblocking(false).unwrap();
                None
            },
        );
        assert!(committed);
    }

    #[test]
    fn stop_still_signals_after_the_client_disconnects() {
        let shared = shared();
        let (server, client) = UnixStream::pair().unwrap();
        drop(client);
        let mut signalled = false;
        stop_with(
            &server,
            &shared,
            Instant::now() + IO_DEADLINE,
            || {},
            || {
                signalled = true;
                None
            },
        );
        assert!(signalled);
    }

    /// A failed self-signal still answers `accepted`, with the error on its
    /// own line; a dead service answers `gone` and commits nothing.
    #[test]
    fn stop_reports_signal_error_and_refuses_when_not_live() {
        let shared = shared();
        let (server, client) = UnixStream::pair().unwrap();
        stop_with(
            &server,
            &shared,
            Instant::now() + IO_DEADLINE,
            || {},
            || Some(io::Error::from_raw_os_error(libc::EPERM)),
        );
        drop(server);
        let text = read_reply(&client, Instant::now() + IO_DEADLINE, REPLY_ALLOWANCE).unwrap();
        assert!(matches!(
            parse_reply(&text),
            Reply::Accepted {
                signal_error: Some(_)
            }
        ));

        *shared.live.lock().unwrap() = false;
        let (server, client) = UnixStream::pair().unwrap();
        stop_with(
            &server,
            &shared,
            Instant::now() + IO_DEADLINE,
            || panic!("a dead service must not commit a stop"),
            || panic!("a dead service must not signal"),
        );
        drop(server);
        let text = read_reply(&client, Instant::now() + IO_DEADLINE, REPLY_ALLOWANCE).unwrap();
        assert!(matches!(parse_reply(&text), Reply::Gone));
    }

    #[test]
    fn held_bypasses_the_report_worker_and_checks_the_acquisition() {
        let shared = shared();
        let (reports, pending) = std::sync::mpsc::sync_channel(1);
        let other = mint_id().unwrap();
        for id in [&shared.id, &other] {
            let (server, mut client) = UnixStream::pair().unwrap();
            handle(server, &format!("held {}", id.as_str()), &shared, &reports);
            assert!(pending.try_recv().is_err());
            let mut answer = String::new();
            client.read_to_string(&mut answer).unwrap();
            if id == &other {
                assert_eq!(answer, "gone\n");
            } else {
                assert!(answer.starts_with("held_secs="));
            }
        }
    }

    #[test]
    fn cleanup_reports_unlink_failures_to_the_invocation_log() {
        let root = crate::test_scratch::SCRATCH.dir("lock-service", "cleanup");
        let dir = PrivateDir::create(&root).unwrap();
        let console = ConsoleSession::new();
        let log = root.join("log");
        console.open_run_log(std::fs::File::create(&log).unwrap());
        let socket = socket_path(&dir, &mint_id().unwrap());
        remove_file(&console, &socket);
        std::fs::create_dir(&socket).unwrap();
        remove_file(&console, &socket);
        console.close_run_log();
        let output = std::fs::read_to_string(log).unwrap();
        assert_eq!(output.matches("cannot remove lock service file").count(), 1);
        assert!(output.contains(socket.file_name().unwrap().to_str().unwrap()));
        assert!(output.contains(&io::Error::from_raw_os_error(libc::EISDIR).to_string()));
    }

    /// A status request is answered over a real socket, a request naming
    /// another acquisition is told `gone`, and once the service drops the
    /// same id is no longer reachable. Scratch state also covers a long home.
    #[test]
    fn service_answers_status_and_stops_answering_after_drop() {
        let id = mint_id().unwrap();
        let identity = Identity::capture(
            crate::lockfile::schema::Scope::new(Some("p"), Path::new("/r")),
            "run".into(),
            "x y".into(),
        );
        let root = crate::test_scratch::SCRATCH.dir("lock-service", "socket");
        let long = root.join("a".repeat(150));
        let state = PrivateDir::create(&long).unwrap();
        let service = Service::start(&ConsoleSession::new(), &id, identity, &state, || {
            Some(Snapshot {
                draining: false,
                progress: Some((2, 5)),
                has_child: true,
                mocks: 1,
            })
        })
        .unwrap();
        assert!(held_in(&state, &id).is_some());
        let Reply::Status(s) = request_in(&state, &id, Verb::Status, REPLY_ALLOWANCE) else {
            panic!("status")
        };
        assert_eq!(s.identity.scope.project.as_deref(), Some("p"));
        assert_eq!(s.identity.args, "x y");
        assert_eq!(s.snapshot.progress, Some((2, 5)));
        assert!(!s.snapshot.draining);
        let other = mint_id().unwrap();
        assert!(matches!(
            request_in(&state, &other, Verb::Status, REPLY_ALLOWANCE),
            Reply::NoAnswer(_)
        ));
        drop(service);
        assert!(matches!(
            request_in(&state, &id, Verb::Status, REPLY_ALLOWANCE),
            Reply::NoAnswer(_) | Reply::Gone
        ));
    }
}
