#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use super::super::accounting::{
    Accounted, DoctestObserved, ExecutionId, LaneRecord, PairId, PlannedArtifact, UnavailableReason,
};
use super::super::lanes::LaneKind;
use super::super::selection::SelectionPhase;
use super::super::{FeatureOracle, test_binary_for_tests};
use super::*;
use crate::profile::{
    Filter, FilterKind, FilterOrigin, LaneExec, LaneFilters, SweepDecl, TargetName, TargetSelector,
};

const TEST: &str = "serial::important";

fn required(binary: &str) -> RequiredTest {
    RequiredTest {
        binary: RequiredBinary::try_from(binary.to_owned()).unwrap(),
        test: TEST.into(),
    }
}

/// A sweep of entry `e` requiring `core::suite`'s test.
fn decl(label: &str) -> SweepDecl {
    SweepDecl {
        label: label.into(),
        entry_name: "e".into(),
        required_tests: vec![required("core::suite")],
        ..SweepDecl::default()
    }
}

fn filter(kind: FilterKind, pattern: &str) -> Filter {
    Filter {
        kind,
        pattern: pattern.into(),
        package: None,
        origin: FilterOrigin::Entry("e".into()),
    }
}

fn filtered(label: &str, filters: Vec<Filter>) -> SweepDecl {
    SweepDecl {
        filters: LaneFilters {
            filters,
            ..LaneFilters::default()
        },
        ..decl(label)
    }
}

/// Members `core` and `other`. Neither has a target: what a package holds
/// must not reach the question of what is owed.
fn metadata() -> std::sync::Arc<CargoMetadata> {
    let package = |name: &str| {
        serde_json::json!({
            "name": name, "version": "0.1.0", "id": format!("path+file:///w/{name}#0.1.0"),
            "manifest_path": format!("/w/{name}/Cargo.toml"), "targets": [],
        })
    };
    let meta = serde_json::json!({
        "packages": [package("core"), package("other")],
        "workspace_members": ["path+file:///w/core#0.1.0", "path+file:///w/other#0.1.0"],
    });
    std::sync::Arc::new(serde_json::from_value(meta).unwrap())
}

fn owed(sweeps: &[PlannedSweep], cli: &[&str], forwarded: &[&str]) -> Owed {
    let strings = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    let selection = PhaseSelection::for_check(
        &ConsoleSession::new(),
        SelectionPhase::Test,
        sweeps,
        &strings(cli),
        &FeatureOracle::unavailable(),
    )
    .unwrap();
    let forwarded = ForwardedArgs::parse(&strings(forwarded));
    obligations(sweeps, &selection, &forwarded, |_| Ok(metadata())).unwrap()
}

fn planned(decls: Vec<SweepDecl>) -> Vec<PlannedSweep> {
    decls.into_iter().map(PlannedSweep::from).collect()
}

fn unit(kind: &str, target: &str) -> BinaryUnit {
    BinaryUnit::of(&test_binary_for_tests("core", kind, target))
}

/// What one lane's inventory holds: the binaries it runs, and the tests it
/// executes and leaves ignored in them.
fn inventory(
    sweep: &PlannedSweep,
    units: &[BinaryUnit],
    executions: &[(&BinaryUnit, &str)],
    ignored: &[(&BinaryUnit, &str)],
) -> Inventory {
    let pairs = |tests: &[(&BinaryUnit, &str)]| {
        tests
            .iter()
            .map(|(unit, test)| PairId {
                shape: shape_id(sweep),
                resolution: Resolution::Combined,
                unit: (*unit).clone(),
                test: (*test).into(),
            })
            .collect()
    };
    Inventory::Prepared {
        executions: pairs(executions),
        ignored_selected: pairs(ignored),
        outside_claim: Vec::new(),
        artifacts: units
            .iter()
            .map(|unit| {
                PlannedArtifact::new(None, unit.clone(), format!("/t/{}", unit.id()), "h".into())
            })
            .collect(),
        unlisted: Vec::new(),
    }
}

