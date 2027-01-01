//! Resolve live observations against a lane and collect its failures.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, Weak};

use super::{
    ChargedTo, JournalRecord, StreamOrigin, Termination, TerminationCause, TerminationScope,
    run_stop_cause,
};
use crate::check_cmd::failures::FailedHow;
use crate::check_cmd::report::{FailedTest, report_failed_test};
use crate::check_cmd::runtime_budget::LaneTiming;
use crate::check_cmd::{CheckRun, Resolution, active_check_run};
use crate::output::ConsoleSession;
use crate::test_runner::{
    KillCause, ObsEvent, Observation, ObservationSink, StreamSource, TestResult, printable,
};

impl StreamOrigin {
    /// The cargo resolution of test `name` of this stream, and its name with
    /// where it ran.
    fn identify(&self, name: &str) -> (Option<&str>, String) {
        match self {
            Self::Binary {
                resolution, unit, ..
            }
            | Self::Engine { resolution, unit } => (resolution.as_deref(), unit.test_name(name)),
            Self::Doctest { resolution } => (resolution.as_deref(), format!("doctest {name}")),
            Self::Unattributed { detail } => (None, format!("{name} (on {detail})")),
        }
    }
}

/// One lane's handle on its run's journal. The tap keeps the decisive
/// termination, failed builds, and the planned binaries that presented a
/// stream so its memory use stays bounded as records arrive.
#[derive(Clone)]
pub(crate) struct LaneTap {
    lane: usize,
    run: Weak<CheckRun>,
    state: Arc<Mutex<TapState>>,
    runtime: Option<Arc<LaneTiming>>,
    /// The sweep a check lane reports its failed tests under. `None` collects
    /// none: `brokkr test` shows its output as it streams.
    sweep: Option<Arc<str>>,
}

#[derive(Default)]
struct TapState {
    decisive: Option<Termination>,
    failed_builds: BTreeSet<Resolution>,
    /// Failed tests since the last [`LaneTap::report_failures`].
    failures: Vec<ObservedFailure>,
    /// Every test that failed or overran, by name alone.
    failed: Vec<FailedName>,
}

/// One failed test as the run's closing list names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FailedName {
    pub(crate) resolution: Option<String>,
    /// With its binary, when the stream says which.
    pub(crate) test: String,
    pub(crate) how: FailedHow,
    /// The test's own name, all that a deadline on a shared stream knows.
    bare: String,
    placed: bool,
}

impl FailedName {
    /// What `rec` says failed. A test stopped by something else than its own
    /// deadline did not.
    fn of(rec: &JournalRecord) -> Option<Self> {
        match rec {
            JournalRecord::Observed { origin, event, .. }
            | JournalRecord::ObservedEnd { origin, event, .. } => {
                let ObsEvent::Finished { name, result } = event else {
                    return None;
                };
                let how = match result {
                    TestResult::Failed => FailedHow::Failed,
                    TestResult::TimedOut => FailedHow::TimedOut,
                    TestResult::Ok | TestResult::Ignored | TestResult::Interrupted => return None,
                };
                let (resolution, test) = origin.identify(name);
                Some(Self {
                    resolution: resolution.map(str::to_owned),
                    test,
                    how,
                    bare: name.clone(),
                    placed: true,
                })
            }
            JournalRecord::Terminated(t) if t.cause == TerminationCause::PerTestDeadline => {
                let bare = t.test.clone()?;
                let (resolution, test) = match &t.charged {
                    Some(charged) => (charged.resolution.clone(), charged.unit.test_name(&bare)),
                    None => (None, bare.clone()),
                };
                Some(Self {
                    resolution,
                    test,
                    how: FailedHow::TimedOut,
                    bare,
                    placed: t.charged.is_some(),
                })
            }
            _ => None,
        }
    }

    /// Add to `known`, once per execution: a deadline and a result can both
    /// describe one, and the deadline may not know its binary.
    fn note(self, known: &mut Vec<Self>) {
        let same = known.iter_mut().find(|other| {
            if self.placed && other.placed {
                (&self.resolution, &self.test) == (&other.resolution, &other.test)
            } else {
                self.bare == other.bare
            }
        });
        let Some(other) = same else {
            known.push(self);
            return;
        };
        let how = if self.how == FailedHow::TimedOut {
            self.how
        } else {
            other.how
        };
        if self.placed {
            *other = self;
        }
        other.how = how;
    }
}

/// One failed test as a libtest stream reported it.
struct ObservedFailure {
    origin: StreamOrigin,
    name: String,
    text: Arc<str>,
}

