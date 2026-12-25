//! Starting a thread a supervisor can't do without: a pipe reader, a
//! presenter, a watchdog.
//!
//! `std::thread::spawn` panics when the kernel refuses a task, and a panic
//! after the child was spawned leaves it with no one to reap it. Every such
//! start goes through here instead, so the caller gets the refusal as an
//! error and cleans up the child it already owns.

use std::io;
use std::thread::{Builder, JoinHandle};

#[cfg(test)]
std::thread_local! {
    /// Refuse the start this many starts from now on this thread, once.
    pub(crate) static REFUSE_AFTER: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Run `work` on a new thread called `name`, or say why the kernel refused.
pub(crate) fn start<T: Send + 'static>(
    name: &'static str,
    work: impl FnOnce() -> T + Send + 'static,
) -> io::Result<JoinHandle<T>> {
    #[cfg(test)]
    if let Some(left) = REFUSE_AFTER.get() {
        REFUSE_AFTER.set(left.checked_sub(1));
        if left == 0 {
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
    }
    Builder::new().name(name.into()).spawn(work)
}
