//! Estimate the end of the whole lane before spending a slot on a long binary.
//! Every multi-slot binary starts immediately. Only singletons queue, so the
//! same first-free-thread model works inside a binary and across binaries.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Clone, Copy)]
struct Job {
    report: usize,
    slots: u32,
    wall: u128,
    can_grow: bool,
}

/// A multi-slot job reserves all its slots until it exits. Allocate heap
/// entries only for actual jobs, even if the configured budget is enormous.
pub(super) fn finish(budget: u32, jobs: impl Iterator<Item = (u32, u128)>) -> u128 {
    let mut busy = BinaryHeap::new();
    let mut free = budget;
    let mut now = 0_u128;
    let mut end = 0;
    for (slots, cost) in jobs {
        while free < slots {
            let Some(Reverse((time, released))) = busy.pop() else {
                return u128::MAX;
            };
            now = time;
            free += released;
        }
        free -= slots;
        let done = now.saturating_add(cost);
        busy.push(Reverse((done, slots)));
        end = end.max(done);
    }
    end
}

fn lane(budget: u32, jobs: &[Job]) -> u128 {
    finish(budget, jobs.iter().map(|job| (job.slots, job.wall)))
}

/// Keep claims in their original reporting order. Return the launch rank
/// of each report, so a change of priority cannot reorder failures.
pub(super) fn schedule(
    claims: &mut [(usize, u32)],
    costs: &[Vec<u128>],
    budget: u32,
    target: u128,
) -> Vec<usize> {
    let wall = |report: usize, slots| {
        let tests = &costs[claims[report].0];
        finish(slots, tests.iter().map(|&us| (1, us)))
    };
    let mut spare = budget;
    let mut jobs: Vec<_> = claims
        .iter()
        .enumerate()
        .map(|(report, &(_, slots))| {
            if slots > 1 {
                spare -= slots;
            }
            Job {
                report,
                slots,
                wall: wall(report, slots),
                can_grow: true,
            }
        })
        .collect();
    let mut best = jobs.clone();
    let mut end = lane(budget, &best);

    // All wide claims must fit together and precede the one-slot queue.
    // Try longest first even if no claim changes.
    let initial_spare = spare;
    loop {
        jobs.sort_by_key(|job| (job.slots == 1, Reverse(job.wall), job.report));
        let candidate = lane(budget, &jobs);
        if candidate < end || (candidate == end && spare == initial_spare) {
            end = candidate;
            best.clone_from(&jobs);
        }
        if spare == 0 || end <= target {
            break;
        }

        // Widen the longest run that can benefit. Going from one to two
        // brings both slots into the initial group. Keep trying past ties:
        // two equal runs may both need widening to shorten the lane.
        let Some(job) = jobs
            .iter_mut()
            .filter(|j| j.can_grow && j.wall > target && (j.slots > 1 || spare >= 2))
            .max_by_key(|j| (j.wall, Reverse(j.report)))
        else {
            break;
        };
        // Never serialize a multi-binary lane behind one full-pool grant.
        if job.slots >= budget - 1 || job.slots as usize >= costs[claims[job.report].0].len() {
            job.can_grow = false;
            continue;
        }
        let wider = wall(job.report, job.slots + 1);
        // A tiny gain can disappear in timing noise while queued
        // binaries still pay for having fewer slots to start in.
        let gain = job.wall.saturating_sub(wider);
        if gain.saturating_mul(100) < job.wall.saturating_mul(u128::from(super::MIN_THREAD_GAIN)) {
            job.can_grow = false;
            continue;
        }
        spare -= if job.slots == 1 { 2 } else { 1 };
        job.slots += 1;
        job.wall = wider;
    }
    let mut ranks = vec![0; best.len()];
    for (rank, job) in best.into_iter().enumerate() {
        claims[job.report].1 = job.slots;
        ranks[job.report] = rank;
    }
    ranks
}
