//! Reconciliation of prepared executions, stops and lane verdicts.

use super::super::super::lanes::LaneKind;
use super::super::plan::LaneRecord;
use super::*;
use crate::test_runner::LaneVerdict;

#[test]
fn replay_excludes_observations_before_supersession() -> Result<(), Box<dyn std::error::Error>> {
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
fn a_recorded_build_failure_explains_only_its_own_unobserved_executions() -> serde_json::Result<()>
{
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

#[test]
fn a_later_phase_deadline_preserves_the_refusal_in_its_resolution() {
    let queued = example_pair("queued");
    let mut peer = example_pair("peer");
    peer.resolution = Resolution::from_option(Some("example"));
    let plan = AccountingPlan {
        lanes: vec![prepared_lane(
            0,
            LaneKind::Parallel,
            vec![queued.clone(), peer],
        )],
        ..AccountingPlan::default()
    };
    let records = [
        JournalRecord::BinaryRefused {
            lane: 0,
            resolution: None,
            unit: queued.unit,
            cause: TerminationCause::FailFast,
        },
        run_stop(TerminationCause::PhaseDeadline),
    ];
    let report = reconcile(&plan, &records, true, Vec::new());
    assert_eq!(
        account(&report, "queued"),
        Some((Outcome::Unobserved, Some(Detail::FailFast)))
    );
    assert_eq!(
        account(&report, "peer"),
        Some((Outcome::Unobserved, Some(Detail::PhaseDeadline)))
    );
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
        (
            [
                lane_stop(TerminationCause::SiblingTimeout),
                lane_stop(TerminationCause::Interrupt),
            ],
            Detail::SiblingTimeout,
        ),
        // The parallel lane's order: held back by a timeout, then
        // interrupted before the join.
        (
            [
                lane_stop(TerminationCause::SiblingTimeout),
                run_stop(TerminationCause::PhaseDeadline),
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
