//! Shared reduction from journal evidence to live and replayed lane verdicts.

use super::{JournalRecord, StreamOrigin, TerminationCause};
use crate::test_runner::{
    ExecutionFailure, ExecutionOutcome, KillCause, LaneVerdict, ObsEvent, StreamSource,
};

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
        | JournalRecord::BinaryRefused { .. }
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
pub(super) fn veto(derived: Option<LaneVerdict>, build_failed: bool) -> LaneVerdict {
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
