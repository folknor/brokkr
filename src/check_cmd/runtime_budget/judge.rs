//! Judges a full check's wall time against the project's limits and the last
//! good warm runs. A run that did the same work as the samples is compared on
//! its wall. One that did different work is compared on what both did, so new
//! tests and sweeps count as growth and not as a slowdown.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::store::{duration, total_walls};
use super::{Measurements, Outcome, TestWall, Work, micros};
use crate::check_cmd::Phase;

/// How many of the latest good runs the baseline is drawn from.
pub(super) const BASELINE_SAMPLES: i64 = 5;
/// How many of them must have measured a value before it is compared.
pub(super) const MIN_BASELINE_SAMPLES: usize = 3;
const ADVISORY_PERCENT: u32 = 15;
/// The least slack an advisory comparison, or one of shared work, allows.
const FLOOR_US: u64 = 3_000_000;

/// One good run the baseline is drawn from.
pub(super) struct Sample {
    pub(super) age_s: u64,
    pub(super) wall: u64,
    pub(super) sha: String,
    pub(super) measurements: Measurements,
    pub(super) tests: Vec<TestWall>,
}

impl Sample {
    pub(super) fn same_work(&self, other: &Self) -> bool {
        let now = self.tests.iter().map(TestWall::key).collect();
        same_work(&self.measurements, &now, other)
    }
}

/// Work this run and the baseline both did.
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Shared {
    what: String,
    now_us: u64,
    baseline_us: u64,
    limit_us: u64,
}

impl Shared {
    pub(super) fn over(&self) -> bool {
        self.now_us > self.limit_us
    }

    pub(super) fn describe(&self) -> String {
        format!(
            "{} took {} against {} with limit {}",
            self.what,
            duration(self.now_us),
            duration(self.baseline_us),
            duration(self.limit_us)
        )
    }
}

/// The stored verdict on one run. History reads old rows through it, so a
/// field added here needs a default.
#[derive(Debug, Default, Deserialize, Serialize)]
pub(super) struct Comparison {
    /// The baseline wall, when the run did the same work as the samples.
    pub(super) baseline_us: Option<u64>,
    pub(super) baseline_sha: Option<String>,
    pub(super) relative_limit_us: Option<u64>,
    pub(super) absolute_limit_us: Option<u64>,
    /// What was compared instead, when the run did different work.
    #[serde(default)]
    pub(super) shared: Vec<Shared>,
    /// Timed tests more (or fewer) than the latest sample had.
    #[serde(default)]
    pub(super) tests_delta: i64,
    pub(super) over: bool,
    pub(super) failed: bool,
    pub(super) first_observed_after: Option<String>,
    pub(super) growth: Vec<String>,
}

impl Comparison {
    /// Whether any limit was applied.
    pub(super) fn judged(&self) -> bool {
        self.absolute_limit_us.is_some()
            || self.relative_limit_us.is_some()
            || !self.shared.is_empty()
    }
}

/// `samples` holds the latest good runs, newest first, and is empty when the
/// run is not comparable. A project without a policy is never judged.
pub(super) fn compare(
    outcome: &Outcome<'_>,
    current: &Measurements,
    samples: &[Sample],
) -> Comparison {
    let Some(policy) = outcome.policy else {
        return Comparison::default();
    };
    let wall = micros(outcome.elapsed);
    let strict = policy.tolerance_percent;
    let max = absolute_limit(outcome);
    let over_absolute = max.is_some_and(|limit| wall > limit);
    let mut verdict = Comparison {
        absolute_limit_us: max,
        ..Comparison::default()
    };

    let now: HashSet<_> = current.tests.iter().map(TestWall::key).collect();
    let mut same: Vec<&Sample> = samples
        .iter()
        .filter(|sample| same_work(current, &now, sample))
        .collect();
    let over_relative = if same.len() >= MIN_BASELINE_SAMPLES {
        same.sort_by_key(|sample| sample.wall);
        let median = same[same.len() / 2];
        let limit = limit(median.wall, strict, strict.is_none());
        verdict.baseline_us = Some(median.wall);
        verdict.baseline_sha = Some(median.sha.clone());
        verdict.relative_limit_us = Some(limit);
        wall > limit
    } else {
        verdict.shared = shared_work(current, samples, strict);
        if let Some(latest) = samples.first() {
            verdict.tests_delta = count(current.tests.len()) - count(latest.tests.len());
        }
        verdict.shared.iter().any(Shared::over)
    };
    verdict.over = over_absolute || over_relative;
    verdict.failed = over_absolute || (strict.is_some() && over_relative);
    verdict
}

