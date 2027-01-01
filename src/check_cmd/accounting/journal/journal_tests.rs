//! Journal durability, replay, retention and live lane tests.

#![allow(clippy::unwrap_used)]

use super::super::plan::BinaryUnit;
use super::retention::select_accounting_prune;
use super::*;
use crate::check_cmd::failures::FailedHow;
use crate::test_runner::{ObsEvent, TestResult};
use std::sync::Arc;

fn plan(run_id: &str) -> AccountingPlan {
    use super::super::super::lanes::{LaneIdx, LaneKind};
    use super::super::plan::LaneRecord;
    AccountingPlan {
        run_id: run_id.into(),
        lanes: vec![LaneRecord::empty(
            LaneIdx::new(0),
            "test".into(),
            LaneKind::Serial,
            "shape".into(),
        )],
        ..AccountingPlan::default()
    }
}

fn write_records(path: &Path, records: &[JournalRecord]) {
    let mut file = File::create(path).unwrap();
    for record in records {
        serde_json::to_writer(&mut file, record).unwrap();
        file.write_all(b"\n").unwrap();
    }
}

#[test]
fn watchdog_uses_its_own_file_and_replays_once_even_after_close() {
    let console = &crate::output::ConsoleSession::new();
    let journal = RunJournal::default();
    let dir = crate::test_scratch::SCRATCH.dir("accounting", "separate_watchdog");
    let plan = plan("100-2");
    let paths = journal.open(console, &dir, &plan).unwrap();
    let before = std::fs::read(&paths.journal).unwrap();
    journal.write_watchdog_marker(console);
    assert_eq!(std::fs::read(&paths.journal).unwrap(), before);
    assert_eq!(
        std::fs::read(paths.journal.with_file_name(WATCHDOG_FILE)).unwrap(),
        b"1"
    );

    let (records, closed, errors) = read_journal(&paths.journal);
    assert!(!closed && errors.is_empty(), "{errors:?}");
    assert_eq!(records.last(), Some(&watchdog_record()));

    let unconfirmed = journal.close(console, || false);
    journal.write_watchdog_marker(console);
    let (records, closed, errors) = read_journal(&paths.journal);
    assert!(closed && errors.is_empty(), "{errors:?}");
    assert_eq!(records.iter().filter(|r| is_watchdog_record(r)).count(), 1);
    assert_eq!(records.last(), Some(&JournalRecord::Closed));
    assert!(!unconfirmed);
}

#[test]
fn a_watchdog_stop_before_open_is_written_when_the_marker_becomes_available() {
    let console = &crate::output::ConsoleSession::new();
    let journal = RunJournal::default();
    journal.write_watchdog_marker(console);
    let dir = crate::test_scratch::SCRATCH.dir("accounting", "pending_watchdog");
    let paths = journal.open(console, &dir, &plan("100-1")).unwrap();

    assert_eq!(
        std::fs::read(paths.journal.with_file_name(WATCHDOG_FILE)).unwrap(),
        b"1"
    );
    let (records, closed, errors) = read_journal(&paths.journal);
    assert!(!closed && errors.is_empty(), "{errors:?}");
    assert_eq!(records.last(), Some(&watchdog_record()));
}

/// One entry per execution, whichever records describe it, and none for a
/// test that something else stopped.
#[test]
fn failed_tests_are_named_once_and_collateral_kills_are_not() {
    let unit = |target: &str| BinaryUnit {
        package_id: "p".into(),
        package: "p".into(),
        kind: "test".into(),
        target: target.into(),
    };
    let finished = |target: &str, name: &str, result| JournalRecord::Observed {
        lane: 0,
        stream: 1,
        origin: StreamOrigin::Engine {
            resolution: None,
            unit: unit(target),
        },
        event: ObsEvent::Finished {
            name: name.into(),
            result,
        },
    };
    let ended = |cause, name: &str, charged: Option<&str>| {
        JournalRecord::Terminated(Termination {
            scope: TerminationScope::Stream,
            lane: Some(0),
            stream: Some(1),
            cause,
            test: Some(name.into()),
            charged: charged.map(|target| ChargedTo {
                resolution: None,
                unit: unit(target),
            }),
        })
    };
    let tap = LaneTap::for_run(0, None);
    for record in [
        finished("a", "passes", TestResult::Ok),
        finished("a", "same", TestResult::Failed),
        finished("b", "same", TestResult::Failed),
        finished("a", "cut", TestResult::Interrupted),
        ended(TerminationCause::PerTestDeadline, "slow", Some("a")),
        finished("a", "slow", TestResult::Failed),
        ended(TerminationCause::PerTestDeadline, "unplaced", None),
        finished("b", "unplaced", TestResult::Failed),
        ended(TerminationCause::SiblingTimeout, "sibling", Some("a")),
    ] {
        tap.record(record);
    }
    let named: Vec<(String, FailedHow)> = tap
        .failed_tests()
        .into_iter()
        .map(|failed| (failed.test, failed.how))
        .collect();
    assert_eq!(
        named,
        [
            ("p [test a]::same".to_owned(), FailedHow::Failed),
            ("p [test b]::same".to_owned(), FailedHow::Failed),
            ("p [test a]::slow".to_owned(), FailedHow::TimedOut),
            ("p [test b]::unplaced".to_owned(), FailedHow::TimedOut),
        ]
    );
}

