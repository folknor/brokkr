#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use super::*;
use crate::output::ConsoleSession;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn hung(reason: TimeoutReason, attribution: Attribution, elapsed: u64, ceiling: u64) -> HungTest {
    HungTest {
        reason,
        attribution,
        leader: Leader::Cargo,
        elapsed: Duration::from_secs(elapsed),
        ceiling: Duration::from_secs(ceiling),
        snapshot_dir: PathBuf::from("/snap"),
        leader_pid: 7,
        test_pids: vec![9],
        killed: true,
        evidence: Vec::new(),
        snapshot_error: None,
    }
}

/// The report states each number once, prints the evidence lines it was
/// given and nothing else, and carries no constant explanation.
#[test]
fn the_hung_test_report_is_terse() {
    let cwd = Path::new("/");
    let on_time = format_hung_test(
        &hung(
            TimeoutReason::Watched,
            Attribution::Exact {
                name: "t::x".into(),
            },
            20,
            20,
        ),
        cwd,
    );
    assert!(
        on_time.starts_with("test t::x exceeded the 20s per-test timeout\n"),
        "{on_time}"
    );
    assert!(!on_time.contains("candidate"), "{on_time}");
    assert!(!on_time.contains("build time excluded"), "{on_time}");

    let late = format_hung_test(
        &hung(
            TimeoutReason::Watched,
            Attribution::Exact {
                name: "t::x".into(),
            },
            23,
            20,
        ),
        cwd,
    );
    assert!(
        late.starts_with("test t::x ran 23s, past the 20s per-test timeout\n"),
        "{late}"
    );

    let mut with_evidence = hung(TimeoutReason::Idle, Attribution::None, 300, 300);
    with_evidence.evidence = vec!["candidate thread t (tid 9, pid 9): live S".into()];
    let idle = format_hung_test(&with_evidence, cwd);
    assert!(
        idle.starts_with("no test in flight for 300s (the idle ceiling) - "),
        "{idle}"
    );
    assert!(
        idle.contains("\n  candidate thread t (tid 9, pid 9): live S\n"),
        "{idle}"
    );

    let wall = format_hung_test(
        &hung(
            TimeoutReason::Wall {
                blamed: vec!["a".into()],
            },
            Attribution::None,
            1800,
            1800,
        ),
        cwd,
    );
    assert!(
        wall.starts_with("the run exceeded its 1800s wall deadline and was killed\n"),
        "{wall}"
    );
    assert!(
        wall.contains("in flight when it expired (unverified): a"),
        "{wall}"
    );
}

