// Pure interpretation of the prepared plan and its journal.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};
use std::path::Path;

use super::super::Resolution;
use super::super::lanes::LaneIdx;
use super::journal::{
    ExecutionEnd, JournalReader, JournalRecord, StreamOrigin, Termination, TerminationCause,
    TerminationScope,
};
use super::plan::{AccountingPlan, BinaryUnit, ExecutionId, Inventory, PairId};
use crate::test_runner::{
    ExecutionFailure, ExecutionOutcome, KillCause, LaneVerdict, ObsEvent, ProtocolIssue,
    StderrCaptureLoss, StreamEnd, StreamOutcome, StreamSource, TestResult, lane_verdict,
};

// ----- outcomes -----

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Passed,
    Failed,
    TimedOut,
    Interrupted,
    Ignored,
    Unobserved,
}

impl Outcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
            Self::Ignored => "ignored",
            Self::Unobserved => "unobserved",
        }
    }
}

/// Why an outcome is what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Detail {
    Assertion,
    Signal,
    /// Replay retains the journal's signal number; the detail label is `signal`.
    EngineSignal(i32),
    SpawnError,
    BuildFailed,
    PerTestDeadline,
    /// A run-level clock with no test to charge.
    RunDeadline,
    PhaseDeadline,
    SiblingTimeout,
    FailFast,
    /// The drain stopped reading with the pipe still open.
    StreamTruncated,
    ReadError,
    Interrupt,
    /// The stream ended normally without this test's terminal record - its
    /// harness died, with no termination brokkr recorded to explain it.
    MissingTerminal,
    EngineError,
}

impl Detail {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Assertion => "assertion",
            Self::Signal | Self::EngineSignal(_) => "signal",
            Self::SpawnError => "spawn_error",
            Self::BuildFailed => "build_failed",
            Self::PerTestDeadline => "per_test_deadline",
            Self::RunDeadline => "run_deadline",
            Self::PhaseDeadline => "phase_deadline",
            Self::SiblingTimeout => "sibling_timeout",
            Self::FailFast => "fail_fast",
            Self::StreamTruncated => "stream_truncated",
            Self::ReadError => "read_error",
            Self::Interrupt => "interrupt",
            Self::MissingTerminal => "missing_terminal",
            Self::EngineError => "engine_error",
        }
    }

    fn of_cause(cause: TerminationCause) -> Self {
        match cause {
            TerminationCause::PerTestDeadline => Self::PerTestDeadline,
            TerminationCause::RunDeadline => Self::RunDeadline,
            TerminationCause::PhaseDeadline => Self::PhaseDeadline,
            TerminationCause::SiblingTimeout => Self::SiblingTimeout,
            TerminationCause::FailFast => Self::FailFast,
            TerminationCause::Interrupt => Self::Interrupt,
            TerminationCause::EngineError => Self::EngineError,
        }
    }

    /// What a stop means for an execution it was not charged to: a per-test
    /// deadline elsewhere is a sibling's timeout, anything else is its own
    /// cause.
    fn of_stop(cause: TerminationCause) -> Self {
        match cause {
            TerminationCause::PerTestDeadline => Self::SiblingTimeout,
            other => Self::of_cause(other),
        }
    }

    /// Why a failed execution failed, from how the engine said it ended. A
    /// stop explains an interruption, never a failure.
    fn of_failure(end: &ExecutionEnd) -> Option<Self> {
        match end {
            ExecutionEnd::Signal { signal } => Some(Self::EngineSignal(*signal)),
            ExecutionEnd::SpawnError { .. } => Some(Self::SpawnError),
            ExecutionEnd::ObservationError { .. } => Some(Self::ReadError),
            ExecutionEnd::Stopped { .. } => None,
        }
    }
}

impl serde::Serialize for Detail {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A protocol or attribution transition that cannot happen in an honest,
/// attributable run. Each one fails the green invariant; none is ever
/// deduplicated away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AnomalyKind {
    DuplicateStart,
    StartAfterTerminal,
    RepeatedTerminal,
    TerminalWithoutStart,
    /// A binary's stream reported a name again in a later suite: its harness
    /// ran the test twice.
    NameAcrossSlots,
    /// One expected execution reported on a second stream: two harness
    /// invocations ran what the plan expects run once.
    DuplicateExecution,
    /// A record for a test the plan does not expect from this binary.
    UnplannedTest,
    OverlappingSuite,
    MissingSuiteClosure,
    MalformedLibtestRecord,
    SuiteTotalsMismatch,
    /// libtest's slow-test warning: past 60s under a 20s cap.
    SlowWarning,
    /// Test records on a stream nothing in the plan accounts for.
    UnattributedEvents,
    AttributionError,
    /// A harness process exited nonzero, or by a signal, though every test it
    /// reported passed, nothing recorded stopped it and it left no test
    /// unfinished: a teardown abort, an `exit(1)` after the last test. The
    /// tests' own results are whole and green; the process they ran in is not,
    /// and a pass that ignored that would be the pass of a crashed run.
    UncleanExit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitDisposition {
    Signal(i32),
    Code(i32),
    Unknown,
}

/// Structured context for a reconciliation anomaly. The serializer emits the
/// same prose string as before, while reconciliation keeps the cause and its
/// data typed until presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AnomalyDetail {
    ExternalMessage(String),
    UnattributedEvents {
        reason: String,
    },
    OverlappingSuite {
        unit: BinaryUnit,
    },
    StartAfterTerminal {
        unit: BinaryUnit,
        test: String,
    },
    DuplicateStart {
        unit: BinaryUnit,
        test: String,
    },
    DuplicateExecution {
        unit: BinaryUnit,
        test: String,
        stream: u64,
    },
    UnplannedStart {
        unit: BinaryUnit,
        test: String,
    },
    RepeatedTerminal {
        unit: BinaryUnit,
        test: String,
    },
    TerminalWithoutStart {
        unit: BinaryUnit,
        test: String,
    },
    NameAcrossSlots {
        unit: BinaryUnit,
        test: String,
    },
    UnplannedTerminal {
        unit: BinaryUnit,
        test: String,
    },
    SlowWarning {
        unit: BinaryUnit,
        test: String,
    },
    SuiteSummaryWithoutOpen {
        unit: BinaryUnit,
    },
    SuiteTotalsMismatch {
        unit: BinaryUnit,
        reported: (u64, u64, u64),
        observed: (u64, u64, u64),
    },
    MissingSuiteClosure {
        unit: BinaryUnit,
    },
    UncleanExit {
        unit: BinaryUnit,
        disposition: ExitDisposition,
    },
}

impl Display for AnomalyDetail {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExternalMessage(message) => f.write_str(message),
            Self::UnattributedEvents { reason } => {
                write!(
                    f,
                    "test records on a stream the plan cannot attribute ({reason})"
                )
            }
            Self::OverlappingSuite { unit } => {
                write!(f, "{}: a suite started inside an open suite", unit.id())
            }
            Self::StartAfterTerminal { unit, test } => {
                write!(
                    f,
                    "{}/{test} started again after its terminal record",
                    unit.id()
                )
            }
            Self::DuplicateStart { unit, test } => write!(f, "{}/{test} started twice", unit.id()),
            Self::DuplicateExecution { unit, test, stream } => write!(
                f,
                "{}/{test} was reported by a second harness invocation (stream {stream}); the plan expects it run once",
                unit.id()
            ),
            Self::UnplannedStart { unit, test } => {
                write!(
                    f,
                    "{}/{test} started but the plan does not expect it",
                    unit.id()
                )
            }
            Self::RepeatedTerminal { unit, test } => {
                write!(f, "{}/{test} reported a second terminal record", unit.id())
            }
            Self::TerminalWithoutStart { unit, test } => {
                write!(
                    f,
                    "{}/{test} reported a result it was never seen starting",
                    unit.id()
                )
            }
            Self::NameAcrossSlots { unit, test } => {
                write!(
                    f,
                    "{}/{test} was reported again in a later suite",
                    unit.id()
                )
            }
            Self::UnplannedTerminal { unit, test } => {
                write!(
                    f,
                    "{}/{test} reported a result the plan does not expect",
                    unit.id()
                )
            }
            Self::SlowWarning { unit, test } => {
                write!(f, "{}/{test} ran past libtest's 60s warning", unit.id())
            }
            Self::SuiteSummaryWithoutOpen { unit } => {
                write!(f, "{}: a suite summary with no open suite", unit.id())
            }
            Self::SuiteTotalsMismatch {
                unit,
                reported: (passed, failed, ignored),
                observed: (observed_passed, observed_failed, observed_ignored),
            } => write!(
                f,
                "{}: the suite claims {passed} passed, {failed} failed, {ignored} ignored; its records show {observed_passed}, {observed_failed}, {observed_ignored}",
                unit.id()
            ),
            Self::MissingSuiteClosure { unit } => {
                write!(
                    f,
                    "{}: the stream ended with its suite still open",
                    unit.id()
                )
            }
            Self::UncleanExit { unit, disposition } => {
                write!(
                    f,
                    "{}: the harness process {disposition} though every test it reported passed",
                    unit.id()
                )
            }
        }
    }
}

impl Display for ExitDisposition {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signal(signal) => write!(f, "was killed by signal {signal}"),
            Self::Code(code) => write!(f, "exited with code {code}"),
            Self::Unknown => f.write_str("exited uncleanly"),
        }
    }
}

impl serde::Serialize for AnomalyDetail {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Anomaly {
    pub(crate) kind: AnomalyKind,
    pub(crate) lane: Option<LaneIdx>,
    pub(crate) detail: AnomalyDetail,
}

/// One expected execution's account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Accounted {
    pub(crate) id: ExecutionId,
    pub(crate) outcome: Outcome,
    pub(crate) detail: Option<Detail>,
}

/// One planned doctest carrier: whether it is known to have run its doctests
/// to the end - its lane finished with nothing stopping it, at least one
/// rustdoc stream presented where the lane's selection holds a doctested target, and
/// every rustdoc stream closed by its writer with its suite closed. Not
/// whether its doctests passed: a failing doctest fails the test verdict.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct CarrierState {
    pub(crate) lane: String,
    pub(crate) completed: bool,
    /// The rustdoc streams this carrier presented.
    pub(crate) streams: usize,
    /// The obliged resolutions that presented no stream (`the lane's
    /// selection` for a combined one).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) missing: Vec<String>,
    /// The libraries a derived carrier declined for their manifest's
    /// `doctest = false`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) declined: Vec<String>,
}

