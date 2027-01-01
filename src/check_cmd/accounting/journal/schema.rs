//! Wire types for observations, terminations and journal frames.

use std::collections::BTreeSet;

use super::super::plan::BinaryUnit;
use crate::check_cmd::Resolution;
use crate::test_runner::ObsEvent;

/// What a stream's records are about, resolved by the lane against its plan
/// when the observation arrives.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum StreamOrigin {
    /// A libtest stream of one planned binary. `one_test` is set when the
    /// process was launched for exactly that test, which is what makes a kill
    /// or a crash attributable to it.
    Binary {
        resolution: Option<String>,
        unit: BinaryUnit,
        one_test: Option<String>,
    },
    /// The engine lane: every record names its own binary.
    Engine {
        resolution: Option<String>,
        unit: BinaryUnit,
    },
    /// rustdoc's stream: doctests, outside binary accounting. `resolution` is
    /// the cargo resolution of the lane that ran it, which is what a carrier's
    /// per-resolution obligation is held against.
    Doctest {
        #[serde(default)]
        resolution: Option<String>,
    },
    /// Nothing in the plan accounts for this stream.
    Unattributed { detail: String },
}

/// Why something stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TerminationCause {
    /// A test crossed its own per-test deadline.
    PerTestDeadline,
    /// A run-level clock (idle, no completion, wall) with no defensible test
    /// to charge.
    RunDeadline,
    /// The phase watchdog.
    PhaseDeadline,
    /// Another execution's timeout stopped this one.
    SiblingTimeout,
    /// A failure elsewhere stopped the run before this was reached.
    FailFast,
    /// A cooperative interrupt (`brokkr kill`, Ctrl-C).
    Interrupt,
    /// The engine could not go on (its reporter failed).
    EngineError,
}

impl TerminationCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::PerTestDeadline => "per_test_timeout",
            Self::RunDeadline => "run_deadline",
            Self::PhaseDeadline => "phase_deadline",
            Self::SiblingTimeout => "sibling_timeout",
            Self::FailFast => "fail_fast",
            Self::Interrupt => "interrupt",
            Self::EngineError => "engine_error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TerminationScope {
    Run,
    Lane,
    Stream,
}

/// What stopped and why. Without a direct binary refusal, the first
/// termination covering a lane explains its unstarted tests. A signal
/// alone cannot distinguish sibling cancellation from a crash.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Termination {
    pub(crate) scope: TerminationScope,
    pub(crate) lane: Option<usize>,
    pub(crate) stream: Option<u64>,
    pub(crate) cause: TerminationCause,
    /// The test this termination is charged to, when one is known.
    pub(crate) test: Option<String>,
    /// The binary that test ran in, when the recorder knows it. A per-test
    /// deadline with a binary is charged to that one execution and no other;
    /// one without (a shared stream's suspect) is charged by name, which is
    /// only ever unambiguous on a stream that is already one binary's.
    #[serde(default)]
    pub(crate) charged: Option<ChargedTo>,
}

/// The execution a termination names.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ChargedTo {
    pub(crate) resolution: Option<String>,
    pub(crate) unit: BinaryUnit,
}

/// What the engine said about how one execution ended, beyond its result.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "how", rename_all = "snake_case")]
pub(crate) enum ExecutionEnd {
    /// The test's process died by a signal nothing in the run sent.
    Signal { signal: i32 },
    /// The test's process never started.
    SpawnError { detail: String },
    /// The process ran, but waiting for it or capturing its output failed.
    ObservationError { detail: String },
    /// A stop ended this execution. `cause` is the stop that killed it, which
    /// is not always the stop that kept the lane's remaining tests from
    /// starting. `signal` is the wait status the judgement was made from.
    Stopped {
        cause: TerminationCause,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
    },
}

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub(crate) enum JournalRecord {
    Opened {
        run_id: String,
    },
    LaneStarted {
        lane: usize,
    },
    Observed {
        lane: usize,
        stream: u64,
        origin: StreamOrigin,
        event: ObsEvent,
    },
    /// An engine test's terminal event with how that one execution ended. The
    /// stream belongs to a binary, so a process exit or a kill recorded on it
    /// would reach the binary's other tests. Every interrupted engine finish
    /// is one of these, with [`ExecutionEnd::Stopped`].
    ObservedEnd {
        lane: usize,
        stream: u64,
        origin: StreamOrigin,
        event: ObsEvent,
        end: ExecutionEnd,
    },
    /// A directly executed process's exit.
    ProcessExited {
        lane: usize,
        stream: u64,
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// A process that could not be started.
    SpawnFailed {
        lane: usize,
        origin: StreamOrigin,
        detail: String,
    },
    /// A queue refusal explains only this binary's unstarted tests.
    BinaryRefused {
        lane: usize,
        resolution: Option<String>,
        unit: BinaryUnit,
        cause: TerminationCause,
    },
    Terminated(Termination),
    LaneFinished {
        lane: usize,
        passed: bool,
    },
    /// The lane's build failed before it could run some or all of its tests.
    LaneBuildFailed {
        lane: usize,
        /// Serial lanes can attempt several independent builds. A focused
        /// rebuild failure or a legacy record applies to the whole lane.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolutions: Option<BTreeSet<Resolution>>,
    },
    /// The lane's plan stopped describing what it ran: an earlier lane's build
    /// replaced its artifacts between the plan and the lane (only a run that
    /// is not certifying survives this - a certifying one refuses the lane).
    /// The lane was prepared again and ran that; its observations answer to
    /// a selection the plan does not hold, so reconciliation drops them and
    /// the lane's inventory is reported unavailable, with this reason.
    LaneSuperseded {
        lane: usize,
        reason: String,
    },
    /// The observation frame is complete and can be replayed.
    Closed,
}
