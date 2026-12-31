//! Process-sensitive services supplied to the test runner by its caller.

use std::sync::Arc;

/// A cooperative stop source. Production callers bridge this to brokkr's
/// shutdown protocol; runner tests can supply an isolated signal.
#[derive(Clone)]
pub(crate) struct StopSignal(Arc<dyn Fn() -> bool + Send + Sync>);

impl StopSignal {
    pub(crate) fn new(is_requested: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(is_requested))
    }

    pub(crate) fn process() -> Self {
        Self::new(crate::shutdown::should_unwind)
    }

    pub(crate) fn is_requested(&self) -> bool {
        (self.0)()
    }
}

/// What the runner asks of its caller while it runs: when to stop.
#[derive(Clone)]
pub(crate) struct RunContext {
    pub(crate) stop: StopSignal,
}

impl RunContext {
    pub(crate) fn new(stop: StopSignal) -> Self {
        Self { stop }
    }

    pub(crate) fn process() -> Self {
        Self::new(StopSignal::process())
    }
}