fn plan(sweeps: &[PlannedSweep], inventories: Vec<Inventory>) -> AccountingPlan {
    AccountingPlan {
        lanes: sweeps
            .iter()
            .zip(inventories)
            .enumerate()
            .map(|(i, (sweep, inventory))| LaneRecord {
                inventory,
                ..LaneRecord::empty(
                    LaneIdx::new(i),
                    sweep.label.clone(),
                    LaneKind::Serial,
                    shape_id(sweep),
                )
            })
            .collect(),
        ..AccountingPlan::default()
    }
}

/// A whole journal in which every planned execution ended as `outcome`.
fn ended(plan: &AccountingPlan, outcome: Outcome) -> Reconciliation {
    let accounted = plan.lanes.iter().flat_map(|lane| {
        lane.inventory.executions().iter().map(|pair| Accounted {
            id: ExecutionId {
                lane: lane.lane,
                attempt: 1,
                pair: pair.clone(),
            },
            outcome,
            detail: None,
        })
    });
    Reconciliation {
        accounted: accounted.collect(),
        anomalies: Vec::new(),
        doctests: DoctestObserved::default(),
        plan_complete: true,
        journal_closed: true,
        journal_errors: Vec::new(),
        first_termination: None,
        lane_verdicts: BTreeMap::new(),
        superseded: BTreeMap::new(),
        truncated_streams: Vec::new(),
    }
}

/// The findings of a run with no `-p` and no forwarded arguments.
fn judged(
    sweeps: &[PlannedSweep],
    plan: &AccountingPlan,
    recon: &Reconciliation,
    green: bool,
) -> Vec<String> {
    let owed = owed(sweeps, &[], &[]);
    unmet(&owed.obligations, sweeps, plan, recon, green)
}

/// The configured spelling and the one reports print are one contract: each
/// names exactly its own binary, whatever the library is called.
#[test]
fn a_configured_binary_is_the_one_reports_name_that_way() {
    let units = [
        unit("lib", "renamed"),
        unit("test", "suite"),
        unit("bin", "suite"),
        unit("example", "suite"),
        unit("bench", "suite"),
    ];
    for named in &units {
        let wanted = RequiredBinary::try_from(named.id()).unwrap();
        assert_eq!(wanted.to_string(), named.id());
        for unit in &units {
            assert_eq!(is_binary(&wanted, unit), unit == named, "{}", unit.id());
        }
    }
}

/// The test is gone, and one whose path holds the same text, there or in
/// another binary, keeps the filter live.
#[test]
fn only_the_exact_test_in_the_exact_binary_meets_it() {
    let sweeps = planned(vec![filtered("e", vec![filter(FilterKind::Only, TEST)])]);
    let (suite, lib) = (unit("test", "suite"), unit("lib", "core"));
    let units = [suite.clone(), lib.clone()];
    let run = |executions: &[(&BinaryUnit, &str)]| {
        let plan = plan(
            &sweeps,
            vec![inventory(&sweeps[0], &units, executions, &[])],
        );
        judged(&sweeps, &plan, &ended(&plan, Outcome::Passed), true)
    };
    assert!(run(&[(&suite, TEST)]).is_empty());
    let missed = run(&[(&suite, "serial::important_too"), (&lib, TEST)]);
    assert_eq!(missed.len(), 1, "{missed:?}");
    assert!(
        missed[0].contains("no such test in that binary"),
        "{missed:?}"
    );
}

