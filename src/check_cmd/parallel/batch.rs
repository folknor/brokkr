//! One admission queue for consecutive lanes. Only execution overlaps.
//! The phase consumes completed lanes and their buffered output in plan order.

use super::*;
use std::collections::VecDeque;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

pub(in crate::check_cmd) struct Completed {
    pub(in crate::check_cmd) tap: LaneTap,
    budget: u32,
    runs: Vec<Result<BinaryRun, DevError>>,
    winner: Option<FirstTimeout>,
    elapsed: Duration,
    allocation_elapsed: Duration,
    pub(in crate::check_cmd) cancelled: bool,
}

impl Completed {
    pub(in crate::check_cmd) fn timed_out(&self) -> bool {
        self.winner.is_some()
    }

    pub(in crate::check_cmd) fn report(
        self,
        console: &ConsoleSession,
        project_root: &Path,
        state_root: &Path,
        sweep: &PlannedSweep,
        timings: Option<&mut Vec<TestTiming>>,
    ) -> Result<bool, DevError> {
        let Self {
            runs, budget, tap, ..
        } = self;
        record_parallel_tail(&sweep.label, budget, &runs);

        // Recorded before reporting, and for a red, aborted or interrupted sweep
        // too: every test that completed took the time it took. Per test name,
        // never `r.elapsed` (wall time moves with the grant). A test this run did
        // not complete - unselected, ignored, never started, hung, or in a binary
        // an interrupt cut off, which returns no observations - keeps its record.
        let observed: Vec<Observed> = runs
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .filter(|r| !r.skipped)
            .map(|r| Observed {
                key: r.timing_key.clone(),
                completed: r.completed.clone(),
            })
            .collect();
        timings_record_now(console, state_root, &sweep.entry_name, &observed);

        // An interrupt (or the watchdog) killed the in-flight groups and refused
        // the queued ones: the runs are not a verdict, so they are not reported.
        // What they observed is already journaled; the stop is what explains the
        // rest.
        if crate::shutdown::should_unwind() {
            tap.terminate(TerminationScope::Lane, stop_cause(), None);
            return Err(DevError::Interrupted);
        }

        let passed = report_runs(
            console,
            project_root,
            sweep,
            runs,
            self.winner.as_ref(),
            self.elapsed,
            self.allocation_elapsed,
            timings,
        )?;
        Ok(passed && !self.cancelled)
    }
}

#[derive(Default)]
struct Progress {
    start: OnceLock<Instant>,
    end: Mutex<Option<Instant>>,
}

impl Progress {
    fn elapsed(&self) -> Option<Duration> {
        let start = *self.start.get()?;
        Some(
            self.end
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .unwrap_or_else(Instant::now)
                .saturating_duration_since(start),
        )
    }
}

