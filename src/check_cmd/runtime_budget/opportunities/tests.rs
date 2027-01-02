//! Completed timelines with known schedules, including barriers and
//! misleadingly similar executable names.
use super::*;
use crate::check_cmd::{
    BinaryUnit, Inventory, LaneIdx, LaneRecord, PairId, PlannedArtifact,
    runtime_budget::{Measurements, TestWall},
    selection::{Resolution, lane_kind},
};
use crate::profile::{LaneBudget, LaneExec, PlannedSweep, SweepDecl};
use serde_json::{Value, json};

fn span(kind: &str, start: u64, end: u64, detail: Value) -> Interval {
    Interval {
        kind: kind.into(),
        start_us: start * SECOND,
        end_us: end * SECOND,
        detail,
    }
}

fn sweep(name: &str, slots: u32) -> PlannedSweep {
    PlannedSweep::literal(SweepDecl {
        label: name.into(),
        entry_name: name.into(),
        lane_exec: LaneExec::Parallel {
            budget: LaneBudget::fixed(slots),
        },
        ..SweepDecl::default()
    })
}

fn fixture(sweeps: &[PlannedSweep]) -> Check {
    let mut check = Check {
        plan: AccountingPlan::default(),
        sample: Sample {
            age_s: 0,
            wall: 20 * SECOND,
            sha: "rev".into(),
            measurements: Measurements::default(),
            tests: vec![],
        },
        spans: vec![],
        cargo_us: 0,
    };
    for (i, s) in sweeps.iter().enumerate() {
        let shape = shape_id(s);
        let mut lane = LaneRecord::empty(
            LaneIdx::new(i),
            s.label.clone(),
            lane_kind(s),
            shape.clone(),
        );
        if let LaneExec::Parallel { budget } = s.lane_exec() {
            let unit = BinaryUnit {
                package_id: "id".into(),
                package: "app".into(),
                kind: "test".into(),
                target: "suite".into(),
            };
            let id = unit.id();
            lane.inventory = Inventory::Prepared {
                executions: vec![PairId {
                    shape,
                    resolution: Resolution::Combined,
                    unit: unit.clone(),
                    test: "slow".into(),
                }],
                ignored_selected: vec![],
                unlisted: vec![],
                artifacts: vec![PlannedArtifact::new(
                    None,
                    unit,
                    "same".into(),
                    "hash".into(),
                )],
                outside_claim: vec![],
            };
            check.sample.tests.push(TestWall {
                lane: s.label.clone(),
                binary: id.clone(),
                resolution: None,
                name: "slow".into(),
                micros: 4 * SECOND,
            });
            let start = i as u64 * 5;
            let key = label(&s.label);
            check
                .spans
                .push(span("group", start, start + 4, json!({"lanes":[key]})));
            check.spans.push(span(
                "program",
                start,
                start + 4,
                json!({
                    "lane": key,
                    "budget": budget.resolve().0,
                    "slots": 1,
                    "program": id,
                    "executable": recording::identity("same"),
                    "resolution": null
                }),
            ));
            check.spans.push(span(
                "support",
                0,
                0,
                json!({"lane":key,"target":"helper","executable":"tool"}),
            ));
        }
        check.plan.lanes.push(lane);
    }
    check
}

#[test]
fn moving_doctests_preserves_their_cost_and_reports_shared_paths() {
    let docs = PlannedSweep::literal(SweepDecl {
        label: "examples".into(),
        lane_exec: LaneExec::DocOnly {
            threads: Default::default(),
        },
        ..SweepDecl::default()
    });
    let sweeps = [sweep("left/a", 2), docs, sweep("right/b", 2)];
    let mut c = fixture(&sweeps);
    c.spans
        .push(span("lane", 4, 10, json!({"label":"examples"})));
    let rows = overlap::opportunities(&[c], &sweeps);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].us, 4 * SECOND);
    for word in [
        "examples",
        "Same test program",
        "Same support program",
        "left/a, right/b",
    ] {
        assert!(rows[0].text.contains(word), "{}", rows[0].text);
    }
}

