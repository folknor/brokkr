//! One reduction of the typed observation stream, used by lane verdicts and
//! by the durable accounting reconciliation.

use std::collections::BTreeMap;

use super::{
    AttributionRefusal, ExecutionFailure, KillCause, ObsEvent, Observation, StreamEnd,
    StreamSource, TestResult,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaneVerdict {
    Pass,
    Fail,
    Incomplete,
    BudgetBlown,
    Stopped,
}

#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ProtocolIssue {
    MalformedRecord {
        detail: String,
    },
    OverlappingSuite,
    TestOutsideSuite {
        name: String,
    },
    SuiteCapacityExceeded {
        announced: u64,
        name: String,
    },
    SuiteCountMismatch {
        announced: u64,
        observed: u64,
    },
    SuiteSummaryWithoutOpen,
    SuiteMeasurementsMismatch {
        reported: u64,
        observed: u64,
    },
    SuiteTotalsMismatch {
        reported: (u64, u64, u64),
        observed: (u64, u64, u64),
    },
    DuplicateStart {
        name: String,
    },
    StartAfterTerminal {
        name: String,
    },
    RepeatedTerminal {
        name: String,
    },
    TerminalWithoutStart {
        name: String,
    },
    /// A name already reported in an earlier slot reported again in another,
    /// on a stream that carries one binary. Its harness ran a test twice; only
    /// cargo's own stream may legitimately reuse a name, one binary's suite
    /// after another's.
    NameAcrossSlots {
        name: String,
    },
}

impl std::fmt::Display for ProtocolIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MalformedRecord { detail } => write!(f, "malformed libtest record: {detail}"),
            Self::TestOutsideSuite { name } => write!(f, "{name} reported outside a suite"),
            Self::SuiteCapacityExceeded { announced, name } => write!(
                f,
                "{name} started after the suite had already started its announced {announced} tests"
            ),
            Self::SuiteCountMismatch {
                announced,
                observed,
            } => write!(
                f,
                "a suite announced {announced} tests but reported {observed} terminal results"
            ),
            Self::OverlappingSuite => f.write_str("a suite started inside an open suite"),
            Self::SuiteSummaryWithoutOpen => {
                f.write_str("a suite summary arrived with no open suite")
            }
            Self::SuiteMeasurementsMismatch { reported, observed } => write!(
                f,
                "a suite claimed {reported} measurements; its records show {observed}"
            ),
            Self::SuiteTotalsMismatch {
                reported: (passed, failed, ignored),
                observed: (observed_passed, observed_failed, observed_ignored),
            } => write!(
                f,
                "a suite claimed {passed} passed, {failed} failed, {ignored} ignored; its records show {observed_passed}, {observed_failed}, {observed_ignored}"
            ),
            Self::DuplicateStart { name } => write!(f, "{name} started twice"),
            Self::StartAfterTerminal { name } => write!(f, "{name} started again after its result"),
            Self::RepeatedTerminal { name } => write!(f, "{name} reported a second result"),
            Self::TerminalWithoutStart { name } => {
                write!(f, "{name} reported a result it was never seen starting")
            }
            Self::NameAcrossSlots { name } => {
                write!(
                    f,
                    "{name} was reported again in a later suite of the same binary"
                )
            }
        }
    }
}

/// One reason a run failed that no red test states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reason {
    /// The reason as printed, led by the stream's process-wide number.
    pub(crate) text: String,
    pub(crate) key: ReasonKey,
}

/// What identifies a [`Reason`] across runs: everything but the stream's
/// number, which differs on every invocation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ReasonKey {
    source: String,
    cause: ReasonCause,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ReasonCause {
    Protocol(ProtocolIssue),
    Other(String),
}

/// Where on a stream a record sits: inside the suite libtest opened (by
/// ordinal), or outside any suite. A test's identity on a stream is its slot
/// and its name, so cargo's stream - one binary's suite after another's - can
/// carry two binaries' tests of the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    Outside,
    Suite(u64),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ExecutionOutcome {
    streams: BTreeMap<u64, StreamOutcome>,
}

