use std::time::Duration;

use super::judge::{Comparison, Sample, compare};
use super::{Lane, Measurements, Outcome, Scope, TestWall, Wall, Work};
use crate::config::CheckRuntimeConfig;

const SECOND: u64 = 1_000_000;

fn tests(names: &[&str], seconds: u64) -> Vec<TestWall> {
    names
        .iter()
        .map(|name| TestWall {
            lane: "suite".into(),
            resolution: None,
            binary: "bin".into(),
            name: (*name).into(),
            micros: seconds * SECOND,
        })
        .collect()
}

/// A run of one sweep: ten seconds or so of clippy, and the tests.
fn run(tests: Vec<TestWall>, clippy: u64) -> Measurements {
    let wall = |kind, phase: &str, label: &str, seconds: u64| Wall {
        kind,
        phase: phase.into(),
        label: label.into(),
        micros: seconds * SECOND,
    };
    let mut m = Measurements {
        walls: vec![
            wall(Work::Phase, "clippy", "", clippy),
            wall(Work::Sweep, "clippy", "suite", clippy),
            wall(Work::Lane, "test", "suite", 1),
        ],
        ..Measurements::default()
    };
    m.lanes.insert(
        "suite".into(),
        Lane {
            observed: tests.len() as u64,
            ..Lane::default()
        },
    );
    m.tests = tests;
    m
}

fn samples(walls: &[u64]) -> Vec<Sample> {
    walls
        .iter()
        .map(|wall| {
            let mut measurements = run(tests(&["a", "b"], 20), 10);
            Sample {
                age_s: 0,
                wall: wall * SECOND,
                sha: format!("sha{wall}"),
                tests: std::mem::take(&mut measurements.tests),
                measurements,
            }
        })
        .collect()
}

fn judge(
    policy: Option<CheckRuntimeConfig>,
    wall: u64,
    current: &Measurements,
    samples: &[Sample],
) -> Comparison {
    let outcome = Outcome {
        profile: None,
        scope: Scope::Full,
        passed: true,
        whole: true,
        elapsed: Duration::from_secs(wall),
        policy,
    };
    compare(&outcome, current, samples)
}

const ADVISORY: Option<CheckRuntimeConfig> = Some(CheckRuntimeConfig {
    max_seconds: None,
    tolerance_percent: None,
});

#[test]
fn a_project_without_the_table_is_never_judged() {
    let current = run(tests(&["a", "b"], 20), 10);
    let verdict = judge(None, 9_000, &current, &samples(&[100, 100, 100]));
    assert!(!verdict.over && !verdict.failed && !verdict.judged());
}

#[test]
fn the_same_work_is_judged_on_its_wall_against_the_median() {
    let current = run(tests(&["a", "b"], 20), 10);
    let good = samples(&[140, 100, 90, 100, 110]);
    let within = judge(ADVISORY, 115, &current, &good);
    assert_eq!(within.baseline_us, Some(100 * SECOND));
    assert!(!within.over);
    let over = judge(ADVISORY, 116, &current, &good);
    assert!(
        over.over && !over.failed,
        "an advisory overrun fails nothing"
    );
}

#[test]
fn a_tolerance_fails_the_run_and_replaces_the_default_slack() {
    let policy = Some(CheckRuntimeConfig {
        max_seconds: None,
        tolerance_percent: Some(0),
    });
    let current = run(tests(&["a", "b"], 20), 10);
    let good = samples(&[100, 100, 100]);
    assert!(!judge(policy, 100, &current, &good).over);
    assert!(judge(policy, 101, &current, &good).failed);
}

#[test]
fn two_samples_are_no_baseline() {
    let current = run(tests(&["a", "b"], 20), 10);
    let verdict = judge(ADVISORY, 900, &current, &samples(&[100, 100]));
    assert!(!verdict.over && !verdict.judged());
}

/// New tests make the run longer without making it slower.
#[test]
fn a_grown_suite_is_not_a_regression() {
    let current = run(tests(&["a", "b", "c", "d"], 20), 10);
    let verdict = judge(ADVISORY, 200, &current, &samples(&[100, 100, 100]));
    assert!(verdict.judged() && !verdict.over, "{verdict:?}");
    assert_eq!(verdict.baseline_us, None);
    assert_eq!(verdict.tests_delta, 2);
}

#[test]
fn growth_does_not_hide_slower_shared_tests() {
    let current = run(tests(&["a", "b", "c"], 30), 10);
    let verdict = judge(ADVISORY, 200, &current, &samples(&[100, 100, 100]));
    assert!(verdict.over, "{verdict:?}");
}

#[test]
fn a_slower_phase_shows_beside_a_grown_suite() {
    let current = run(tests(&["a", "b", "c"], 20), 30);
    let verdict = judge(ADVISORY, 200, &current, &samples(&[100, 100, 100]));
    assert!(verdict.over, "{verdict:?}");
}

/// A sweep the samples never ran is growth, in the phase it was added to.
#[test]
fn a_phase_with_a_new_sweep_is_not_compared() {
    let mut current = run(tests(&["a", "b"], 20), 60);
    current.walls.push(Wall {
        kind: Work::Sweep,
        phase: "clippy".into(),
        label: "extra".into(),
        micros: 50 * SECOND,
    });
    let verdict = judge(ADVISORY, 200, &current, &samples(&[100, 100, 100]));
    assert!(verdict.judged() && !verdict.over, "{verdict:?}");
}

#[test]
fn the_absolute_limit_needs_no_baseline() {
    let policy = Some(CheckRuntimeConfig {
        max_seconds: std::num::NonZeroU32::new(90),
        tolerance_percent: None,
    });
    let current = run(tests(&["a"], 1), 1);
    assert!(!judge(policy, 90, &current, &[]).over);
    assert!(judge(policy, 91, &current, &[]).failed);
}
