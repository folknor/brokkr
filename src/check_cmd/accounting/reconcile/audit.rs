//! Detect protocol anomalies, unexplained exits and truncated streams after replay.

use std::collections::BTreeMap;

use super::{
    AccountingPlan, AnomalyDetail, AnomalyKind, ExitDisposition, LaneIdx, StreamOrigin,
    StreamState, Termination, reduced,
};
use crate::test_runner::{ExecutionOutcome, ProtocolIssue, StreamEnd, StreamOutcome, TestResult};

fn protocol(
    streams: &BTreeMap<u64, StreamState>,
    lane_outcomes: &BTreeMap<usize, ExecutionOutcome>,
    mut anomaly: impl FnMut(AnomalyKind, Option<usize>, AnomalyDetail),
) {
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
        let Some(outcome) = reduced(st, lane_outcomes) else {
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
}

pub(super) fn anomalies(
    streams: &BTreeMap<u64, StreamState>,
    lane_outcomes: &BTreeMap<usize, ExecutionOutcome>,
    run_terms: &[(usize, Termination)],
    lane_terms: &BTreeMap<usize, Vec<(usize, Termination)>>,
    mut anomaly: impl FnMut(AnomalyKind, Option<usize>, AnomalyDetail),
) {
    protocol(streams, lane_outcomes, &mut anomaly);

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
        let observed = reduced(st, lane_outcomes);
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
        let Some((code, signal)) = reduced(st, lane_outcomes).and_then(StreamOutcome::exit) else {
            continue;
        };
        let Some(observed) = reduced(st, lane_outcomes) else {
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
}

pub(super) fn truncations(
    plan: &AccountingPlan,
    superseded: &BTreeMap<usize, String>,
    streams: &BTreeMap<u64, StreamState>,
    lane_outcomes: &BTreeMap<usize, ExecutionOutcome>,
) -> Vec<String> {
    // Named binary and doctest streams owe an end. So do streams whose
    // records establish that they ran, including cargo with only an exit.
    // An explicit cancellation or read error can truncate any stream.
    let mut truncated_streams: Vec<String> = Vec::new();
    for (id, st) in streams {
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
        let observed = reduced(st, lane_outcomes);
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
    truncated_streams
}