#[test]
fn an_absence_says_what_the_plan_can_tell() {
    let suite = unit("test", "suite");
    let reason = |sweep: SweepDecl, units: &[BinaryUnit], ignored: &[(&BinaryUnit, &str)]| {
        let sweeps = planned(vec![sweep]);
        let plan = plan(&sweeps, vec![inventory(&sweeps[0], units, &[], ignored)]);
        // The selection is known, so a red run reports it too.
        let recon = ended(&plan, Outcome::Passed);
        let lines = judged(&sweeps, &plan, &recon, false);
        assert_eq!(lines, judged(&sweeps, &plan, &recon, true));
        lines.join("\n")
    };
    let units = std::slice::from_ref(&suite);
    assert!(reason(decl("e"), &[], &[]).contains("runs no such binary"));
    assert!(reason(decl("e"), units, &[(&suite, TEST)]).contains("#[ignore]"));
    let skip = filtered("e", vec![filter(FilterKind::Skip, "serial::")]);
    assert!(reason(skip, units, &[]).contains("skip \"serial::\" in [[check]] 'e'"));
    let only = filtered("e", vec![filter(FilterKind::Only, "other")]);
    assert!(reason(only, units, &[]).contains("`only`"));
    let elsewhere = SweepDecl {
        packages: vec!["other".into()],
        ..decl("e")
    };
    assert!(reason(elsewhere, units, &[]).contains("packages don't include core"));
}

/// Lanes that split one entry answer together. A second build of the entry
/// answers for itself, and so does each package resolution.
#[test]
fn lanes_of_one_build_union_and_two_builds_do_not() {
    let suite = unit("test", "suite");
    let units = std::slice::from_ref(&suite);
    let found = |sweeps: &[PlannedSweep]| {
        let plan = plan(
            sweeps,
            vec![
                inventory(&sweeps[0], units, &[], &[]),
                inventory(&sweeps[1], units, &[(&suite, TEST)], &[]),
            ],
        );
        judged(sweeps, &plan, &ended(&plan, Outcome::Passed), true).len()
    };
    let split = vec![
        filtered("fast/e", vec![filter(FilterKind::Skip, "serial::")]),
        filtered("serial/e", vec![filter(FilterKind::Only, "serial::")]),
    ];
    assert_eq!(found(&planned(split.clone())), 0);
    let mut other_env = split;
    other_env[1].env.insert("MODE".into(), "1".into());
    assert_eq!(found(&planned(other_env)), 1);

    let per_package = planned(vec![SweepDecl {
        packages: vec!["core".into(), "*".into(), "other".into()],
        feature_unification: crate::config::FeatureUnification::Package,
        ..decl("e")
    }]);
    let owed = owed(&per_package, &[], &[]).obligations;
    let resolutions: Vec<_> = owed.iter().map(|o| o.resolution.as_option()).collect();
    assert_eq!(resolutions, [Some("core"), Some("*")]);
}

/// A green phase has to show the test passed. A sibling lane that can't say
/// takes nothing from one that can.
#[test]
fn a_green_run_without_evidence_fails_and_a_red_one_waits() {
    let suite = unit("test", "suite");
    let units = std::slice::from_ref(&suite);
    let sweeps = planned(vec![decl("a"), decl("b")]);
    let runs = || inventory(&sweeps[0], units, &[(&suite, TEST)], &[]);
    let blind = || Inventory::Unavailable(UnavailableReason::CargoThreaded);

    let proven = plan(&sweeps, vec![runs(), blind()]);
    let passed = ended(&proven, Outcome::Passed);
    assert!(judged(&sweeps, &proven, &passed, true).is_empty());

    let nothing = plan(&sweeps, vec![blind(), blind()]);
    let recon = ended(&nothing, Outcome::Passed);
    assert!(judged(&sweeps, &nothing, &recon, true)[0].contains("can't be shown"));
    assert!(judged(&sweeps, &nothing, &recon, false).is_empty());

    let unobserved = ended(&proven, Outcome::Unobserved);
    assert!(judged(&sweeps, &proven, &unobserved, true)[0].contains("unobserved"));
    assert!(judged(&sweeps, &proven, &unobserved, false).is_empty());

    let mut torn = passed.clone();
    torn.journal_errors.push("cut short".into());
    assert!(judged(&sweeps, &proven, &torn, true)[0].contains("no complete record"));

    // A lane that ran another build than the planned one: what the plan left
    // out of it is not a finding, and what it held is no proof.
    let mut rebuilt = passed;
    rebuilt.accounted.clear();
    rebuilt.superseded.insert(0, "rebuilt".into());
    assert!(judged(&sweeps, &proven, &rebuilt, true)[0].contains("rebuilt"));
    assert!(judged(&sweeps, &proven, &rebuilt, false).is_empty());
}

