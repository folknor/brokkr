//! Small selected plans, with sparse indices and deliberately reused outputs.

use super::*;
use brokkr_build_plan::Plan;
use std::rc::Rc;

pub(super) fn unit(index: u64, package: &str, kind: TargetKind, deps: Vec<Dep>) -> Unit {
    Unit {
        index,
        package_id: format!("path+file:///w/{package}#1.0.0"),
        package: package.into(),
        target: package.into(),
        kind,
        mode: Mode::Build,
        platform: "host".into(),
        std: false,
        profile: "dev".into(),
        features: vec![],
        hash: format!("{index}"),
        dir: format!("/store/{index}").into(),
        shared_dir: false,
        doc_variant: None,
        incremental: None,
        outputs: vec![],
        deps,
    }
}

pub(super) fn edge(unit: u64, kinds: &[DepKind]) -> Dep {
    Dep {
        unit,
        name: format!("alias_{unit}"),
        kinds: kinds.to_vec(),
    }
}

pub(super) fn build(units: Vec<Unit>) -> Build {
    Build {
        sweep: "all".into(),
        operation: "test".into(),
        named_tests: vec![],
        plan: Rc::new(Plan {
            cargo: String::new(),
            rustc: String::new(),
            domain_roots: 1,
            domain_units: 100,
            widened: false,
            unmatched: vec![],
            roots: vec![units[0].index],
            units,
        }),
    }
}

fn trace<'a>(plans: &'a [Build], seed: impl Fn(&Unit) -> bool) -> Result<Report<'a>, DevError> {
    let mut report = Report::default();
    for plan in plans {
        Graph::new(plan)?.trace(&mut report, &Members::new(), &seed)?;
    }
    Ok(report)
}

#[test]
fn bin_is_only_needed_to_run_the_test() -> Result<(), DevError> {
    let plans = [build(vec![
        unit(12, "a", TargetKind::Test, vec![edge(8, &[]), edge(3, &[])]),
        unit(8, "a", TargetKind::Bin, vec![edge(3, &[])]),
        unit(3, "a", TargetKind::Lib, vec![]),
    ])];
    assert_eq!(
        trace(&plans, |u| u.kind == TargetKind::Bin)?.outputs.len(),
        1
    );
    assert_eq!(
        trace(&plans, |u| u.kind == TargetKind::Lib)?.outputs.len(),
        3
    );
    Ok(())
}