#[test]
fn barriers_missing_costs_and_unstable_gains_are_not_advice() {
    let sweeps = [sweep("a", 2), sweep("b", 4)];
    assert!(overlap::opportunities(&[fixture(&sweeps)], &sweeps).is_empty());
    let sweeps = [sweep("a", 2), sweep("b", 2)];
    // This profile selects one program. Another can owe doctests on b.
    let mut b = sweeps[1].declaration().clone();
    b.lane_exec = LaneExec::default();
    b.filters.targets.push(crate::profile::TargetSelector::Test(
        crate::profile::TargetName::new("suite"),
    ));
    let mixed = [sweeps[0].clone(), PlannedSweep::literal(b)];
    assert!(overlap::opportunities(&[fixture(&sweeps)], &mixed).is_empty());
    let mut c = fixture(&sweeps);
    for program in &mut c.spans {
        if program.kind == "program" {
            program.detail["executable"] = json!("replaced");
        }
    }
    assert!(overlap::opportunities(&[c], &sweeps).is_empty());
    let mut c = fixture(&sweeps);
    c.sample.tests.pop();
    assert!(overlap::opportunities(&[c], &sweeps).is_empty());
    assert!(estimate(vec![SECOND, SECOND, 0], "").is_none());
}

#[test]
fn equal_names_alone_do_not_prove_sharing() {
    let sweeps = [sweep("a", 2), sweep("b", 2)];
    let mut c = fixture(&sweeps);
    if let Inventory::Prepared { artifacts, .. } = &mut c.plan.lanes[1].inventory {
        let unit = artifacts[0].unit.clone();
        artifacts[0] = PlannedArtifact::new(None, unit, "different".into(), "hash".into());
    }
    for s in &mut c.spans {
        if s.detail["lane"] == "b" {
            s.detail["executable"] = json!(recording::identity("different"));
        }
    }
    let rows = overlap::opportunities(&[c], &sweeps);
    assert!(!rows[0].text.contains("Same "));
}

#[test]
fn last_program_is_alone_only_after_all_peers_finish() {
    let sweeps = [sweep("a", 2), sweep("b", 2)];
    let mut c = fixture(&sweeps);
    c.spans.retain(|s| s.kind == "program");
    c.spans[1].start_us = SECOND;
    c.spans[1].end_us = 5 * SECOND;
    c.spans
        .push(span("group", 0, 5, json!({"lanes":["a","b"]})));
    assert!(tails(std::slice::from_ref(&c)).is_empty());
    assert!(overlap::opportunities(std::slice::from_ref(&c), &sweeps).is_empty());
    c.spans[0].end_us = 2 * SECOND;
    let waits = tails(&[c]);
    assert_eq!(waits[0].us, 3 * SECOND);
    assert!(waits[0].text.contains("slow"));
}

#[test]
fn script_wait_charges_the_join_and_excludes_background() {
    let mut c = fixture(&[]);
    c.spans = vec![
        span("phase", 0, 2, json!({"phase":"clippy"})),
        span("script", 2, 7, json!({"label":"validate"})),
    ];
    let mut script: ScriptCheck =
        toml::from_str("name='validate'\ncommand='true'\nexpect='ok'").expect("valid script");
    let row = background(std::slice::from_ref(&c), std::slice::from_ref(&script))
        .expect("two seconds hidden");
    assert_eq!(row.us, 2 * SECOND);
    script.stage = Stage::Background;
    assert!(background(&[c], &[script]).is_none());
}

#[test]
fn moving_a_script_cannot_shorten_an_existing_background_wait() {
    let mut c = fixture(&[]);
    c.spans = vec![
        span(
            "script",
            0,
            10,
            json!({"label":"suite","stage":"Background"}),
        ),
        span(
            "script",
            0,
            6,
            json!({"label":"other","stage":"Background"}),
        ),
        span(
            "script",
            1,
            3,
            json!({"label":"validate","stage":"PreClippy"}),
        ),
        span("phase", 3, 5, json!({"phase":"clippy"})),
        span(
            "phase",
            5,
            10,
            json!({"phase":"script_check","label":label(crate::check_cmd::concurrency::BACKGROUND_JOIN)}),
        ),
    ];
    let script: ScriptCheck =
        toml::from_str("name='validate'\ncommand='true'\nexpect='ok'").expect("valid script");
    assert!(background(std::slice::from_ref(&c), std::slice::from_ref(&script)).is_none());
    let suite = ScriptCheck {
        name: "suite".into(),
        ..script
    };
    let wait = background_wait(&[c], &[suite]).expect("last job");
    assert_eq!(wait.us, 4 * SECOND);
    assert!(wait.text.contains("suite"));
}
