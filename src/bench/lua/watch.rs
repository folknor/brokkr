//! The watcher thread that interrupts a State on a stop or a deadline.

use super::STOP_POLL;
use super::host::Host;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Request watcher exit before the thread scope joins, including on unwind.
struct StopWatcher<'a> {
    done: &'a AtomicBool,
    thread: std::thread::Thread,
}

impl Drop for StopWatcher<'_> {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        self.thread.unpark();
    }
}

/// Run `work` while a watcher thread triggers `interrupt` once the host
/// reports a pending stop. The host owns the stop decision and the watcher
/// only forwards it. The watcher ends with `work`.
pub(super) fn watched<H: Host, T>(
    interrupt: &::dellingr::Interrupt,
    work: impl FnOnce() -> T,
) -> std::io::Result<T> {
    watched_until::<H, T>(interrupt, None, work)
}

/// [`watched`], the watcher also triggering `interrupt` once `expires`
/// passes, should no stop come first.
pub(super) fn watched_until<H: Host, T>(
    interrupt: &::dellingr::Interrupt,
    expires: Option<Instant>,
    work: impl FnOnce() -> T,
) -> std::io::Result<T> {
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = std::thread::Builder::new()
            .spawn_scoped(scope, || {
                while !done.load(Ordering::Relaxed) {
                    let left = expires.map(|at| at.saturating_duration_since(Instant::now()));
                    if H::stop_requested() || left.is_some_and(|left| left.is_zero()) {
                        interrupt.trigger();
                        return;
                    }
                    std::thread::park_timeout(left.map_or(STOP_POLL, |left| left.min(STOP_POLL)));
                }
            })
            .map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("cannot start the Lua interrupt watcher: {error}"),
                )
            })?;
        let _stop = StopWatcher {
            done: &done,
            thread: watcher.thread().clone(),
        };
        Ok(work())
    })
}