#[derive(Clone, Debug)]
pub(crate) struct StreamOutcome {
    source: StreamSource,
    suites_started: u64,
    suites_finished: u64,
    suite_open: bool,
    announced: u64,
    suite_starts: u64,
    /// The slot records land in now. Opened only by a valid suite start, so an
    /// overlapping start keeps the open suite's namespace.
    slot: Slot,
    suite_counts: (u64, u64, u64),
    suite_measured: u64,
    filtered_out: u64,
    tests: BTreeMap<(Slot, String), TestObservation>,
    /// The slots each name appeared in, so recurrence and lookup by name do
    /// not scan the stream.
    slots_by_name: BTreeMap<String, Vec<Slot>>,
    end: Option<StreamEnd>,
    exit: Option<(Option<i32>, Option<i32>)>,
    kills: Vec<KillCause>,
    refusals: Vec<AttributionRefusal>,
    run_failures: Vec<ExecutionFailure>,
    issues: Vec<ProtocolIssue>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TestObservation {
    pub(crate) started: bool,
    pub(crate) terminal: Option<TestResult>,
}

impl Default for StreamOutcome {
    fn default() -> Self {
        Self {
            source: StreamSource::Process,
            suites_started: 0,
            suites_finished: 0,
            suite_open: false,
            announced: 0,
            suite_starts: 0,
            slot: Slot::Outside,
            suite_counts: (0, 0, 0),
            suite_measured: 0,
            filtered_out: 0,
            tests: BTreeMap::new(),
            slots_by_name: BTreeMap::new(),
            end: None,
            exit: None,
            kills: Vec::new(),
            refusals: Vec::new(),
            run_failures: Vec::new(),
            issues: Vec::new(),
        }
    }
}

impl ExecutionOutcome {
    pub(crate) fn observe(&mut self, observation: &Observation) {
        self.observe_event(
            observation.stream,
            observation.source.clone(),
            &observation.event,
        );
    }

    pub(crate) fn observe_event(&mut self, stream: u64, source: StreamSource, event: &ObsEvent) {
        // Accounting tracks diagnostic capture separately. The live test
        // verdict still follows the test records and process status.
        if matches!(event, ObsEvent::StderrCaptureLost { .. }) {
            return;
        }
        let test_event = matches!(
            event,
            ObsEvent::SuiteStarted { .. }
                | ObsEvent::SuiteFinished { .. }
                | ObsEvent::LibtestSuiteFinished { .. }
                | ObsEvent::Measured { .. }
                | ObsEvent::Started { .. }
                | ObsEvent::Finished { .. }
        );
        let outcome = self.streams.entry(stream).or_insert_with(|| StreamOutcome {
            source: source.clone(),
            ..StreamOutcome::default()
        });
        // A kill or an exit can reach a stream first, under a placeholder
        // source; the stream's own records name what it really is, and that
        // decides whether a name may recur across its suites.
        if test_event && !outcome.has_test_activity() {
            outcome.source = source;
        }
        outcome.observe(event);
    }

    pub(crate) fn stream(&self, id: u64) -> Option<&StreamOutcome> {
        self.streams.get(&id)
    }

    pub(crate) fn counts(&self) -> (u64, u64, u64) {
        self.streams.values().fold((0, 0, 0), |mut counts, stream| {
            for test in stream.tests.values() {
                match test.terminal {
                    Some(TestResult::Ok) => counts.0 += 1,
                    Some(TestResult::Ignored) => counts.2 += 1,
                    Some(TestResult::Failed | TestResult::TimedOut | TestResult::Interrupted) => {
                        counts.1 += 1;
                    }
                    None => {}
                }
            }
            counts
        })
    }

    pub(crate) fn terminal_count(&self) -> usize {
        self.streams
            .values()
            .flat_map(|stream| stream.tests.values())
            .filter(|test| test.terminal.is_some())
            .count()
    }

    /// Summaries validated by the reducer and the tests those suites filtered out.
    pub(crate) fn summary_counts(&self) -> (u64, u64) {
        self.streams
            .values()
            .fold((0, 0), |(suites, filtered), stream| {
                (
                    suites + stream.suites_finished,
                    filtered.saturating_add(stream.filtered_out),
                )
            })
    }

