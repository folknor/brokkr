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
) -> Vec<(usize, bool, bool)> {
    let console = ConsoleSession::new();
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
    overlap(&console, &args, Some(prepared), 0)
        .into_iter()
        .map(|done| {
            let i = done.tap.lane();
            let cancelled = done.cancelled;
            let passed = done.report(&console, dir, dir, &sweeps[i], None).unwrap();
            (i, passed, cancelled)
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
        run(&dir, &sweeps, &prepared),
        [(0, true, false), (1, true, false)]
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
    assert_eq!(run(&dir, &sweeps, &prepared), [(0, true, false)]);
    second(&mut prepared, false);
    fs::write(dir.join("two-bin"), "#!/bin/sh\ntouch two\n").unwrap();
    assert_eq!(run(&dir, &sweeps, &prepared), [(0, true, false)]);
    assert!(!dir.join("two").exists());
}

#[test]
fn a_failure_preserves_an_admitted_peer_but_stops_its_queue() {
    let _lock = crate::test_scratch::process_global_lock();
    let dir = crate::test_scratch::SCRATCH.dir("overlap", "red");
    let sweeps = [opted("one", 2), opted("two", 2), opted("three", 2)];
    let prepared = Lanes::from_sweeps(&sweeps, |i, s| {
        let mut p = match i.get() {
            0 => lane(
                &dir,
                "one",
                "i=0; until test -f two; do i=$((i+1)); test $i -lt 300; sleep 0.01; done; exit 1",
            ),
            _ => lane(&dir, &s.label, "sleep 0.4"),
        };
        if i.get() == 1 {
            let mut other = lane(&dir, "waiting", "");
            let b = other.resolutions[0].binaries.remove(0);
            p.resolutions[0].binaries.push(b);
        }
        Some(p)
    });
    let results = run(&dir, &sweeps, &prepared);
    assert_eq!(results, [(0, false, false), (1, false, true)]);
    assert!(!dir.join("waiting").exists());
    assert!(!dir.join("three").exists());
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
            s.lane_exec = LaneExec::DocOnly {
                threads: crate::profile::Threads::Watchdogged,
            }
        }),
        revise(second, |s| {
            s.lane_exec = LaneExec::Nextest {
                threads: None,
                fail_fast: false,
            }
        }),
    ] {
        let sweeps = [first.clone(), barrier, last.clone()];
        assert_eq!(run(&dir, &sweeps, &prepared), [(0, true, false)]);
    }
    assert!(!dir.join("two").exists());
    assert!(!dir.join("three").exists());
}