/// `-p` excuses a requirement of a package it leaves out, never one it admits:
/// the members here have no target at all, which is how a deleted one looks.
#[test]
fn a_package_narrowing_excuses_only_the_packages_it_leaves_out() {
    let sweeps = planned(vec![decl("e")]);
    assert_eq!(owed(&sweeps, &["core", "other"], &[]).obligations.len(), 1);
    let left_out = owed(&sweeps, &["other"], &[]);
    assert!(left_out.obligations.is_empty());
    assert_eq!(left_out.exempt.len(), 1);
    // Cargo reads `-p other --workspace` as the workspace.
    for wide in ["--workspace", "--all"] {
        let widened = owed(&sweeps, &["other"], &[wide]).obligations;
        assert_eq!(widened.len(), 1, "{wide}");
        assert_eq!(widened[0].lanes, [LaneIdx::new(0)], "{wide}");
    }
    // Never the entry's to run, so `-p` is not what leaves it out.
    let foreign = planned(vec![SweepDecl {
        required_tests: vec![required("gone::suite")],
        ..decl("e")
    }]);
    assert_eq!(owed(&foreign, &["other"], &[]).obligations.len(), 1);
}

#[test]
fn forwarded_arguments_excuse_only_what_they_exclude() {
    let plain = planned(vec![decl("e")]);
    let is_owed = |sweeps: &[PlannedSweep], args: &[&str]| {
        let owed = owed(sweeps, &[], args);
        assert_eq!(
            owed.obligations.len() + owed.exempt.len(),
            1,
            "{args:?}: {owed:?}"
        );
        owed.obligations.len() == 1
    };
    for args in [
        &["--offline"][..],
        &["-j", "4"],
        &["--", "--nocapture"],
        &["--test", "su*"],
        &["important"],
        &["--", "--exact", TEST],
    ] {
        assert!(is_owed(&plain, args), "{args:?}");
    }
    for args in [
        &["--lib"][..],
        &["elsewhere"],
        &["--", "--skip", TEST],
        &["--", "--exact", "important"],
        &["--", "--ignored"],
        &["--release"],
        &["--doc"],
    ] {
        assert!(!is_owed(&plain, args), "{args:?}");
    }
    // Selectors union, so `--lib` takes nothing from a lane that names the
    // target itself.
    let selecting = |targets, exclude| {
        planned(vec![SweepDecl {
            lane_exec: LaneExec::Isolated,
            filters: LaneFilters {
                targets,
                exclude,
                ..LaneFilters::default()
            },
            ..decl("e")
        }])
    };
    let suite = || TargetName::new("suite");
    let names_it = selecting(vec![TargetSelector::Test(suite())], Vec::new());
    assert!(is_owed(&names_it, &["--lib"]));
    // A lane that could never run it is not excused by arguments that change
    // nothing for it.
    let excludes_it = selecting(Vec::new(), vec![suite()]);
    assert!(is_owed(&excludes_it, &["--lib"]));
}

/// The arguments are judged over the lanes of the build together.
#[test]
fn a_lane_that_never_ran_the_test_does_not_keep_it_owed() {
    let sweeps = planned(vec![
        filtered("fast/e", vec![filter(FilterKind::Skip, "serial::")]),
        filtered("serial/e", vec![filter(FilterKind::Only, "serial::")]),
    ]);
    let skipped = owed(&sweeps, &[], &["--", "--skip", TEST]);
    assert!(skipped.obligations.is_empty(), "{skipped:?}");
    let unrelated = owed(&sweeps, &[], &["--", "--skip", "unrelated"]);
    assert_eq!(unrelated.obligations.len(), 1);
}