    /// Each terminal record's name and result, retaining occurrences across streams and suites.
    pub(crate) fn terminal_results(&self) -> impl Iterator<Item = (&str, TestResult)> {
        self.streams
            .values()
            .flat_map(|stream| stream.tests.iter())
            .filter_map(|((_, name), test)| test.terminal.map(|result| (name.as_str(), result)))
    }

    /// The result of the one test by this name. `None` when no stream or
    /// several report it - a second occurrence, finished or not, makes the
    /// name ambiguous, and an ambiguous name proves nothing passed.
    pub(crate) fn test_result(&self, name: &str) -> Option<TestResult> {
        let mut holders = self
            .streams
            .values()
            .filter(|stream| stream.slots_by_name.contains_key(name));
        let only = holders.next()?;
        if holders.next().is_some() {
            return None;
        }
        only.test(name)?.terminal
    }

    /// Every reason the run failed that no red test states:
    /// [`Self::record_reasons`] and then [`Self::exit_reasons`].
    pub(crate) fn structural_reasons(&self) -> Vec<String> {
        self.record_reasons()
            .into_iter()
            .chain(self.exit_reasons())
            .map(|reason| reason.text)
            .collect()
    }

    /// What is wrong with the record itself: protocol issues, attribution
    /// refusals, engine failures.
    pub(crate) fn record_reasons(&self) -> Vec<Reason> {
        let mut reasons = Vec::new();
        for (id, stream) in &self.streams {
            for issue in &stream.issues {
                reasons.push(stream.reason(*id, ReasonCause::Protocol(issue.clone())));
            }
            for refusal in &stream.refusals {
                reasons.push(stream.reason(*id, ReasonCause::Other(refusal.detail())));
            }
            for failure in &stream.run_failures {
                match failure {
                    ExecutionFailure::EngineError => reasons.push(
                        stream.reason(*id, ReasonCause::Other("the test engine failed".into())),
                    ),
                }
            }
        }
        reasons
    }

    /// Each signal not attributed to a runner kill, and each unsuccessful
    /// exit no red test explains (on that stream, or anywhere for cargo), in a
    /// run that saw tests: cargo killed after green suites (its own stream
    /// carries none when harnesses are isolated), an `exit(1)` after the last
    /// test, a death mid-test - naming the tests it left unfinished.
    pub(crate) fn exit_reasons(&self) -> Vec<Reason> {
        // A run with no test activity anywhere (a build that failed) has its
        // own report. A red test explains its own harness's exit code and
        // cargo's exit code. A signal is a separate failure.
        if !self.has_test_activity() {
            return Vec::new();
        }
        let red = |stream: &StreamOutcome| {
            stream.tests.values().any(|test| {
                matches!(
                    test.terminal,
                    Some(TestResult::Failed | TestResult::TimedOut)
                )
            })
        };
        let red_anywhere = self.streams.values().any(red);
        let mut reasons = Vec::new();
        let mut cargo = Vec::new();
        for (id, stream) in &self.streams {
            let is_cargo = matches!(stream.source, StreamSource::Cargo);
            if !stream.kills.is_empty() {
                continue;
            }
            let has_red = red(stream) || (is_cargo && red_anywhere);
            let (how, into) = match stream.exit {
                Some((_, Some(signal))) => (format!("was killed by signal {signal}"), &mut reasons),
                Some((Some(code), None)) if code != 0 && !has_red => (
                    format!("exited with code {code}"),
                    if is_cargo { &mut cargo } else { &mut reasons },
                ),
                _ => continue,
            };
            // A death mid-test names what was running: the suspect.
            let unfinished: Vec<&str> = stream
                .tests
                .iter()
                .filter(|(_, test)| test.started && test.terminal.is_none())
                .map(|((_, name), _)| name.as_str())
                .collect();
            let detail = if unfinished.is_empty() {
                if has_red {
                    format!("the process {how}")
                } else {
                    format!("the process {how} though no test failed")
                }
            } else {
                format!("the process {how} while running {}", unfinished.join(", "))
            };
            into.push(stream.reason(*id, ReasonCause::Other(detail)));
        }
        // A harness that died is why cargo exited unsuccessfully; cargo's own
        // exit is a reason only when no harness gives one.
        if reasons.is_empty() {
            reasons = cargo;
        }
        reasons
    }

