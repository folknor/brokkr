//! Exercise admission with real direct children, lane-local environments
//! and snapshots. A handshake proves overlap without comparing durations.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::fixtures::{prepared_from, revise, selected, sweep};
use super::{PreparedLane, take_snapshot};
use crate::check_cmd::artifacts::BuildRuntimeIndex;
use crate::check_cmd::direct_runtime::DirectRuntime;
use crate::check_cmd::parallel::Verdict;
use crate::check_cmd::test_phase::{TestPhaseArgs, overlap};
use crate::check_cmd::{LaneIdx, Lanes};
use crate::output::ConsoleSession;
use crate::profile::{LaneBudget, LaneExec, PlannedSweep};

fn opted(label: &str, slots: u32) -> PlannedSweep {
    revise(sweep(label), |s| {
        s.overlap = true;
        s.entry_name = label.to_owned();
        s.lane_exec = LaneExec::Parallel {
            budget: LaneBudget::fixed(slots),
        };
    })
}

fn lane(dir: &Path, label: &str, body: &str) -> PreparedLane {
    let script = format!(
        r#"#!/bin/sh
set -eu
touch "$ENTRY"
{body}
echo '{{"type":"suite","event":"started","test_count":1}}'
echo '{{"type":"test","event":"started","name":"t"}}'
echo '{{"type":"test","event":"ok","name":"t"}}'
echo '{{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0,"exec_time":0.0}}'
"#
    );
    let mut p = prepared_from(
        dir,
        &[(&format!("{label}-bin"), script.as_bytes())],
        &[None],
    );
    let binary = &mut p.resolutions[0].binaries[0].binary;
    binary.manifest_dir = dir.to_owned();
    fs::set_permissions(&binary.executable, fs::Permissions::from_mode(0o755)).unwrap();
    p.snapshot = Some(take_snapshot(&ConsoleSession::new(), [binary.executable.clone()]).unwrap());
    p.env.env.push(("ENTRY".into(), label.into()));
    p.runtimes.insert(
        None,
        DirectRuntime::for_tests(dir, BuildRuntimeIndex::default()),
    );
    p.verify = true;
    p
}

fn run(
    dir: &Path,
    sweeps: &[PlannedSweep],
    prepared: &Lanes<Option<PreparedLane>>,
    first_refusal: Option<usize>,
) -> Vec<(usize, Verdict)> {
    let console = ConsoleSession::new();
    console.open_run_log(fs::File::create(dir.join("run.log")).unwrap());
    let args = TestPhaseArgs {
        project: None,
        project_root: dir,
        state_root: dir,
        sweeps,
        selection: &selected(&console, sweeps, &[]),
        doctests: false,
        commands: false,
        extra_args: &[],
        lints: &Default::default(),
        certifying: true,
    };
    let batch = overlap(&console, &args, Some(prepared), 0);
    assert_eq!(batch.fail_fast, first_refusal);
    batch
        .ready
        .into_iter()
        .map(|done| {
            let i = done.tap.lane();
            let verdict = done.report(&console, dir, dir, &sweeps[i], None).unwrap();
            (i, verdict)
        })
        .collect()
}

#[test]
fn adjacent_entries_meet_but_a_different_budget_waits() {
    let _lock = crate::test_scratch::process_global_lock();
    let dir = crate::test_scratch::SCRATCH.dir("overlap", "meet");
    let sweeps = [opted("one", 2), opted("two", 2), opted("three", 3)];
    let prepared = Lanes::from_sweeps(&sweeps, |_, s| {
        Some(lane(
            &dir,
            &s.label,
            "i=0; until test -f one && test -f two; do i=$((i+1)); test $i -lt 300; sleep 0.01; done",
        ))
    });
    assert_eq!(
        run(&dir, &sweeps, &prepared, None),
        [(0, Verdict::Passed), (1, Verdict::Passed)]
    );
    let log = fs::read_to_string(dir.join("run.log")).unwrap();
    assert_eq!(
        log.matches("overlap group: one, two (shared budget 2)")
            .count(),
        1
    );
    assert!(!dir.join("three").exists());
}

