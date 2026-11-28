//! Shared best-effort signalling and procfs environment reads.
//!
//! These helpers are for brokkr-owned children. Callers that target recorded
//! identities use the verified pidfd APIs in `reap`.
//!
//! - [`signal_pid`] - send a signal to a known PID.
//! - [`signal_process_group`] - send a signal to a known PGID.

use std::fs;
use std::io::{self, Read};
use std::path::Path;
#[cfg(test)]
use std::time::{Duration, Instant};

#[cfg(test)]
use crate::error::DevError;

/// Signal a PID that the caller already owns or has independently verified.
///
/// Returns `Ok(false)` when the process has already exited. Callers targeting
/// a stored or otherwise untrusted identity must use
/// [`crate::process::VerifiedProcess`]
/// instead, so PID recycling cannot redirect the signal.
pub fn signal_pid(pid: u32, signal: libc::c_int) -> std::io::Result<bool> {
    let pid = checked_pid(pid)?;
    // SAFETY: libc::kill takes scalar arguments and no pointers.
    let ret = unsafe { libc::kill(pid, signal) };
    signal_result(ret)
}

/// Signal a process group by PGID. `Ok(false)` means the group has exited.
/// PGIDs must be greater than one.
///
/// This is for groups whose membership and lifetime the caller controls. A
/// process group has no pidfd-equivalent handle, so callers that target a
/// recorded group leader must verify its identity immediately before calling.
pub fn signal_process_group(pgid: u32, signal: libc::c_int) -> std::io::Result<bool> {
    let pgid = checked_pid(pgid)?;
    let ret = signal_process_group_raw(pgid, signal).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "process group ID must be greater than one",
        )
    })?;
    signal_result(ret)
}

/// The syscall-only process-group path used by the shutdown signal handler.
/// It performs no allocation or error formatting, so it is safe to call from
/// that handler. An invalid group ID returns `None` without a syscall.
pub(crate) fn signal_process_group_raw(
    pgid: libc::pid_t,
    signal: libc::c_int,
) -> Option<libc::c_int> {
    // kill(0) targets our own group, and kill(-1) can reach unrelated processes.
    if pgid <= 1 {
        return None;
    }
    // SAFETY: pgid is greater than one; libc::kill is async-signal-safe.
    Some(unsafe { libc::kill(-pgid, signal) })
}

fn checked_pid(pid: u32) -> std::io::Result<libc::pid_t> {
    let pid = libc::pid_t::try_from(pid).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "PID does not fit pid_t")
    })?;
    if pid <= 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "PID must be positive",
        ));
    }
    Ok(pid)
}

fn signal_result(ret: libc::c_int) -> std::io::Result<bool> {
    if ret == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(false);
    }
    Err(err)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EnvironValue {
    /// The first complete exact-name match, with its original bytes.
    pub(crate) value: Option<Vec<u8>>,
    /// The read limit omitted part of the block. A missing match is unknown.
    pub(crate) truncated: bool,
}

/// Read a procfs environment block. The optional limit is in bytes, with one
/// extra byte read to distinguish the limit from EOF. Callers own marker
/// validation and the policy for missing, truncated or unreadable blocks.
pub(crate) fn environ_value(
    path: &Path,
    name: &str,
    limit: Option<u64>,
) -> io::Result<EnvironValue> {
    let mut file = fs::File::open(path)?;
    let mut block = Vec::new();
    let truncated = if let Some(limit) = limit {
        file.take(limit.saturating_add(1)).read_to_end(&mut block)?;
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let truncated = block.len() > limit;
        block.truncate(limit);
        truncated
    } else {
        file.read_to_end(&mut block)?;
        false
    };
    Ok(EnvironValue {
        value: env_value(&block, name, truncated).map(<[u8]>::to_vec),
        truncated,
    })
}

/// A final entry can end at EOF. A cut entry needs a NUL within the limit
/// before we can use its bytes. Select the first match before decoding it.
fn env_value<'a>(block: &'a [u8], name: &str, truncated: bool) -> Option<&'a [u8]> {
    block.split_inclusive(|&b| b == 0).find_map(|entry| {
        let entry = match entry.strip_suffix(b"\0") {
            Some(terminated) => terminated,
            None if truncated => return None,
            None => entry,
        };
        entry.strip_prefix(name.as_bytes())?.strip_prefix(b"=")
    })
}

/// Whether `pid` refers to a live process.
///
/// Implemented as `kill(pid, 0)`:
/// - `Ok` -> process exists and we can signal it -> alive
/// - `EPERM` -> process exists but we can't signal it -> still alive
/// - `ESRCH` -> no such process -> dead
///
/// A zombie process counts as alive here (`kill(pid, 0)` succeeds until
/// the parent reaps it). That is the correct answer for most tests:
/// "still occupying a PID slot, has not been waited on yet."
#[cfg(test)]
fn pid_is_alive(pid: u32) -> bool {
    signal_pid(pid, 0).unwrap_or(true)
}

/// Outcome of [`wait_for_sentinel`].
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SentinelOutcome {
    /// File appeared within the backstop window.
    Appeared,
    /// Backstop expired before the file appeared.
    BackstopExpired,
}