pub(super) fn absolute_limit(outcome: &Outcome<'_>) -> Option<u64> {
    let seconds = outcome.policy?.max_seconds?;
    Some(u64::from(seconds.get()) * 1_000_000)
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn limit(baseline: u64, strict: Option<u32>, floor: bool) -> u64 {
    let percent = u64::from(strict.unwrap_or(ADVISORY_PERCENT));
    let slack = baseline.saturating_mul(percent) / 100;
    baseline.saturating_add(if floor { slack.max(FLOOR_US) } else { slack })
}

/// The middle value, the higher one of an even count, once enough samples
/// measured it.
fn median(mut values: Vec<u64>) -> Option<u64> {
    if values.len() < MIN_BASELINE_SAMPLES {
        return None;
    }
    values.sort_unstable();
    values.get(values.len() / 2).copied()
}

type Job<'a> = (Work, &'a str, &'a str);
type TestKey<'a> = (&'a str, Option<&'a str>, &'a str, &'a str);

/// The sweeps, lanes and scripts a run did.
fn jobs(m: &Measurements) -> BTreeSet<Job<'_>> {
    m.walls
        .iter()
        .filter(|wall| matches!(wall.kind, Work::Sweep | Work::Lane | Work::Script))
        .map(|wall| (wall.kind, wall.phase.as_str(), wall.label.as_str()))
        .collect()
}

/// The same sweeps, the same executions per lane, and the same tests in the
/// same binaries.
fn same_work(current: &Measurements, now: &HashSet<TestKey<'_>>, sample: &Sample) -> bool {
    let executed = |m: &Measurements| -> Vec<(String, u64)> {
        m.lanes
            .iter()
            .map(|(label, lane)| (label.clone(), lane.observed))
            .collect()
    };
    let then: HashSet<_> = sample.tests.iter().map(TestWall::key).collect();
    jobs(current) == jobs(&sample.measurements)
        && executed(current) == executed(&sample.measurements)
        && *now == then
}

fn shared_work(current: &Measurements, samples: &[Sample], strict: Option<u32>) -> Vec<Shared> {
    let mut parts = Vec::new();
    let mut push = |what: &str, pairs: Vec<(u64, u64)>| {
        if pairs.is_empty() {
            return;
        }
        let (now_us, baseline_us) = pairs
            .into_iter()
            .fold((0_u64, 0_u64), |(now, base), (n, b)| {
                (now.saturating_add(n), base.saturating_add(b))
            });
        parts.push(Shared {
            what: what.into(),
            now_us,
            baseline_us,
            limit_us: limit(baseline_us, strict, true),
        });
    };

    let timed: Vec<HashMap<_, _>> = samples
        .iter()
        .map(|sample| {
            sample
                .tests
                .iter()
                .map(|test| (test.key(), test.micros))
                .collect()
        })
        .collect();
    push(
        "shared tests",
        current
            .tests
            .iter()
            .filter_map(|test| {
                let before = timed
                    .iter()
                    .filter_map(|tests| tests.get(&test.key()).copied())
                    .collect();
                Some((test.micros, median(before)?))
            })
            .collect(),
    );

    let jobs_now = jobs(current);
    let before: Vec<(BTreeSet<Job<'_>>, BTreeMap<Job<'_>, u64>)> = samples
        .iter()
        .map(|sample| {
            (
                jobs(&sample.measurements),
                total_walls(&sample.measurements),
            )
        })
        .collect();
    push(
        "shared phases outside the tests",
        total_walls(current)
            .into_iter()
            .filter(|((kind, phase, _), _)| *kind == Work::Phase && *phase != Phase::Test.as_str())
            .filter_map(|(key, wall)| {
                let in_phase = |jobs: &BTreeSet<Job<'_>>| -> Vec<(Work, String)> {
                    jobs.iter()
                        .filter(|(_, phase, _)| *phase == key.1)
                        .map(|(kind, _, label)| (*kind, (*label).to_owned()))
                        .collect()
                };
                let owed = in_phase(&jobs_now);
                let walls = before
                    .iter()
                    .filter(|(jobs, _)| in_phase(jobs) == owed)
                    .filter_map(|(_, walls)| walls.get(&key).copied())
                    .collect();
                Some((wall, median(walls)?))
            })
            .collect(),
    );
    parts
}