#[test]
fn drift_and_benches_end_the_group_before_any_launch() {
    let _lock = crate::test_scratch::process_global_lock();
    let dir = crate::test_scratch::SCRATCH.dir("overlap", "drift");
    let sweeps = [opted("one", 2), opted("two", 2)];
    let mut prepared = Lanes::from_sweeps(&sweeps, |_, s| Some(lane(&dir, &s.label, "")));
    let second = |p: &mut Lanes<Option<PreparedLane>>, add: bool| {
        let b = &mut p
            .get_mut(LaneIdx::new(1))
            .unwrap()
            .as_mut()
            .unwrap()
            .resolutions[0]
            .binaries[0];
        if add {
            b.benchmarks.push("bench".into());
        } else {
            b.benchmarks.clear();
        }
    };
    second(&mut prepared, true);
    assert_eq!(run(&dir, &sweeps, &prepared, None), [(0, Verdict::Passed)]);
    second(&mut prepared, false);
    fs::write(dir.join("two-bin"), "#!/bin/sh\ntouch two\n").unwrap();
    assert_eq!(run(&dir, &sweeps, &prepared, None), [(0, Verdict::Passed)]);
    assert!(!dir.join("two").exists());
}

#[test]
fn a_failure_preserves_an_admitted_peer_but_stops_its_queue() {
    assert_eq!(
        mixed("red", "sleep 0.4"),
        [(0, Verdict::Failed), (1, Verdict::Cancelled)]
    );
}

#[test]
fn a_crash_is_still_a_failure_with_a_refused_peer() {
    assert_eq!(
        mixed("crash", "sleep 0.4; kill -KILL $$"),
        [(0, Verdict::Failed), (1, Verdict::Failed)]
    );
}

fn mixed(name: &'static str, body: &str) -> Vec<(usize, Verdict)> {
    let _lock = crate::test_scratch::process_global_lock();
    let dir = crate::test_scratch::SCRATCH.dir("overlap", name);
    let sweeps = [opted("one", 2), opted("two", 2), opted("withheld", 2)];
    let prepared = Lanes::from_sweeps(&sweeps, |i, s| {
        let mut p = match i.get() {
            0 => lane(
                &dir,
                "one",
                "i=0; until test -f two; do i=$((i+1)); test $i -lt 300; sleep 0.01; done; exit 1",
            ),
            _ => lane(&dir, &s.label, body),
        };
        if i.get() == 1 {
            let mut other = lane(&dir, "waiting", "touch waiting");
            let b = other.resolutions[0].binaries.remove(0);
            p.resolutions[0].binaries.push(b);
        }
        Some(p)
    });
    let results = run(&dir, &sweeps, &prepared, Some(1));
    assert!(!dir.join("waiting").exists());
    assert!(!dir.join("withheld").exists());
    results
}

#[test]
fn an_exclusive_lane_or_missing_consent_blocks_the_whole_suffix() {
    let _lock = crate::test_scratch::process_global_lock();
    let dir = crate::test_scratch::SCRATCH.dir("overlap", "barriers");
    let first = opted("one", 2);
    let second = opted("two", 2);
    let last = opted("three", 2);
    let prepared = Lanes::from_sweeps(&[&first, &second, &last], |_, s| {
        Some(lane(&dir, &s.label, ""))
    });
    for barrier in [
        revise(second.clone(), |s| s.overlap = false),
        revise(second.clone(), |s| s.lane_exec = LaneExec::default()),
        revise(second.clone(), |s| s.lane_exec = LaneExec::Isolated),
        revise(second.clone(), |s| {
            s.lane_exec = LaneExec::doc_only();
            s.build_packages.push("helper".into());
        }),
        revise(second, |s| {
            s.lane_exec = LaneExec::Nextest {
                threads: None,
                fail_fast: false,
            }
        }),
    ] {
        let sweeps = [first.clone(), barrier, last.clone()];
        assert_eq!(run(&dir, &sweeps, &prepared, None), [(0, Verdict::Passed)]);
    }
    assert!(!dir.join("two").exists());
    assert!(!dir.join("three").exists());
}

#[test]
fn doctests_wait_for_both_sides_of_the_group() {
    let _lock = crate::test_scratch::process_global_lock();
    let dir = crate::test_scratch::SCRATCH.dir("overlap", "docs");
    let docs = revise(sweep("docs"), |s| s.lane_exec = LaneExec::doc_only());
    let sweeps = [opted("one", 2), docs, opted("two", 2)];
    let prepared = Lanes::from_sweeps(&sweeps, |_, s| Some(lane(&dir, &s.label, "")));
    assert_eq!(
        run(&dir, &sweeps, &prepared, None),
        [(0, Verdict::Passed), (2, Verdict::Passed)]
    );
    assert!(!dir.join("docs").exists());
}
