//! Completed check runtime observations. The accounting tap supplies test
//! events, and phase and sweep scopes supply wall time. `judge` compares, and
//! `store` keeps the timeline.

mod opportunities;
pub(super) use opportunities::shorter;
mod judge;
#[cfg(test)]
mod judge_tests;
#[cfg(test)]
pub(crate) const SCHEMA_VERSION: i64 = store::SCHEMA.version;
mod store;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use super::{AccountingPlan, JournalRecord, Phase, StreamOrigin};
use crate::config::CheckRuntimeConfig;
use crate::git::{self, ReadDeadline, TreeState};
use crate::output::{CapturedOutput, ConsoleSession};
use crate::test_runner::{ObsEvent, TestResult};

pub(crate) use store::history;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Work {
    Phase,
    Sweep,
    Lane,
    Script,
    Rebuild,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Measurements {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recording: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_id: Option<String>,
    walls: Vec<Wall>,
    lanes: BTreeMap<String, Lane>,
    accounting_run: Option<String>,
    fresh: u64,
    rebuilt: u64,
    #[serde(skip)]
    artifacts: HashMap<Vec<String>, bool>,
    #[serde(skip)]
    tests: Vec<TestWall>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Wall {
    kind: Work,
    phase: String,
    label: String,
    micros: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Lane {
    expected: Option<usize>,
    observed: u64,
    timed: u64,
    /// Binaries with a timed test. Older rows don't have it.
    #[serde(default)]
    binaries: Option<usize>,
    tail: Option<Tail>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Tail {
    pub(super) binary: String,
    pub(super) binary_us: u64,
    pub(super) alone_us: u64,
    pub(super) slots: u32,
    pub(super) budget: u32,
    pub(super) cores: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct TestWall {
    lane: String,
    resolution: Option<String>,
    binary: String,
    name: String,
    micros: u64,
}

impl TestWall {
    fn key(&self) -> (&str, Option<&str>, &str, &str) {
        (
            &self.lane,
            self.resolution.as_deref(),
            &self.binary,
            &self.name,
        )
    }
}

static ACTIVE: Mutex<Option<Measurements>> = Mutex::new(None);

fn record(update: impl FnOnce(&mut Measurements)) {
    if let Ok(mut active) = ACTIVE.lock()
        && let Some(metrics) = active.as_mut()
    {
        update(metrics);
    }
}

pub(super) fn micros(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}

pub(super) struct Timer {
    _span: Option<crate::recording::Span>,
    kind: Work,
    phase: Phase,
    label: String,
    started: Instant,
}

pub(super) fn measure(kind: Work, phase: Phase, label: &str) -> Timer {
    Timer {
        _span: match kind {
            Work::Script | Work::Rebuild => None,
            _ => Some(crate::recording::detail(
                match kind {
                    Work::Lane => "lane",
                    Work::Sweep => "sweep",
                    _ => "phase",
                },
                || serde_json::json!({"phase":phase.as_str(),"label":crate::recording::label(label)}),
            )),
        },
        kind,
        phase,
        label: label.to_owned(),
        started: Instant::now(),
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        record_wall(
            self.kind,
            self.phase,
            std::mem::take(&mut self.label),
            self.started.elapsed(),
        );
    }
}

pub(super) fn record_wall(kind: Work, phase: Phase, label: String, elapsed: Duration) {
    let elapsed = micros(elapsed);
    record(|metrics| {
        metrics.walls.push(Wall {
            kind,
            phase: phase.as_str().into(),
            label,
            micros: elapsed,
        });
    });
}

pub(super) fn planned(plan: &super::check_plan::CheckPlan<'_>) {
    record(|m| m.work_id = Some(plan.work_id()));
}

pub(super) fn inventory(plan: &AccountingPlan, persisted: bool) {
    record(|metrics| {
        metrics.accounting_run = persisted.then(|| plan.run_id.clone());
        for lane in &plan.lanes {
            if matches!(
                lane.inventory,
                super::Inventory::Prepared { .. } | super::Inventory::Skipped(_)
            ) {
                metrics
                    .lanes
                    .entry(lane.label.clone())
                    .or_default()
                    .expected = Some(lane.inventory.executions().len());
            }
        }
    });
}

pub(super) fn lane_tail(label: &str, tail: Tail) {
    record(|metrics| metrics.lanes.entry(label.into()).or_default().tail = Some(tail));
}

fn lane_tests(label: &str, observations: LaneObservations) {
    record(|metrics| {
        observations.collect_into(metrics, label);
    });
}

impl LaneObservations {
    fn collect_into(self, metrics: &mut Measurements, label: &str) {
        let lane = metrics.lanes.entry(label.into()).or_default();
        if self.superseded {
            lane.expected = None;
        }
        lane.observed = self.completed;
        lane.timed = self.tests.len() as u64;
        let binaries: HashSet<_> = self
            .tests
            .keys()
            .map(|(resolution, binary, _)| (resolution, binary))
            .collect();
        lane.binaries = Some(binaries.len());
        metrics.tests.extend(self.tests.into_values());
    }
}

/// Use Cargo's compiler-artifact freshness field, from the build output
/// already captured by check. Stop at the build boundary in mixed streams.
pub(super) fn cargo(
    captured: &CapturedOutput,
    phase: Option<Phase>,
    build_wall: Option<Duration>,
    mixed_stream: bool,
) {
    #[derive(Deserialize)]
    struct Artifact {
        reason: String,
        fresh: bool,
        filenames: Vec<String>,
    }
    if !ACTIVE.lock().is_ok_and(|active| active.is_some()) {
        return;
    }
    let stdout = String::from_utf8_lossy(&captured.stdout);
    let mut artifacts = Vec::new();
    for line in stdout.lines() {
        if mixed_stream
            && line.contains("\"build-finished\"")
            && matches!(
                crate::cargo_json::CargoRecord::parse(line),
                Some(crate::cargo_json::CargoRecord::BuildFinished(_))
            )
        {
            break;
        }
        if !line.contains("\"compiler-artifact\"") {
            continue;
        }
        if let Ok(mut artifact) = serde_json::from_str::<Artifact>(line)
            && artifact.reason == "compiler-artifact"
            && !artifact.filenames.is_empty()
        {
            artifact.filenames.sort_unstable();
            artifacts.push(artifact);
        }
    }
    record(|metrics| {
        if let (Some(phase), Some(elapsed)) = (phase, build_wall)
            && artifacts.iter().any(|artifact| !artifact.fresh)
        {
            metrics.walls.push(Wall {
                kind: Work::Rebuild,
                phase: phase.as_str().into(),
                label: String::new(),
                micros: micros(elapsed),
            });
        }
        for artifact in artifacts {
            metrics
                .artifacts
                .entry(artifact.filenames)
                .and_modify(|fresh| *fresh &= artifact.fresh)
                .or_insert(artifact.fresh);
        }
    });
}

/// Time the typed test events that already reach the accounting tap.
/// Stream ids disambiguate concurrent harnesses and recurring test names.
#[derive(Default)]
struct LaneObservations {
    superseded: bool,
    started: HashMap<(u64, String), Instant>,
    tests: HashMap<(Option<String>, String, String), TestWall>,
    completed: u64,
}

pub(super) struct LaneTiming {
    label: String,
    observations: Mutex<LaneObservations>,
}

impl LaneTiming {
    pub(super) fn new(label: &str) -> Self {
        Self {
            label: label.into(),
            observations: Mutex::default(),
        }
    }

    pub(super) fn observe(&self, record: &JournalRecord) {
        let now = Instant::now();
        if let Ok(mut observations) = self.observations.lock() {
            observations.observe(&self.label, record, now);
        }
    }

    pub(super) fn collect(&self) {
        if let Ok(mut observations) = self.observations.lock() {
            lane_tests(&self.label, std::mem::take(&mut *observations));
        }
    }
}

impl LaneObservations {
    fn observe(&mut self, label: &str, record: &JournalRecord, now: Instant) {
        let (stream, origin, event) = match record {
            JournalRecord::Observed {
                stream,
                origin,
                event,
                ..
            }
            | JournalRecord::ObservedEnd {
                stream,
                origin,
                event,
                ..
            } => (*stream, origin, event),
            JournalRecord::LaneSuperseded { .. } => {
                *self = Self {
                    superseded: true,
                    ..Self::default()
                };
                return;
            }
            _ => return,
        };
        match event {
            ObsEvent::Started { name } => {
                self.started.entry((stream, name.clone())).or_insert(now);
            }
            ObsEvent::Finished { name, result } => {
                let started = self.started.remove(&(stream, name.clone()));
                if *result != TestResult::Ignored {
                    self.completed += 1;
                }
                if *result == TestResult::Ok
                    && let Some(started) = started
                {
                    self.finished(label, origin, name, now.saturating_duration_since(started));
                }
            }
            ObsEvent::Measured { name } => {
                self.started.remove(&(stream, name.clone()));
                self.completed += 1;
            }
            _ => {}
        }
    }

    fn finished(&mut self, label: &str, origin: &StreamOrigin, name: &str, elapsed: Duration) {
        let (resolution, unit) = match origin {
            StreamOrigin::Binary {
                resolution, unit, ..
            }
            | StreamOrigin::Engine { resolution, unit } => (resolution, unit),
            _ => return,
        };
        let binary = unit.id();
        let key = (resolution.clone(), binary.clone(), name.to_owned());
        self.tests.entry(key).or_insert_with(|| TestWall {
            lane: label.into(),
            resolution: resolution.clone(),
            binary,
            name: name.into(),
            micros: micros(elapsed),
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Full,
    Partial,
    Scoped,
    Prose,
    Selection,
    Planning,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Partial => "partial",
            Self::Scoped => "scoped",
            Self::Prose => "prose",
            Self::Selection => "selection",
            Self::Planning => "planning",
        }
    }
}

struct GitSample {
    head: Option<git::Commit>,
    clean: Option<bool>,
}

impl GitSample {
    fn capture(console: &ConsoleSession, root: &Path) -> Self {
        let head = git::head(console, root, ReadDeadline::Standard).ok();
        let clean = head.as_ref().and_then(|_| {
            TreeState::read_for_measurement(console, root, &[], None)
                .map(|tree| !tree.for_install(console))
        });
        Self { head, clean }
    }
}

pub(super) struct Recording<'a> {
    state_root: &'a Path,
    build_root: &'a Path,
    git: GitSample,
    started: SystemTime,
}

#[derive(Clone, Copy)]
pub(super) struct Outcome<'a> {
    pub(super) profile: Option<&'a str>,
    pub(super) scope: Scope,
    /// Every phase that ran passed, so the budget applies.
    pub(super) passed: bool,
    /// Nothing the run owed was left out. One with a gap is held to the budget
    /// and never becomes a baseline.
    pub(super) whole: bool,
    pub(super) elapsed: Duration,
    /// The project's `[test.check_runtime]`. Without one nothing is compared.
    pub(super) policy: Option<CheckRuntimeConfig>,
}

impl<'a> Recording<'a> {
    pub(super) fn begin(
        console: &ConsoleSession,
        state_root: &'a Path,
        build_root: &'a Path,
    ) -> Self {
        let git = GitSample::capture(console, build_root);
        if let Ok(mut active) = ACTIVE.lock() {
            *active = Some(Measurements::default());
        }
        Self {
            state_root,
            build_root,
            git,
            started: SystemTime::now(),
        }
    }

    /// Return whether an otherwise successful check failed its runtime policy.
    pub(super) fn finish(self, console: &ConsoleSession, outcome: Outcome<'_>) -> bool {
        let Some(mut measurements) = ACTIVE.lock().ok().and_then(|mut active| active.take()) else {
            return false;
        };
        for fresh in measurements.artifacts.drain().map(|(_, fresh)| fresh) {
            if fresh {
                measurements.fresh += 1;
            } else {
                measurements.rebuilt += 1;
            }
        }
        measurements.recording = crate::recording::id();
        crate::recording::fact("check", || {
            serde_json::json!({
                "scope": outcome.scope.name(), "whole":outcome.whole,
                "accounting_run": measurements.accounting_run,
            })
        });
        if measurements.fresh + measurements.rebuilt > 0 {
            crate::recording::fact(
                "artifacts",
                || serde_json::json!({"fresh":measurements.fresh,"rebuilt":measurements.rebuilt}),
            );
        }
        let clean = if !outcome.whole {
            // Only a run known to be clean is a baseline candidate.
            None
        } else if self.git.clean == Some(true) && outcome.passed {
            let end = GitSample::capture(console, self.build_root);
            Some(end.clean == Some(true) && end.head == self.git.head)
        } else {
            self.git.clean
        };
        let assessed = store::record(
            console,
            self.state_root,
            self.started,
            self.git.head.as_ref(),
            clean,
            &outcome,
            &measurements,
        );
        match assessed {
            Ok(failed) => failed,
            Err(error) => {
                console.warn(&format!(
                    "check runtime history could not be updated ({error})"
                ));
                store::absolute(console, &outcome)
            }
        }
    }
}

impl Drop for Recording<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE.lock() {
            active.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check_cmd::{BinaryUnit, ExecutionEnd, TerminationCause};

    /// A finish that carries how it ended counts like any other, and only a
    /// pass gets a duration.
    #[test]
    fn finishes_with_an_execution_end_are_counted() {
        let origin = StreamOrigin::Engine {
            resolution: None,
            unit: BinaryUnit {
                package_id: "path+file:///example#0.1.0".into(),
                package: "example".into(),
                kind: "test".into(),
                target: "suite".into(),
            },
        };
        let observed = |event| JournalRecord::Observed {
            lane: 0,
            stream: 1,
            origin: origin.clone(),
            event,
        };
        let finished = |name: &str, result| ObsEvent::Finished {
            name: name.into(),
            result,
        };
        let ended = |name, result, end| JournalRecord::ObservedEnd {
            lane: 0,
            stream: 1,
            origin: origin.clone(),
            event: finished(name, result),
            end,
        };
        let mut seen = LaneObservations::default();
        let now = Instant::now();
        for name in ["passed", "aborted", "killed"] {
            let started = observed(ObsEvent::Started { name: name.into() });
            seen.observe("engine", &started, now);
        }
        for record in [
            observed(finished("passed", TestResult::Ok)),
            ended(
                "aborted",
                TestResult::Failed,
                ExecutionEnd::Signal { signal: 6 },
            ),
            ended(
                "killed",
                TestResult::Interrupted,
                ExecutionEnd::Stopped {
                    cause: TerminationCause::FailFast,
                    signal: Some(9),
                },
            ),
        ] {
            seen.observe("engine", &record, now + Duration::from_millis(5));
        }
        assert_eq!(seen.completed, 3);
        assert!(seen.started.is_empty(), "every start was paired");
        let timed: Vec<_> = seen
            .tests
            .values()
            .map(|test| (test.name.as_str(), test.micros))
            .collect();
        assert_eq!(timed, [("passed", 5_000)]);
    }

    #[test]
    fn replacement_counts_have_no_planned_denominator() {
        let mut metrics = Measurements::default();
        metrics.lanes.entry("suite".into()).or_default().expected = Some(1);
        let mut seen = LaneObservations::default();
        let now = Instant::now();
        let finish = |name: &str| JournalRecord::Observed {
            lane: 0,
            stream: 1,
            origin: StreamOrigin::Engine {
                resolution: None,
                unit: BinaryUnit {
                    package_id: "pkg".into(),
                    package: "pkg".into(),
                    kind: "test".into(),
                    target: "suite".into(),
                },
            },
            event: ObsEvent::Finished {
                name: name.into(),
                result: TestResult::Ok,
            },
        };
        seen.observe("suite", &finish("old"), now);
        let replacement = JournalRecord::LaneSuperseded {
            lane: 0,
            reason: "changed artifacts".into(),
        };
        seen.observe("suite", &replacement, now);
        for name in ["first", "second"] {
            seen.observe("suite", &finish(name), now);
        }
        seen.collect_into(&mut metrics, "suite");
        let lane = &metrics.lanes["suite"];
        assert_eq!(lane.expected, None);
        assert_eq!(lane.observed, 2);
    }
}
