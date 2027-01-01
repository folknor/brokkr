//! One admission queue for overlapping lanes. Only execution overlaps.
//! The phase consumes completed lanes and their buffered output in plan order.

use super::*;
use std::collections::VecDeque;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[derive(Default)]
pub(in crate::check_cmd) struct Batch {
    pub(in crate::check_cmd) ready: VecDeque<Completed>,
    /// First lane denied a reservation by an ordinary failure. It can be
    /// partially admitted or entirely absent from the reports.
    pub(in crate::check_cmd) fail_fast: Option<usize>,
}

pub(in crate::check_cmd) struct Completed {
    pub(in crate::check_cmd) tap: LaneTap,
    budget: u32,
    runs: Vec<RunResult>,
    winner: Option<FirstTimeout>,
    elapsed: Duration,
    allocation_elapsed: Duration,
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
    ) -> Result<Verdict, DevError> {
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

        report_runs(
            console,
            project_root,
            sweep,
            runs,
            self.winner.as_ref(),
            self.elapsed,
            self.allocation_elapsed,
            timings,
        )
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
/// closes the shared queue. Granted binaries keep their permits and finish.
#[allow(clippy::too_many_lines)]
pub(in crate::check_cmd) fn execute(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    mut plans: Vec<Plan<'_>>,
    commands: bool,
) -> Batch {
    let overlap = plans.len() > 1;
    assign(console, state_root, &mut plans);
    let Some(first) = plans.first() else {
        return Batch::default();
    };
    let budget = first.budget;
    debug_assert!(plans.iter().all(|p| p.budget == budget));
    if overlap {
        let labels = plans
            .iter()
            .map(|p| p.sweep.label.as_str())
            .collect::<Vec<_>>();
        console.detail(&format!(
            "test overlap group: {} (shared budget {budget})",
            labels.join(", ")
        ));
    }
    let _group = crate::recording::detail("group", || {
        let labels = plans
            .iter()
            .map(|p| crate::recording::label(&p.sweep.label))
            .collect::<Vec<_>>();
        serde_json::json!({"budget": budget, "lanes": labels})
    });
    let pool = Budget::new(budget);
    // Once the head of the shared queue is refused, every
    // remaining reservation is blocked by that same stop.
    let closed = OnceLock::new();
    let aborted = Arc::new(OnceLock::new());
    let failed = AtomicBool::new(false);
    let progress: Vec<_> = plans.iter().map(|_| Progress::default()).collect();
    let mut runs: Vec<_> = plans
        .iter()
        .flat_map(|p| p.planned.iter().map(|_| None))
        .collect();
    // Results are disjoint mutable slots in report order. Reorder only the
    // references across the entire group. A timeout identifies its slot even if
    // the worker then fails during cleanup.
    let mut pending = Vec::with_capacity(runs.len());
    let mut results = runs.iter_mut().enumerate();
    for (lane, plan) in plans.iter().enumerate() {
        for (run, (index, result)) in plan.planned.iter().zip(&mut results) {
            pending.push((run.slots, (lane, index, run, result)));
        }
    }
    pending.sort_by_key(|(_, (_, _, run, _))| run.rank);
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
                    if let Some(&(_, reason)) = closed.get() {
                        return Some(reason);
                    }
                    let reason = if crate::shutdown::should_unwind() {
                        stop_cause()
                    } else if aborted.get().is_some() {
                        TerminationCause::SiblingTimeout
                    } else if overlap
                        && (failed.load(Ordering::Acquire)
                            || plans.iter().any(|p| p.tap.has_failed_test()))
                    {
                        TerminationCause::FailFast
                    } else {
                        return None;
                    };
                    Some(closed.get_or_init(|| (plans[*lane].tap.lane(), reason)).1)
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
            // Keep the claim until the result is published. A sibling
            // can also stop a granted launch just before spawn.
            let out = match &claim {
                Err(reason) => Err(RunError::Refused(*reason)),
                Ok(_) => {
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
                    plan.run(console, project_root, state_root, run, &abort)
                }
            };
            if overlap && let Err(RunError::Refused(reason)) = &out {
                plan.tap.record(JournalRecord::BinaryRefused {
                    lane: plan.tap.lane(),
                    resolution: run.resolution.clone(),
                    unit: run.planned.unit.clone(),
                    cause: *reason,
                });
            }
            if claim.is_err() {
                *result = Some(out);
                continue;
            }
            // A standalone lane stops as soon as the deciding worker
            // returns, even if another worker is still draining output.
            if !overlap && aborted.get().is_some_and(|(first, _)| *first == index) {
                plan.tap.terminate(
                    TerminationScope::Lane,
                    TerminationCause::SiblingTimeout,
                    None,
                );
            }
            if !matches!(&out, Ok(r) if r.verdict == LaneVerdict::Pass) {
                failed.store(true, Ordering::Release);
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
    Batch {
        ready: collect(plans, progress, runs, errors, aborted.get(), overlap),
        fail_fast: match closed.into_inner() {
            Some((lane, TerminationCause::FailFast)) => Some(lane),
            _ => None,
        },
    }
}

/// Translate group-wide indices back to lane-local report positions.
/// An unstarted lane has no timings or verdict. Its slots still count
/// toward the global index of a timeout in another lane.
fn collect(
    plans: Vec<Plan<'_>>,
    progress: Vec<Progress>,
    runs: Vec<Option<RunResult>>,
    mut errors: Vec<DevError>,
    timeout: Option<&(usize, test_runner::TimeoutReason)>,
    overlap: bool,
) -> VecDeque<Completed> {
    let mut runs = runs.into_iter();
    let mut offset = 0;
    let mut completed = VecDeque::new();
    for (plan, state) in plans.into_iter().zip(progress) {
        let count = plan.planned.len();
        let lane_runs = runs.by_ref().take(count);
        let Some(elapsed) = state.elapsed() else {
            lane_runs.for_each(drop);
            offset += count;
            continue;
        };
        let mut results: Vec<_> = lane_runs
            .map(|r| {
                r.unwrap_or_else(|| {
                    Err(DevError::Internal("parallel worker left no result".into()).into())
                })
            })
            .collect();
        results.extend(errors.drain(..).map(|e| Err(e.into())));
        let winner = timeout.and_then(|(global, reason)| {
            let index = global.checked_sub(offset)?;
            let binary = &plan.planned.get(index)?.planned.binary;
            plan.tap.decide_timeout(reason);
            Some(FirstTimeout {
                index,
                label: format!("{}/{}", binary.package, binary.target),
                reason: reason.clone(),
            })
        });
        offset += count;
        if overlap {
            if let Some(&start) = state.start.get() {
                crate::recording::interval(
                    "lane",
                    start,
                    elapsed,
                    || serde_json::json!({"label":crate::recording::label(&plan.sweep.label),"phase":"test","overlap":true}),
                );
            }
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
        });
    }
    completed
}