#[test]
fn joint_cut_and_mixed_edge_have_different_answers() -> Result<(), DevError> {
    use DepKind::{Dev, Normal};
    let plans = [build(vec![
        unit(
            7,
            "a",
            TargetKind::Test,
            vec![edge(3, &[Dev]), edge(4, &[Dev])],
        ),
        unit(
            8,
            "b",
            TargetKind::Test,
            vec![edge(3, &[Normal, Dev]), edge(4, &[Dev])],
        ),
        unit(4, "helper", TargetKind::Lib, vec![edge(3, &[Normal])]),
        unit(3, "db", TargetKind::Lib, vec![edge(2, &[Normal])]),
        unit(2, "a", TargetKind::Lib, vec![]),
    ])];
    let report = trace(&plans, |u| u.package == "db")?;
    assert_eq!(report.outputs.len(), 4);
    let reports = [report];
    let rank = render::reports(&reports, "edit", &FanoutCmd::default());
    assert!(
        rank.lines().any(|line| line
            .split_whitespace()
            .take(5)
            .eq(["1", "unknown", "1", "1", "4"])),
        "{rank}"
    );
    let summary = render::reports(
        &reports,
        "edit",
        &FanoutCmd {
            package: Some("db".into()),
            ..Default::default()
        },
    );
    assert!(
        summary.contains("joint cut") && summary.contains("survives dev cut"),
        "{summary}"
    );
    assert!(!summary.contains(" -> ") && !summary.contains("resolution"));
    let text = render::reports(
        &reports,
        "edit",
        &FanoutCmd {
            details: true,
            ..Default::default()
        },
    );
    for expected in [
        "joint cut",
        "normal+dev alias_3",
        "survives dev cut",
        "helper -> db",
        "normal path back",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    Ok(())
}

#[test]
fn paths_are_local_before_the_union() -> Result<(), DevError> {
    let a = unit(3, "a", TargetKind::Lib, vec![]);
    let consumer = unit(8, "b", TargetKind::Test, vec![edge(3, &[DepKind::Dev])]);
    let mut distinct = consumer.clone();
    distinct.dir = "/other/8".into();
    let mut other = a.clone();
    other.package_id.push_str("-other");
    let plans = [
        build(vec![consumer.clone(), a.clone()]),
        build(vec![consumer, a.clone()]),
        build(vec![distinct.clone(), other]),
    ];
    let seed = |u: &Unit| u.package_id == a.package_id;
    assert_eq!(trace(&plans, seed)?.outputs.len(), 2);
    let mut more = Vec::from(plans);
    more.push(build(vec![distinct, a.clone()]));
    assert_eq!(trace(&more, seed)?.outputs.len(), 3);
    Ok(())
}

#[test]
fn harnesses_seed_independently_of_the_ordinary_library() -> Result<(), DevError> {
    let mut plans = Vec::new();
    for shape in 0..6 {
        let mut units = vec![unit(10, "google", TargetKind::Lib, vec![])];
        for i in 0..64 {
            let kind = if i == 0 {
                TargetKind::Lib
            } else {
                TargetKind::Test
            };
            let mut test = unit(20 + i, "sync", kind, vec![edge(10, &[DepKind::Dev])]);
            test.mode = if shape % 2 == 0 {
                Mode::Test
            } else {
                Mode::CheckTest
            };
            test.target = format!("target{i}");
            units.push(test);
        }
        let mut harness = unit(11, "google", TargetKind::Lib, vec![]);
        harness.mode = Mode::Test;
        units.push(harness);
        if shape < 2 {
            units.push(unit(12, "google", TargetKind::Example, vec![edge(10, &[])]));
        }
        for u in &mut units {
            u.dir = format!("/store/{shape}/{}", u.index).into();
        }
        plans.push(build(units));
    }
    let report = trace(&plans, |u| {
        u.package == "google" && u.kind == TargetKind::Lib
    })?;
    assert_eq!(report.outputs.len(), 398);
    assert_eq!(
        report
            .outputs
            .values()
            .filter(|h| h.unit.package == "sync")
            .count(),
        384
    );
    assert_eq!(trace(&plans, |u| u.target == "target1")?.outputs.len(), 6);
    Ok(())
}

#[test]
fn ranking_weights_exposure_and_distinguishes_zero_from_missing_history() -> Result<(), DevError> {
    let plans = [build(vec![
        unit(
            1,
            "a",
            TargetKind::Test,
            vec![edge(3, &[DepKind::Dev]), edge(4, &[DepKind::Dev])],
        ),
        unit(2, "b", TargetKind::Test, vec![edge(3, &[DepKind::Dev])]),
        unit(3, "wide", TargetKind::Lib, vec![]),
        unit(4, "busy", TargetKind::Lib, vec![]),
    ])];
    let mut wide = trace(&plans, |u| u.package == "wide")?;
    wide.source = "wide";
    let mut busy = trace(&plans, |u| u.package == "busy")?;
    busy.source = "busy";
    let mut reports = [wide, busy];
    for (wide, busy, first) in [
        (None, None, "wide"),
        (Some(2), Some(3), "wide"),
        (Some(2), Some(5), "busy"),
        (Some(0), None, "busy"),
    ] {
        reports[0].commits = wide;
        reports[1].commits = busy;
        let text = render::reports(&reports, "edit", &FanoutCmd::default());
        let row = text
            .lines()
            .find(|line| line.ends_with("wide") || line.ends_with("busy"))
            .expect("ranking");
        assert!(row.ends_with(first), "{text}");
    }
    Ok(())
}