/// A check lane's tap reports a failure whole, with a timeout after it,
/// and says where it came from. `uncaptured_failure` is the runner's.
#[test]
fn a_failure_before_a_timeout_is_reported_whole() {
    use crate::test_runner::{
        Ceilings, LaneVerdict, Launch, LibtestArgs, LibtestInvocation, Observe, RunContext,
        StopSignal, lane_verdict, run_libtest,
    };
    let root = crate::test_scratch::SCRATCH.dir("accounting", "failure_then_timeout");
    std::fs::write(
        root.join("harness.sh"),
        r#"printf '%s\n' \
  '{"type":"suite","event":"started","test_count":3}' \
  '{"type":"test","event":"started","name":"bad"}' \
  '{"type":"test","event":"failed","name":"bad","stdout":"first line\nsecond line\nlast line\n"}' \
  '{"type":"test","event":"started","name":"quiet"}' \
  '{"type":"test","event":"failed","name":"quiet"}' \
  '{"type":"test","event":"started","name":"hangs"}'
exec sleep 30
"#,
    )
    .unwrap();
    let console = &crate::output::ConsoleSession::new();
    let log = root.join("run.log");
    console.open_run_log(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&log)
            .unwrap(),
    );
    let tap = LaneTap::for_check(0, "serial");
    let detail = "cargo's shared stream";
    let sink = tap.sink(
        move |_| StreamOrigin::Unattributed {
            detail: detail.into(),
        },
        false,
    );
    let launch = Launch::Direct { program: "/bin/sh" };
    let run = run_libtest(
        console,
        launch,
        LibtestInvocation {
            args: LibtestArgs::from_argv(&["harness.sh"]).unwrap(),
            cwd: &root,
            state_root: &root,
            env: &[],
            context: RunContext::new(StopSignal::new(|| false)),
            abort: None,
        },
        Ceilings::shared_harness_with(std::time::Duration::from_secs(1)),
        &Observe { sink: Some(sink) },
        |_| {},
        |_| {},
    )
    .unwrap();
    assert_eq!(lane_verdict(&run.outcome), LaneVerdict::BudgetBlown);
    assert!(run.uncaptured_failure, "quiet's record carried no output");
    tap.report_failures(console);
    tap.report_failures(console);
    let log = std::fs::read_to_string(&log).unwrap();
    let whole = "[error]   FAIL serial: bad (on cargo's shared stream)\n\
                     [error]   first line\n[error]   second line\n[error]   last line\n";
    assert_eq!(log.matches(whole).count(), 1, "{log}");
    assert!(log.contains("FAIL serial: quiet (on"), "{log}");
}

#[test]
fn a_tap_and_watchdog_keep_their_own_run() {
    let console = &crate::output::ConsoleSession::new();
    let dir = crate::test_scratch::SCRATCH.dir("accounting", "stale_tap");
    let first = Arc::new(CheckRun::new(None));
    let first_paths = first.journal().open(console, &dir, &plan("100-1")).unwrap();
    let old = LaneTap::for_run(0, Some(&first));
    let second = Arc::new(CheckRun::new(None));
    let second_paths = second
        .journal()
        .open(console, &dir, &plan("100-2"))
        .unwrap();
    let live = LaneTap::for_run(0, Some(&second));

    old.record(JournalRecord::LaneStarted { lane: 0 });
    live.record(JournalRecord::LaneStarted { lane: 0 });
    first.journal().write_watchdog_marker(console);
    old.finish(false);
    first.close_journal(console);
    assert!(!old.record_acknowledged(JournalRecord::LaneStarted { lane: 0 }));
    first.journal().write_watchdog_marker(console);
    live.finish(true);
    second.close_journal(console);

    for (paths, passed) in [(first_paths, false), (second_paths, true)] {
        let (records, closed, errors) = read_journal(&paths.journal);
        assert!(closed && errors.is_empty(), "{errors:?}");
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r, JournalRecord::LaneStarted { lane: 0 }))
                .count(),
            1
        );
        assert!(records.contains(&JournalRecord::LaneFinished { lane: 0, passed }));
        assert_eq!(
            records.iter().filter(|r| is_watchdog_record(r)).count(),
            usize::from(!passed)
        );
    }
}