/// What the doctest streams said. Doctests cannot be enumerated, so there is
/// no inventory to account against: these are observations, not accounting.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct DoctestObserved {
    pub(crate) passed: u64,
    pub(crate) failed: u64,
    pub(crate) ignored: u64,
    pub(crate) carriers: Vec<CarrierState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AccountingStatus {
    /// Every expected execution has a resolved outcome and nothing anomalous
    /// was seen. Says the record is whole - not that the run passed.
    Complete,
    /// Something is unresolved: interrupted or unobserved executions, an
    /// incomplete plan, a journal cut short.
    Incomplete,
    /// The record cannot be trusted: a protocol or attribution anomaly.
    Violated,
}

impl AccountingStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
            Self::Violated => "violated",
        }
    }
}

/// The reconciliation of a plan against its journal.
#[derive(Debug, Clone)]
pub(crate) struct Reconciliation {
    pub(crate) accounted: Vec<Accounted>,
    pub(crate) anomalies: Vec<Anomaly>,
    pub(crate) doctests: DoctestObserved,
    pub(crate) plan_complete: bool,
    pub(crate) journal_closed: bool,
    pub(crate) journal_errors: Vec<String>,
    pub(crate) first_termination: Option<Termination>,
    /// The observation reduction for each lane. The phase verdict and the
    /// accounting gate use the same record reducer. A failed finish or build
    /// turns a verdict that would pass into a failure and leaves a more
    /// specific one alone.
    pub(crate) lane_verdicts: BTreeMap<usize, LaneVerdict>,
    /// Lanes whose plan stopped describing what they ran, by index, with the
    /// reason ([`JournalRecord::LaneSuperseded`]). Their executions are not
    /// in `accounted` and their observations were not read.
    pub(crate) superseded: BTreeMap<usize, String>,
    /// Streams whose records may not all have been read: brokkr stopped
    /// reading with the pipe open, a read failed, or the stream never said
    /// how it ended. What was lost cannot be known - a later duplicate, an
    /// unplanned test, a suite total - so such a record is never whole,
    /// however complete the terminals that did arrive look.
    pub(crate) truncated_streams: Vec<String>,
}

impl Reconciliation {
    pub(crate) fn count(&self, outcome: Outcome) -> usize {
        self.accounted
            .iter()
            .filter(|a| a.outcome == outcome)
            .count()
    }

    pub(crate) fn status(&self) -> AccountingStatus {
        if !self.anomalies.is_empty() {
            return AccountingStatus::Violated;
        }
        let unresolved = self
            .accounted
            .iter()
            .any(|a| matches!(a.outcome, Outcome::Interrupted | Outcome::Unobserved));
        if unresolved
            || !self.truncated_streams.is_empty()
            || !self.plan_complete
            || !self.journal_closed
            || !self.journal_errors.is_empty()
        {
            return AccountingStatus::Incomplete;
        }
        AccountingStatus::Complete
    }

    /// The green invariant: the plan complete, every expected execution
    /// passed, nothing anomalous - and every planned doctest carrier known to
    /// have completed. `ignored` fails it as surely as `failed` - an expected
    /// execution is one the lane promised to run. The carrier condition sits
    /// here rather than in [`Self::status`] because the status is the binary
    /// accounting's, and doctests have no inventory to account against: what
    /// can be certified is only that the carrier ran to the end.
    ///
    /// And no termination on the record. Every cause one can carry is a stop
    /// (a deadline, an interrupt, a fail-fast, an engine error), and a
    /// stopped run is not a gate, even where every expected execution had
    /// already passed when it came (the watchdog firing after the last test,
    /// say: everything finished, and the run still did not).
    pub(crate) fn green(&self) -> bool {
        self.status() == AccountingStatus::Complete
            && self.first_termination.is_none()
            && self
                .lane_verdicts
                .values()
                .all(|verdict| *verdict == LaneVerdict::Pass)
            && self.accounted.iter().all(|a| a.outcome == Outcome::Passed)
            && self.doctests.carriers.iter().all(|c| c.completed)
    }
}

#[derive(Default)]
struct StreamState {
    stream_id: u64,
    lane: usize,
    origin: Option<StreamOrigin>,
    stderr_loss: Option<StderrCaptureLoss>,
    kills: Vec<Termination>,
    /// Number of stops already recorded at the first end or process exit.
    /// A stream kill is direct evidence even if its record arrives later.
    stop_limit: Option<usize>,
    reported_unattributed: bool,
    /// A decline record rather than a rustdoc stream: nothing ran on it.
    declined: bool,
}

impl StreamState {
    fn allows_stop(&self, position: usize) -> bool {
        self.stop_limit.is_none_or(|limit| position < limit)
    }

    fn explained(&self, first_run: Option<usize>, first_lane: Option<usize>) -> bool {
        !self.kills.is_empty()
            || first_run.is_some_and(|pos| self.allows_stop(pos))
            || first_lane.is_some_and(|pos| self.allows_stop(pos))
    }
}

type StreamKey<'a> = (usize, Option<&'a str>, &'a BinaryUnit, Option<&'a str>);

/// Shared harnesses and engine streams cover a binary. An isolated stream
/// covers only its named test. Preserve stream id order across both buckets.
#[derive(Default)]
struct StreamIndex<'a> {
    groups: BTreeMap<StreamKey<'a>, Vec<&'a StreamState>>,
}

impl<'a> StreamIndex<'a> {
    fn new(streams: impl Iterator<Item = &'a StreamState>) -> Self {
        let mut index = Self::default();
        for stream in streams {
            let (resolution, unit, test) = match &stream.origin {
                Some(StreamOrigin::Binary {
                    resolution,
                    unit,
                    one_test,
                }) => (resolution, unit, one_test.as_deref()),
                Some(StreamOrigin::Engine { resolution, unit }) => (resolution, unit, None),
                _ => continue,
            };
            index
                .groups
                .entry((stream.lane, resolution.as_deref(), unit, test))
                .or_default()
                .push(stream);
        }
        index
    }

    fn matching(&self, key: &ExecKey) -> Vec<&'a StreamState> {
        let mut matches: Vec<_> = [None, Some(key.test.as_str())]
            .into_iter()
            .filter_map(|test| {
                self.groups
                    .get(&(key.lane.get(), key.resolution.as_option(), &key.unit, test))
            })
            .flatten()
            .copied()
            .collect();
        matches.sort_unstable_by_key(|stream| stream.stream_id);
        matches
    }
}

fn reduced<'a>(
    stream: &StreamState,
    lanes: &'a BTreeMap<usize, ExecutionOutcome>,
) -> Option<&'a StreamOutcome> {
    lanes.get(&stream.lane)?.stream(stream.stream_id)
}

fn source_for(origin: &StreamOrigin) -> StreamSource {
    match origin {
        StreamOrigin::Binary { unit, .. } => StreamSource::Harness {
            executable: unit.id(),
        },
        StreamOrigin::Engine { .. } => StreamSource::Engine,
        StreamOrigin::Doctest { .. } => StreamSource::Rustdoc,
        // Mostly cargo's shared stream, and permissive like it; an unknown
        // harness or engine binary replayed so loses no verdict, since any test
        // record on an unattributed stream is already an anomaly.
        StreamOrigin::Unattributed { .. } => StreamSource::Cargo,
    }
}

#[derive(Default)]
struct ExecState {
    started_on: Option<u64>,
    /// Keep how it ended with the first terminal from the owning stream,
    /// which is the same terminal the reducer uses.
    finished: bool,
    end: Option<ExecutionEnd>,
    /// The stream that first reported this execution - its harness
    /// invocation. Every later record must come from it.
    owner: Option<u64>,
    /// Streams already reported as a duplicate execution, so one second
    /// harness is one anomaly rather than one per record.
    duplicated_on: BTreeSet<u64>,
}

impl ExecState {
    /// Claim this execution for `stream`: `Ok` when `stream` is (now) its
    /// owner, `Err(first)` when another stream already owns it, `first` being
    /// whether this is the first time `stream` trespassed.
    fn claim(&mut self, stream: u64) -> Result<(), bool> {
        match self.owner {
            None => {
                self.owner = Some(stream);
                Ok(())
            }
            Some(s) if s == stream => Ok(()),
            // `Err(true)` the first time this stream trespasses.
            Some(_) => Err(self.duplicated_on.insert(stream)),
        }
    }
}

/// Reduce one journal record into its lane's outcome. Replay uses it for
/// every lane, and the nextest lane for each record it writes, so a live
/// verdict and a replayed one come from the same reduction. Records that carry
/// no evidence about the lane's streams change nothing. The caller picks the
/// lane: a run-wide termination belongs to no lane's outcome.
pub(crate) fn reduce_record(outcome: &mut ExecutionOutcome, record: &JournalRecord) {
    match record {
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
        } => outcome.observe_event(*stream, source_for(origin), event),
        // The stream's own test records name its source.
        JournalRecord::ProcessExited {
            stream,
            code,
            signal,
            ..
        } => outcome.observe_event(
            *stream,
            StreamSource::Process,
            &ObsEvent::Exited {
                code: *code,
                signal: *signal,
            },
        ),
        // Stream ids start at one, so zero holds a stop that names no stream.
        JournalRecord::Terminated(t) => outcome.observe_event(
            t.stream.unwrap_or_default(),
            StreamSource::Process,
            &termination_event(t.cause, t.test.clone()),
        ),
        JournalRecord::Opened { .. }
        | JournalRecord::LaneStarted { .. }
        | JournalRecord::SpawnFailed { .. }
        | JournalRecord::LaneFinished { .. }
        | JournalRecord::LaneBuildFailed { .. }
        | JournalRecord::LaneSuperseded { .. }
        | JournalRecord::Closed => {}
    }
}

/// Apply a lane's failed finish or failed build to the verdict its records
/// reduce to. A finish says only that the lane did not pass, so it replaces
/// `Pass` or a missing verdict. A failed build is a failure in itself and also
/// explains an incomplete record.
fn veto(derived: Option<LaneVerdict>, build_failed: bool) -> LaneVerdict {
    match derived {
        None | Some(LaneVerdict::Pass) => LaneVerdict::Fail,
        Some(LaneVerdict::Incomplete) if build_failed => LaneVerdict::Fail,
        Some(verdict) => verdict,
    }
}

/// The observation a termination reduces to.
fn termination_event(cause: TerminationCause, test: Option<String>) -> ObsEvent {
    match cause {
        TerminationCause::PerTestDeadline => ObsEvent::Killed {
            cause: KillCause::PerTest,
            test,
        },
        TerminationCause::RunDeadline => ObsEvent::Killed {
            cause: KillCause::Wall,
            test,
        },
        TerminationCause::PhaseDeadline | TerminationCause::Interrupt => ObsEvent::Killed {
            cause: KillCause::Stopped,
            test: None,
        },
        TerminationCause::SiblingTimeout | TerminationCause::FailFast => ObsEvent::Killed {
            cause: KillCause::Cancelled,
            test: None,
        },
        TerminationCause::EngineError => ObsEvent::RunFailed {
            reason: ExecutionFailure::EngineError,
        },
    }
}

