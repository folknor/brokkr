//! The argv contract across every path that compiles a sweep: clippy,
//! rustdoc, the `build_packages` pre-build, the test lane and the coverage
//! enumeration. Each builder lives with its own producer; these tests hold
//! them together, since a profile or unification pin that reached only some
//! of them would lint one build, run another and audit a third.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::diagnostics::{clippy_args, doc_args};
use super::selection::ForwardedArgs;
use super::support::pre_build_args;
use super::*;
use crate::profile::PlannedSweep;

/// The one request a sweep's own selection runs as in `phase`.
fn only_run(
    console: &crate::output::ConsoleSession,
    sweep: &PlannedSweep,
    phase: SelectionPhase,
) -> ResolutionRun {
    let sel = PhaseSelection::for_check(
        console,
        phase,
        std::slice::from_ref(sweep),
        &[],
        &FeatureOracle::unavailable(),
    )
    .unwrap();
    sel.attempt(LaneIdx::new(0)).unwrap().runs()[0].clone()
}

/// The support request for `package`, built as the selection builds it.
fn support_req(
    console: &crate::output::ConsoleSession,
    sweep: &PlannedSweep,
    package: &str,
) -> SupportRequest {
    let with = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
        build_packages: vec![package.to_owned()],
        ..sweep.declaration().clone()
    });
    let sel = PhaseSelection::for_check(
        console,
        SelectionPhase::Test,
        std::slice::from_ref(&with),
        &[],
        &FeatureOracle::unavailable(),
    )
    .unwrap();
    sel.attempt(LaneIdx::new(0)).unwrap().support()[0].clone()
}

fn release_sweep() -> PlannedSweep {
    crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
        label: "timing".into(),
        profile_pin: crate::config::ProfilePin::Pinned(crate::config::SweepProfile::Release),
        ..crate::profile::SweepDecl::default()
    })
}

#[test]
fn a_pinned_profile_reaches_every_compiling_path() {
    let console = &crate::output::ConsoleSession::new();
    // The invariant the key stands on: clippy, the test invocation, the
    // process-isolated selection and the coverage enumeration all compile
    // the same sweep, and a profile that reached only some of them would
    // mean linting one build, running another, and auditing a third.
    let sweep = release_sweep();
    assert_eq!(sweep.cargo_profile().cargo_args(), ["--release"]);

    let run = only_run(console, &sweep, SelectionPhase::Test);
    let test_args = cargo_selection_args(
        &sweep,
        &run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::TestLane,
    );
    assert_eq!(test_args.first().map(String::as_str), Some("--release"));

    let clippy = clippy_args(
        &sweep,
        &only_run(console, &sweep, SelectionPhase::Clippy),
        &crate::config::LintsConfig::default(),
    );
    assert!(clippy.iter().any(|a| a == "--release"), "got: {clippy:?}");

    let enumeration = cargo_selection_args(
        &sweep,
        &run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::Shape,
    );
    assert_eq!(enumeration.first().map(String::as_str), Some("--release"));

    // `--release` must not read as a target selector - that would suppress
    // the `--tests` scoping and let doctests back into the sweep.
    assert!(!ForwardedArgs::parse(&test_args).has_target_selector());
}

