//! Drain the server's merged output, retain a bounded log and report readiness.

use crate::output::ConsoleSession;
use crate::process::pipe_capture::{self, PipeRead};
use std::fs::{self, File, OpenOptions};
use std::io::{self, PipeReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::fd::{AsRawFd as _, RawFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

pub(super) const LOG: &str = "log";
pub(super) const STATUS: &str = "log.status";
const STARTUP: &str = "log.startup";
const PREVIOUS: &str = "log.previous";
brokkr_policy::declare! {
    pub(crate) SERVE_LOG_POLICIES in "src/serve/log.rs" {
        const TAIL_BYTES: Bytes(u64) = 64 * 1024;
        "Serve log tail cap";
        const SEGMENT_BYTES: Bytes(usize) = 8 * 1024 * 1024;
        "Serve log segment size";
    }
}
const READY: &str = "R";
const READ_FAILED: &str = "E";
const RECORD_FAILED: &str = "F";
/// Created in the generation once the ready text matched, before the
/// launcher hears of it, so the match outlives the launcher's wait: a start
/// interrupted after the match is still known ready, one before it never is.
const READY_MARK: &str = "ready";

/// Whether this generation's server printed its ready text. Only a regular
/// file at the name counts.
pub(super) fn ready_recorded(generation: &Path) -> bool {
    ready_mark(generation).unwrap_or(false)
}

/// [`ready_recorded`] keeping a failed inspection apart from a verified
/// absence, for a caller that must not act on a guess.
pub(super) fn ready_mark(generation: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(generation.join(READY_MARK)) {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn record_ready(generation: &Path) -> io::Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(generation.join(READY_MARK))?;
    file.sync_all()?;
    File::open(generation)?.sync_all()
}

/// The launcher reads only this pipe. Supervisor diagnostics go to STATUS.
pub(super) fn read_ready(reader: &mut PipeReader) -> io::Result<bool> {
    let mut byte = [0];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return Ok(false),
            Ok(_) if byte.as_slice() == READY.as_bytes() => return Ok(true),
            Ok(_) if byte.as_slice() == READ_FAILED.as_bytes() => {
                return Err(io::Error::other(
                    "the supervisor could not read server output",
                ));
            }
            Ok(_) if byte.as_slice() == RECORD_FAILED.as_bytes() => {
                return Err(io::Error::other(
                    "the server printed its ready text, but the supervisor could not record it",
                ));
            }
            Ok(_) => return Err(io::Error::other("invalid serve readiness notification")),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Pass the pattern on a private descriptor and unlink it before writing.
/// The detached supervisor's argv needs no copy of the readiness text.
pub(super) fn pattern_input(generation: &Path, pattern: &str) -> io::Result<File> {
    let path = generation.join("launch.ready");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    fs::remove_file(path)?; // gate: the unpublished generation owns this scratch file
    file.write_all(pattern.as_bytes())?;
    file.rewind()?;
    Ok(file)
}

pub(super) fn nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: the caller owns the pipe reader and these calls access only its flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Keep one startup segment and at most two recent segments. The supervisor's
/// failure diagnostics use their own file and survive output rotation.
struct RetainedLog {
    dir: PathBuf,
    current: File,
    bytes: usize,
    saved_startup: bool,
}

impl RetainedLog {
    /// Create the first segment. Every segment is created exclusively by this
    /// writer, so nothing that replaced the name (a symlink, a hard link, a
    /// FIFO) is ever written through or waited on; an occupied name fails.
    fn open(generation: &Path) -> io::Result<Self> {
        let current = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(generation.join(LOG))?;
        Ok(Self {
            dir: generation.to_owned(),
            current,
            bytes: 0,
            saved_startup: false,
        })
    }

    fn append(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.bytes == SEGMENT_BYTES {
                let current = self.dir.join(LOG);
                let archive = if self.saved_startup {
                    PREVIOUS
                } else {
                    STARTUP
                };
                fs::rename(&current, self.dir.join(archive))?; // gate: this generation's log
                self.saved_startup = true;
                self.current = OpenOptions::new()
                    .append(true)
                    .create_new(true)
                    .open(current)?;
                self.bytes = 0;
            }
            let count = bytes.len().min(SEGMENT_BYTES - self.bytes);
            self.current.write_all(&bytes[..count])?;
            self.bytes += count;
            bytes = &bytes[count..];
        }
        Ok(())
    }
}

/// A streaming substring matcher. The failure table keeps a partial match
/// across pipe reads without retaining or rescanning the server's output.
struct Matcher {
    text: Vec<u8>,
    fallback: Vec<usize>,
    matched: usize,
}

impl Matcher {
    fn advance(text: &[u8], fallback: &[usize], mut matched: usize, byte: u8) -> usize {
        while matched != 0 && text[matched] != byte {
            matched = fallback[matched - 1];
        }
        matched + usize::from(text[matched] == byte)
    }

    fn new(text: &[u8]) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        let text = text.to_vec();
        let mut fallback = vec![0; text.len()];
        for i in 1..text.len() {
            fallback[i] = Self::advance(&text, &fallback, fallback[i - 1], text[i]);
        }
        Some(Self {
            text,
            fallback,
            matched: 0,
        })
    }

    fn feed(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            self.matched = Self::advance(&self.text, &self.fallback, self.matched, byte);
            if self.matched == self.text.len() {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    Matcher::new(needle).is_some_and(|mut matcher| matcher.feed(haystack))
}

/// Own the merged pipe reader for as long as the supervisor owns the server.
pub(super) struct Pump {
    finish: Arc<AtomicBool>,
    worker: JoinHandle<io::Result<()>>,
}

impl Pump {
    pub(super) fn start(
        console: &ConsoleSession,
        generation: &Path,
        mut reader: PipeReader,
        ready: &[u8],
    ) -> io::Result<Self> {
        nonblocking(reader.as_raw_fd())?;
        // SAFETY: F_GETPIPE_SZ only queries the kernel pipe capacity.
        let capacity = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETPIPE_SZ) };
        let capacity = usize::try_from(capacity).map_err(|_| io::Error::last_os_error())?;
        let mut log = Some(RetainedLog::open(generation)?);
        let mut matcher = Matcher::new(ready);
        let generation = generation.to_owned();
        let finish = Arc::new(AtomicBool::new(false));
        let finishing = Arc::clone(&finish);
        let console = console.clone();
        let worker = thread::Builder::new()
            .name("serve-log".into())
            .spawn(move || {
                let mut bytes = [0; 16 * 1024];
                let mut drain = None;
                loop {
                    let read = if let Some(room) = drain {
                        // Once the server is reaped and its carriers have been
                        // swept, drain queued output without waiting for EOF.
                        let count = bytes.len().min(room);
                        reader.read(&mut bytes[..count])
                    } else {
                        match pipe_capture::read(&mut reader, &mut bytes, &finishing) {
                            Ok(PipeRead::Data(n)) => Ok(n),
                            Ok(PipeRead::Eof) => Ok(0),
                            Ok(PipeRead::Stopped) => {
                                drain = Some(capacity);
                                continue;
                            }
                            Err(e) => Err(e),
                        }
                    };
                    let count = match read {
                        Ok(0) => return Ok(()),
                        Ok(n) => n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && drain.is_some() => {
                            return Ok(());
                        }
                        // A readiness poll on this non-blocking pipe can still
                        // find it empty; poll again rather than fail the log.
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                        Err(e) => {
                            if matcher.is_some() {
                                drop(console.write_stdout(READ_FAILED));
                            }
                            return Err(e);
                        }
                    };
                    if let Some(left) = &mut drain {
                        *left -= count;
                    }
                    let chunk = &bytes[..count];
                    if matcher.as_mut().is_some_and(|m| m.feed(chunk)) {
                        matcher = None;
                        // Record before reporting: a ready the launcher saw is
                        // always on disk. A failed record withholds the report,
                        // so the start fails rather than claim what no later
                        // reader could confirm.
                        match record_ready(&generation) {
                            // A launcher that left the wait closes its read end.
                            Ok(()) => drop(console.write_stdout(READY)),
                            Err(e) => {
                                console.warn(&format!("cannot record serve readiness: {e}"));
                                drop(console.write_stdout(RECORD_FAILED));
                            }
                        }
                    }
                    if let Some(writer) = &mut log
                        && let Err(e) = writer.append(chunk)
                    {
                        // Keep draining after a storage error so the server can
                        // continue and readiness can still observe its output.
                        console.warn(&format!("cannot retain serve output: {e}"));
                        log = None;
                    }
                }
            })?;
        Ok(Self { finish, worker })
    }

    pub(super) fn finish(self) -> io::Result<()> {
        self.finish.store(true, Ordering::Release);
        self.worker
            .join()
            .map_err(|_| io::Error::other("the serve log reader panicked"))?
    }
}

/// Read a byte-bounded tail, crossing the most recent rotation if needed.
pub(super) fn failure_tail(generation: &Path) -> String {
    let server = output_tail(generation)
        .unwrap_or_else(|e| format!("cannot read the server output tail: {e}"));
    let supervisor = tail(&generation.join(STATUS), TAIL_BYTES)
        .map(|bytes| last_lines(&bytes))
        .unwrap_or_else(|e| format!("cannot read the supervisor diagnostics: {e}"));
    [server, supervisor]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn output_tail(generation: &Path) -> io::Result<String> {
    let mut bytes = tail(&generation.join(LOG), TAIL_BYTES)?;
    if (bytes.len() as u64) < TAIL_BYTES {
        let room = TAIL_BYTES - bytes.len() as u64;
        let mut previous = tail(&generation.join(PREVIOUS), room)?;
        if previous.is_empty() {
            previous = tail(&generation.join(STARTUP), room)?;
        }
        previous.append(&mut bytes);
        bytes = previous;
    }
    Ok(last_lines(&bytes))
}

/// Readers may follow a link, but open only a regular file, type-checked
/// before any readable open, so a FIFO, device or socket that replaced an
/// entry can neither hang the launcher nor be opened.
fn tail(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let (mut file, meta) =
        match crate::fs_probe::open_regular(path, crate::fs_probe::LeafSymlinks::Follow) {
            Ok(Some(opened)) => opened,
            Ok(None) => {
                return Err(io::Error::other(format!(
                    "{} is not a regular file",
                    crate::output::path(path)
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
    let end = meta.len();
    file.seek(SeekFrom::Start(end.saturating_sub(cap)))?;
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn last_lines(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<_> = text.lines().collect();
    lines[lines.len().saturating_sub(20)..].join("\n")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn readiness_is_recorded_once_as_a_regular_file() {
        let dir = crate::test_scratch::SCRATCH.dir("serve", "ready-mark");
        assert!(!ready_recorded(&dir));
        record_ready(&dir).unwrap();
        assert!(ready_recorded(&dir));
        // Exclusive: a second match never rewrites a mark that exists.
        assert!(record_ready(&dir).is_err());

        let other = crate::test_scratch::SCRATCH.dir("serve", "ready-mark-link");
        std::os::unix::fs::symlink(dir.join(READY_MARK), other.join(READY_MARK)).unwrap();
        assert!(!ready_recorded(&other), "a link at the name is not a mark");
    }
}
