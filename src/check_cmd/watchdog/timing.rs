//! The clock and the waits of the watchdog, injectable in tests.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

// Keep channel wakeups and the disarm unpark in production. Tests can advance
// the monotonic clock and expire either type of wait without sleeping.
pub(super) trait WatchdogTiming: Clone + Send + 'static {
    fn now(&self) -> Instant;
    fn park(&self, wait: Duration);
    fn receive<T>(&self, receiver: &Receiver<T>, wait: Duration) -> Result<T, RecvTimeoutError>;

    fn remaining(&self, started: Instant, budget: Duration) -> Duration {
        budget.saturating_sub(self.now().saturating_duration_since(started))
    }
}

#[derive(Clone, Copy)]
pub(super) struct SystemWatchdogTiming;

impl WatchdogTiming for SystemWatchdogTiming {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn park(&self, wait: Duration) {
        std::thread::park_timeout(wait);
    }

    fn receive<T>(&self, receiver: &Receiver<T>, wait: Duration) -> Result<T, RecvTimeoutError> {
        receiver.recv_timeout(wait)
    }
}

#[cfg(test)]
pub(super) mod manual {
    use super::*;

    #[derive(Clone)]
    pub(crate) struct ManualTiming {
        pub(crate) now: std::cell::Cell<Instant>,
        pub(crate) read_step: Duration,
        pub(crate) waited: std::sync::mpsc::Sender<Duration>,
    }

    impl WatchdogTiming for ManualTiming {
        fn now(&self) -> Instant {
            let now = self.now.get();
            self.now.set(now + self.read_step);
            now
        }

        fn park(&self, wait: Duration) {
            self.waited.send(wait).expect("poll wait");
            self.now.set(self.now.get() + wait);
        }

        fn receive<T>(
            &self,
            _receiver: &Receiver<T>,
            wait: Duration,
        ) -> Result<T, RecvTimeoutError> {
            self.waited.send(wait).ok();
            Err(RecvTimeoutError::Timeout)
        }
    }
}