#[test]
fn replay_rejects_the_wrong_run_or_records_outside_its_frame() {
    let dir = crate::test_scratch::SCRATCH.dir("accounting", "validate_frame");
    let path = dir.join("journal.jsonl");
    let plan = plan("100-3");
    let opened = JournalRecord::Opened {
        run_id: plan.run_id.clone(),
    };
    let wrong = JournalRecord::Opened {
        run_id: "100-4".into(),
    };
    std::fs::write(dir.join(WATCHDOG_FILE), WATCHDOG_MARKER).unwrap();

    write_records(&path, &[wrong.clone(), JournalRecord::Closed]);
    let mut reader = JournalReader::open(&path, Some(&plan)).unwrap();
    let mut accepted = Vec::new();
    let (closed, errors) = reader.replay(|record| accepted.push(record));
    assert!(!closed && accepted.is_empty());
    assert!(errors[0].contains("unexpected run"), "{errors:?}");

    write_records(&path, &[opened.clone(), JournalRecord::Closed, wrong]);
    let (closed, errors) = reader.replay(|record| accepted.push(record));
    assert!(!closed);
    assert_eq!(
        accepted,
        vec![opened, watchdog_record(), JournalRecord::Closed]
    );
    assert!(errors[0].contains("after the closing record"), "{errors:?}");
}

#[test]
fn replay_checks_lane_lifetime_and_accepts_the_legacy_shape() {
    let dir = crate::test_scratch::SCRATCH.dir("accounting", "validate_lanes");
    let path = dir.join("journal.jsonl");
    let marker = dir.join(WATCHDOG_FILE);
    let plan = plan("100-3");
    let opened = JournalRecord::Opened {
        run_id: plan.run_id.clone(),
    };
    let finished = JournalRecord::LaneFinished {
        lane: 0,
        passed: true,
    };
    let foreign = JournalRecord::LaneStarted { lane: 1 };
    write_records(
        &path,
        &[
            opened.clone(),
            foreign,
            finished.clone(),
            JournalRecord::Closed,
        ],
    );

    let mut accepted = Vec::new();
    std::fs::write(&marker, b"").unwrap();
    let mut reader = JournalReader::open(&path, Some(&plan)).unwrap();
    let (closed, errors) = reader.replay(|record| accepted.push(record));
    assert!(closed);
    assert!(errors[0].contains("unknown lane 1"), "{errors:?}");
    assert!(errors[1].contains("out of order for lane 0"), "{errors:?}");
    assert_eq!(accepted, vec![opened.clone(), JournalRecord::Closed]);

    std::fs::remove_file(marker).unwrap();
    write_records(
        &path,
        &[opened.clone(), finished.clone(), JournalRecord::Closed],
    );
    let mut reader = JournalReader::open(&path, Some(&plan)).unwrap();
    accepted.clear();
    let (closed, errors) = reader.replay(|record| accepted.push(record));
    assert!(closed && errors.is_empty());
    assert_eq!(accepted, vec![opened, finished, JournalRecord::Closed]);
}

#[test]
fn quota_rejects_a_whole_record_and_keeps_the_first_error() {
    let dir = crate::test_scratch::SCRATCH.dir("accounting", "journal_quota");
    let path = dir.join("journal.jsonl");
    let opened = JournalRecord::Opened {
        run_id: "100-3".into(),
    };
    let encoded = serde_json::to_vec(&opened).unwrap();
    let mut journal = JournalFile {
        file: File::create_new(&path).unwrap(),
        path: path.clone(),
        bytes_left: encoded.len() + 2,
        watchdog_recorded: false,
        failed: None,
    };
    journal.record(&opened);
    journal.record(&JournalRecord::LaneStarted { lane: 0 });
    let first_failure = journal.failed.as_ref().unwrap().to_string();
    journal.record(&JournalRecord::Closed);
    assert_eq!(journal.failed.as_ref().unwrap().to_string(), first_failure);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        [encoded, vec![b'\n']].concat()
    );
    let (records, closed, errors) = read_journal(&path);
    assert!(!closed && errors.is_empty());
    assert_eq!(records, vec![opened]);

    let mut buffer = LimitedBuffer::new(3);
    assert!(serde_json::to_writer(&mut buffer, "1234").is_err());
    assert!(buffer.bytes.len() <= 3);
}

#[test]
fn rollback_reserves_the_opening_slot_and_retention_uses_bytes() {
    let name = |ms| format!("{ms}-2");
    let runs: Vec<_> = (1..=11)
        .map(|ms| (name(ms), u64::from(ms == 10) * 4))
        .collect();
    assert_eq!(
        select_accounting_prune(&runs, &name(1), 10, 4),
        vec![name(2)]
    );
    assert_eq!(
        select_accounting_prune(&runs, &name(1), 10, 3),
        vec![name(10)]
    );
}

#[test]
fn the_deciding_clock_outweighs_an_earlier_sibling_record() {
    use crate::test_runner::TimeoutReason;
    for (clock, expected) in [
        (TimeoutReason::Watched, TerminationCause::PerTestDeadline),
        (TimeoutReason::Idle, TerminationCause::RunDeadline),
    ] {
        let tap = LaneTap::new(2);
        tap.terminate(
            TerminationScope::Stream,
            TerminationCause::SiblingTimeout,
            None,
        );
        tap.terminate(TerminationScope::Stream, expected, None);
        tap.decide_timeout(&clock);
        let stop = tap.decisive_termination().unwrap();
        assert_eq!(stop.cause, expected);
        assert_eq!(stop.lane, Some(2));
    }
}