#[test]
fn a_pinned_unification_reaches_every_compiling_path() {
    let console = &crate::output::ConsoleSession::new();
    // The twin of the profile invariant above, and the one that shipped
    // broken: the ordinary test path never emitted the pin, so a lane was
    // labelled `unification package`, isolated into its own target dir,
    // and then compiled under workspace resolution. It ran 839 green tests
    // against a defect it was created to catch. Assert the flags on every
    // compiling path, not the label.
    let pkg = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
        packages: vec!["daemon".to_owned()],
        feature_unification: crate::config::FeatureUnification::Package,
        ..crate::profile::SweepDecl::default()
    });
    let pin = "resolver.feature-unification=\"package\"";

    let daemon = only_run(console, &pkg, SelectionPhase::Test);
    assert_eq!(
        daemon.selection,
        Selection::Explicit(vec!["daemon".to_owned()])
    );
    let test_args = cargo_selection_args(
        &pkg,
        &daemon,
        pkg.cargo_profile(),
        CargoSelectionPurpose::TestLane,
    );
    assert!(
        test_args.iter().any(|a| a == "-Zfeature-unification"),
        "test: {test_args:?}"
    );
    assert!(test_args.iter().any(|a| a == pin), "test: {test_args:?}");

    let clippy = clippy_args(&pkg, &daemon, &crate::config::LintsConfig::default());
    assert!(clippy.iter().any(|a| a == pin), "clippy: {clippy:?}");

    let enumeration = cargo_selection_args(
        &pkg,
        &daemon,
        pkg.cargo_profile(),
        CargoSelectionPurpose::Shape,
    );
    assert!(
        enumeration.iter().any(|a| a == pin),
        "audit: {enumeration:?}"
    );

    // The `build_packages` pre-build and the rustdoc phase compile the
    // sweep too; both once went out without the pin.
    let pre_build = pre_build_args(&pkg, &support_req(console, &pkg, "daemon"), &[]);
    assert!(
        pre_build.iter().any(|a| a == pin),
        "pre-build: {pre_build:?}"
    );
    // And it reports what it built, so a complete plan can hash it.
    assert!(
        pre_build.iter().any(|a| a == "--message-format=json"),
        "{pre_build:?}"
    );

    let doc = doc_args(&pkg, &daemon, &crate::config::RustdocConfig::default());
    crate::disk_gate::assert_diagnostic_admission(&clippy);
    crate::disk_gate::assert_diagnostic_admission(&doc);
    assert!(doc.iter().any(|a| a == pin), "rustdoc: {doc:?}");

    // The pin is a cargo option, so it must land before the `--` split or
    // libtest receives it.
    if let Some(split) = test_args.iter().position(|a| a == "--") {
        let z = test_args.iter().position(|a| a == "-Zfeature-unification");
        assert!(
            z.is_some_and(|i| i < split),
            "pin after `--`: {test_args:?}"
        );
    }
}

#[test]
fn an_unpinned_sweep_is_untouched() {
    let console = &crate::output::ConsoleSession::new();
    // Every repo that never sets the key must produce byte-identical argv
    // to what it produced before the key existed.
    let plain = crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default());
    let run = only_run(console, &plain, SelectionPhase::Test);
    assert!(plain.cargo_profile().cargo_args().is_empty());
    assert!(
        !cargo_selection_args(
            &plain,
            &run,
            plain.cargo_profile(),
            CargoSelectionPurpose::TestLane,
        )
        .iter()
        .any(|a| a == "--release")
    );
    assert!(
        !clippy_args(&plain, &run, &crate::config::LintsConfig::default())
            .iter()
            .any(|a| a == "--release")
    );
    assert!(
        !cargo_selection_args(
            &plain,
            &run,
            plain.cargo_profile(),
            CargoSelectionPurpose::Shape,
        )
        .iter()
        .any(|a| a == "--release")
    );
    // Same for unification: `auto` un-promoted pins nothing anywhere.
    for args in [
        cargo_selection_args(
            &plain,
            &run,
            plain.cargo_profile(),
            CargoSelectionPurpose::TestLane,
        ),
        clippy_args(&plain, &run, &crate::config::LintsConfig::default()),
        cargo_selection_args(
            &plain,
            &run,
            plain.cargo_profile(),
            CargoSelectionPurpose::Shape,
        ),
        pre_build_args(&plain, &support_req(console, &plain, "bin"), &[]),
    ] {
        assert!(
            !args.iter().any(|a| a == "-Zfeature-unification"),
            "got: {args:?}"
        );
    }
}