/// A timeout cancels the whole live fan-out. An ordinary failure only
/// closes admission to later lanes. Keep running the failing lane's queue.
#[allow(clippy::too_many_lines)]
pub(in crate::check_cmd) fn execute(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    mut plans: Vec<Plan<'_>>,
    commands: bool,
    overlap: bool,
) -> VecDeque<Completed> {
    assign(console, state_root, &mut plans);
    let Some(first) = plans.first() else {
        return VecDeque::new();
    };
    let budget = first.budget;
    debug_assert!(plans.iter().all(|p| p.budget == budget));
    let pool = Budget::new(budget);
    let aborted = Arc::new(OnceLock::new());
    let failed = AtomicUsize::new(plans.len());
    let progress: Vec<_> = plans.iter().map(|_| Progress::default()).collect();
    let mut runs: Vec<_> = plans
        .iter()
        .flat_map(|p| p.planned.iter().map(|_| None))
        .collect();
    // Results are disjoint mutable slots in report order. Reorder only the
    // references within each lane. A timeout identifies its slot even if
    // the worker then fails during cleanup.
    let mut pending = Vec::with_capacity(runs.len());
    let mut results = runs.iter_mut().enumerate();
    for (lane, plan) in plans.iter().enumerate() {
        let offset = pending.len();
        for (run, (index, result)) in plan.planned.iter().zip(&mut results) {
            pending.push((run.slots, (lane, index, run, result)));
        }
        pending[offset..].sort_by_key(|(_, (_, _, run, _))| run.rank);
    }
    let total = pending.len() as u64;
    let workers = pending
        .len()
        .min(usize::try_from(budget).unwrap_or(usize::MAX));
    let queue = Mutex::new(pending.into_iter());
    let label = if plans.len() == 1 {
        format!("parallel lane {}", first.sweep.label)
    } else {
        format!("{} parallel lanes from {}", plans.len(), first.sweep.label)
    };
    let activity = crate::lockfile::activity::Activity::begin(label);
    let handle = activity.handle();
    let finished = AtomicUsize::new(0);
    handle.progress(0, total);
    let work = || {
        loop {
            let next = admit(
                &queue,
                &pool,
                |(lane, ..)| {
                    aborted.get().is_some()
                        || *lane > failed.load(Ordering::Acquire)
                        || plans[..*lane].iter().any(|p| p.tap.has_failed_test())
                },
                |(lane, ..)| {
                    let plan = &plans[*lane];
                    progress[*lane].start.get_or_init(|| {
                        if overlap {
                            plan.tap.record(JournalRecord::LaneStarted {
                                lane: plan.tap.lane(),
                            });
                        }
                        plan.announce(console, commands);
                        Instant::now()
                    });
                },
            );
            let Some(((lane, index, run, result), claim)) = next else {
                break;
            };
            let plan = &plans[lane];
            let Ok(_permit) = claim else {
                *result = Some(Ok(BinaryRun::skipped_after_abort(
                    run.resolution,
                    &run.planned.binary,
                )));
                continue;
            };
            let _binary = crate::lockfile::activity::Activity::begin_under(
                &handle,
                format!(
                    "{}: {}/{}",
                    plan.sweep.label, run.planned.binary.package, run.planned.binary.target
                ),
            );
            let abort = test_runner::ParallelAbort {
                first: Arc::clone(&aborted),
                index,
            };
            let out = plan.run(console, project_root, state_root, run, &abort);
            if !matches!(&out, Ok(r) if r.verdict == LaneVerdict::Pass) {
                failed.fetch_min(lane, Ordering::Release);
            }
            if aborted.get().is_some_and(|(first, _)| *first == index) {
                plan.tap.terminate(
                    TerminationScope::Lane,
                    TerminationCause::SiblingTimeout,
                    None,
                );
            }
            *result = Some(out);
            let state = &progress[lane];
            *state
                .end
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
            handle.progress((finished.fetch_add(1, Ordering::Relaxed) + 1) as u64, total);
        }
    };
    let errors = run_parallel_workers(console, workers, &work);
    collect(plans, progress, runs, errors, aborted.get(), overlap)
}

/// Translate group-wide indices back to lane-local report positions.
/// The unstarted suffix has no journal, timings or verdicts to publish.
fn collect(
    plans: Vec<Plan<'_>>,
    progress: Vec<Progress>,
    runs: Vec<Option<Result<BinaryRun, DevError>>>,
    mut errors: Vec<DevError>,
    timeout: Option<&(usize, test_runner::TimeoutReason)>,
    overlap: bool,
) -> VecDeque<Completed> {
    let mut runs = runs.into_iter();
    let mut offset = 0;
    let mut completed = VecDeque::new();
    for (plan, state) in plans.into_iter().zip(progress) {
        let Some(elapsed) = state.elapsed() else {
            break;
        };
        let count = plan.planned.len();
        let mut results: Vec<_> = runs
            .by_ref()
            .take(count)
            .map(|r| {
                r.unwrap_or_else(|| {
                    Err(DevError::Internal("parallel worker left no result".into()))
                })
            })
            .collect();
        results.extend(errors.drain(..).map(Err));
        let winner = timeout.and_then(|(global, reason)| {
            let index = global.checked_sub(offset)?;
            let binary = &plan.planned.get(index)?.planned.binary;
            Some(FirstTimeout {
                index,
                label: format!("{}/{}", binary.package, binary.target),
                reason: reason.clone(),
            })
        });
        offset += count;
        let cancelled = winner.is_none()
            && (results.iter().any(|r| matches!(r, Ok(r) if r.skipped))
                || plan
                    .tap
                    .decisive_termination()
                    .is_some_and(|t| t.cause == TerminationCause::SiblingTimeout));
        if cancelled && timeout.is_some() {
            plan.tap.terminate(
                TerminationScope::Lane,
                TerminationCause::SiblingTimeout,
                None,
            );
        }
        if overlap {
            runtime_budget::record_wall(
                runtime_budget::Work::Lane,
                crate::check_cmd::Phase::Test,
                plan.sweep.label.clone(),
                elapsed,
            );
        }
        completed.push_back(Completed {
            tap: plan.tap,
            budget: plan.budget,
            runs: results,
            winner,
            elapsed,
            allocation_elapsed: plan.allocation_elapsed,
            cancelled,
        });
    }
    completed
}