/// Block until `path` exists or `backstop` elapses.
///
/// The harness is structurally race-free: every wait is "predicate, OR
/// backstop." This helper is the simplest form of that pattern - it
/// returns [`SentinelOutcome::Appeared`] the moment the file appears,
/// or [`SentinelOutcome::BackstopExpired`] when the wall clock catches
/// the named ceiling. Both outcomes are first-class returns; the caller
/// asserts on whichever they expected.
///
/// Polls the shared 50 ms harness cadence - low enough to be tight on
/// wall-clock budgets, high enough that 200-test soak runs do not melt
/// the inotify-less polling implementation. inotify support could be
/// layered later if a class of tests benefits from sub-50ms latency.
#[cfg(test)]
fn wait_for_sentinel(path: &Path, backstop: Duration) -> Result<SentinelOutcome, DevError> {
    let deadline = Instant::now() + backstop;
    loop {
        if path.exists() {
            return Ok(SentinelOutcome::Appeared);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(SentinelOutcome::BackstopExpired);
        }
        let remaining = deadline - now;
        std::thread::sleep(Duration::from_millis(50).min(remaining));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;

    /// A fresh scratch dir for one test. `test_name` must be unique within
    /// this module - the allocator asserts it.
    fn tmpdir(test_name: &str) -> PathBuf {
        crate::test_scratch::scratch("process", test_name)
    }

    /// Spawn `sleep <seconds>` and return its PID. Caller is
    /// responsible for cleanup (kill or wait).
    fn spawn_sleep(seconds: u64) -> std::process::Child {
        Command::new("sleep")
            .arg(seconds.to_string())
            .spawn()
            .unwrap()
    }

    #[test]
    fn pid_is_alive_true_for_running_process() {
        let mut child = spawn_sleep(30);
        assert!(pid_is_alive(child.id()));
        child.kill().ok();
        child.wait().ok();
    }

    #[test]
    fn pid_is_alive_false_for_unused_pid() {
        // PID 0x7FFF_FFFE - well outside any reasonable kernel.pid_max.
        // Using a large but-still-i32 value avoids the cast_signed
        // edge case while being effectively guaranteed unused.
        assert!(!pid_is_alive(2_147_483_646));
    }

    #[test]
    fn send_signal_kills_process() {
        let mut child = spawn_sleep(60);
        let pid = child.id();
        assert!(signal_pid(pid, libc::SIGKILL).unwrap());
        // Wait briefly for the kernel to reap.
        child.wait().ok();
        // After wait(), the PID is reaped; pid_is_alive should be false
        // (kernel does not reuse PIDs immediately on a quiet system).
        assert!(!pid_is_alive(pid));
    }

    #[test]
    fn env_value_takes_the_first_exact_name() {
        let block = b"PATH=/bin\0MARKER_EXTRA=x\0X_MARKER=x\0MARKER=\xff\0MARKER=valid";
        assert_eq!(env_value(block, "MARKER", false), Some(&b"\xff"[..]));
        assert_eq!(
            env_value(b"MARKER=\0MARKER=x\0", "MARKER", false),
            Some(&b""[..])
        );
        assert_eq!(
            env_value(b"X_MARKER=x\0MARKER_EXTRA=x", "MARKER", false),
            None
        );
        assert_eq!(env_value(b"", "MARKER", false), None);
    }

    #[test]
    fn environ_read_keeps_truncation_distinct_from_eof_and_io_failure() {
        let dir = tmpdir("environ_limit");
        let path = dir.join("environ");
        fs::write(&path, b"M=a\0X=z").unwrap();
        let read = |name, limit| environ_value(&path, name, Some(limit)).unwrap();

        for (name, limit, value, truncated) in [
            ("M", 4, Some(b"a".to_vec()), true),
            ("M", 3, None, true),
            ("X", 6, None, true),
            ("X", 7, Some(b"z".to_vec()), false),
            ("Y", 7, None, false),
        ] {
            assert_eq!(read(name, limit), EnvironValue { value, truncated });
        }
        assert_eq!(environ_value(&path, "X", None).unwrap(), read("X", 7));
        assert_eq!(
            environ_value(&dir.join("missing"), "M", None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            environ_value(&dir, "M", Some(4))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EISDIR)
        );
    }

    #[test]
    fn signal_pid_reports_dead_pid() {
        let result = signal_pid(2_147_483_646, libc::SIGTERM).unwrap();
        assert!(!result);
    }

    #[test]
    fn group_signals_reject_ids_with_special_kill_semantics() {
        for pgid in [libc::pid_t::MIN, -1, 0, 1] {
            assert_eq!(signal_process_group_raw(pgid, 0), None);
        }
        for pgid in [0, 1, u32::MAX] {
            let error = signal_process_group(pgid, 0).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn wait_for_sentinel_returns_appeared_when_file_exists() {
        let dir = tmpdir("sentinel_existing");
        let path = dir.join("ready");
        fs::write(&path, "").unwrap();
        let outcome = wait_for_sentinel(&path, Duration::from_millis(200)).unwrap();
        assert_eq!(outcome, SentinelOutcome::Appeared);
    }

    #[test]
    fn wait_for_sentinel_returns_appeared_when_file_appears() {
        let dir = tmpdir("sentinel_appears");
        let path = dir.join("ready");

        let path_in_thread = path.clone();
        let appeared_count = std::sync::Arc::new(AtomicUsize::new(0));
        let appeared_count_in_thread = std::sync::Arc::clone(&appeared_count);
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            fs::write(&path_in_thread, "").unwrap();
            appeared_count_in_thread.fetch_add(1, Ordering::SeqCst);
        });

        let outcome = wait_for_sentinel(&path, Duration::from_secs(2)).unwrap();
        writer.join().unwrap();
        assert_eq!(outcome, SentinelOutcome::Appeared);
        assert_eq!(appeared_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn wait_for_sentinel_returns_backstop_when_missing() {
        let dir = tmpdir("sentinel_backstop");
        let path = dir.join("never");
        let start = Instant::now();
        let outcome = wait_for_sentinel(&path, Duration::from_millis(150)).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(outcome, SentinelOutcome::BackstopExpired);
        assert!(elapsed >= Duration::from_millis(150));
        // Generous upper bound to avoid flakes on a busy CI box.
        assert!(elapsed < Duration::from_secs(2), "elapsed = {elapsed:?}");
    }
}
