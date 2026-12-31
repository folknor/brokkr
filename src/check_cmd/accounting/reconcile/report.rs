//! Execution outcomes, anomalies and the conditions for a green report.

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};

use super::{BinaryUnit, ExecutionEnd, ExecutionId, LaneIdx, Termination, TerminationCause};
use crate::test_runner::LaneVerdict;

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

    pub(super) fn of_cause(cause: TerminationCause) -> Self {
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
    pub(super) fn of_stop(cause: TerminationCause) -> Self {
        match cause {
            TerminationCause::PerTestDeadline => Self::SiblingTimeout,
            other => Self::of_cause(other),
        }
    }

    /// Why a failed execution failed, from how the engine said it ended. A
    /// stop explains an interruption, never a failure.
    pub(super) fn of_failure(end: &ExecutionEnd) -> Option<Self> {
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
    /// reason ([`super::JournalRecord::LaneSuperseded`]). Their executions are not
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
