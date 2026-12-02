//! OOM protection: `protect_child` marks a child as the kernel OOM killer's
//! preferred target.

use crate::output::ConsoleSession;
brokkr_policy::declare! {
    pub(crate) OOM_POLICIES in "src/oom.rs" {
        const OOM_SCORE_ADJ: Text(&'static str) = "1000";
        "Child Linux OOM score adjustment";
    }
}

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

// The largest oom_score_adj the kernel accepts.
const PREFERRED_OOM_SCORE_ADJ: &[u8] = OOM_SCORE_ADJ.as_bytes();

/// Set the child process as the preferred OOM kill target.
///
/// Writes `1000` to `/proc/self/oom_score_adj` in the child process before
/// exec, so the Linux OOM killer targets the benchmark rather than the desktop.
/// Uses raw libc syscalls so it can run between fork and exec. The spawn
/// owner reports an error in the parent and still lets the child exec.
pub(crate) fn protect_child() -> io::Result<()> {
    // SAFETY: the path and score are static and the descriptor is ours to
    // write and close. All errors retain their errno and require no allocation.
    unsafe {
        let fd = libc::open(
            c"/proc/self/oom_score_adj".as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        write_adjustment(
            |value| {
                let written = libc::write(fd, value.as_ptr().cast(), value.len());
                usize::try_from(written).map_err(|_| io::Error::last_os_error())
            },
            || {
                if libc::close(fd) != 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            },
        )
    }
}

/// Report the first failure in this process, to the run log only. An
/// unwritable procfs (a container without permission) fails for every child
/// of every command, so a console line would repeat on each invocation.
pub(crate) fn report_failure(console: &ConsoleSession, program: &str, errno: libc::c_int) {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.swap(true, Ordering::Relaxed) {
        let error = io::Error::from_raw_os_error(errno);
        console.detail(&format!(
            "could not set the OOM score for {program}: {error}"
        ));
    }
}

fn write_adjustment(
    mut write: impl FnMut(&[u8]) -> io::Result<usize>,
    close: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let written = loop {
        match write(PREFERRED_OOM_SCORE_ADJ) {
            Err(error) if error.raw_os_error() == Some(libc::EINTR) => {}
            Ok(n) if n == PREFERRED_OOM_SCORE_ADJ.len() => break Ok(()),
            // procfs parses each write as a value. A short write must not
            // be followed by a second write of the remaining digits.
            Ok(_) => break Err(io::Error::from_raw_os_error(libc::EIO)),
            Err(error) => break Err(error),
        }
    };
    // Linux closes the descriptor even if close returns EINTR. Keep the
    // original write error if both steps failed.
    written.and(close())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn interrupted_write_retries_the_entire_adjustment() {
        let mut calls = 0;
        let result = write_adjustment(
            |value| {
                assert_eq!(value, PREFERRED_OOM_SCORE_ADJ);
                calls += 1;
                if calls == 1 {
                    Err(io::Error::from_raw_os_error(libc::EINTR))
                } else {
                    Ok(value.len())
                }
            },
            || Ok(()),
        );
        assert!(result.is_ok());
        assert_eq!(calls, 2);
    }

    #[test]
    fn short_write_closes_once_and_returns_the_write_error() {
        let calls = Cell::new(0);
        let result = write_adjustment(
            |_| {
                assert_eq!(calls.replace(1), 0);
                Ok(1)
            },
            || {
                assert_eq!(calls.replace(2), 1);
                Err(io::Error::from_raw_os_error(libc::EINTR))
            },
        );
        assert_eq!(
            result.err().and_then(|error| error.raw_os_error()),
            Some(libc::EIO)
        );
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn close_failure_after_a_full_write_keeps_its_errno() {
        let result = write_adjustment(
            |value| Ok(value.len()),
            || Err(io::Error::from_raw_os_error(libc::EINTR)),
        );
        assert_eq!(
            result.err().and_then(|error| error.raw_os_error()),
            Some(libc::EINTR)
        );
    }
}