impl Termination {
    /// Whether this termination is a per-test deadline charged to exactly
    /// this execution.
    fn charges(&self, resolution: &Option<String>, unit: &BinaryUnit, test: &str) -> bool {
        self.cause == TerminationCause::PerTestDeadline
            && self.test.as_deref() == Some(test)
            && self
                .charged
                .as_ref()
                .is_none_or(|c| &c.resolution == resolution && &c.unit == unit)
    }

    /// What this termination means for one execution: its own cause where it
    /// charges that execution, a stop from elsewhere otherwise.
    fn detail_for(&self, resolution: &Option<String>, unit: &BinaryUnit, test: &str) -> Detail {
        if self.charges(resolution, unit, test) {
            Detail::of_cause(self.cause)
        } else {
            Detail::of_stop(self.cause)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ExecKey {
    lane: LaneIdx,
    resolution: Resolution,
    unit: BinaryUnit,
    test: String,
}

impl ExecKey {
    fn new(lane: usize, resolution: Option<&str>, unit: &BinaryUnit, test: &str) -> Self {
        Self {
            lane: LaneIdx::new(lane),
            resolution: Resolution::from_option(resolution),
            unit: unit.clone(),
            test: test.to_owned(),
        }
    }

    fn resolution_option(&self) -> Option<String> {
        self.resolution.as_option().map(str::to_owned)
    }
}

/// Reconcile a plan against an in-memory record sequence.
#[cfg(test)]
pub(crate) fn reconcile(
    plan: &AccountingPlan,
    records: &[JournalRecord],
    journal_closed: bool,
    journal_errors: Vec<String>,
) -> Reconciliation {
    reconcile_records(plan, superseded_lanes(records.iter()), |visit| {
        records.iter().for_each(visit);
        (journal_closed, journal_errors)
    })
}

/// Read the persisted journal and reconcile it against the plan: the replay
/// entry the audit and the continuation report both start from. The returned
/// records are only the named terminations continuation can use.
pub(crate) fn reconcile_run(
    plan: &AccountingPlan,
    journal: Option<&Path>,
    journal_marker_unconfirmed: bool,
) -> (Vec<JournalRecord>, Reconciliation) {
    let (suspects, mut recon) = reconcile_journal(plan, journal);
    if journal.is_some() && journal_marker_unconfirmed {
        recon
            .journal_errors
            .push("the watchdog's stop marker was not confirmed before journal close".into());
    }
    (suspects, recon)
}

/// Replay the journal through reconciliation. The second pass excludes all
/// observations from superseded lanes, even those recorded before the
/// supersession. Continuation needs only terminations that name a test.
pub(crate) fn reconcile_journal(
    plan: &AccountingPlan,
    path: Option<&Path>,
) -> (Vec<JournalRecord>, Reconciliation) {
    let reader = path
        .ok_or_else(|| "the plan was never persisted, so no journal exists".to_owned())
        .and_then(|path| {
            JournalReader::open(path, Some(plan))
                .map_err(|e| format!("{} could not be read: {e}", crate::output::path(path)))
        });
    let mut reader = match reader {
        Ok(reader) => reader,
        Err(error) => {
            return (
                Vec::new(),
                reconcile_records(plan, BTreeMap::new(), |_| (false, vec![error])),
            );
        }
    };

    let mut superseded = BTreeMap::new();
    reader.replay(|record| {
        if let JournalRecord::LaneSuperseded { lane, reason } = record {
            superseded.insert(lane, reason);
        }
    });
    let mut suspects = Vec::new();
    let reconciliation = reconcile_records(plan, superseded, |visit| {
        reader.replay(|record| {
            visit(&record);
            if is_named_termination(&record) {
                suspects.push(record);
            }
        })
    });
    (suspects, reconciliation)
}

#[cfg(test)]
fn superseded_lanes<'a>(
    records: impl Iterator<Item = &'a JournalRecord>,
) -> BTreeMap<usize, String> {
    records
        .filter_map(|record| match record {
            JournalRecord::LaneSuperseded { lane, reason } => Some((*lane, reason.clone())),
            _ => None,
        })
        .collect()
}

fn is_named_termination(record: &JournalRecord) -> bool {
    matches!(record, JournalRecord::Terminated(t) if t.lane.is_some() && t.test.is_some())
}

/// Reduce journal records in order. The callback can replay a file or borrow
/// an in-memory sequence.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
fn reconcile_records(
    plan: &AccountingPlan,
    superseded: BTreeMap<usize, String>,
    replay: impl FnOnce(&mut dyn FnMut(&JournalRecord)) -> (bool, Vec<String>),
) -> Reconciliation {
    let mut expected: BTreeMap<ExecKey, PairId> = BTreeMap::new();
    let mut ignored_selected: BTreeSet<ExecKey> = BTreeSet::new();
    let mut outside_claim: BTreeSet<ExecKey> = BTreeSet::new();
    // A superseded lane answers to a selection the plan does not hold.
    for lane in plan
        .lanes
        .iter()
        .filter(|l| !superseded.contains_key(&l.lane.get()))
    {
        let Inventory::Prepared {
            executions,
            ignored_selected: ignored,
            outside_claim: outside,
            ..
        } = &lane.inventory
        else {
            continue;
        };
        for pair in executions {
            expected.insert(
                ExecKey::new(
                    lane.lane.get(),
                    pair.resolution.as_option(),
                    &pair.unit,
                    pair.test.as_str(),
                ),
                pair.clone(),
            );
        }
        for pair in ignored {
            ignored_selected.insert(ExecKey::new(
                lane.lane.get(),
                pair.resolution.as_option(),
                &pair.unit,
                pair.test.as_str(),
            ));
        }
        for pair in outside {
            outside_claim.insert(ExecKey::new(
                lane.lane.get(),
                pair.resolution.as_option(),
                &pair.unit,
                pair.test.as_str(),
            ));
        }
    }

    let mut anomalies: Vec<Anomaly> = Vec::new();
    let mut anomaly = |kind: AnomalyKind, lane: Option<usize>, detail: AnomalyDetail| {
        anomalies.push(Anomaly {
            kind,
            lane: lane.map(LaneIdx::new),
            detail,
        });
    };
    let mut streams: BTreeMap<u64, StreamState> = BTreeMap::new();
    let mut lane_outcomes: BTreeMap<usize, ExecutionOutcome> = BTreeMap::new();
    let mut execs: BTreeMap<ExecKey, ExecState> = BTreeMap::new();
    // Lane and run stops keep their place in the journal: whichever began
    // first is what kept an execution from starting.
    let mut stops_seen = 0_usize;
    let mut lane_terms: BTreeMap<usize, Vec<(usize, Termination)>> = BTreeMap::new();
    let mut run_terms: Vec<(usize, Termination)> = Vec::new();
    let mut first_termination: Option<Termination> = None;
    let mut spawn_failures: Vec<(usize, StreamOrigin)> = Vec::new();
    let mut failed_finishes = BTreeSet::new();
    let mut build_failed = BTreeMap::new();
    // Per lane, whether it finished with nothing yet recorded that stopped
    // it - decided when its `LaneFinished` arrives, so a termination a later
    // lane caused does not reach back and unsettle a carrier that had ended.
    let mut lane_finished_clean: BTreeMap<usize, bool> = BTreeMap::new();
    let mut doctests = DoctestObserved::default();
    // Per lane, the libraries a derived carrier declined for their manifest's
    // `doctest = false`.
    let mut declined: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let duplicate = |execs: &mut BTreeMap<ExecKey, ExecState>,
                     key: &ExecKey,
                     stream: u64|
     -> Option<AnomalyDetail> {
        let e = execs.entry(key.clone()).or_default();
        match e.claim(stream) {
            Ok(()) => None,
            Err(true) => Some(AnomalyDetail::DuplicateExecution {
                unit: key.unit.clone(),
                test: key.test.clone(),
                stream,
            }),
            Err(false) => None,
        }
    };

    let (journal_closed, journal_errors) = replay(&mut |rec| {
        match rec {
            JournalRecord::Observed {
                lane,
                stream,
                origin,
                event,
            }
            | JournalRecord::ObservedEnd {
                lane,
                stream,
                origin,
                event,
                ..
            } => {
                if superseded.contains_key(lane) {
                    return;
                }
                reduce_record(lane_outcomes.entry(*lane).or_default(), rec);
                let st = streams.entry(*stream).or_default();
                st.stream_id = *stream;
                st.lane = *lane;
                if matches!(
                    event,
                    ObsEvent::StreamEnded { .. } | ObsEvent::Exited { .. }
                ) {
                    st.stop_limit.get_or_insert(stops_seen);
                }
                if st.origin.is_none() {
                    st.origin = Some(origin.clone());
                }
                if let ObsEvent::StderrCaptureLost { reason } = event {
                    st.stderr_loss = Some(*reason);
                    return;
                }
                let (resolution, unit) = match origin {
                    StreamOrigin::Binary {
                        resolution, unit, ..
                    } => (resolution.clone(), unit.clone()),
                    StreamOrigin::Engine { resolution, unit } => (resolution.clone(), unit.clone()),
                    StreamOrigin::Doctest { .. } => {
                        match event {
                            ObsEvent::Finished { result, .. } => match result {
                                TestResult::Ok => doctests.passed += 1,
                                TestResult::Ignored => doctests.ignored += 1,
                                _ => doctests.failed += 1,
                            },
                            ObsEvent::RejectedLibtest { issue } => {
                                anomaly(
                                    AnomalyKind::MalformedLibtestRecord,
                                    Some(*lane),
                                    AnomalyDetail::ExternalMessage(format!(
                                        "doctest stream: {issue}"
                                    )),
                                );
                            }
                            // Policy evidence, not a stream: it presents nothing
                            // a carrier owes, and is never held to a suite.
                            ObsEvent::DoctestDeclined { package } => {
                                st.declined = true;
                                declined.entry(*lane).or_default().push(package.clone());
                            }
                            ObsEvent::AttributionRefused { refusal } => {
                                anomaly(
                                    AnomalyKind::AttributionError,
                                    Some(*lane),
                                    AnomalyDetail::ExternalMessage(refusal.detail()),
                                );
                            }
                            _ => {}
                        }
                        return;
                    }
                    StreamOrigin::Unattributed { detail } => {
                        match event {
                            ObsEvent::AttributionRefused { refusal } => {
                                anomaly(
                                    AnomalyKind::AttributionError,
                                    Some(*lane),
                                    AnomalyDetail::ExternalMessage(refusal.detail()),
                                );
                            }
                            ObsEvent::SuiteStarted { .. }
                            | ObsEvent::SuiteFinished { .. }
                            | ObsEvent::LibtestSuiteFinished { .. }
                            | ObsEvent::Measured { .. }
                            | ObsEvent::Started { .. }
                            | ObsEvent::Finished { .. }
                            | ObsEvent::SlowWarning { .. }
                            | ObsEvent::RejectedLibtest { .. }
                                if !st.reported_unattributed =>
                            {
                                st.reported_unattributed = true;
                                anomaly(
                                    AnomalyKind::UnattributedEvents,
                                    Some(*lane),
                                    AnomalyDetail::UnattributedEvents {
                                        reason: detail.clone(),
                                    },
                                );
                            }
                            _ => {}
                        }
                        return;
                    }
                };
                match event {
                    ObsEvent::Started { name } => {
                        let key = ExecKey::new(*lane, resolution.as_deref(), &unit, name);
                        if expected.contains_key(&key) {
                            if let Some(d) = duplicate(&mut execs, &key, *stream) {
                                anomaly(AnomalyKind::DuplicateExecution, Some(*lane), d);
                            }
                            let e = execs.entry(key).or_default();
                            if e.started_on.is_none() && e.owner == Some(*stream) {
                                e.started_on = Some(*stream);
                            }
                        } else if !ignored_selected.contains(&key) && !outside_claim.contains(&key)
                        {
                            anomaly(
                                AnomalyKind::UnplannedTest,
                                Some(*lane),
                                AnomalyDetail::UnplannedStart {
                                    unit: unit.clone(),
                                    test: name.clone(),
                                },
                            );
                        }
                    }
                    ObsEvent::Finished { name, .. } | ObsEvent::Measured { name } => {
                        let result = match event {
                            ObsEvent::Finished { result, .. } => *result,
                            // Benchmarks that libtest measured ran to completion.
                            _ => TestResult::Ok,
                        };
                        let key = ExecKey::new(*lane, resolution.as_deref(), &unit, name);
                        if expected.contains_key(&key) {
                            if let Some(d) = duplicate(&mut execs, &key, *stream) {
                                anomaly(AnomalyKind::DuplicateExecution, Some(*lane), d);
                            }
                            let e = execs.entry(key).or_default();
                            if !e.finished && e.owner == Some(*stream) {
                                e.finished = true;
                                if let JournalRecord::ObservedEnd { end, .. } = rec {
                                    e.end = Some(end.clone());
                                }
                            }
                        } else if !(result == TestResult::Ignored
                            && ignored_selected.contains(&key))
                            && !outside_claim.contains(&key)
                        {
                            anomaly(
                                AnomalyKind::UnplannedTest,
                                Some(*lane),
                                AnomalyDetail::UnplannedTerminal {
                                    unit: unit.clone(),
                                    test: name.clone(),
                                },
                            );
                        }
                    }
                    ObsEvent::SlowWarning { name } => anomaly(
                        AnomalyKind::SlowWarning,
                        Some(*lane),
                        AnomalyDetail::SlowWarning {
                            unit: unit.clone(),
                            test: name.clone(),
                        },
                    ),
                    ObsEvent::SuiteStarted { .. }
                    | ObsEvent::SuiteFinished { .. }
                    | ObsEvent::LibtestSuiteFinished { .. }
                    | ObsEvent::StreamEnded { .. }
                    | ObsEvent::Exited { .. }
                    | ObsEvent::Killed { .. }
                    | ObsEvent::RunFailed { .. }
                    | ObsEvent::DoctestDeclined { .. }
                    | ObsEvent::RejectedLibtest { .. }
                    | ObsEvent::StderrCaptureLost { .. } => {}
                    ObsEvent::AttributionRefused { refusal } => {
                        anomaly(
                            AnomalyKind::AttributionError,
                            Some(*lane),
                            AnomalyDetail::ExternalMessage(refusal.detail()),
                        );
                    }
                }
            }
            JournalRecord::ProcessExited { lane, stream, .. } => {
                if superseded.contains_key(lane) {
                    return;
                }
                let st = streams.entry(*stream).or_default();
                st.stream_id = *stream;
                st.lane = *lane;
                st.stop_limit.get_or_insert(stops_seen);
                reduce_record(lane_outcomes.entry(*lane).or_default(), rec);
            }
            JournalRecord::SpawnFailed { lane, origin, .. } if !superseded.contains_key(lane) => {
                spawn_failures.push((*lane, origin.clone()));
            }
            JournalRecord::SpawnFailed { .. } => {}
            JournalRecord::Terminated(t) => {
                if first_termination.is_none() {
                    first_termination = Some(t.clone());
                }
                if let Some(lane) = t.lane {
                    reduce_record(lane_outcomes.entry(lane).or_default(), rec);
                }
                let position = stops_seen;
                stops_seen += 1;
                match (t.scope, t.stream, t.lane) {
                    (TerminationScope::Stream, Some(s), lane) => {
                        let st = streams.entry(s).or_default();
                        st.stream_id = s;
                        if let Some(lane) = lane {
                            st.lane = lane;
                        }
                        st.kills.push(t.clone());
                    }
                    (TerminationScope::Lane, killed, Some(l)) => {
                        // A lane stop naming a stream killed cargo's whole
                        // group, and is recorded once the group's pipes have
                        // closed. Cargo runs one harness at a time, so the
                        // harness it caught is the last this cargo started.
                        // One that crashed before a later harness began keeps
                        // its own ending.
                        if let Some(cargo) = killed
                            && let Some(st) = streams.values_mut().rev().find(|st| {
                                st.lane == l
                                    && st.stream_id > cargo
                                    && matches!(st.origin, Some(StreamOrigin::Binary { .. }))
                            })
                        {
                            st.kills.push(t.clone());
                        }
                        lane_terms.entry(l).or_default().push((position, t.clone()));
                    }
                    _ => run_terms.push((position, t.clone())),
                }
            }
            JournalRecord::LaneFinished { lane, passed } => {
                // A failing finish vetoes a passing lane verdict. It cannot
                // locate the failure in the build or the test execution.
                if !passed {
                    failed_finishes.insert(*lane);
                }
                let stopped = lane_terms.contains_key(lane)
                    || !run_terms.is_empty()
                    || streams
                        .values()
                        .any(|s| s.lane == *lane && !s.kills.is_empty());
                lane_finished_clean.insert(*lane, !stopped);
            }
            JournalRecord::LaneBuildFailed { lane, resolutions } => {
                build_failed.insert(*lane, resolutions.clone());
                lane_finished_clean.insert(*lane, false);
            }
            JournalRecord::Opened { .. }
            | JournalRecord::LaneStarted { .. }
            | JournalRecord::LaneSuperseded { .. }
            | JournalRecord::Closed => {}
        }
    });

    // Protocol consistency is reduced once from observations, then translated
    // into plan-aware accounting anomalies for the report.
    for st in streams.values() {
        let Some(unit) = (match &st.origin {
            Some(StreamOrigin::Binary { unit, .. } | StreamOrigin::Engine { unit, .. }) => {
                Some(unit)
            }
            _ => None,
        }) else {
            continue;
        };
        let Some(outcome) = reduced(st, &lane_outcomes) else {
            continue;
        };
        for issue in outcome.issues() {
            let (kind, detail) = match issue {
                ProtocolIssue::MalformedRecord { .. } | ProtocolIssue::TestOutsideSuite { .. } => (
                    AnomalyKind::MalformedLibtestRecord,
                    AnomalyDetail::ExternalMessage(format!("{}: {issue}", unit.id())),
                ),
                ProtocolIssue::SuiteCapacityExceeded { .. }
                | ProtocolIssue::SuiteCountMismatch { .. }
                | ProtocolIssue::SuiteMeasurementsMismatch { .. } => (
                    AnomalyKind::SuiteTotalsMismatch,
                    AnomalyDetail::ExternalMessage(format!("{}: {issue}", unit.id())),
                ),
                ProtocolIssue::OverlappingSuite => (
                    AnomalyKind::OverlappingSuite,
                    AnomalyDetail::OverlappingSuite {
                        unit: (*unit).clone(),
                    },
                ),
                ProtocolIssue::SuiteSummaryWithoutOpen => (
                    AnomalyKind::SuiteTotalsMismatch,
                    AnomalyDetail::SuiteSummaryWithoutOpen {
                        unit: (*unit).clone(),
                    },
                ),
                ProtocolIssue::SuiteTotalsMismatch { reported, observed } => (
                    AnomalyKind::SuiteTotalsMismatch,
                    AnomalyDetail::SuiteTotalsMismatch {
                        unit: (*unit).clone(),
                        reported: *reported,
                        observed: *observed,
                    },
                ),
                ProtocolIssue::DuplicateStart { name } => (
                    AnomalyKind::DuplicateStart,
                    AnomalyDetail::DuplicateStart {
                        unit: (*unit).clone(),
                        test: name.clone(),
                    },
                ),
                ProtocolIssue::StartAfterTerminal { name } => (
                    AnomalyKind::StartAfterTerminal,
                    AnomalyDetail::StartAfterTerminal {
                        unit: (*unit).clone(),
                        test: name.clone(),
                    },
                ),
                ProtocolIssue::RepeatedTerminal { name } => (
                    AnomalyKind::RepeatedTerminal,
                    AnomalyDetail::RepeatedTerminal {
                        unit: (*unit).clone(),
                        test: name.clone(),
                    },
                ),
                ProtocolIssue::TerminalWithoutStart { name } => (
                    AnomalyKind::TerminalWithoutStart,
                    AnomalyDetail::TerminalWithoutStart {
                        unit: (*unit).clone(),
                        test: name.clone(),
                    },
                ),
                ProtocolIssue::NameAcrossSlots { name } => (
                    AnomalyKind::NameAcrossSlots,
                    AnomalyDetail::NameAcrossSlots {
                        unit: (*unit).clone(),
                        test: name.clone(),
                    },
                ),
            };
            anomaly(kind, Some(st.lane), detail);
        }
    }

    // Both suite and process anomalies use the same stop horizon.
    let explained_by_stop = |st: &StreamState| {
        st.explained(
            run_terms.first().map(|term| term.0),
            lane_terms
                .get(&st.lane)
                .and_then(|terms| terms.first())
                .map(|term| term.0),
        )
    };

    // A libtest stream its writer closed with the suite still open, with
    // nothing recorded to explain it: the harness ended mid-suite on its own.
    // A stream brokkr stopped reading (cancelled) or could not read is
    // explained by that - its missing records are the truncation's, and its
    // executions say so.
    for st in streams.values() {
        let Some(StreamOrigin::Binary { unit, .. }) = &st.origin else {
            continue;
        };
        let explained = explained_by_stop(st);
        let observed = reduced(st, &lane_outcomes);
        if !explained
            && observed.is_some_and(|outcome| {
                outcome.suite_open()
                    && outcome.issues().is_empty()
                    && outcome.end() == Some(StreamEnd::Eof)
            })
        {
            anomaly(
                AnomalyKind::MissingSuiteClosure,
                Some(st.lane),
                AnomalyDetail::MissingSuiteClosure { unit: unit.clone() },
            );
        }
    }

    // A harness process that ended badly with every test it reported green and
    // nothing recorded to explain it. A failed test, a kill, a stop, or a test
    // left unfinished already says why the process ended as it did; this is
    // the exit nothing else accounts for.
    for st in streams.values() {
        let Some(StreamOrigin::Binary { unit, .. }) = &st.origin else {
            continue;
        };
        let Some((code, signal)) = reduced(st, &lane_outcomes).and_then(StreamOutcome::exit) else {
            continue;
        };
        let Some(observed) = reduced(st, &lane_outcomes) else {
            continue;
        };
        let explained = explained_by_stop(st);
        let unclean = signal.is_some() || code.is_some_and(|c| c != 0);
        let has_bad_terminal = observed.tests().any(|test| {
            test.terminal
                .is_some_and(|result| !matches!(result, TestResult::Ok | TestResult::Ignored))
        });
        if unclean
            && !explained
            && !has_bad_terminal
            && observed.tests().next().is_some()
            && observed.tests().all(|test| test.terminal.is_some())
        {
            let disposition = match (code, signal) {
                (_, Some(signal)) => ExitDisposition::Signal(signal),
                (Some(code), None) => ExitDisposition::Code(code),
                (None, None) => ExitDisposition::Unknown,
            };
            anomaly(
                AnomalyKind::UncleanExit,
                Some(st.lane),
                AnomalyDetail::UncleanExit {
                    unit: unit.clone(),
                    disposition,
                },
            );
        }
    }

    // Named binary and doctest streams owe an end. So do streams whose
    // records establish that they ran, including cargo with only an exit.
    // An explicit cancellation or read error can truncate any stream.
    let mut truncated_streams: Vec<String> = Vec::new();
    for (id, st) in &streams {
        if st.declined || superseded.contains_key(&st.lane) {
            continue;
        }
        let name = match &st.origin {
            Some(StreamOrigin::Binary { unit, .. }) => Some(unit.id()),
            Some(StreamOrigin::Doctest { .. }) => Some("rustdoc".to_owned()),
            Some(StreamOrigin::Engine { .. } | StreamOrigin::Unattributed { .. }) | None => None,
        };
        let label = plan
            .lane(LaneIdx::new(st.lane))
            .map_or_else(|| format!("lane {}", st.lane), |l| l.label.clone());
        let observed = reduced(st, &lane_outcomes);
        let suffix = || {
            name.as_ref()
                .map_or_else(String::new, |n| format!(" ({n})"))
        };
        if let Some(reason) = st.stderr_loss {
            truncated_streams.push(format!("{label}: stream {id}{} stderr {reason}", suffix()));
        }
        match observed.and_then(StreamOutcome::end) {
            Some(StreamEnd::Cancelled) => truncated_streams.push(format!(
                "{label}: stream {id}{} was cut short - brokkr stopped reading with the pipe open",
                suffix()
            )),
            Some(StreamEnd::ReadError) => truncated_streams.push(format!(
                "{label}: stream {id}{} ended in a read error",
                suffix()
            )),
            None if name.is_some() || observed.is_some_and(StreamOutcome::expects_end) => {
                truncated_streams.push(format!(
                    "{label}: stream {id}{} never recorded how it ended",
                    suffix()
                ));
            }
            None | Some(StreamEnd::Eof) => {}
        }
    }

    for lane in plan.lanes.iter().filter(|l| l.doc_carrier) {
        let doc_streams: Vec<(&StreamState, Resolution)> = streams
            .values()
            .filter(|s| s.lane == lane.lane.get() && !s.declined)
            .filter_map(|s| match &s.origin {
                Some(StreamOrigin::Doctest { resolution }) => {
                    Some((s, Resolution::from_option(resolution.as_deref())))
                }
                _ => None,
            })
            .collect();
        // `all` over no streams is vacuously true, which is exactly the
        // carrier that never ran: every resolution the plan says holds a
        // doctested library must have presented a stream of its own - one
        // package's stream does not stand in for another's.
        let missing: Vec<String> = lane
            .doc_required
            .iter()
            .filter(|required| !doc_streams.iter().any(|(_, r)| r == *required))
            .map(|r| r.as_option().unwrap_or("the lane's selection").to_owned())
            .collect();
        // Every stream that did present is held to a clean end, required or
        // not: a `--doc` run over a library the plan did not oblige is still
        // a run.
        let completed = lane_finished_clean
            .get(&lane.lane.get())
            .copied()
            .unwrap_or(false)
            && missing.is_empty()
            && doc_streams.iter().all(|(s, _)| {
                reduced(s, &lane_outcomes)
                    .is_some_and(|o| !o.suite_open() && o.end() == Some(StreamEnd::Eof))
            });
        doctests.carriers.push(CarrierState {
            lane: lane.label.clone(),
            completed,
            streams: doc_streams.len(),
            missing,
            declined: declined.remove(&lane.lane.get()).unwrap_or_default(),
        });
    }

    let index = StreamIndex::new(streams.values());
    let mut accounted = Vec::with_capacity(expected.len());
    for (key, pair) in &expected {
        let lane = key.lane.get();
        let resolution = key.resolution_option();
        let unit = &key.unit;
        let test = key.test.as_str();
        let state = execs.get(key);
        let owner = state
            .and_then(|state| state.owner)
            .and_then(|stream_id| streams.get(&stream_id));
        let terminal = owner
            .and_then(|stream| reduced(stream, &lane_outcomes))
            .and_then(|stream| stream.test(test))
            .and_then(|test| test.terminal);
        let my_streams = std::cell::LazyCell::new(|| index.matching(key));
        let my_lane_terms = lane_terms.get(&lane).map(Vec::as_slice).unwrap_or_default();
        // The stop that kept this lane from starting more tests: the first to
        // begin, whether it was the lane's or the run's.
        let first_stop = my_lane_terms
            .first()
            .into_iter()
            .chain(run_terms.first())
            .min_by_key(|(position, _)| *position);
        // Every termination read from this execution's point of view: a
        // per-test deadline charged to it is its own, one charged elsewhere
        // is a sibling's timeout.
        let seen_as = |t: &Termination| t.detail_for(&resolution, unit, test);
        let wider = || first_stop.map(|(_, term)| seen_as(term));
        let active_stop = || {
            first_stop
                .filter(|(position, _)| owner.is_none_or(|s| s.allows_stop(*position)))
                .map(|(_, term)| seen_as(term))
        };
        let stream_kill = |s: &StreamState| s.kills.first().map(seen_as);
        let (outcome, detail) = if let Some(result) = terminal {
            match result {
                TestResult::Ok => (Outcome::Passed, None),
                TestResult::Failed => {
                    let detail = state
                        .and_then(|e| e.end.as_ref())
                        .and_then(Detail::of_failure)
                        .or_else(|| {
                            owner
                                .is_some_and(|s| {
                                    matches!(&s.origin, Some(StreamOrigin::Binary { .. }))
                                })
                                .then_some(Detail::Assertion)
                        });
                    (Outcome::Failed, detail)
                }
                TestResult::Ignored => (Outcome::Ignored, None),
                TestResult::TimedOut => (Outcome::TimedOut, Some(Detail::PerTestDeadline)),
                // The stop that killed it, which the lane recorded with it. A
                // record without one falls back to the stops around it, and
                // to no reason at all rather than a guessed one.
                TestResult::Interrupted => (
                    Outcome::Interrupted,
                    match state.and_then(|e| e.end.as_ref()) {
                        Some(ExecutionEnd::Stopped { cause, .. }) => Some(Detail::of_stop(*cause)),
                        _ => active_stop(),
                    },
                ),
            }
        } else if my_streams
            .iter()
            .any(|s| s.kills.iter().any(|k| k.charges(&resolution, unit, test)))
            || my_lane_terms.iter().any(|(pos, t)| {
                // A deadline charged to this execution is evidence about
                // it, as a stream kill is, wherever its record falls.
                (t.charged.is_some() || owner.is_none_or(|s| s.allows_stop(*pos)))
                    && t.charges(&resolution, unit, test)
            })
        {
            (Outcome::TimedOut, Some(Detail::PerTestDeadline))
        } else if spawn_failures.iter().any(|(l, o)| {
            *l == lane
                && match o {
                    StreamOrigin::Binary {
                        resolution: r,
                        unit: u,
                        one_test,
                    } => {
                        r == &resolution && u == unit && one_test.as_ref().is_none_or(|t| t == test)
                    }
                    _ => false,
                }
        }) {
            (Outcome::Failed, Some(Detail::SpawnError))
        } else if let Some(started_on) = state.and_then(|s| s.started_on) {
            let s = streams.get(&started_on);
            let one_test = s.is_some_and(|s| {
                matches!(
                    &s.origin,
                    Some(StreamOrigin::Binary {
                        one_test: Some(_),
                        ..
                    })
                )
            });
            // Every test the engine kills still finishes, so one it lost was
            // lost to the engine's own failure, whatever stop came first.
            let lost_by_engine = (s
                .is_some_and(|s| matches!(&s.origin, Some(StreamOrigin::Engine { .. })))
                && my_lane_terms
                    .iter()
                    .any(|(_, t)| t.cause == TerminationCause::EngineError))
            .then_some(Detail::EngineError);
            let detail = lost_by_engine
                .or_else(|| s.and_then(stream_kill))
                .or_else(active_stop)
                .or_else(|| {
                    match s
                        .and_then(|s| reduced(s, &lane_outcomes))
                        .and_then(StreamOutcome::end)
                    {
                        Some(StreamEnd::Cancelled) => Some(Detail::StreamTruncated),
                        Some(StreamEnd::ReadError) => Some(Detail::ReadError),
                        _ => None,
                    }
                });
            match (
                detail,
                s.and_then(|s| reduced(s, &lane_outcomes))
                    .and_then(StreamOutcome::exit),
            ) {
                (Some(d), _) => (Outcome::Interrupted, Some(d)),
                // A crash of a process that ran this one test is that test's
                // failure; in a shared process it is only a suspect's.
                (None, Some((_, Some(_)))) if one_test => (Outcome::Failed, Some(Detail::Signal)),
                (None, Some((_, Some(_)))) => (Outcome::Interrupted, Some(Detail::Signal)),
                (None, _) => (Outcome::Interrupted, Some(Detail::MissingTerminal)),
            }
        } else {
            let one_test_crash = my_streams.iter().find_map(|s| {
                match (
                    &s.origin,
                    reduced(s, &lane_outcomes).and_then(StreamOutcome::exit),
                ) {
                    (
                        Some(StreamOrigin::Binary {
                            one_test: Some(_), ..
                        }),
                        Some((code, signal)),
                    ) if s.kills.is_empty()
                        && (signal.is_some() || code.is_some_and(|c| c != 0)) =>
                    {
                        Some(if signal.is_some() {
                            Detail::Signal
                        } else {
                            Detail::MissingTerminal
                        })
                    }
                    _ => None,
                }
            });
            match one_test_crash {
                Some(d) => (Outcome::Failed, Some(d)),
                None => {
                    let detail = my_streams
                        .iter()
                        .find_map(|s| stream_kill(s))
                        .or_else(|| {
                            build_failed
                                .get(&lane)
                                .is_some_and(|resolutions| {
                                    resolutions
                                        .as_ref()
                                        .is_none_or(|rs| rs.contains(&key.resolution))
                                })
                                .then_some(Detail::BuildFailed)
                        })
                        .or_else(wider)
                        .or_else(|| {
                            my_streams.iter().find_map(|s| {
                                match reduced(s, &lane_outcomes).and_then(StreamOutcome::end) {
                                    Some(StreamEnd::Cancelled) => Some(Detail::StreamTruncated),
                                    Some(StreamEnd::ReadError) => Some(Detail::ReadError),
                                    _ => None,
                                }
                            })
                        });
                    (Outcome::Unobserved, detail)
                }
            }
        };
        accounted.push(Accounted {
            id: ExecutionId {
                lane: key.lane,
                attempt: 1,
                pair: pair.clone(),
            },
            outcome,
            detail,
        });
    }

    let mut lane_verdicts: BTreeMap<_, _> = lane_outcomes
        .iter()
        .map(|(lane, outcome)| (*lane, lane_verdict(outcome)))
        .collect();
    for (lane, by_build) in failed_finishes
        .into_iter()
        .map(|lane| (lane, false))
        .chain(build_failed.keys().map(|lane| (*lane, true)))
    {
        let verdict = veto(lane_verdicts.get(&lane).copied(), by_build);
        lane_verdicts.insert(lane, verdict);
    }

    Reconciliation {
        accounted,
        anomalies,
        doctests,
        plan_complete: plan.complete,
        journal_closed,
        journal_errors,
        first_termination,
        lane_verdicts,
        superseded,
        truncated_streams,
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::lanes::LaneKind;
    use super::super::plan::LaneRecord;
    use super::*;

    #[test]
    fn replay_excludes_observations_before_supersession() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::io::Write as _;

        let dir = crate::test_scratch::SCRATCH.dir("accounting", "replay_supersession");
        let path = dir.join("journal.jsonl");
        let plan = AccountingPlan {
            run_id: "100-2".into(),
            complete: true,
            lanes: vec![prepared_lane(0, LaneKind::Serial, vec![example_pair("a")])],
            ..AccountingPlan::default()
        };
        let mut journal = std::fs::File::create_new(&path)?;
        for record in [
            JournalRecord::Opened {
                run_id: plan.run_id.clone(),
            },
            JournalRecord::LaneStarted { lane: 0 },
            JournalRecord::ProcessExited {
                lane: 0,
                stream: 1,
                code: Some(3),
                signal: None,
            },
            JournalRecord::LaneSuperseded {
                lane: 0,
                reason: "build drift".into(),
            },
            JournalRecord::LaneFinished {
                lane: 0,
                passed: true,
            },
            JournalRecord::Closed,
        ] {
            serde_json::to_writer(&mut journal, &record)?;
            journal.write_all(b"\n")?;
        }
        drop(journal);
        std::fs::write(dir.join("watchdog.stop"), b"")?;
        let (records, result) = reconcile_journal(&plan, Some(&path));
        assert!(records.is_empty());
        assert!(result.accounted.is_empty());
        assert!(!result.lane_verdicts.contains_key(&0));
        assert!(result.journal_closed && result.journal_errors.is_empty());
        assert_eq!(
            result.superseded.get(&0).map(String::as_str),
            Some("build drift")
        );
        Ok(())
    }

    #[test]
    fn failed_lane_finish_vetoes_a_green_accounting_record() {
        let plan = AccountingPlan {
            complete: true,
            ..AccountingPlan::default()
        };
        let record = JournalRecord::LaneFinished {
            lane: 0,
            passed: false,
        };
        let reconciliation = reconcile(&plan, &[record], true, Vec::new());
        assert_eq!(reconciliation.status(), AccountingStatus::Complete);
        assert_eq!(
            reconciliation.lane_verdicts.get(&0),
            Some(&LaneVerdict::Fail)
        );
        assert!(!reconciliation.green());
    }

    #[test]
    fn an_exit_without_an_end_is_truncated_unless_the_lane_was_superseded() {
        let lane = LaneRecord::empty(
            LaneIdx::new(0),
            "doc".into(),
            LaneKind::DocOnly,
            "doc".into(),
        );
        let plan = AccountingPlan {
            complete: true,
            lanes: vec![lane],
            ..AccountingPlan::default()
        };
        let mut records = vec![
            JournalRecord::ProcessExited {
                lane: 0,
                stream: 1,
                code: Some(0),
                signal: None,
            },
            JournalRecord::Closed,
        ];
        let report = reconcile(&plan, &records, true, Vec::new());
        assert_eq!(report.status(), AccountingStatus::Incomplete);
        assert_eq!(
            report.truncated_streams,
            vec!["doc: stream 1 never recorded how it ended".to_owned()]
        );

        records.insert(
            0,
            JournalRecord::LaneSuperseded {
                lane: 0,
                reason: "build drift".into(),
            },
        );
        let report = reconcile(&plan, &records, true, Vec::new());
        assert_eq!(report.status(), AccountingStatus::Complete);
        assert!(report.truncated_streams.is_empty());
    }

    fn example_pair(test: &str) -> PairId {
        PairId {
            shape: "default".into(),
            resolution: Resolution::Combined,
            unit: BinaryUnit {
                package_id: "path+file:///example#0.1.0".into(),
                package: "example".into(),
                kind: "lib".into(),
                target: "example".into(),
            },
            test: test.into(),
        }
    }

    fn prepared_lane(index: usize, kind: LaneKind, executions: Vec<PairId>) -> LaneRecord {
        let mut lane = LaneRecord::empty(
            LaneIdx::new(index),
            "default".into(),
            kind,
            "default".into(),
        );
        lane.inventory = Inventory::Prepared {
            executions,
            ignored_selected: Vec::new(),
            outside_claim: Vec::new(),
            artifacts: Vec::new(),
            unlisted: Vec::new(),
        };
        lane
    }

    #[test]
    fn a_recorded_build_failure_explains_only_its_own_unobserved_executions()
    -> serde_json::Result<()> {
        let pair = example_pair("never_started");
        let plan = AccountingPlan {
            complete: true,
            lanes: vec![
                prepared_lane(0, LaneKind::Serial, vec![pair.clone()]),
                prepared_lane(1, LaneKind::Serial, vec![pair]),
            ],
            ..AccountingPlan::default()
        };
        let build = JournalRecord::LaneBuildFailed {
            lane: 0,
            resolutions: None,
        };
        let mut records = vec![
            serde_json::from_str(&serde_json::to_string(&build)?)?,
            serde_json::from_str(r#"{"record":"lane_finished","lane":1,"passed":false}"#)?,
            JournalRecord::Closed,
        ];
        let report = reconcile(&plan, &records, true, Vec::new());
        assert_eq!(report.status(), AccountingStatus::Incomplete);
        assert_eq!(report.lane_verdicts.get(&0), Some(&LaneVerdict::Fail));
        assert_eq!(report.lane_verdicts.get(&1), Some(&LaneVerdict::Fail));
        assert_eq!(report.accounted.len(), 2);
        assert_eq!(
            (report.accounted[0].outcome, report.accounted[0].detail),
            (Outcome::Unobserved, Some(Detail::BuildFailed)),
        );
        assert_eq!(
            (report.accounted[1].outcome, report.accounted[1].detail),
            (Outcome::Unobserved, None),
        );

        records.insert(
            2,
            JournalRecord::Terminated(Termination {
                scope: TerminationScope::Run,
                lane: None,
                stream: None,
                cause: TerminationCause::Interrupt,
                test: None,
                charged: None,
            }),
        );
        let report = reconcile(&plan, &records, true, Vec::new());
        assert_eq!(report.accounted[0].detail, Some(Detail::BuildFailed));
        assert_eq!(report.accounted[1].detail, Some(Detail::Interrupt));
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_signal_marks_only_its_engine_failure_on_the_shared_stream() -> serde_json::Result<()> {
        let pair = example_pair("aborts");
        let sibling = example_pair("fails");
        let unit = pair.unit.clone();
        let binary = StreamOrigin::Binary {
            resolution: None,
            unit: unit.clone(),
            one_test: None,
        };
        let engine = StreamOrigin::Engine {
            resolution: None,
            unit,
        };
        for (kind, origin, signal, detail, other_detail) in [
            (
                LaneKind::Parallel,
                binary,
                None,
                Some(Detail::Assertion),
                Some(Detail::Assertion),
            ),
            (LaneKind::Nextest, engine.clone(), None, None, None),
            (
                LaneKind::Nextest,
                engine,
                Some(libc::SIGABRT),
                Some(Detail::EngineSignal(libc::SIGABRT)),
                None,
            ),
        ] {
            let lane = prepared_lane(0, kind, vec![pair.clone(), sibling.clone()]);
            let plan = AccountingPlan {
                complete: true,
                lanes: vec![lane],
                ..AccountingPlan::default()
            };
            let observed = |event| JournalRecord::Observed {
                lane: 0,
                stream: 1,
                origin: origin.clone(),
                event,
            };
            let mut records = Vec::new();
            if kind == LaneKind::Parallel {
                records.push(observed(ObsEvent::SuiteStarted { test_count: 2 }));
            }
            records.push(observed(ObsEvent::Started {
                name: "aborts".into(),
            }));
            let event = ObsEvent::Finished {
                name: "aborts".into(),
                result: TestResult::Failed,
            };
            if let Some(signal) = signal {
                let record = JournalRecord::ObservedEnd {
                    lane: 0,
                    stream: 1,
                    origin: origin.clone(),
                    event,
                    end: ExecutionEnd::Signal { signal },
                };
                records.push(serde_json::from_str(&serde_json::to_string(&record)?)?);
            } else {
                records.push(observed(event));
            }
            records.push(observed(ObsEvent::Started {
                name: "fails".into(),
            }));
            records.push(observed(ObsEvent::Finished {
                name: "fails".into(),
                result: TestResult::Failed,
            }));
            if kind == LaneKind::Parallel {
                records.push(observed(ObsEvent::SuiteFinished {
                    passed: 0,
                    failed: 2,
                    ignored: 0,
                }));
            }
            records.push(observed(ObsEvent::StreamEnded {
                end: StreamEnd::Eof,
            }));
            records.push(JournalRecord::Closed);

            let report = reconcile(&plan, &records, true, Vec::new());
            assert_eq!(report.status(), AccountingStatus::Complete, "{kind:?}");
            assert_eq!(report.lane_verdicts.get(&0), Some(&LaneVerdict::Fail));
            assert!(!report.green());
            assert_eq!(report.accounted.len(), 2);
            let execution = &report.accounted[0];
            assert_eq!(
                (execution.outcome, execution.detail),
                (Outcome::Failed, detail)
            );
            let sibling = &report.accounted[1];
            assert_eq!(
                (sibling.outcome, sibling.detail),
                (Outcome::Failed, other_detail)
            );

            if kind == LaneKind::Nextest {
                records.insert(
                    records.len() - 2,
                    JournalRecord::ObservedEnd {
                        lane: 0,
                        stream: 1,
                        origin: origin.clone(),
                        event: ObsEvent::Finished {
                            name: "fails".into(),
                            result: TestResult::Failed,
                        },
                        end: ExecutionEnd::Signal {
                            signal: libc::SIGSEGV,
                        },
                    },
                );
                let report = reconcile(&plan, &records, true, Vec::new());
                assert_eq!(report.status(), AccountingStatus::Violated);
                assert!(
                    report
                        .anomalies
                        .iter()
                        .any(|a| a.kind == AnomalyKind::RepeatedTerminal)
                );
                assert_eq!(report.accounted[1].detail, None);
            }
        }
        Ok(())
    }

    #[test]
    fn fallback_merges_shared_and_isolated_streams_in_id_order() {
        let unit = example_pair("a").unit;
        let binary = |name: Option<&str>| StreamOrigin::Binary {
            resolution: None,
            unit: unit.clone(),
            one_test: name.map(str::to_owned),
        };
        let streams = [
            binary(Some("a")),
            binary(None),
            binary(Some("b")),
            StreamOrigin::Engine {
                resolution: None,
                unit: unit.clone(),
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(id, origin)| StreamState {
            stream_id: id as u64,
            origin: Some(origin),
            ..StreamState::default()
        })
        .collect::<Vec<_>>();
        let index = StreamIndex::new(streams.iter());
        let ids = |lane, resolution, test| {
            index
                .matching(&ExecKey::new(lane, resolution, &unit, test))
                .into_iter()
                .map(|s| s.stream_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(0, None, "a"), vec![0, 1, 3]);
        assert_eq!(ids(0, None, "b"), vec![1, 2, 3]);
        assert!(ids(1, None, "a").is_empty());
        assert!(ids(0, Some("example"), "a").is_empty());
    }

    #[test]
    fn later_stops_explain_queued_work_but_preserve_an_earlier_crash() {
        let pair = example_pair("crash");
        let origin = StreamOrigin::Binary {
            resolution: None,
            unit: pair.unit.clone(),
            one_test: Some("crash".into()),
        };
        let plan = AccountingPlan {
            complete: true,
            lanes: vec![prepared_lane(
                0,
                LaneKind::Serial,
                vec![pair, example_pair("queued")],
            )],
            ..AccountingPlan::default()
        };
        let observed = |event| JournalRecord::Observed {
            lane: 0,
            stream: 1,
            origin: origin.clone(),
            event,
        };
        let mut records = vec![
            observed(ObsEvent::SuiteStarted { test_count: 1 }),
            observed(ObsEvent::Started {
                name: "crash".into(),
            }),
            observed(ObsEvent::StreamEnded {
                end: StreamEnd::Eof,
            }),
            JournalRecord::ProcessExited {
                lane: 0,
                stream: 1,
                code: None,
                signal: Some(libc::SIGABRT),
            },
        ];
        let before = reconcile(&plan, &records, true, Vec::new());
        assert_eq!(
            account(&before, "crash"),
            Some((Outcome::Failed, Some(Detail::Signal)))
        );
        assert!(
            before
                .anomalies
                .iter()
                .any(|a| a.kind == AnomalyKind::MissingSuiteClosure)
        );
        for stop in [
            run_stop(TerminationCause::PhaseDeadline),
            lane_stop(TerminationCause::PhaseDeadline),
        ] {
            records.push(stop);
            let after = reconcile(&plan, &records, true, Vec::new());
            assert_eq!(after.anomalies, before.anomalies);
            assert_eq!(account(&after, "crash"), account(&before, "crash"));
            assert_eq!(
                account(&after, "queued"),
                Some((Outcome::Unobserved, Some(Detail::PhaseDeadline)))
            );
            records.pop();
        }

        records.insert(
            2,
            observed(ObsEvent::Finished {
                name: "crash".into(),
                result: TestResult::Ok,
            }),
        );
        records.push(run_stop(TerminationCause::PhaseDeadline));
        let report = reconcile(&plan, &records, true, Vec::new());
        assert!(
            report
                .anomalies
                .iter()
                .any(|a| a.kind == AnomalyKind::UncleanExit)
        );
    }

    /// The serial lane's order: the harness pipe closes before the kill of
    /// cargo's group is on the record. The kill still explains the harness it
    /// caught, and not one that crashed before that harness began.
    #[test]
    fn a_kill_of_cargos_group_explains_the_harness_it_caught() {
        let plan = AccountingPlan {
            complete: true,
            lanes: vec![prepared_lane(
                0,
                LaneKind::Serial,
                vec![example_pair("crash"), example_pair("caught")],
            )],
            ..AccountingPlan::default()
        };
        let cargo = 1;
        let harness = |stream: u64, test: &str| {
            [
                ObsEvent::SuiteStarted { test_count: 1 },
                ObsEvent::Started { name: test.into() },
                ObsEvent::StreamEnded {
                    end: StreamEnd::Eof,
                },
            ]
            .map(|event| JournalRecord::Observed {
                lane: 0,
                stream,
                origin: StreamOrigin::Binary {
                    resolution: None,
                    unit: example_pair(test).unit,
                    one_test: None,
                },
                event,
            })
        };
        let mut records = Vec::new();
        records.extend(harness(cargo + 1, "crash"));
        records.extend(harness(cargo + 2, "caught"));
        records.push(JournalRecord::Terminated(Termination {
            scope: TerminationScope::Lane,
            lane: Some(0),
            stream: Some(cargo),
            cause: TerminationCause::Interrupt,
            test: None,
            charged: None,
        }));
        let report = reconcile(&plan, &records, true, Vec::new());
        assert_eq!(
            account(&report, "caught"),
            Some((Outcome::Interrupted, Some(Detail::Interrupt)))
        );
        assert_eq!(
            account(&report, "crash"),
            Some((Outcome::Interrupted, Some(Detail::MissingTerminal)))
        );
        let open_suites = report
            .anomalies
            .iter()
            .filter(|a| a.kind == AnomalyKind::MissingSuiteClosure)
            .count();
        assert_eq!(open_suites, 1, "{:?}", report.anomalies);
    }

    fn engine_plan(tests: &[&str]) -> AccountingPlan {
        AccountingPlan {
            complete: true,
            lanes: vec![prepared_lane(
                0,
                LaneKind::Nextest,
                tests.iter().map(|test| example_pair(test)).collect(),
            )],
            ..AccountingPlan::default()
        }
    }

    fn engine_origin() -> StreamOrigin {
        StreamOrigin::Engine {
            resolution: None,
            unit: example_pair("").unit,
        }
    }

    fn engine_started(test: &str) -> JournalRecord {
        JournalRecord::Observed {
            lane: 0,
            stream: 1,
            origin: engine_origin(),
            event: ObsEvent::Started { name: test.into() },
        }
    }

    fn engine_finished(test: &str, result: TestResult) -> JournalRecord {
        JournalRecord::Observed {
            lane: 0,
            stream: 1,
            origin: engine_origin(),
            event: ObsEvent::Finished {
                name: test.into(),
                result,
            },
        }
    }

    fn engine_ended(test: &str, result: TestResult, end: ExecutionEnd) -> JournalRecord {
        JournalRecord::ObservedEnd {
            lane: 0,
            stream: 1,
            origin: engine_origin(),
            event: ObsEvent::Finished {
                name: test.into(),
                result,
            },
            end,
        }
    }

    fn engine_killed(test: &str, cause: TerminationCause) -> JournalRecord {
        engine_ended(
            test,
            TestResult::Interrupted,
            ExecutionEnd::Stopped {
                cause,
                signal: Some(libc::SIGKILL),
            },
        )
    }

    fn engine_closed() -> JournalRecord {
        JournalRecord::Observed {
            lane: 0,
            stream: 1,
            origin: engine_origin(),
            event: ObsEvent::StreamEnded {
                end: StreamEnd::Eof,
            },
        }
    }

    fn lane_stop(cause: TerminationCause) -> JournalRecord {
        JournalRecord::Terminated(Termination {
            scope: TerminationScope::Lane,
            lane: Some(0),
            stream: None,
            cause,
            test: None,
            charged: None,
        })
    }

    fn lane_timeout(test: &str) -> JournalRecord {
        JournalRecord::Terminated(Termination {
            scope: TerminationScope::Lane,
            lane: Some(0),
            stream: None,
            cause: TerminationCause::PerTestDeadline,
            test: Some(test.into()),
            charged: Some(super::super::journal::ChargedTo {
                resolution: None,
                unit: example_pair(test).unit,
            }),
        })
    }

    fn run_stop(cause: TerminationCause) -> JournalRecord {
        JournalRecord::Terminated(Termination {
            scope: TerminationScope::Run,
            lane: None,
            stream: None,
            cause,
            test: None,
            charged: None,
        })
    }

    fn account(report: &Reconciliation, test: &str) -> Option<(Outcome, Option<Detail>)> {
        report
            .accounted
            .iter()
            .find(|a| a.id.pair.test.as_str() == test)
            .map(|a| (a.outcome, a.detail))
    }

    /// The live reduction of a lane's own records, as the engine lane makes it.
    fn live_verdict(records: &[JournalRecord]) -> LaneVerdict {
        let mut outcome = ExecutionOutcome::default();
        for record in records {
            reduce_record(&mut outcome, record);
        }
        lane_verdict(&outcome)
    }

    /// A timeout stops new starts and lets `in_flight` run on; an interrupt
    /// then kills it. Each execution keeps the stop that decided it.
    #[test]
    fn an_interrupt_after_a_timeout_explains_only_what_it_killed() {
        let records = [
            engine_started("slow"),
            engine_started("in_flight"),
            lane_timeout("slow"),
            engine_finished("slow", TestResult::TimedOut),
            lane_stop(TerminationCause::Interrupt),
            engine_killed("in_flight", TerminationCause::Interrupt),
            engine_closed(),
        ];
        let live = live_verdict(&records);
        let mut journal = records.to_vec();
        journal.extend([
            JournalRecord::LaneFinished {
                lane: 0,
                passed: false,
            },
            run_stop(TerminationCause::Interrupt),
            JournalRecord::Closed,
        ]);
        let report = reconcile(
            &engine_plan(&["slow", "in_flight", "queued"]),
            &journal,
            true,
            Vec::new(),
        );
        assert_eq!(
            account(&report, "slow"),
            Some((Outcome::TimedOut, Some(Detail::PerTestDeadline)))
        );
        assert_eq!(
            account(&report, "in_flight"),
            Some((Outcome::Interrupted, Some(Detail::Interrupt)))
        );
        assert_eq!(
            account(&report, "queued"),
            Some((Outcome::Unobserved, Some(Detail::SiblingTimeout)))
        );
        assert_eq!(live, LaneVerdict::Stopped);
        assert_eq!(report.lane_verdicts.get(&0), Some(&live));
        assert!(!report.green());
    }

    /// Fail-fast began before `late`'s timeout was delivered, so the timeout
    /// stopped nothing, and the tests never started stay fail-fast
    /// casualties, which the report counts instead of naming.
    #[test]
    fn a_late_timeout_leaves_the_fail_fast_its_casualties() {
        let records = [
            engine_started("bad"),
            engine_started("late"),
            engine_started("victim"),
            engine_finished("bad", TestResult::Failed),
            lane_stop(TerminationCause::FailFast),
            engine_finished("late", TestResult::TimedOut),
            engine_killed("victim", TerminationCause::FailFast),
            engine_closed(),
        ];
        let live = live_verdict(&records);
        let mut journal = records.to_vec();
        journal.extend([
            JournalRecord::LaneFinished {
                lane: 0,
                passed: false,
            },
            JournalRecord::Closed,
        ]);
        let plan = engine_plan(&["bad", "late", "victim", "queued_a", "queued_b"]);
        let report = reconcile(&plan, &journal, true, Vec::new());
        assert_eq!(account(&report, "bad"), Some((Outcome::Failed, None)));
        assert_eq!(
            account(&report, "late"),
            Some((Outcome::TimedOut, Some(Detail::PerTestDeadline)))
        );
        assert_eq!(
            account(&report, "victim"),
            Some((Outcome::Interrupted, Some(Detail::FailFast)))
        );
        assert_eq!(
            report.first_termination.as_ref().map(|t| t.cause),
            Some(TerminationCause::FailFast)
        );
        assert_eq!(report.lane_verdicts.get(&0), Some(&live));
        assert!(!report.green());

        let text = super::super::build_continuation(&plan, &report, &journal)
            .map(|c| super::super::render_continuation(&c).join("\n"))
            .unwrap_or_default();
        assert!(text.contains("  interrupted  victim  fail fast"), "{text}");
        assert!(text.contains("  not reached: 2 tests"), "{text}");
        assert!(!text.contains("queued_a"), "{text}");
    }

    /// The stop that began first is why a test never started, whether it was
    /// recorded for the lane or for the run.
    #[test]
    fn the_earlier_of_a_lane_and_a_run_stop_explains_the_unstarted() {
        let plan = engine_plan(&["queued"]);
        for (records, detail) in [
            (
                [
                    run_stop(TerminationCause::PhaseDeadline),
                    lane_stop(TerminationCause::FailFast),
                ],
                Detail::PhaseDeadline,
            ),
            (
                [
                    lane_stop(TerminationCause::FailFast),
                    run_stop(TerminationCause::PhaseDeadline),
                ],
                Detail::FailFast,
            ),
            // The parallel lane's order: held back by a timeout, then
            // interrupted before the join.
            (
                [
                    lane_stop(TerminationCause::SiblingTimeout),
                    lane_stop(TerminationCause::Interrupt),
                ],
                Detail::SiblingTimeout,
            ),
        ] {
            let report = reconcile(&plan, &records, true, Vec::new());
            assert_eq!(
                account(&report, "queued"),
                Some((Outcome::Unobserved, Some(detail)))
            );
            assert!(!report.green());
        }
    }

    /// The engine finishes every test it kills, so one with no terminal was
    /// lost to the engine's failure even where a timeout came first.
    #[test]
    fn a_test_the_engine_lost_reads_engine_error_beside_a_timeout() {
        let records = [
            engine_started("slow"),
            engine_started("lost"),
            lane_timeout("slow"),
            engine_finished("slow", TestResult::TimedOut),
            lane_stop(TerminationCause::EngineError),
        ];
        let report = reconcile(
            &engine_plan(&["slow", "lost", "queued"]),
            &records,
            true,
            Vec::new(),
        );
        assert_eq!(
            account(&report, "lost"),
            Some((Outcome::Interrupted, Some(Detail::EngineError)))
        );
        assert_eq!(
            account(&report, "queued"),
            Some((Outcome::Unobserved, Some(Detail::SiblingTimeout)))
        );
        assert!(!report.green());
    }

    /// An interruption with no stop on the record has no reason. None is
    /// invented for it.
    #[test]
    fn an_unexplained_interruption_has_no_detail() {
        let records = [
            engine_started("a"),
            engine_finished("a", TestResult::Interrupted),
            engine_closed(),
        ];
        let report = reconcile(&engine_plan(&["a"]), &records, true, Vec::new());
        assert_eq!(account(&report, "a"), Some((Outcome::Interrupted, None)));
        assert!(!report.green());
    }

    /// Every way an execution can end survives the journal's text and keeps
    /// its own detail.
    #[test]
    fn each_execution_end_round_trips_with_its_own_detail() -> serde_json::Result<()> {
        let stopped = |cause, signal| ExecutionEnd::Stopped { cause, signal };
        for (end, result, outcome, detail) in [
            (
                ExecutionEnd::Signal {
                    signal: libc::SIGABRT,
                },
                TestResult::Failed,
                Outcome::Failed,
                Detail::EngineSignal(libc::SIGABRT),
            ),
            (
                ExecutionEnd::SpawnError {
                    detail: "no such file".into(),
                },
                TestResult::Failed,
                Outcome::Failed,
                Detail::SpawnError,
            ),
            (
                ExecutionEnd::ObservationError {
                    detail: "reading stdout failed".into(),
                },
                TestResult::Failed,
                Outcome::Failed,
                Detail::ReadError,
            ),
            (
                stopped(TerminationCause::PhaseDeadline, Some(libc::SIGKILL)),
                TestResult::Interrupted,
                Outcome::Interrupted,
                Detail::PhaseDeadline,
            ),
            (
                stopped(TerminationCause::SiblingTimeout, None),
                TestResult::Interrupted,
                Outcome::Interrupted,
                Detail::SiblingTimeout,
            ),
            // Another test's deadline is never this one's own.
            (
                stopped(TerminationCause::PerTestDeadline, Some(libc::SIGKILL)),
                TestResult::Interrupted,
                Outcome::Interrupted,
                Detail::SiblingTimeout,
            ),
        ] {
            let record = engine_ended("a", result, end);
            let read: JournalRecord = serde_json::from_str(&serde_json::to_string(&record)?)?;
            assert_eq!(read, record);
            let report = reconcile(
                &engine_plan(&["a"]),
                &[engine_started("a"), read, engine_closed()],
                true,
                Vec::new(),
            );
            assert_eq!(account(&report, "a"), Some((outcome, Some(detail))));
            assert!(!report.green());
        }
        Ok(())
    }

    /// A failed finish or build never hides why the lane really ended.
    #[test]
    fn a_failed_lane_vetoes_a_pass_and_keeps_a_specific_verdict() {
        let plan = engine_plan(&["a"]);
        let ran = |result| vec![engine_started("a"), engine_finished("a", result)];
        let with = |mut records: Vec<JournalRecord>, last| {
            records.push(last);
            records
        };
        for (records, derived, finished, built) in [
            (
                with(ran(TestResult::Ok), engine_closed()),
                LaneVerdict::Pass,
                LaneVerdict::Fail,
                LaneVerdict::Fail,
            ),
            (
                with(ran(TestResult::Failed), engine_closed()),
                LaneVerdict::Fail,
                LaneVerdict::Fail,
                LaneVerdict::Fail,
            ),
            (
                ran(TestResult::Ok),
                LaneVerdict::Incomplete,
                LaneVerdict::Incomplete,
                LaneVerdict::Fail,
            ),
            (
                with(ran(TestResult::TimedOut), engine_closed()),
                LaneVerdict::BudgetBlown,
                LaneVerdict::BudgetBlown,
                LaneVerdict::BudgetBlown,
            ),
            (
                with(ran(TestResult::Ok), lane_stop(TerminationCause::Interrupt)),
                LaneVerdict::Stopped,
                LaneVerdict::Stopped,
                LaneVerdict::Stopped,
            ),
        ] {
            assert_eq!(live_verdict(&records), derived);
            for (finish, expected) in [
                (
                    JournalRecord::LaneFinished {
                        lane: 0,
                        passed: false,
                    },
                    finished,
                ),
                (
                    JournalRecord::LaneBuildFailed {
                        lane: 0,
                        resolutions: None,
                    },
                    built,
                ),
            ] {
                let journal = with(records.clone(), finish);
                let report = reconcile(&plan, &journal, true, Vec::new());
                assert_eq!(
                    report.lane_verdicts.get(&0),
                    Some(&expected),
                    "{derived:?}: {journal:?}"
                );
                assert!(!report.green());
            }
        }
    }
}
