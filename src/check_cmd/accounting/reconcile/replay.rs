//! Match journal observations to planned executions and decide each outcome in record order.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    Accounted, AccountingPlan, Anomaly, AnomalyDetail, AnomalyKind, CarrierState, Detail,
    DoctestObserved, ExecKey, ExecState, ExecutionEnd, ExecutionId, ExecutionOutcome, Inventory,
    JournalRecord, LaneIdx, ObsEvent, Outcome, PairId, Reconciliation, Resolution, StreamEnd,
    StreamIndex, StreamOrigin, StreamOutcome, StreamState, Termination, TerminationCause,
    TerminationScope, TestResult, audit, lane_verdict, reduce, reduce_record, reduced,
};

/// Reduce journal records in order. The callback can replay a file or borrow
/// an in-memory sequence.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
pub(super) fn reconcile_records(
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
    // A refusal identifies the binary directly, even if a wider stop
    // arrives while the workers are draining the queue.
    let mut refused = BTreeMap::new();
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
            JournalRecord::BinaryRefused {
                lane,
                resolution,
                unit,
                cause,
            } => {
                refused.insert(
                    (*lane, resolution.clone(), unit.clone()),
                    Detail::of_stop(*cause),
                );
            }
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

    audit::anomalies(&streams, &lane_outcomes, &run_terms, &lane_terms, anomaly);
    let truncated_streams = audit::truncations(plan, &superseded, &streams, &lane_outcomes);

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
        // The first wider stop, for work without a direct refusal or kill.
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
                        .or_else(|| {
                            refused
                                .get(&(lane, resolution.clone(), unit.clone()))
                                .copied()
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
        let verdict = reduce::veto(lane_verdicts.get(&lane).copied(), by_build);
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
