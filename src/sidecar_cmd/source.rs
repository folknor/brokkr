//! Where a view's evidence comes from: a typed run's rows in sidecar.db, read
//! by the queries it always used, or one child of a script-bench run's
//! iterations, converted from the stored document. The views are written
//! once over it.

use super::bench::BenchRun;
use crate::db;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::sidecar::{CallSpan, Counter, Marker, Sample, StoredSinkEnd};
use crate::sidecar_fmt::Process;

pub(super) enum Source<'a> {
    Typed {
        store: &'a db::RunStore,
        id: db::RunId,
    },
    Bench(Box<BenchRun>),
}

impl Source<'_> {
    /// Resolve the selection, print its provenance and warn about capture loss.
    pub(super) fn run_filter(
        &self,
        console: &ConsoleSession,
        run_arg: Option<&str>,
    ) -> Result<Option<usize>, DevError> {
        match self {
            Self::Typed { store, id } => super::resolve_run_filter(console, store, id, run_arg),
            Self::Bench(run) => {
                run.print_header(console);
                run.warn_and_show(console);
                Ok(run.filter())
            }
        }
    }

    /// The samples, each with the iteration it belongs to for a bench child
    /// (`None` for a typed run, whose sample JSON never named its run).
    pub(super) fn samples(
        &self,
        run: Option<usize>,
    ) -> Result<(Vec<Sample>, Vec<Option<usize>>), DevError> {
        match self {
            Self::Typed { store, id } => {
                let samples = store.query_sidecar_samples(id, run)?;
                let runs = vec![None; samples.len()];
                Ok((samples, runs))
            }
            Self::Bench(bench) => {
                let (samples, runs) = bench.samples(run);
                Ok((samples, runs.into_iter().map(Some).collect()))
            }
        }
    }

    pub(super) fn markers(&self, run: Option<usize>) -> Result<Vec<Marker>, DevError> {
        match self {
            Self::Typed { store, id } => store.query_sidecar_markers(id, run),
            Self::Bench(bench) => Ok(bench.markers(run)),
        }
    }

    pub(super) fn counters(&self, run: Option<usize>) -> Result<Vec<Counter>, DevError> {
        match self {
            Self::Typed { store, id } => store.query_sidecar_counters(id, run),
            Self::Bench(bench) => Ok(bench.counters(run)),
        }
    }

    /// A library call's stored boundaries; a bench child has none.
    pub(super) fn calls(&self, run: Option<usize>) -> Result<Vec<CallSpan>, DevError> {
        match self {
            Self::Typed { store, id } => store.query_sidecar_calls(id, run),
            Self::Bench(_) => Ok(Vec::new()),
        }
    }

    pub(super) fn sink_ends(&self, run: Option<usize>) -> Result<Vec<StoredSinkEnd>, DevError> {
        match self {
            Self::Typed { store, id } => store.query_sidecar_sink_ends(id, run),
            Self::Bench(bench) => Ok(bench.sink_ends(run)),
        }
    }

    /// What is known of run `run`'s process.
    pub(super) fn process(&self, console: &ConsoleSession, run: usize) -> Process {
        match self {
            Self::Typed { .. } => Process::Sampled,
            Self::Bench(bench) => bench.process(console, run),
        }
    }

    pub(super) fn cpu_tick_hz(&self, run: usize) -> Option<std::num::NonZeroU32> {
        match self {
            // Typed history predates source rates and keeps its local-rate
            // estimate when the reader can obtain one.
            Self::Typed { .. } => crate::process::clock_ticks_per_second(),
            Self::Bench(bench) => bench.cpu_tick_hz(run),
        }
    }

    /// Run `run`'s host trace from its child's clock: a bench child's only.
    pub(super) fn host(&self, run: usize) -> Option<crate::sidecar_fmt::HostProjection<'_>> {
        match self {
            Self::Typed { .. } => None,
            Self::Bench(bench) => bench.host(run),
        }
    }

    /// The selected process wall, when a measurement recorded one.
    pub(super) fn stall_wall_us(
        &self,
        console: &ConsoleSession,
        run: usize,
    ) -> Result<Option<i64>, DevError> {
        let Self::Typed { store, id } = self else {
            return Ok(self.process(console, run).wall_us());
        };
        let Some(row) = store.result_preview(console, id)? else {
            return Ok(None);
        };
        let (best, total) = store.query_sidecar_meta(id)?;
        Ok(typed_wall_us(
            run,
            best,
            total,
            row.elapsed,
            &row.iterations,
        ))
    }

    /// Refuse a `--call` that names no stream in the selected runs, looking
    /// at every kind of record, before any view filter narrows them.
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
        if let Self::Bench(bench) = self {
            return bench.check_call(console, run, call);
        }
        // A call is known by its boundaries, its markers, its counters or its
        // sink records: a sealed call with an empty snapshot may emit nothing
        // but its terminal record.
        let known = self.calls(run)?.iter().any(|s| s.call == call)
            || self
                .markers(run)?
                .iter()
                .any(|m| m.call.as_deref() == Some(call))
            || self
                .counters(run)?
                .iter()
                .any(|c| c.call.as_deref() == Some(call))
            || self.sink_ends(run)?.iter().any(|s| s.call == call);
        if known {
            Ok(())
        } else {
            Err(DevError::Config(format!(
                "--call: no call '{call}' in the selected runs"
            )))
        }
    }
}

/// The result row records the best run's wall. Only use positional iteration
/// data for other runs when the list covers the session. A sample span
/// measures the sampling window and cannot supply a missing process wall.
fn typed_wall_us(
    run: usize,
    best: usize,
    total: usize,
    elapsed: db::Wall,
    iterations: &[(Option<i64>, db::Wall)],
) -> Option<i64> {
    let wall = if run >= total {
        return None;
    } else if run == best {
        elapsed
    } else if iterations.len() == total && db::iteration_walls_are_contiguous(iterations) {
        iterations.get(run)?.1
    } else {
        return None;
    };
    i64::try_from(wall.ordering_key()).ok().filter(|&us| us > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_stalls_use_the_selected_runs_recorded_wall() {
        let best = db::Wall::from_micros(1_234);
        let other = db::Wall::from_legacy_millis(7);
        assert_eq!(typed_wall_us(1, 1, 2, best, &[]), Some(1_234));
        let iterations = [(Some(0), other), (Some(1), best)];
        assert_eq!(typed_wall_us(0, 1, 2, best, &iterations), Some(7_000));
        assert_eq!(typed_wall_us(0, 1, 2, best, &[(Some(0), best)]), None);
        assert_eq!(typed_wall_us(2, 1, 2, best, &iterations), None);
    }

    #[test]
    fn typed_stalls_omit_unusable_walls() {
        assert_eq!(typed_wall_us(0, 0, 1, db::Wall::from_micros(0), &[]), None);
        let huge = db::Wall::from_legacy_millis(i64::MAX);
        assert_eq!(typed_wall_us(0, 0, 1, huge, &[]), None);
    }
}