impl ObservedFailure {
    fn describe(&self, sweep: &str) -> FailedTest {
        let (resolution, what) = self.origin.identify(&self.name);
        let resolution = resolution.map_or_else(String::new, |r| format!(" ({r})"));
        let text = printable(&self.text);
        let text = text.trim_end();
        FailedTest {
            heading: printable(&format!("FAIL {sweep}{resolution}: {what}")),
            output: if text.is_empty() {
                "(its record carried no output)".into()
            } else {
                text.to_owned()
            },
        }
    }
}

impl LaneTap {
    pub(crate) fn new(lane: usize) -> Self {
        // Resolve the CLI's active run once. Runner workers and callbacks
        // use that captured owner even if a later command becomes active.
        Self::for_run(lane, active_check_run().as_ref())
    }

    pub(super) fn for_run(lane: usize, run: Option<&Arc<CheckRun>>) -> Self {
        Self {
            lane,
            run: run.map(Arc::downgrade).unwrap_or_default(),
            state: Arc::default(),
            runtime: None,
            sweep: None,
        }
    }

    pub(crate) fn for_check(lane: usize, label: &str) -> Self {
        let mut tap = Self::new(lane);
        tap.runtime = Some(Arc::new(LaneTiming::new(label)));
        tap.sweep = Some(label.into());
        tap
    }

    /// Report every failed test observed since the last call, whole. For the
    /// check's own thread, after each run that ended, however it ended: the
    /// sink only collects, because it runs on the thread that reads the test's
    /// output, and a slow console or log there would age the tests still
    /// running. Sorted, so concurrent binaries report in one order.
    pub(crate) fn report_failures(&self, console: &ConsoleSession) {
        let Some(sweep) = &self.sweep else {
            return;
        };
        let observed = self
            .state
            .lock()
            .map(|mut state| std::mem::take(&mut state.failures))
            .unwrap_or_default();
        let mut failures: Vec<FailedTest> = observed
            .iter()
            .map(|failure| failure.describe(sweep))
            .collect();
        failures.sort_by(|a, b| a.heading.cmp(&b.heading));
        for failed in failures {
            report_failed_test(console, failed);
        }
    }