    pub(crate) fn has_test_activity(&self) -> bool {
        self.streams.values().any(StreamOutcome::has_test_activity)
    }

    /// The supervisor killed this process after another binary timed out.
    /// Its signal exit alone would look like a crash.
    pub(crate) fn cancelled_by_sibling(&self) -> bool {
        self.streams
            .values()
            .any(|stream| stream.kills.contains(&KillCause::Cancelled))
    }

    /// True when any stream's process ended by a signal.
    pub(crate) fn signalled(&self) -> bool {
        self.streams
            .values()
            .any(|stream| matches!(stream.exit, Some((_, Some(_)))))
    }

    pub(crate) fn failed_tests(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .streams
            .values()
            .flat_map(|stream| stream.tests.iter())
            .filter(|(_, test)| test.terminal == Some(TestResult::Failed))
            .map(|((_, name), _)| name.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    pub(crate) fn incomplete_reason(&self) -> String {
        if let Some(reason) = self
            .streams
            .values()
            .find_map(StreamOutcome::incomplete_reason)
        {
            return reason.into();
        }
        if !self.has_test_activity() {
            return "no libtest suite or terminal test record was observed".into();
        }
        "the observation stream did not contain a complete test run".into()
    }
}

impl StreamOutcome {
    pub(super) fn for_source(source: StreamSource) -> Self {
        Self {
            source,
            ..Self::default()
        }
    }

    /// Validate an input record before it can reach the clock or the journal.
    pub(super) fn accept(&mut self, event: &ObsEvent) -> Result<(), ProtocolIssue> {
        self.reduce(event, true)
    }

    fn observe(&mut self, event: &ObsEvent) {
        if let Err(issue) = self.reduce(event, false) {
            self.issues.push(issue);
        }
    }

    /// Older journals can contain raw terminal evidence that lacked a start,
    /// or repeat a name across slots. Keep those observations with their
    /// anomalies on replay. Live rejection leaves the lifecycle state intact.
    fn reduce(&mut self, event: &ObsEvent, live: bool) -> Result<(), ProtocolIssue> {
        match event {
            ObsEvent::SuiteStarted { test_count } => {
                if self.suite_open {
                    return Err(ProtocolIssue::OverlappingSuite);
                }
                self.slot = Slot::Suite(self.suites_started);
                self.suite_open = true;
                self.suites_started += 1;
                self.announced = *test_count;
                self.suite_starts = 0;
                self.suite_counts = (0, 0, 0);
                self.suite_measured = 0;
            }
            ObsEvent::Started { name } => return self.start(name, live),
            ObsEvent::Finished { name, result } => return self.finish(name, *result, false, live),
            ObsEvent::Measured { name } => return self.finish(name, TestResult::Ok, true, live),
            ObsEvent::SuiteFinished {
                passed,
                failed,
                ignored,
            } => {
                return self.close((*passed, *failed, *ignored), 0, 0);
            }
            ObsEvent::LibtestSuiteFinished {
                passed,
                failed,
                ignored,
                measured,
                filtered_out,
            } => {
                return self.close((*passed, *failed, *ignored), *measured, *filtered_out);
            }
            ObsEvent::RejectedLibtest { issue } => return Err(issue.clone()),
            ObsEvent::StreamEnded { end } => self.end = Some(*end),
            ObsEvent::Exited { code, signal } => self.exit = Some((*code, *signal)),
            ObsEvent::Killed { cause, .. } => self.kills.push(*cause),
            ObsEvent::RunFailed { reason } => self.run_failures.push(*reason),
            ObsEvent::AttributionRefused { refusal } => self.refusals.push(refusal.clone()),
            ObsEvent::SlowWarning { name } if live => {
                if !self
                    .tests
                    .get(&(self.slot, name.clone()))
                    .is_some_and(|test| test.started && test.terminal.is_none())
                {
                    return Err(ProtocolIssue::MalformedRecord {
                        detail: format!("slow warning for {name:?} without a running test"),
                    });
                }
            }
            ObsEvent::SlowWarning { .. }
            | ObsEvent::DoctestDeclined { .. }
            | ObsEvent::StderrCaptureLost { .. } => {}
        }
        Ok(())
    }

    fn start(&mut self, name: &str, live: bool) -> Result<(), ProtocolIssue> {
        if live && !self.suite_open {
            return Err(ProtocolIssue::TestOutsideSuite {
                name: name.to_owned(),
            });
        }
        let key = (self.slot, name.to_owned());
        if let Some(state) = self.tests.get(&key) {
            if state.terminal.is_some() {
                return Err(ProtocolIssue::StartAfterTerminal {
                    name: name.to_owned(),
                });
            }
            if state.started {
                return Err(ProtocolIssue::DuplicateStart {
                    name: name.to_owned(),
                });
            }
        }
        if live && self.suite_starts >= self.announced {
            return Err(ProtocolIssue::SuiteCapacityExceeded {
                announced: self.announced,
                name: name.to_owned(),
            });
        }
        let slot = self.note_slot(name, live);
        if live && slot.is_err() {
            return slot;
        }
        self.tests.entry(key).or_default().started = true;
        self.suite_starts += 1;
        slot
    }

    fn finish(
        &mut self,
        name: &str,
        result: TestResult,
        measured: bool,
        live: bool,
    ) -> Result<(), ProtocolIssue> {
        if live && !self.suite_open {
            return Err(ProtocolIssue::TestOutsideSuite {
                name: name.to_owned(),
            });
        }
        let key = (self.slot, name.to_owned());
        let started = self.tests.get(&key).is_some_and(|test| test.started);
        if live && !started {
            return Err(ProtocolIssue::TerminalWithoutStart {
                name: name.to_owned(),
            });
        }
        let slot = self.note_slot(name, live);
        if live && slot.is_err() {
            return slot;
        }
        let state = self.tests.entry(key).or_default();
        if state.terminal.is_some() {
            return Err(ProtocolIssue::RepeatedTerminal {
                name: name.to_owned(),
            });
        }
        state.terminal = Some(result);
        if measured {
            self.suite_measured += 1;
        } else if self.suite_open {
            match result {
                TestResult::Ok => self.suite_counts.0 += 1,
                TestResult::Ignored => self.suite_counts.2 += 1,
                _ => self.suite_counts.1 += 1,
            }
        }
        slot?;
        if started {
            Ok(())
        } else {
            Err(ProtocolIssue::TerminalWithoutStart {
                name: name.to_owned(),
            })
        }
    }

    fn close(
        &mut self,
        reported: (u64, u64, u64),
        measured: u64,
        filtered_out: u64,
    ) -> Result<(), ProtocolIssue> {
        if !self.suite_open {
            return Err(ProtocolIssue::SuiteSummaryWithoutOpen);
        }
        if self.suite_counts != reported {
            return Err(ProtocolIssue::SuiteTotalsMismatch {
                reported,
                observed: self.suite_counts,
            });
        }
        if self.suite_measured != measured {
            return Err(ProtocolIssue::SuiteMeasurementsMismatch {
                reported: measured,
                observed: self.suite_measured,
            });
        }
        let observed = reported.0 + reported.1 + reported.2 + measured;
        // Libtest's own --fail-fast can close a red suite early. Require
        // the summary to match every observed result even in that case.
        if observed > self.announced || (observed < self.announced && reported.1 == 0) {
            return Err(ProtocolIssue::SuiteCountMismatch {
                announced: self.announced,
                observed,
            });
        }
        self.suite_open = false;
        self.slot = Slot::Outside;
        self.suites_finished += 1;
        self.filtered_out = self.filtered_out.saturating_add(filtered_out);
        Ok(())
    }

    /// Record a name's first occurrence in a slot. The shared Cargo stream
    /// can reuse a name in a later binary, each with its own suite.
    fn note_slot(&mut self, name: &str, live: bool) -> Result<(), ProtocolIssue> {
        let slots = self.slots_by_name.entry(name.to_owned()).or_default();
        if slots.contains(&self.slot) {
            return Ok(());
        }
        let repeated = !slots.is_empty() && !matches!(self.source, StreamSource::Cargo);
        if !repeated || !live {
            slots.push(self.slot);
        }
        if repeated {
            Err(ProtocolIssue::NameAcrossSlots {
                name: name.to_owned(),
            })
        } else {
            Ok(())
        }
    }

    fn reason(&self, id: u64, cause: ReasonCause) -> Reason {
        let source = self.source.describe();
        let text = match &cause {
            ReasonCause::Protocol(issue) => format!("stream {id} ({source}): {issue}"),
            ReasonCause::Other(detail) => format!("stream {id} ({source}): {detail}"),
        };
        Reason {
            text,
            key: ReasonKey { source, cause },
        }
    }

    pub(crate) fn suite_open(&self) -> bool {
        self.suite_open
    }

    /// Every test observation on this stream, one per slot a name appeared in.
    pub(crate) fn tests(&self) -> impl Iterator<Item = &TestObservation> {
        self.tests.values()
    }

    /// The one observation of `name` on this stream; `None` when it never
    /// appeared or appeared in more than one slot.
    pub(crate) fn test(&self, name: &str) -> Option<&TestObservation> {
        match self.slots_by_name.get(name)?.as_slice() {
            [slot] => self.tests.get(&(*slot, name.to_owned())),
            _ => None,
        }
    }

    pub(crate) fn end(&self) -> Option<StreamEnd> {
        self.end
    }

    pub(crate) fn exit(&self) -> Option<(Option<i32>, Option<i32>)> {
        self.exit
    }

    pub(crate) fn issues(&self) -> &[ProtocolIssue] {
        &self.issues
    }

    pub(crate) fn has_test_activity(&self) -> bool {
        self.suites_started > 0 || !self.tests.is_empty()
    }

    fn requires_suite(&self) -> bool {
        !matches!(self.source, StreamSource::Engine)
    }

    /// Whether the observations establish a stream that owes an end.
    pub(crate) fn expects_end(&self) -> bool {
        self.has_test_activity() || self.exit.is_some()
    }

    fn incomplete_reason(&self) -> Option<&'static str> {
        // The drain can lose records before the first suite, including on
        // cargo's own stdout when the harnesses use dedicated pipes. A
        // process exit also identifies a stream whose drain owes an end.
        match self.end {
            Some(StreamEnd::Cancelled) => {
                return Some("brokkr stopped reading a test stream before it reached EOF");
            }
            Some(StreamEnd::ReadError) => {
                return Some("reading a test observation stream failed");
            }
            None if self.expects_end() => {
                return Some("a test observation stream never recorded how it ended");
            }
            None | Some(StreamEnd::Eof) => {}
        }
        if !self.has_test_activity() {
            return None;
        }
        if self.suite_open {
            return Some("a test suite started but did not report its summary");
        }
        if self.requires_suite()
            && (self.suites_started == 0 || self.suites_started != self.suites_finished)
        {
            return Some("the observed test suites did not all report their summaries");
        }
        self.tests
            .values()
            .any(|test| test.started && test.terminal.is_none())
            .then_some("a started test did not report a terminal result")
    }

    fn has_failure(&self) -> bool {
        self.tests.values().any(|test| {
            matches!(
                test.terminal,
                Some(TestResult::Failed | TestResult::TimedOut)
            )
        }) || self
            .exit
            .is_some_and(|(code, signal)| signal.is_some() || code.is_some_and(|code| code != 0))
    }
}

/// The only lane-level verdict, derived from the typed observations. Human
/// output reconstructed from JSON remains available for diagnostics, never as
/// evidence that a run passed or finished.
pub(crate) fn lane_verdict(outcome: &ExecutionOutcome) -> LaneVerdict {
    let streams: Vec<&StreamOutcome> = outcome.streams.values().collect();
    if streams
        .iter()
        .any(|stream| stream.kills.contains(&KillCause::Stopped))
    {
        return LaneVerdict::Stopped;
    }
    if streams.iter().any(|stream| {
        stream.kills.iter().any(|cause| {
            matches!(
                cause,
                KillCause::PerTest | KillCause::NoCompletion | KillCause::Idle | KillCause::Wall
            )
        }) || stream
            .tests
            .values()
            .any(|test| test.terminal == Some(TestResult::TimedOut))
    }) {
        return LaneVerdict::BudgetBlown;
    }
    if streams.iter().any(|stream| {
        !stream.issues.is_empty() || !stream.refusals.is_empty() || !stream.run_failures.is_empty()
    }) {
        return LaneVerdict::Fail;
    }
    if streams.iter().any(|stream| stream.has_failure()) {
        return LaneVerdict::Fail;
    }
    if !outcome.has_test_activity()
        || streams
            .iter()
            .any(|stream| stream.incomplete_reason().is_some())
    {
        return LaneVerdict::Incomplete;
    }
    if outcome.cancelled_by_sibling() {
        return LaneVerdict::Incomplete;
    }
    if streams.iter().any(|stream| {
        stream
            .tests
            .values()
            .any(|test| test.terminal == Some(TestResult::Interrupted))
    }) {
        return LaneVerdict::Incomplete;
    }
    LaneVerdict::Pass
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn green_harness_requires_the_silent_cargo_stream_to_reach_eof() {
        let mut green = ExecutionOutcome::default();
        let harness = StreamSource::Harness {
            executable: "example".into(),
        };
        for event in [
            ObsEvent::SuiteStarted { test_count: 1 },
            ObsEvent::Started { name: "a".into() },
            ObsEvent::Finished {
                name: "a".into(),
                result: TestResult::Ok,
            },
            ObsEvent::SuiteFinished {
                passed: 1,
                failed: 0,
                ignored: 0,
            },
            ObsEvent::StreamEnded {
                end: StreamEnd::Eof,
            },
        ] {
            green.observe_event(2, harness.clone(), &event);
        }
        green.observe_event(
            3,
            StreamSource::Rustdoc,
            &ObsEvent::DoctestDeclined {
                package: "example".into(),
            },
        );
        assert_eq!(lane_verdict(&green), LaneVerdict::Pass);

        for (end, reason) in [
            (
                None,
                Some("a test observation stream never recorded how it ended"),
            ),
            (
                Some(StreamEnd::Cancelled),
                Some("brokkr stopped reading a test stream before it reached EOF"),
            ),
            (
                Some(StreamEnd::ReadError),
                Some("reading a test observation stream failed"),
            ),
            (Some(StreamEnd::Eof), None),
        ] {
            let mut outcome = green.clone();
            if let Some(end) = end {
                outcome.observe_event(1, StreamSource::Cargo, &ObsEvent::StreamEnded { end });
            }
            outcome.observe_event(
                1,
                StreamSource::Cargo,
                &ObsEvent::Exited {
                    code: Some(0),
                    signal: None,
                },
            );
            if let Some(reason) = reason {
                assert_eq!(lane_verdict(&outcome), LaneVerdict::Incomplete, "{end:?}");
                assert_eq!(outcome.incomplete_reason(), reason);
            } else {
                assert_eq!(lane_verdict(&outcome), LaneVerdict::Pass);
            }
        }
    }

    #[test]
    fn a_failed_test_explains_an_exit_code_but_not_a_signal() {
        let mut outcome = ExecutionOutcome::default();
        for event in [
            ObsEvent::SuiteStarted { test_count: 2 },
            ObsEvent::Started { name: "red".into() },
            ObsEvent::Finished {
                name: "red".into(),
                result: TestResult::Failed,
            },
            ObsEvent::Exited {
                code: Some(101),
                signal: None,
            },
        ] {
            outcome.observe_event(1, StreamSource::Process, &event);
        }
        assert!(outcome.exit_reasons().is_empty());

        outcome.observe_event(
            1,
            StreamSource::Process,
            &ObsEvent::Started {
                name: "next".into(),
            },
        );
        outcome.observe_event(
            1,
            StreamSource::Process,
            &ObsEvent::Exited {
                code: None,
                signal: Some(6),
            },
        );
        assert_eq!(outcome.failed_tests(), vec!["red".to_owned()]);
        let reasons = outcome.exit_reasons();
        assert_eq!(reasons.len(), 1);
        assert!(
            reasons[0]
                .text
                .contains("killed by signal 6 while running next")
        );
    }
}
