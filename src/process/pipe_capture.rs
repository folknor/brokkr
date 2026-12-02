//! Cancellable pipe reads and bounded settling for child output workers.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

brokkr_policy::declare! {
    pub(crate) PIPE_CAPTURE_POLICIES in "src/process/pipe_capture.rs" {
        pub(crate) const CANCEL_POLL: Milliseconds = 100;
        "Cancellable pipe read poll";
        const SETTLE_TICK: Milliseconds = 10;
        "Child stream drain settle tick";
        const STOP_GRACE: Milliseconds = 250;
        "Child stream cancellation grace";
    }
}

use super::pipe_read;
pub(crate) use super::pipe_read::PipeRead;

pub(crate) fn read_or_idle<R: Read + AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> io::Result<Option<PipeRead>> {
    pipe_read::read_or_idle(pipe, buf, || wait(cancel))
}

pub(crate) fn read<R: Read + AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> io::Result<PipeRead> {
    pipe_read::read_until(pipe, buf, || wait(cancel))
}

fn wait(cancel: &AtomicBool) -> Option<Duration> {
    (!cancel.load(Ordering::Acquire)).then_some(CANCEL_POLL)
}

/// A fresh observation after gate arrival. Data, hangup and errors all
/// prevent declaring the stream idle.
pub(crate) fn is_idle(fd: RawFd) -> bool {
    pipe_read::poll(fd, Duration::ZERO).is_ok_and(|ready| !ready)
}

/// Settle workers owned by one run. After signalling cancellation, give
/// a pipe poll time to wake. Callers join only workers that have finished.
pub(crate) fn settle(grace: Duration, finished: impl Fn() -> bool, stop: impl FnOnce()) {
    if !wait_for(grace, &finished) {
        stop();
        wait_for(STOP_GRACE, &finished);
    }
}

fn wait_for(budget: Duration, finished: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if finished() {
            return true;
        }
        let left = budget.saturating_sub(start.elapsed());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(SETTLE_TICK.min(left));
    }
}