/// A child that exits while a background process it started still holds
/// its stdout: the drain is cut after the grace period instead of waiting
/// for that process, and what arrived before the exit is kept.
#[test]
fn a_leaked_pipe_holder_does_not_hang_the_drain_join() {
    let console = &ConsoleSession::new();
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 15 & echo $!; echo captured")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sh");
    let pipe = child.stdout.take().expect("piped stdout");
    let buf = Arc::new(Mutex::new(Vec::new()));
    let tracker = Arc::new(Mutex::new(TestTracker::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let (b, t, c) = (Arc::clone(&buf), Arc::clone(&tracker), Arc::clone(&cancel));
    let drain =
        thread::spawn(move || drain_libtest_json(pipe, &b, &t, &c, None, None, |_| {}, |_| {}));
    child.wait().expect("sh exits");
    let started = Instant::now();
    join_drains(
        console,
        vec![procgroup::Drain {
            label: "test stdout".into(),
            thread: drain,
        }],
        &cancel,
    );
    assert!(
        cancel.load(Ordering::Acquire),
        "the leaked holder kept the pipe open"
    );
    assert!(started.elapsed() < DRAIN_GRACE + Duration::from_secs(2));
    let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(text.contains("captured"), "{text}");
    if let Some(pid) = text
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
    {
        crate::process::signal_pid(pid, libc::SIGKILL).ok();
    }
}

/// The build stream ends only once a shim arrived and the pipe is idle after
/// it: lines written before the arrival all reach the callback first,
/// however long the pipe sat idle before it, and an unframed tail is named.
#[test]
fn the_build_stream_ends_at_the_first_idle_pipe_after_an_arrival() {
    use std::io::Write;
    let (read, mut write) = std::io::pipe().expect("pipe");
    let gate = Arc::new(BuildGate::default());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let tracker = Arc::new(Mutex::new(TestTracker::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let (b, t, c, g) = (
        Arc::clone(&buf),
        Arc::clone(&tracker),
        Arc::clone(&cancel),
        Arc::clone(&gate),
    );
    let (lines, drained) = (Arc::clone(&events), Arc::clone(&events));
    let drain = thread::spawn(move || {
        drain_libtest_json(
            read,
            &b,
            &t,
            &c,
            None,
            Some(&g),
            |line| {
                lines
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(line).into_owned());
            },
            |partial| drained.lock().unwrap().push(format!("drained {partial}")),
        )
    });
    writeln!(write, "early").unwrap();
    // Idle with no arrival: nothing ends.
    thread::sleep(Duration::from_millis(300));
    writeln!(write, "late").unwrap();
    write!(write, "tail").unwrap();
    gate.arrive();
    let deadline = Instant::now() + Duration::from_secs(5);
    while events.lock().unwrap().len() < 3 {
        assert!(
            Instant::now() < deadline,
            "the drain never reported the boundary"
        );
        thread::sleep(Duration::from_millis(10));
    }
    // Written after the boundary: forwarded, never a second boundary.
    writeln!(write, "after").unwrap();
    drop(write);
    assert!(
        drain.join().unwrap().unwrap(),
        "the stream ended framed at EOF"
    );
    assert_eq!(
        *events.lock().unwrap(),
        ["early", "late", "drained true", "tailafter"]
    );
}

#[test]
fn drains_keep_cr_and_non_utf8_before_lf() {
    let mut child = Command::new("sh")
        .args(["-c", r"printf 'a\377\r\n'; printf 'a\377\r\n' >&2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start fixture");
    let cancel = AtomicBool::new(false);
    let capture = Mutex::new(Vec::new());
    let mut lines = Vec::new();
    drain_libtest_json(
        child.stdout.take().expect("stdout"),
        &capture,
        &Mutex::new(TestTracker::default()),
        &cancel,
        None,
        None,
        |line| lines.push(line.to_vec()),
        |_| {},
    )
    .expect("read stdout");
    drain_stderr(
        child.stderr.take().expect("stderr"),
        &Mutex::new(Vec::new()),
        &cancel,
        |line| lines.push(line),
        Instant::now(),
        None::<fn(Duration)>,
    )
    .expect("read stderr");
    assert!(child.wait().expect("wait for fixture").success());
    assert_eq!(lines, [b"a\xff\r".to_vec(), b"a\xff\r".to_vec()]);
    assert_eq!(*capture.lock().expect("stdout capture"), b"a\xff\r\n");
}

fn collecting_sink() -> (ObservationSink, Arc<Mutex<Vec<Observation>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_t = Arc::clone(&seen);
    let sink: ObservationSink = Arc::new(move |o| {
        seen_t.lock().unwrap().push(o);
        true
    });
    (sink, seen)
}

fn drained_end(console: &ConsoleSession, script: &str) -> (Option<StreamEnd>, String) {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sh");
    let pipe = child.stdout.take().expect("piped stdout");
    let (sink, seen) = collecting_sink();
    let tap = StreamTap::new(&sink, StreamSource::Process);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let tracker = Arc::new(Mutex::new(TestTracker::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let (b, t, c) = (Arc::clone(&buf), Arc::clone(&tracker), Arc::clone(&cancel));
    let drain = thread::spawn(move || {
        drain_libtest_json(pipe, &b, &t, &c, Some(tap), None, |_| {}, |_| {})
    });
    child.wait().expect("sh exits");
    join_drains(
        console,
        vec![procgroup::Drain {
            label: "test stdout".into(),
            thread: drain,
        }],
        &cancel,
    );
    let end = seen.lock().unwrap().iter().find_map(|o| match o.event {
        ObsEvent::StreamEnded { end } => Some(end),
        _ => None,
    });
    let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    (end, text)
}

#[test]
fn a_libtest_pipe_error_preserves_the_os_cause_and_stream_end() -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::net::UnixStream;

    struct BrokenPipe(UnixStream);

    impl AsRawFd for BrokenPipe {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl std::io::Read for BrokenPipe {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        }
    }

    let (pipe, peer) = UnixStream::pair()?;
    drop(peer);
    let (sink, seen) = collecting_sink();
    let error = drain_libtest_json(
        BrokenPipe(pipe),
        &Mutex::new(Vec::new()),
        &Mutex::new(TestTracker::default()),
        &AtomicBool::new(false),
        Some(StreamTap::new(&sink, StreamSource::Process)),
        None,
        |_| {},
        |_| {},
    )
    .expect_err("the injected read must fail");
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    let observations = seen
        .lock()
        .map_err(|_| std::io::Error::other("observations poisoned"))?;
    assert!(matches!(
        observations.as_slice(),
        [Observation {
            event: ObsEvent::StreamEnded {
                end: StreamEnd::ReadError
            },
            ..
        }]
    ));
    Ok(())
}

/// The three ends of a stream are three facts. A drain the grace period
/// cancelled - a leaked process still holding the pipe - says so, because
/// whatever that stream had not delivered yet is lost; a writer that
/// closed says EOF.
#[test]
fn a_cancelled_drain_is_told_apart_from_an_eof() {
    let console = &ConsoleSession::new();
    let (end, text) = drained_end(console, "sleep 15 & echo $!; echo captured");
    assert_eq!(end, Some(StreamEnd::Cancelled), "{text}");
    if let Some(pid) = text
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
    {
        crate::process::signal_pid(pid, libc::SIGKILL).ok();
    }
    let (end, _) = drained_end(console, "echo done");
    assert_eq!(end, Some(StreamEnd::Eof));
}

/// Every recognised record reaches the sink typed, `test/timeout`
/// included, and nothing the reconstructor renders on its own does.
#[test]
fn recognised_records_reach_the_sink_typed() {
    let (sink, seen) = collecting_sink();
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::new(Some(StreamTap::new(&sink, StreamSource::Process)));
    for ev in [
        r#"{"type":"suite","event":"started","test_count":2}"#,
        r#"{"type":"test","event":"started","name":"a::one"}"#,
        r#"{"type":"test","event":"timeout","name":"a::one"}"#,
        r#"{"type":"test","name":"a::one","event":"ok"}"#,
        r#"{"type":"test","event":"started","name":"a::two"}"#,
        r#"{"type":"test","name":"a::two","event":"failed","stdout":"boom"}"#,
        r#"{"type":"suite","event":"failed","passed":1,"failed":1,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.0}"#,
    ] {
        recon.observe(ev, &tracker);
    }
    let events: Vec<ObsEvent> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|o| o.event.clone())
        .collect();
    assert_eq!(
        events,
        vec![
            ObsEvent::SuiteStarted { test_count: 2 },
            ObsEvent::Started {
                name: "a::one".into()
            },
            ObsEvent::SlowWarning {
                name: "a::one".into()
            },
            ObsEvent::Finished {
                name: "a::one".into(),
                result: TestResult::Ok
            },
            ObsEvent::Started {
                name: "a::two".into()
            },
            ObsEvent::Finished {
                name: "a::two".into(),
                result: TestResult::Failed
            },
            ObsEvent::LibtestSuiteFinished {
                passed: 1,
                failed: 1,
                ignored: 0,
                measured: 0,
                filtered_out: 0,
            },
        ]
    );
}

#[test]
fn rejected_protocol_records_do_not_move_the_clocks() {
    let (sink, seen) = collecting_sink();
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::new(Some(StreamTap::new(&sink, StreamSource::Process)));
    for line in [
        r#"{"type":"suite","event":"started","test_count":1}"#,
        r#"{"type":"test","event":"started","name":"waiting"}"#,
    ] {
        recon.observe(line, &tracker);
    }
    let last_progress = tracker.lock().unwrap().last_progress;
    for line in [
        r#"{"type":"suite","event":"started","test_count":1}"#,
        r#"{"type":"test","event":"started","name":"waiting"}"#,
        r#"{"type":"test","event":"started","name":"extra"}"#,
        r#"{"type":"test","event":"ok","name":"extra"}"#,
        r#"{"type":"test","event":"ok"}"#,
        r#"{"type":"test","event":"future_event","name":"waiting"}"#,
        r#"{"type":"suite","event":"ok","passed":"bad","failed":0,"ignored":0,"measured":0,"filtered_out":500}"#,
        r#"{"type":"suite","event":"ok","passed":0,"failed":0,"ignored":0,"measured":0,"filtered_out":500}"#,
    ] {
        recon.observe(line, &tracker);
        assert_eq!(
            tracker.lock().unwrap().last_progress,
            last_progress,
            "{line}"
        );
        assert!(recon.suite_open(), "{line}");
    }
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|obs| matches!(obs.event, ObsEvent::RejectedLibtest { .. }))
            .count(),
        8
    );
    assert_eq!(
        tracker
            .lock()
            .unwrap()
            .current
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["waiting"]
    );
    recon.observe(r#"{"type":"test","event":"ok","name":"waiting"}"#, &tracker);
    recon.observe(r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":4}"#, &tracker);
    assert!(!recon.suite_open());
    recon.tap.as_ref().unwrap().emit(ObsEvent::StreamEnded {
        end: StreamEnd::Eof,
    });
    let mut replay = ExecutionOutcome::default();
    for event in seen.lock().unwrap().iter() {
        replay.observe(event);
    }
    assert_eq!(replay.test_result("waiting"), Some(TestResult::Ok));
    assert_eq!(replay.test_result("extra"), None);
    assert_eq!(replay.summary_counts(), (1, 4));
    assert_eq!(lane_verdict(&replay), LaneVerdict::Fail);
}

#[test]
fn the_same_name_in_a_second_binary_still_counts_as_progress() {
    let (sink, _) = collecting_sink();
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::new(Some(StreamTap::new(&sink, StreamSource::Cargo)));
    for _ in 0..2 {
        recon.observe(
            r#"{"type":"suite","event":"started","test_count":1}"#,
            &tracker,
        );
        let earlier = Instant::now() - TEST_TIMEOUT / 2;
        tracker.lock().expect("tracker").last_progress = earlier;
        recon.observe(r#"{"type":"test","event":"started","name":"a"}"#, &tracker);
        assert!(tracker.lock().expect("tracker").last_progress > earlier);
        assert!(
            tracker
                .lock()
                .expect("tracker")
                .timed_out(TEST_TIMEOUT)
                .is_none()
        );
        recon.observe(r#"{"type":"test","event":"ok","name":"a"}"#, &tracker);
        recon.observe(r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0}"#, &tracker);
    }
}

#[test]
fn native_benchmarks_have_a_distinct_summary_count() {
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::default();
    for line in [
        r#"{"type":"suite","event":"started","test_count":1}"#,
        r#"{"type":"test","event":"started","name":"bench"}"#,
        r#"{"type":"bench","name":"bench","median":1,"deviation":0}"#,
    ] {
        recon.observe(line, &tracker);
    }
    recon.observe(r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0}"#, &tracker);
    assert!(recon.suite_open());
    recon.observe(r#"{"type":"suite","event":"ok","passed":0,"failed":0,"ignored":0,"measured":1,"filtered_out":0}"#, &tracker);
    assert!(!recon.suite_open());
    assert!(tracker.lock().unwrap().current.is_empty());
}

#[test]
fn a_failed_suite_can_close_early_after_a_failed_test() {
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::default();
    for line in [
        r#"{"type":"suite","event":"started","test_count":3}"#,
        r#"{"type":"test","event":"started","name":"red"}"#,
        r#"{"type":"test","event":"failed","name":"red"}"#,
    ] {
        recon.observe(line, &tracker);
    }
    let rendered = recon.observe(r#"{"type":"suite","event":"failed","passed":0,"failed":1,"ignored":0,"measured":0,"filtered_out":0}"#, &tracker);
    assert!(!recon.suite_open());
    assert!(rendered.iter().any(|line| line == "    red"));
}

#[test]
fn effective_test_threads_uses_last_value() {
    let args = vec![
        "--test-threads=1".to_owned(),
        "--test-threads".to_owned(),
        "4".to_owned(),
    ];
    assert_eq!(effective_test_threads(&args).unwrap(), Some(4));
}

#[test]
fn sanitize_test_name_for_path_component() {
    assert_eq!(
        sanitize_path_component("src/lib.rs - foo::bar (line 42)"),
        "src_lib.rs_-_foo_bar_line_42"
    );
}

#[test]
fn progress_cannot_erase_a_deadline_between_samples() {
    let now = Instant::now();
    let old = now - TEST_TIMEOUT;
    let clock = super::deadline::Activity::shared(old, TEST_TIMEOUT);
    let mut tracker = TestTracker::tracking(Arc::clone(&clock));
    tracker.observe_start("first".into());
    tracker.current.insert("first".into(), old);
    tracker.observe_result("first", true);
    tracker.observe_start("second".into());
    tracker.retire();
    assert!(matches!(
        tracker.timed_out(TEST_TIMEOUT),
        Some(Expiry::Watched { test, elapsed }) if test == "first" && elapsed >= TEST_TIMEOUT
    ));
    assert!(tracker.completed[0].1 >= TEST_TIMEOUT);

    for suite in [false, true] {
        let mut next = TestTracker::tracking(Arc::clone(&clock));
        next.observe_suite_start();
        next.last_progress = old;
        if suite {
            next.observe_suite_start();
        } else {
            next.observe_start("late".into());
        }
        assert!(matches!(
            next.timed_out(TEST_TIMEOUT),
            Some(Expiry::NoCompletion { .. })
        ));
    }
}

#[test]
fn buffered_results_check_the_budget_at_peer_exit_only_once() {
    let mut peer = TestTracker::default();
    peer.observe_start("late".into());
    let started = Instant::now() - TEST_TIMEOUT;
    peer.current.insert("late".into(), started);
    peer.retire();
    let exit = peer.retired_at.expect("exit");
    assert!(peer.timed_out(TEST_TIMEOUT).is_none());
    peer.retire();
    peer.observe_result("late", true);
    assert_eq!(peer.completed[0].1, exit.duration_since(started));
    assert!(matches!(
        peer.timed_out(TEST_TIMEOUT),
        Some(Expiry::Watched { test, .. }) if test == "late"
    ));
    let mut held = TestTracker::default();
    held.retire();
    held.observe_start("buffered".into());
    held.observe_result("buffered", true);
    assert_eq!(held.completed[0].1, Duration::ZERO);
    assert!(held.timed_out(TEST_TIMEOUT).is_none());
}

#[test]
fn a_whole_harness_between_idle_samples_refreshes_the_gap() {
    use super::deadline::Activity;
    let now = Instant::now();
    let gap = Duration::from_secs(3);
    let clock = Activity::shared(now - IDLE_TIMEOUT + gap, TEST_TIMEOUT);
    let mut short = TestTracker::tracking(Arc::clone(&clock));
    short.observe_suite_start();
    short.observe_start("quick".into());
    short.observe_result("quick", true);
    let finished = short.last_progress;
    short.retire();
    short.retire();
    assert_eq!(clock.lock().expect("clock").idle(finished + gap), Some(gap));
    assert!(short.timed_out(TEST_TIMEOUT).is_none());

    let late = Activity::shared(now - IDLE_TIMEOUT, TEST_TIMEOUT);
    let mut peer = TestTracker::tracking(Arc::clone(&late));
    peer.observe_suite_start();
    assert!(
        late.lock()
            .expect("clock")
            .idle(now)
            .is_some_and(|d| d >= IDLE_TIMEOUT)
    );
}

#[test]
fn a_delayed_watchdog_uses_the_observed_exit_even_after_reap() {
    let console = ConsoleSession::new();
    let root = test_root("exit_deadline");
    let mut child = Command::new("true").spawn().expect("spawn child");
    let leader = LeaderHandle::of(&child);
    child.wait().expect("reap child");
    let finished = Instant::now();
    for (elapsed, over) in [(Duration::ZERO, false), (TEST_TIMEOUT, true)] {
        let done = Arc::new(Doorbell::default());
        done.ring_at(finished);
        let abort = ParallelAbort {
            first: Arc::new(std::sync::OnceLock::new()),
            index: 3,
        };
        let hung = Arc::new(Mutex::new(None));
        watchdog_loop_with_timing(
            &console,
            root.clone(),
            Arc::clone(&leader),
            Leader::TestBinary,
            Arc::new(Mutex::new(TestTracker::default())),
            done,
            Arc::clone(&hung),
            Ceilings::one_test(TEST_TIMEOUT, "late"),
            Duration::from_secs(3600),
            finished - elapsed,
            None,
            Some(&abort),
        );
        let report = hung.lock().expect("report");
        assert_eq!(report.is_some(), over);
        assert_eq!(abort.first.get().is_some(), over);
        if over {
            let sibling = ParallelAbort {
                first: Arc::clone(&abort.first),
                index: 1,
            };
            assert!(!abort.sibling_expired());
            assert!(sibling.sibling_expired());
            sibling.publish(&TimeoutReason::Idle);
            assert_eq!(abort.first.get(), Some(&(3, TimeoutReason::OneTestWall)));
        }
        if let Some(report) = report.as_ref() {
            assert_eq!(report.reason, TimeoutReason::OneTestWall);
            assert!(!report.killed);
        }
    }
}

#[test]
fn idle_wedge_fires_only_with_nothing_in_flight() {
    let long_ago = Instant::now()
        .checked_sub(IDLE_TIMEOUT + Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut tracker =
        TestTracker::tracking(super::deadline::Activity::shared(long_ago, TEST_TIMEOUT));
    let Expiry::Idle { elapsed } = tracker.timed_out(TEST_TIMEOUT).expect("idle expiry") else {
        panic!("the idle clock should be identified by type");
    };
    assert!(elapsed >= IDLE_TIMEOUT);

    tracker.observe_start("late".into());
    assert!(matches!(
        tracker.timed_out(TEST_TIMEOUT),
        Some(Expiry::Idle { .. })
    ));

    // A timely start switches a fresh stream to per-test aging.
    let mut tracker = TestTracker::default();
    tracker.observe_start("a::fast".to_owned());
    assert!(tracker.timed_out(TEST_TIMEOUT).is_none());
    tracker.observe_result("a::fast", true);
    assert!(
        tracker.timed_out(TEST_TIMEOUT).is_none(),
        "idle window restarts at the result"
    );
}

/// Ringing the doorbell ends a watchdog's sleep at once. The poll here is an
/// hour, so a watchdog that only noticed `done` between sleeps would never be
/// joined; the join returning at all is the proof, the clock is a sanity bound.
#[test]
fn ringing_the_doorbell_wakes_a_sleeping_watchdog() {
    let console = &ConsoleSession::new();
    let root = test_root("watchdog_doorbell");
    let done = Arc::new(Doorbell::default());
    let hung = Arc::new(Mutex::new(None::<HungTest>));
    let mut child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep");
    let leader = LeaderHandle::of(&child);
    let watchdog = {
        let done = Arc::clone(&done);
        let hung = Arc::clone(&hung);
        let console = console.clone();
        thread::spawn(move || {
            watchdog_loop_with_timing(
                &console,
                root,
                leader,
                Leader::Cargo,
                Arc::new(Mutex::new(TestTracker::default())),
                done,
                hung,
                Ceilings {
                    per_test: Duration::from_secs(3600),
                    wall: None,
                    shape: WallShape::SharedHarness,
                },
                Duration::from_secs(3600),
                Instant::now(),
                None,
                None,
            );
        })
    };
    thread::sleep(Duration::from_millis(20));
    let rung = Instant::now();
    done.ring();
    watchdog.join().expect("watchdog thread");
    child.kill().ok();
    child.wait().ok();
    assert!(
        rung.elapsed() < Duration::from_secs(5),
        "the ring woke the sleep"
    );
    assert!(
        hung.lock().unwrap().is_none(),
        "a rung watchdog enforces nothing"
    );
}

/// A pidfd wait returns when the child exits, not when the timeout runs out.
#[cfg(target_os = "linux")]
#[test]
fn a_pidfd_wait_wakes_on_child_exit() {
    let mut child = Command::new("sh")
        .args(["-c", "sleep 0.05"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn shell");
    let fd = harness_shim::open_pidfd(child.id()).expect("pidfd");
    let started = Instant::now();
    assert!(
        harness_shim::pidfd_wait(&fd, Duration::from_secs(30)),
        "the exit makes the pidfd readable"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "woken by the exit"
    );
    child.wait().ok();
}

/// The wall deadline must fire with an entirely empty tracker: no announced
/// start, no announced result, nothing for either event-driven ceiling to
/// age. That is the case the whole struct exists for - a run whose lifecycle
/// events were lost or never emitted must still be bounded, and the bound
/// must come from a clock no input can reach.
#[cfg(target_os = "linux")]
#[test]
fn the_wall_deadline_fires_with_no_events_at_all() {
    let console = &ConsoleSession::new();
    use std::os::unix::process::CommandExt;

    let root = test_root("watchdog_wall_deadline");
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 60 & wait")
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("spawn shell");
    let cargo_pid = child.id();

    // Deliberately pristine: `timed_out` would report the idle wedge only
    // after IDLE_TIMEOUT (five minutes), and per-test aging needs a start
    // that never comes. Neither can explain a kill here.
    let tracker = Arc::new(Mutex::new(TestTracker::default()));
    let done = Arc::new(Doorbell::default());
    let hung = Arc::new(Mutex::new(None::<HungTest>));

    watchdog_loop_with_timing(
        console,
        root.clone(),
        LeaderHandle::of(&child),
        Leader::Cargo,
        Arc::clone(&tracker),
        Arc::clone(&done),
        Arc::clone(&hung),
        Ceilings {
            per_test: Duration::from_secs(3600),
            wall: Some(Duration::from_millis(40)),
            shape: WallShape::SharedHarness,
        },
        Duration::from_millis(5),
        Instant::now(),
        None,
        None,
    );
    child.wait().ok();

    let hung = hung
        .lock()
        .unwrap()
        .clone()
        .expect("wall deadline must produce a verdict");
    assert_eq!(hung.reason, TimeoutReason::Wall { blamed: Vec::new() });
    assert_eq!(
        hung.attribution,
        Attribution::None,
        "the wall names no offender"
    );
    assert_eq!(hung.ceiling, Duration::from_millis(40));
    assert!(
        wait_for_process_group_exit(cargo_pid),
        "the process group must be killed"
    );
}

/// The hole a lost START record opened. With no start, `current` stays empty,
/// so the per-test clock has nothing to age - and the only remaining bound was
/// the five-minute idle ceiling, letting a test run for minutes under a
/// twenty-second contract. Once a suite announces itself, brokkr must see a
/// completion at least every `per_test`.
#[test]
fn a_lost_start_record_does_not_escape_the_per_test_cap() {
    let long_ago = Instant::now()
        .checked_sub(Duration::from_secs(3600))
        .unwrap_or_else(Instant::now);
    let mut tracker = TestTracker::default();
    // A suite announced itself, then nothing: no start, no result. Exactly
    // what a swallowed start marker leaves behind.
    tracker.observe_suite_start();
    tracker.last_progress = long_ago;

    let Expiry::NoCompletion { elapsed } = tracker
        .timed_out(TEST_TIMEOUT)
        .expect("execution under way with no completion must blow the budget")
    else {
        panic!("the no-completion clock should be identified by type");
    };
    assert!(elapsed >= TEST_TIMEOUT);

    // And before any suite announces itself there is no test to bill, so the
    // per-test cap must NOT fire - that window belongs to the idle ceiling.
    let fresh = TestTracker {
        last_progress: long_ago,
        ..TestTracker::default()
    };
    assert!(
        fresh
            .timed_out(TEST_TIMEOUT)
            .is_none_or(|expiry| matches!(expiry, Expiry::Idle { .. })),
        "before execution begins only the idle ceiling applies"
    );
}

/// A summary alone must not disarm the no-progress clock: a live test can
/// print `suite/ok`. Only a process boundary (an isolated harness's exit)
/// retires a tracker.
#[test]
fn suite_summary_alone_cannot_disarm_a_live_process_clock() {
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::default();
    recon.observe(
        r#"{"type":"suite","event":"started","test_count":0}"#,
        &tracker,
    );
    recon.observe(r#"{"type":"suite","event":"ok","passed":0,"failed":0,"ignored":0,"measured":0,"filtered_out":0}"#, &tracker);
    let mut tracker = tracker.lock().unwrap();
    tracker.last_progress = Instant::now() - TEST_TIMEOUT;
    assert!(matches!(
        tracker.timed_out(TEST_TIMEOUT),
        Some(Expiry::NoCompletion { .. })
    ));
}

/// A suite that is slow to reach its first test has broken no budget. Arming
/// the no-progress clock on the suite event alone killed it: suite at t=0,
/// first test starting at t=2 and finishing at t=19 was killed at t=20 for
/// consuming 19 seconds of its 20. An observed START has to count as progress.
#[test]
fn a_slow_suite_startup_is_not_a_blown_budget() {
    let mut tracker = TestTracker::default();
    tracker.observe_suite_start();
    // Pretend the suite announced itself 19 seconds ago and the first test
    // started 2 seconds later - so 17 seconds into a 20 second budget.
    tracker.last_progress = Instant::now()
        .checked_sub(Duration::from_secs(19))
        .unwrap_or_else(Instant::now);
    tracker.observe_start("a::first".to_owned());
    assert!(
        tracker.timed_out(TEST_TIMEOUT).is_none(),
        "a test that started 0s ago has spent none of its budget"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_expired_per_test_cap_kills_even_with_the_wall_far_away() {
    let console = &ConsoleSession::new();
    use std::os::unix::process::CommandExt;

    let root = test_root("watchdog_expired_per_test_cap");
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 60 & wait")
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("spawn shell");
    let cargo_pid = child.id();

    // A test that has apparently been running an hour: the per-test ceiling
    // is long expired, so an implementation that lets attribution terminate
    // kills the group here.
    let long_ago = Instant::now()
        .checked_sub(Duration::from_secs(3600))
        .unwrap_or_else(Instant::now);
    let tracker = Arc::new(Mutex::new(TestTracker {
        current: HashMap::from([("a::apparently_overdue".to_owned(), long_ago)]),
        completed: Vec::new(),
        executing: true,
        last_progress: Instant::now(),
        ..TestTracker::default()
    }));
    let done = Arc::new(Doorbell::default());
    let hung = Arc::new(Mutex::new(None::<HungTest>));

    // The wall is an hour away and must not be what saves or condemns this
    // run: the per-test cap alone has to fire.
    watchdog_loop_with_timing(
        console,
        root.clone(),
        LeaderHandle::of(&child),
        Leader::Cargo,
        Arc::clone(&tracker),
        Arc::clone(&done),
        Arc::clone(&hung),
        Ceilings {
            per_test: Duration::from_millis(10),
            wall: Some(Duration::from_secs(3600)),
            shape: WallShape::SharedHarness,
        },
        Duration::from_millis(5),
        Instant::now(),
        None,
        None,
    );
    child.wait().ok();

    let hung = hung
        .lock()
        .unwrap()
        .clone()
        .expect("the per-test cap must fire");
    assert_eq!(
        hung.reason,
        TimeoutReason::Watched,
        "the cap records the clock that fired"
    );
    assert_eq!(
        hung.attribution,
        Attribution::Suspect {
            name: "a::apparently_overdue".to_owned(),
        },
        "a shared stream name is a suspect, not exact attribution"
    );
    assert_eq!(hung.ceiling, Duration::from_millis(10));
    assert!(
        wait_for_process_group_exit(cargo_pid),
        "exceeding the per-test cap must kill the run"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn watchdog_kills_process_group_and_writes_snapshot() {
    let console = &ConsoleSession::new();
    use std::os::unix::process::CommandExt;

    let root = test_root("watchdog_kill_snapshot");
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 60 & wait")
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("spawn shell");
    let cargo_pid = child.id();
    let child_pids = wait_for_direct_children(cargo_pid);
    assert!(!child_pids.is_empty(), "shell did not spawn sleep child");

    let started = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let tracker = Arc::new(Mutex::new(TestTracker {
        current: HashMap::from([("watchdog::hangs".to_owned(), started)]),
        completed: Vec::new(),
        executing: true,
        last_progress: Instant::now(),
        ..TestTracker::default()
    }));
    let done = Arc::new(Doorbell::default());
    let hung = Arc::new(Mutex::new(None::<HungTest>));

    watchdog_loop_with_timing(
        console,
        root.clone(),
        LeaderHandle::of(&child),
        Leader::Cargo,
        Arc::clone(&tracker),
        Arc::clone(&done),
        Arc::clone(&hung),
        // One process, one test, named by the caller: the only shape whose
        // verdict names a test, since a shared-harness wall expiry cannot
        // know which test to blame. `wall` is also what kills now, so the
        // ceiling has to be there for this test to exercise a kill at all.
        Ceilings::one_test(Duration::from_millis(20), "watchdog::hangs"),
        Duration::from_millis(5),
        Instant::now(),
        None,
        None,
    );
    child.wait().ok();

    let hung = hung.lock().unwrap().clone().expect("hung result");
    assert_eq!(
        hung.attribution,
        Attribution::Exact {
            name: "watchdog::hangs".to_owned(),
        }
    );
    assert!(hung.snapshot_dir.join("evidence.txt").exists());
    assert!(
        hung.evidence
            .iter()
            .any(|line| line.starts_with("stop sent at +") && line.contains(", kill sent at +")),
        "{:?}",
        hung.evidence
    );
    assert_eq!(hung.test_pids, child_pids);
    assert!(
        wait_for_process_group_exit(cargo_pid),
        "process group {cargo_pid} survived watchdog kill"
    );
}

/// Run a one-test watchdog over `sh -c 'sleep 60 & wait'` whose test is
/// named `sh`, the shell's own thread name, and return its report.
#[cfg(target_os = "linux")]
fn hung_shell(console: &ConsoleSession, name: &str, kind: Leader) -> (u32, HungTest) {
    use std::os::unix::process::CommandExt;

    let root = test_root(name);
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 60 & wait")
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("spawn shell");
    let leader = child.id();
    assert!(
        !wait_for_direct_children(leader).is_empty(),
        "shell did not spawn sleep child"
    );
    let hung = Arc::new(Mutex::new(None::<HungTest>));
    watchdog_loop_with_timing(
        console,
        root,
        LeaderHandle::of(&child),
        kind,
        Arc::new(Mutex::new(TestTracker::default())),
        Arc::new(Doorbell::default()),
        Arc::clone(&hung),
        Ceilings::one_test(Duration::from_millis(20), "sh"),
        Duration::from_millis(5),
        Instant::now(),
        None,
        None,
    );
    child.wait().ok();
    let report = hung.lock().unwrap().clone().expect("hung result");
    (leader, report)
}

// A directly executed test binary is the hung harness itself, so its threads
// are candidates, read before the stop: the wait channel is the shell's own
// wait, not the stop. Cargo's shared stream maps to no one process, so it
// names no candidate.
#[cfg(target_os = "linux")]
#[test]
fn a_direct_launch_names_the_leader_threads_and_cargo_names_none() {
    let console = &ConsoleSession::new();
    let (leader, direct) = hung_shell(console, "direct_leader_evidence", Leader::TestBinary);
    let line = direct
        .evidence
        .iter()
        .find(|l| l.starts_with(&format!("candidate thread sh (tid {leader}, pid {leader})")))
        .unwrap_or_else(|| panic!("{:?}", direct.evidence));
    assert!(!line.contains("do_signal_stop"), "{line}");
    assert!(line.contains("after the stop request"), "{line}");

    let (_, cargo) = hung_shell(console, "cargo_leader_evidence", Leader::Cargo);
    assert!(
        !cargo.evidence.iter().any(|l| l.contains("candidate")),
        "{:?}",
        cargo.evidence
    );
}

/// Drive a JSON event stream through the reconstructor, returning the
/// emitted human lines and the set of tests still in-flight in the tracker
/// (i.e. what the watchdog would age).
fn drive_recon(events: &[&str]) -> (Vec<String>, Vec<String>) {
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::default();
    let mut lines = Vec::new();
    for ev in events {
        lines.extend(recon.observe(ev, &tracker));
    }
    let mut in_flight: Vec<String> = tracker.lock().unwrap().current.keys().cloned().collect();
    in_flight.sort();
    (lines, in_flight)
}

/// The concatenation case. libtest writes a record and its newline as one
/// write with no boundary against preceding output, so a test that prints
/// without a trailing newline lands its text on the same line as the next
/// event. Requiring the line to START with `{` silently dropped that event:
/// the test stayed in-flight, its duration ran to the next transition, and
/// the per-test clock aged the wrong thing.
#[test]
fn an_event_glued_after_unterminated_output_is_still_consumed() {
    let (lines, in_flight) = drive_recon(&[
        r#"{"type":"suite","event":"started","test_count":1}"#,
        r#"{"type":"test","event":"started","name":"a::one"}"#,
        // `print!("breadcrumb")` with no newline, then libtest's record.
        r#"breadcrumb{"type":"test","name":"a::one","event":"ok"}"#,
        r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.01}"#,
    ]);
    assert!(
        in_flight.is_empty(),
        "the glued terminal event must clear the tracker"
    );
    assert!(
        lines.iter().any(|l| l == "breadcrumb"),
        "the test's own output must survive verbatim: {lines:?}"
    );
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let parsed = crate::test_runner::parse_test_output(&refs);
    assert_eq!(parsed.passed, 1, "the event must be counted: {lines:?}");
}

/// Test output that itself ends in JSON, immediately before a real record.
/// Only the later boundary parses cleanly to end-of-line, which is why the
/// scan runs right to left.
#[test]
fn json_shaped_test_output_before_a_real_event_is_preserved() {
    let (lines, in_flight) = drive_recon(&[
        r#"{"type":"suite","event":"started","test_count":1}"#,
        r#"{"type":"test","event":"started","name":"a::one"}"#,
        r#"{"cfg":"mine"}{"type":"test","name":"a::one","event":"ok"}"#,
    ]);
    assert!(
        in_flight.is_empty(),
        "the real event must still be consumed"
    );
    assert!(
        lines.iter().any(|l| l == r#"{"cfg":"mine"}"#),
        "the test's JSON-shaped output must survive verbatim: {lines:?}"
    );
}

/// Neither arbitrary JSON nor cargo's own artifact records are libtest
/// events, however JSON-shaped they are.
#[test]
fn non_libtest_json_is_passed_through_not_interpreted() {
    let (lines, in_flight) = drive_recon(&[
        r#"{"type":"suite","event":"started","test_count":1}"#,
        r#"{"type":"test","event":"started","name":"a::one"}"#,
        // cargo's message-format record: `reason`, no `type`.
        r#"{"reason":"compiler-artifact","package_id":"p"}"#,
        // An object with a `type` that is not one of libtest's.
        r#"{"type":"telemetry","event":"ok","name":"a::one"}"#,
    ]);
    assert_eq!(
        in_flight,
        vec!["a::one"],
        "no impostor may clear a test from the tracker"
    );
    assert!(
        lines.iter().any(|l| l.contains("compiler-artifact")),
        "{lines:?}"
    );
    assert!(lines.iter().any(|l| l.contains("telemetry")), "{lines:?}");
}

#[test]
fn recon_passing_suite_round_trips_to_parseable_text() {
    let (lines, in_flight) = drive_recon(&[
        r#"{"type":"suite","event":"started","test_count":2}"#,
        r#"{"type":"test","event":"started","name":"a::one"}"#,
        r#"{"type":"test","event":"started","name":"a::two"}"#,
        r#"{"type":"test","name":"a::one","event":"ok"}"#,
        r#"{"type":"test","name":"a::two","event":"ok"}"#,
        r#"{"type":"suite","event":"ok","passed":2,"failed":0,"ignored":0,"measured":0,"filtered_out":3,"exec_time":0.01}"#,
    ]);
    assert!(in_flight.is_empty(), "all tests should have finished");
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let parsed = crate::test_runner::parse_test_output(&refs);
    assert_eq!(parsed.passed, 2);
    assert_eq!(parsed.failed, 0);
    assert_eq!(parsed.filtered_out, 3);
    assert_eq!(parsed.suites, 1);
}

#[test]
fn recon_failure_renders_failures_block_with_panic() {
    let (lines, _) = drive_recon(&[
        r#"{"type":"suite","event":"started","test_count":1}"#,
        r#"{"type":"test","event":"started","name":"a::boom"}"#,
        r#"{"type":"test","name":"a::boom","event":"failed","stdout":"thread 'a::boom' panicked at src/lib.rs:10:5:\nassertion failed\n"}"#,
        r#"{"type":"suite","event":"failed","passed":0,"failed":1,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.02}"#,
    ]);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let parsed = crate::test_runner::parse_test_output(&refs);
    assert_eq!(parsed.failed, 1);
    assert_eq!(parsed.failures.len(), 1, "panic detail recovered: {refs:?}");
    assert_eq!(parsed.failures[0].name, "a::boom");
    assert!(
        parsed.failures[0]
            .location
            .as_deref()
            .is_some_and(|l| l.contains("src/lib.rs:10:5")),
        "location parsed: {:?}",
        parsed.failures[0].location
    );
}

/// The whole of what a failed record said reaches the sink beside its event,
/// libtest's own verdict included, and `captured` speaks for the output alone.
#[test]
fn a_failed_record_carries_its_whole_text_to_the_sink() {
    let (sink, seen) = collecting_sink();
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::new(Some(StreamTap::new(&sink, StreamSource::Process)));
    recon.observe(
        r#"{"type":"suite","event":"started","test_count":4}"#,
        &tracker,
    );
    for (name, fields, text, captured) in [
        (
            "whole",
            r#","stdout":"thread panicked\nline two\n\nlast line\n""#,
            "thread panicked\nline two\n\nlast line\n",
            true,
        ),
        (
            "both",
            r#","stdout":"boom","message":"wrong panic","reason":"time limit exceeded""#,
            "boom\nnote: wrong panic\nnote: time limit exceeded",
            true,
        ),
        (
            "nocapture",
            r#","message":"wrong panic""#,
            "note: wrong panic",
            false,
        ),
        ("silent", "", "", false),
    ] {
        let start = format!(r#"{{"type":"test","event":"started","name":"{name}"}}"#);
        recon.observe(&start, &tracker);
        let failed = format!(r#"{{"type":"test","event":"failed","name":"{name}"{fields}}}"#);
        recon.observe(&failed, &tracker);
        let seen = seen.lock().unwrap();
        let failure = seen.last().and_then(|o| o.failure.clone()).expect(name);
        assert_eq!((&*failure.text, failure.captured), (text, captured));
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.iter().filter(|o| o.failure.is_some()).count(), 4);
}

/// A message holding another test run's whole output adds no failure to the
/// summary, ends no block, and does not take the test's own location.
#[test]
fn a_quoted_test_run_is_not_read_as_the_summarys_own() {
    let quoted = "thread 'install' panicked at tests/install.rs:81:5:\\ninstaller failed\\n\
        running 1 test\\ntest other ... FAILED\\nfailures:\\n---- other stdout ----\\n\
        thread 'other' panicked at src/x.rs:1:1:\\nmissing\\nfailures:\\n    other\\n\\n\
        test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\\n";
    let failed =
        format!(r#"{{"type":"test","name":"install","event":"failed","stdout":"{quoted}"}}"#);
    let (lines, _) = drive_recon(&[
        r#"{"type":"suite","event":"started","test_count":1}"#,
        r#"{"type":"test","event":"started","name":"install"}"#,
        &failed,
        r#"{"type":"suite","event":"failed","passed":0,"failed":1,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.02}"#,
    ]);
    let report = crate::test_runner::filter_test(&lines.join("\n"), "").text;
    assert_eq!(
        report,
        "cargo test: 1 failure\n  FAILED install tests/install.rs:81:5 installer failed"
    );
}

/// libtest emits `started` for an `#[ignore]`d test, then `ignored`. The
/// test leaves the in-flight set but must not land in `completed`, which
/// the parallel lane sums as its pass count: counting it reported ignored
/// tests as passed and hid an all-ignored binary from the empty-unit note.
#[test]
fn an_ignored_test_is_not_counted_as_completed() {
    let tracker = Mutex::new(TestTracker::default());
    let mut recon = JsonReconstructor::default();
    for ev in [
        r#"{"type":"suite","event":"started","test_count":2}"#,
        r#"{"type":"test","event":"started","name":"a::skipped"}"#,
        r#"{"type":"test","name":"a::skipped","event":"ignored"}"#,
        r#"{"type":"test","event":"started","name":"a::ran"}"#,
        r#"{"type":"test","name":"a::ran","event":"ok"}"#,
    ] {
        recon.observe(ev, &tracker);
    }
    let t = tracker.lock().unwrap();
    assert!(t.current.is_empty(), "an ignored test is not in flight");
    let names: Vec<&str> = t.completed.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, vec!["a::ran"]);
}

#[test]
fn recon_leaves_started_test_in_flight_for_watchdog() {
    // A test that started but never emitted a terminating event is what the
    // per-test watchdog must be able to age and blame.
    let (_, in_flight) = drive_recon(&[
        r#"{"type":"suite","event":"started","test_count":2}"#,
        r#"{"type":"test","event":"started","name":"a::done"}"#,
        r#"{"type":"test","event":"started","name":"a::hangs"}"#,
        r#"{"type":"test","name":"a::done","event":"ok"}"#,
    ]);
    assert_eq!(in_flight, vec!["a::hangs".to_owned()]);
}

#[test]
fn recon_passes_cargo_json_and_stray_output_through() {
    // cargo's own message-format=json line (has `reason`, no `type`) and a
    // non-JSON stray print must survive verbatim - the former for the
    // `--json` path, the latter for `--nocapture` test output.
    let (lines, _) = drive_recon(&[
        r#"{"reason":"compiler-artifact","target":{"name":"brokkr"}}"#,
        "hello from a test under --nocapture",
    ]);
    assert_eq!(
        lines,
        vec![
            r#"{"reason":"compiler-artifact","target":{"name":"brokkr"}}"#.to_owned(),
            "hello from a test under --nocapture".to_owned(),
        ]
    );
}

/// A fresh scratch dir for one test. `name` must be unique within this
/// module - see `crate::test_scratch`.
fn test_root(name: &str) -> PathBuf {
    crate::test_scratch::SCRATCH.dir("test-runner", name)
}

fn wait_for_direct_children(parent: u32) -> Vec<u32> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let pids = direct_child_pids(parent);
        if !pids.is_empty() || Instant::now() >= deadline {
            return pids;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_process_group_exit(pgid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !process_group_exists(pgid) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    !process_group_exists(pgid)
}

fn process_group_exists(pgid: u32) -> bool {
    crate::process::signal_process_group(pgid, 0).unwrap_or(true)
}

/// One stream of closed suites, each `[(name, result)]`, ending cleanly.
fn suites_on(source: &StreamSource, suites: &[&[(&str, TestResult)]]) -> ExecutionOutcome {
    let mut outcome = ExecutionOutcome::default();
    let mut emit = |event: ObsEvent| outcome.observe_event(1, source.clone(), &event);
    for suite in suites {
        emit(ObsEvent::SuiteStarted {
            test_count: suite.len() as u64,
        });
        let mut counts = (0, 0, 0);
        for (name, result) in *suite {
            emit(ObsEvent::Started {
                name: (*name).into(),
            });
            emit(ObsEvent::Finished {
                name: (*name).into(),
                result: *result,
            });
            match result {
                TestResult::Ok => counts.0 += 1,
                TestResult::Ignored => counts.2 += 1,
                _ => counts.1 += 1,
            }
        }
        emit(ObsEvent::SuiteFinished {
            passed: counts.0,
            failed: counts.1,
            ignored: counts.2,
        });
    }
    emit(ObsEvent::StreamEnded {
        end: StreamEnd::Eof,
    });
    emit(ObsEvent::Exited {
        code: Some(0),
        signal: None,
    });
    outcome
}

/// Cargo's shared stream carries one binary's suite after another's, and two
/// integration-test binaries may each hold a test of the same name: legal
/// Rust, and two tests, not one test reported twice.
#[test]
fn cargo_stream_allows_one_name_in_two_binaries() {
    let ok = TestResult::Ok;
    let outcome = suites_on(
        &StreamSource::Cargo,
        &[&[("same", ok), ("a", ok)], &[("same", ok)]],
    );
    assert_eq!(lane_verdict(&outcome), LaneVerdict::Pass);
    assert!(outcome.structural_reasons().is_empty());
    assert_eq!(outcome.counts(), (3, 0, 0));
    assert_eq!(outcome.terminal_count(), 3);
    // Two tests answer to the name: neither alone is its result.
    assert_eq!(outcome.test_result("same"), None);
    assert_eq!(outcome.test_result("a"), Some(ok));
}

/// A directly run binary is one harness: a name in a second suite is that
/// harness running the test again, and a matching terminal count must not
/// let `a` reported twice stand in for `a` and `b`.
#[test]
fn one_binary_reporting_a_name_in_two_suites_fails_and_says_why() {
    let ok = TestResult::Ok;
    let outcome = suites_on(&StreamSource::Process, &[&[("a", ok)], &[("a", ok)]]);
    assert_eq!(lane_verdict(&outcome), LaneVerdict::Fail);
    assert_eq!(outcome.terminal_count(), 2);
    let reasons = outcome.structural_reasons();
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(
        reasons[0].contains("a was reported again in a later suite"),
        "{reasons:?}"
    );
}

/// Cargo killed after every suite reported green fails the lane, and the
/// failure says so rather than leaving a green summary to speak.
#[test]
fn an_unexplained_exit_after_green_suites_names_itself() {
    let mut outcome = suites_on(&StreamSource::Cargo, &[&[("a", TestResult::Ok)]]);
    outcome.observe_event(
        1,
        StreamSource::Cargo,
        &ObsEvent::Exited {
            code: None,
            signal: Some(9),
        },
    );
    assert_eq!(lane_verdict(&outcome), LaneVerdict::Fail);
    assert!(outcome.record_reasons().is_empty());
    let exits = outcome.exit_reasons();
    assert_eq!(exits.len(), 1, "{exits:?}");
    assert!(
        exits[0]
            .text
            .contains("killed by signal 9 though no test failed"),
        "{exits:?}"
    );
}

/// Cargo's stream carries no test when harnesses are isolated, and its own
/// unsuccessful exit after green harnesses is still named - unless a harness
/// that died mid-test explains it, which names its suspect instead.
#[test]
fn exit_reasons_cover_cargo_and_name_a_mid_test_suspect() {
    let mut outcome = ExecutionOutcome::default();
    let harness = StreamSource::Harness {
        executable: "it".into(),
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
    ] {
        outcome.observe_event(2, harness.clone(), &event);
    }
    outcome.observe_event(
        1,
        StreamSource::Cargo,
        &ObsEvent::Exited {
            code: Some(101),
            signal: None,
        },
    );
    let exits = outcome.exit_reasons();
    assert_eq!(exits.len(), 1, "{exits:?}");
    assert!(
        exits[0]
            .text
            .contains("cargo's shared stream): the process exited with code 101"),
        "{exits:?}"
    );

    outcome.observe_event(
        3,
        harness.clone(),
        &ObsEvent::SuiteStarted { test_count: 1 },
    );
    outcome.observe_event(3, harness.clone(), &ObsEvent::Started { name: "b".into() });
    outcome.observe_event(
        3,
        harness,
        &ObsEvent::Exited {
            code: None,
            signal: Some(6),
        },
    );
    let exits = outcome.exit_reasons();
    assert_eq!(exits.len(), 1, "{exits:?}");
    assert!(
        exits[0].text.contains("killed by signal 6 while running b"),
        "{exits:?}"
    );

    // A red test in another harness explains cargo's exit, not this one's.
    for event in [
        ObsEvent::SuiteStarted { test_count: 1 },
        ObsEvent::Started { name: "c".into() },
        ObsEvent::Finished {
            name: "c".into(),
            result: TestResult::Failed,
        },
        ObsEvent::SuiteFinished {
            passed: 0,
            failed: 1,
            ignored: 0,
        },
    ] {
        outcome.observe_event(
            4,
            StreamSource::Harness {
                executable: "other".into(),
            },
            &event,
        );
    }
    let exits = outcome.exit_reasons();
    assert_eq!(exits.len(), 1, "{exits:?}");
    assert!(exits[0].text.contains("while running b"), "{exits:?}");
}

/// Within one suite the old rules hold on every stream, cargo's included.
#[test]
fn a_repeated_result_in_one_suite_fails_cargo_stream_too() {
    let mut outcome = ExecutionOutcome::default();
    for event in [
        ObsEvent::SuiteStarted { test_count: 1 },
        ObsEvent::Started { name: "a".into() },
        ObsEvent::Finished {
            name: "a".into(),
            result: TestResult::Ok,
        },
        ObsEvent::Finished {
            name: "a".into(),
            result: TestResult::Ok,
        },
        ObsEvent::SuiteFinished {
            passed: 2,
            failed: 0,
            ignored: 0,
        },
    ] {
        outcome.observe_event(1, StreamSource::Cargo, &event);
    }
    assert_eq!(lane_verdict(&outcome), LaneVerdict::Fail);
    let reasons = outcome.structural_reasons();
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("a reported a second result")),
        "{reasons:?}"
    );
}

/// A start inside an open suite is malformed, and must not open a fresh
/// namespace in which the open suite's names could be reported again.
#[test]
fn an_overlapping_suite_start_keeps_the_open_namespace() {
    let mut outcome = ExecutionOutcome::default();
    for event in [
        ObsEvent::SuiteStarted { test_count: 1 },
        ObsEvent::Started { name: "a".into() },
        ObsEvent::Finished {
            name: "a".into(),
            result: TestResult::Ok,
        },
        ObsEvent::SuiteStarted { test_count: 1 },
        ObsEvent::Started { name: "a".into() },
    ] {
        outcome.observe_event(1, StreamSource::Cargo, &event);
    }
    let reasons = outcome.structural_reasons();
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("a suite started inside an open suite")),
        "{reasons:?}"
    );
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("a started again after its result")),
        "{reasons:?}"
    );
}

/// A kill can reach a stream before its first record, under a placeholder
/// source; the stream's own records still decide what it is.
#[test]
fn a_streams_records_name_its_source_over_an_earlier_placeholder() {
    let mut outcome = ExecutionOutcome::default();
    outcome.observe_event(
        1,
        StreamSource::Process,
        &ObsEvent::Exited {
            code: Some(0),
            signal: None,
        },
    );
    let ok = TestResult::Ok;
    for suite in [["same"], ["same"]] {
        outcome.observe_event(
            1,
            StreamSource::Cargo,
            &ObsEvent::SuiteStarted { test_count: 1 },
        );
        outcome.observe_event(
            1,
            StreamSource::Cargo,
            &ObsEvent::Started {
                name: suite[0].into(),
            },
        );
        outcome.observe_event(
            1,
            StreamSource::Cargo,
            &ObsEvent::Finished {
                name: suite[0].into(),
                result: ok,
            },
        );
        outcome.observe_event(
            1,
            StreamSource::Cargo,
            &ObsEvent::SuiteFinished {
                passed: 1,
                failed: 0,
                ignored: 0,
            },
        );
    }
    assert!(outcome.structural_reasons().is_empty());
}
