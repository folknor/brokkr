//! Resolution, source and compiler-output boundaries of the test report.

use super::super::tests::{build, edge, unit};
use super::*;
use crate::test_scratch::SCRATCH;
use serde_json::json;
use std::fs;

#[test]
fn planned_feature_gaps_never_prescribe_manifest_edits() -> Result<(), Box<dyn std::error::Error>> {
    let dir = SCRATCH.dir("fanout", "gates");
    let manifest = dir.join("Cargo.toml");
    let source = dir.join("nested.rs");
    fs::write(&manifest, "[package]\nname='a'\n")?;
    let mut test = unit(1, "a", TargetKind::Test, vec![]);
    test.mode = Mode::CheckTest;
    test.features.push("base".into());
    let package: CargoPackage = serde_json::from_value(json!({
        "name":"a", "id":test.package_id, "manifest_path":manifest,
        "features":{"x":[], "y":[], "base":[]},
        "targets":[{"name":"a","kind":["test"],"src_path":source,"required-features":["base"]}]
    }))?;
    let members = Members::from([(test.package_id.clone(), &package)]);
    let mut enabled = test.clone();
    enabled.mode = Mode::Test;
    enabled.dir = dir.join("enabled");
    enabled.features.extend(["x".into(), "y".into()]);
    let mut second = build(vec![test.clone()]);
    second.named_tests.push("a*".into());
    second.sweep = "again".into();
    let plans = [build(vec![test]), second, build(vec![enabled])];
    let graphs = plans
        .iter()
        .map(Graph::new)
        .collect::<Result<Vec<_>, _>>()?;
    let show = || report(&graphs, &members, None, true);
    for (prefix, expected) in [
        (
            r#"#![cfg(feature="x")] #![cfg(all(feature="y",))]"#,
            "missing x, y",
        ),
        (r#"#![cfg(any(feature="x",feature="y"))]"#, "alternative"),
        (r#"#![cfg(all(unix,feature="x"))]"#, "platform or other cfg"),
        (
            r#"#![cfg_attr(not(feature="x"), cfg(any()))]"#,
            "conditional cfg_attr",
        ),
        (r#"#![cfg(feature="missing")]"#, "undeclared feature"),
        (r#"#![cfg(not(feature="x"))]"#, "negative"),
        ("#![cfg(windows)]", "unresolved cfg"),
        (r#"#[cfg(feature="x")]"#, "item gates, missing x"),
        ("// #![cfg(any())]\n", "0 targets"),
    ] {
        fs::write(&source, format!("{prefix}\n#[test] fn case() {{}}"))?;
        let text = show()?;
        assert!(text.contains(expected), "{prefix}: {text}");
        assert!(!text.contains("required-features"), "{text}");
        assert!(!text.contains("empty"), "{text}");
        if expected.starts_with("missing") {
            assert!(text.contains("Explicit --test in again"), "{text}");
            assert!(
                text.contains("1 target, 1 output across 2 requests"),
                "{text}"
            );
            assert!(text.contains("again/test, all/test"), "{text}");
        }
        if expected.starts_with("platform") {
            let (_, unknown) = text.split_once("Unknown:").ok_or("missing unknown")?;
            assert!(
                unknown.contains("1 target, 1 output across 1 request"),
                "{text}"
            );
            assert!(
                unknown.contains("test host 1 features base, x, y  all/test"),
                "{text}"
            );
            assert!(!unknown.contains("again/test"), "{text}");
        }
    }
    fs::write(&source, r#"#![cfg(feature="x")] fn case() {}"#)?;
    let covered = report(&graphs[2..], &members, None, false)?;
    assert!(covered.contains("Other feature gates: 1"), "{covered}");
    assert!(covered.contains("0 outputs"), "{covered}");
    fs::write(
        &source,
        r#"#[cfg(feature="x")] #[test] fn a() {} #[test] fn b() {}"#,
    )?;
    assert!(show()?.contains("0 targets"));
    fs::write(
        &source,
        r#"#[cfg(feature="x")] #[test] fn a() {} #[cfg(feature="y")] mod b;"#,
    )?;
    assert!(show()?.contains("1 target, 1 output across 2 requests"));
    fs::write(&source, "// placeholder")?;
    assert!(show()?.contains("possibly intentional"));
    fs::write(&manifest, "[[test]]\nname='a'\nharness=false\n")?;
    assert!(show()?.contains("custom harness"));
    Ok(())
}

#[test]
fn only_normal_returns_in_the_same_plan_count() -> Result<(), Box<dyn std::error::Error>> {
    use DepKind::{Build, Dev, Normal};
    let mut harness = unit(80, "a", TargetKind::Lib, vec![edge(6, &[Dev])]);
    harness.mode = Mode::Test;
    let package: CargoPackage =
        serde_json::from_value(json!({"name":"a","id":harness.package_id}))?;
    let members = Members::from([(harness.package_id.clone(), &package)]);
    let plan = |h: Unit, kinds: &[DepKind]| {
        build(vec![
            h,
            unit(6, "helper", TargetKind::Lib, vec![edge(3, &[Normal])]),
            unit(3, "middle", TargetKind::Lib, vec![edge(2, kinds)]),
            unit(2, "a", TargetKind::Lib, vec![]),
        ])
    };
    let mut integration = harness.clone();
    integration.kind = TargetKind::Test;
    let plans = [
        plan(harness.clone(), &[Build]),
        plan(integration, &[Normal]),
        plan(harness.clone(), &[Normal]),
        plan(harness, &[Normal]),
    ];
    let graphs = plans
        .iter()
        .map(Graph::new)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(report(&graphs[..2], &members, None, false)?.contains("path back: 0"));
    let text = report(&graphs, &members, None, false)?;
    assert!(
        text.contains("a --dev alias_6--> helper -> middle -> a"),
        "{text}"
    );
    assert!(
        text.contains("library test (harness unknown) 1 test  ordinary library 1 build"),
        "{text}"
    );
    Ok(())
}

#[test]
fn every_library_variant_keeps_a_shortest_witness() -> Result<(), Box<dyn std::error::Error>> {
    use DepKind::{Dev, Normal};
    let dir = SCRATCH.dir("fanout", "variants");
    let manifest = dir.join("Cargo.toml");
    fs::write(&manifest, "[lib]\nharness=false\n")?;
    let mut test = unit(1, "a", TargetKind::Lib, vec![edge(2, &[Dev])]);
    test.mode = Mode::Test;
    let package: CargoPackage =
        serde_json::from_value(json!({"name":"a","id":test.package_id,"manifest_path":manifest}))?;
    let members = Members::from([(test.package_id.clone(), &package)]);
    let mut host = unit(5, "a", TargetKind::Lib, vec![]);
    host.features.push("host-feature".into());
    let plan = build(vec![
        test,
        unit(
            2,
            "helper",
            TargetKind::Lib,
            vec![edge(3, &[Normal]), edge(4, &[Normal])],
        ),
        unit(
            3,
            "derive",
            TargetKind::Lib,
            vec![edge(4, &[Normal]), edge(5, &[Normal])],
        ),
        unit(4, "a", TargetKind::Lib, vec![]),
        host,
    ]);
    let graphs = [Graph::new(&plan)?, Graph::new(&plan)?];
    let text = report(&graphs, &members, None, true)?;
    assert!(
        text.contains("custom library test 1 test  ordinary library 2 builds"),
        "{text}"
    );
    assert!(
        text.contains("4 features none  all/test  a --dev alias_2--> helper -> a"),
        "{text}"
    );
    assert!(
        text.contains(
            "5 features host-feature  all/test  a --dev alias_2--> helper -> derive -> a"
        ),
        "{text}"
    );
    fs::write(&manifest, "[lib]\n")?;
    assert!(report(&graphs, &members, None, false)?.contains("library harness 1 test"));
    Ok(())
}