    pub(crate) fn collect_runtime(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.collect();
        }
    }

    pub(crate) fn lane(&self) -> usize {
        self.lane
    }

    pub(crate) fn record(&self, rec: JournalRecord) {
        self.record_acknowledged(rec);
    }

    /// Admission to a shared queue stops as soon as a failure arrives,
    /// even when its binary has other tests left to run.
    pub(crate) fn has_failed_test(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| !state.failed.is_empty())
    }

    /// The tests that failed or overran so far, whatever became of the journal.
    pub(crate) fn failed_tests(&self) -> Vec<FailedName> {
        self.state
            .lock()
            .map(|state| state.failed.clone())
            .unwrap_or_default()
    }

    pub(super) fn record_acknowledged(&self, rec: JournalRecord) -> bool {
        // Ahead of the journal, whose write can block past the point where the
        // lane collects.
        if let Some(failed) = FailedName::of(&rec)
            && let Ok(mut state) = self.state.lock()
        {
            failed.note(&mut state.failed);
        }
        if let Some(runtime) = &self.runtime {
            runtime.observe(&rec);
        }
        let appended = self
            .run
            .upgrade()
            .is_some_and(|run| run.append_journal(&rec));
        if let JournalRecord::Terminated(t) = rec
            && let Ok(mut s) = self.state.lock()
        {
            s.decisive.get_or_insert(t);
        }
        appended
    }

    pub(crate) fn note_build_failure(&self, resolution: Resolution) {
        if let Ok(mut state) = self.state.lock() {
            state.failed_builds.insert(resolution);
        }
    }

    /// A build failure closes the lane in the journal. Write exactly one
    /// finish, after all its resolutions have had a chance to run.
    pub(crate) fn finish(&self, passed: bool) {
        let lane = self.lane();
        let failed_builds = self
            .state
            .lock()
            .map(|mut state| std::mem::take(&mut state.failed_builds))
            .unwrap_or_default();
        self.record(if !passed && !failed_builds.is_empty() {
            JournalRecord::LaneBuildFailed {
                lane,
                resolutions: Some(failed_builds),
            }
        } else {
            JournalRecord::LaneFinished { lane, passed }
        });
    }

    pub(crate) fn terminate(
        &self,
        scope: TerminationScope,
        cause: TerminationCause,
        test: Option<String>,
    ) {
        self.record(JournalRecord::Terminated(
            self.termination(scope, cause, test),
        ));
    }

    fn termination(
        &self,
        scope: TerminationScope,
        cause: TerminationCause,
        test: Option<String>,
    ) -> Termination {
        Termination {
            scope,
            lane: Some(self.lane),
            stream: None,
            cause,
            test,
            charged: None,
        }
    }

    /// At the join, use the winning watchdog's clock for the run stop and
    /// trailer. A sibling can record its cancellation before evidence collection
    /// finishes. Leave those stream records in their original order.
    pub(crate) fn decide_timeout(&self, reason: &crate::test_runner::TimeoutReason) {
        use crate::test_runner::TimeoutReason;
        let cause = match reason {
            TimeoutReason::Watched | TimeoutReason::OneTestWall => {
                TerminationCause::PerTestDeadline
            }
            TimeoutReason::NoCompletion | TimeoutReason::Idle | TimeoutReason::Wall { .. } => {
                TerminationCause::RunDeadline
            }
        };
        if let Ok(mut state) = self.state.lock() {
            state.decisive = Some(self.termination(TerminationScope::Lane, cause, None));
        }
    }

    /// The winning parallel deadline, otherwise the first termination.
    pub(crate) fn decisive_termination(&self) -> Option<Termination> {
        self.state.lock().ok().and_then(|s| s.decisive.clone())
    }

    /// A sink for one runner call. `origin` resolves each stream's source
    /// against the lane's plan. `shared` marks a cargo-launched run, whose
    /// own (`Process`) stream is cargo's: a kill charged there took the whole
    /// cargo group down, so it is lane-wide rather than one stream's.
    pub(crate) fn sink(
        &self,
        origin: impl Fn(&StreamSource) -> StreamOrigin + Send + Sync + 'static,
        shared: bool,
    ) -> ObservationSink {
        let tap = self.clone();
        std::sync::Arc::new(move |o: Observation| {
            let origin = origin(&o.source);
            // Ahead of the journal, whose write can block past the point
            // where the lane collects.
            if let (Some(_), Some(failure), ObsEvent::Finished { name, .. }) =
                (&tap.sweep, o.failure, &o.event)
                && let Ok(mut state) = tap.state.lock()
            {
                state.failures.push(ObservedFailure {
                    origin: origin.clone(),
                    name: name.clone(),
                    text: failure.text,
                });
            }
            let rec = match o.event {
                ObsEvent::Killed { cause, test } => {
                    let one_test = match &origin {
                        StreamOrigin::Binary { one_test, .. } => one_test.clone(),
                        _ => None,
                    };
                    let (cause, test) = match (cause, one_test) {
                        // A process launched for one test: whatever clock
                        // killed it was that test's own.
                        (
                            KillCause::PerTest
                            | KillCause::NoCompletion
                            | KillCause::Idle
                            | KillCause::Wall,
                            Some(t),
                        ) => (TerminationCause::PerTestDeadline, Some(t)),
                        (KillCause::PerTest, None) => (TerminationCause::PerTestDeadline, test),
                        (KillCause::NoCompletion | KillCause::Idle | KillCause::Wall, None) => {
                            (TerminationCause::RunDeadline, None)
                        }
                        (KillCause::Cancelled, _) => (TerminationCause::SiblingTimeout, None),
                        (KillCause::Stopped, _) => {
                            (run_stop_cause(tap.run.upgrade().as_deref()), None)
                        }
                    };
                    let lane_wide =
                        shared && matches!(o.source, StreamSource::Process | StreamSource::Cargo);
                    // A kill on one binary's stream is that binary's: the
                    // test it names is charged there and nowhere else.
                    let charged = match (&origin, &test, lane_wide) {
                        (
                            StreamOrigin::Binary {
                                resolution, unit, ..
                            },
                            Some(_),
                            false,
                        ) => Some(ChargedTo {
                            resolution: resolution.clone(),
                            unit: unit.clone(),
                        }),
                        _ => None,
                    };
                    JournalRecord::Terminated(Termination {
                        scope: if lane_wide {
                            TerminationScope::Lane
                        } else {
                            TerminationScope::Stream
                        },
                        lane: Some(tap.lane),
                        stream: Some(o.stream),
                        cause,
                        test,
                        charged,
                    })
                }
                ObsEvent::Exited { code, signal } => JournalRecord::ProcessExited {
                    lane: tap.lane,
                    stream: o.stream,
                    code,
                    signal,
                },
                event => JournalRecord::Observed {
                    lane: tap.lane,
                    stream: o.stream,
                    origin,
                    event,
                },
            };
            tap.record_acknowledged(rec)
        })
    }
}
