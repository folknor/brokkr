//! Where a view's evidence comes from: one child of a script-bench run's
//! selected iterations, converted from the stored document. The views are
//! written once over it.

use super::bench::BenchRun;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::sidecar::{CallSpan, Counter, Marker, Sample, StoredSinkEnd};
use crate::sidecar_fmt::Process;

pub(super) struct Source(pub(super) Box<BenchRun>);

impl Source {
    /// Resolve the selection, print its provenance and warn about capture loss.
    pub(super) fn run_filter(
        &self,
        console: &ConsoleSession,
        _run_arg: Option<&str>,
    ) -> Result<Option<usize>, DevError> {
        self.0.print_header(console);
        self.0.warn_and_show(console);
        Ok(self.0.filter())
    }

    /// The samples, each with the iteration it belongs to.
    pub(super) fn samples(
        &self,
        run: Option<usize>,
    ) -> Result<(Vec<Sample>, Vec<Option<usize>>), DevError> {
        let (samples, runs) = self.0.samples(run);
        Ok((samples, runs.into_iter().map(Some).collect()))
    }

    pub(super) fn markers(&self, run: Option<usize>) -> Result<Vec<Marker>, DevError> {
        Ok(self.0.markers(run))
    }

    pub(super) fn counters(&self, run: Option<usize>) -> Result<Vec<Counter>, DevError> {
        Ok(self.0.counters(run))
    }

    /// Call boundaries: only a library call document supplies them, and a
    /// script bench parses none.
    pub(super) fn calls(&self, _run: Option<usize>) -> Result<Vec<CallSpan>, DevError> {
        Ok(Vec::new())
    }

    pub(super) fn sink_ends(&self, run: Option<usize>) -> Result<Vec<StoredSinkEnd>, DevError> {
        Ok(self.0.sink_ends(run))
    }

    /// What is known of iteration `run`'s process.
    pub(super) fn process(&self, console: &ConsoleSession, run: usize) -> Process {
        self.0.process(console, run)
    }

    pub(super) fn cpu_tick_hz(&self, run: usize) -> Option<std::num::NonZeroU32> {
        self.0.cpu_tick_hz(run)
    }

    /// Iteration `run`'s host trace from its child's clock.
    pub(super) fn host(&self, run: usize) -> Option<crate::sidecar_fmt::HostProjection<'_>> {
        self.0.host(run)
    }

    /// The selected process wall, when the child recorded one.
    pub(super) fn stall_wall_us(
        &self,
        console: &ConsoleSession,
        run: usize,
    ) -> Result<Option<i64>, DevError> {
        Ok(self.process(console, run).wall_us())
    }

    /// Refuse a `--call` that is not a call id, or that names no stream in
    /// the selected children.
    pub(super) fn check_call(
        &self,
        console: &ConsoleSession,
        run: Option<usize>,
        call: Option<&str>,
    ) -> Result<(), DevError> {
        let Some(call) = call else {
            return Ok(());
        };
        if !brokkr_marker_fifo::is_valid_call_id(call) {
            return Err(DevError::Usage(format!(
                "--call: '{call}' is not a call id (1 to {} bytes of A-Z a-z 0-9 _ . -)",
                brokkr_marker_fifo::CALL_ID_MAX
            )));
        }
        self.0.check_call(console, run, call)
    }
}
