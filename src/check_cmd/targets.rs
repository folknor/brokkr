//! Cargo target selectors against workspace packages: which packages a sweep's
//! own selection reaches, whether every selector names a target there, and the
//! share of them one resolution carries. `check`'s package-mode lanes and
//! `brokkr test` both scope cargo to one `packages` entry at a time, and cargo
//! refuses a selector naming a target that nothing it selected has.

use super::selection::{CargoTargetSelector, ForwardedArgs, Selection, SelectionPhase};
use crate::cargo::metadata::{CargoMetadata, CargoPackage};
use crate::cargo::packages::WorkspaceMembers;
use crate::error::DevError;
use crate::profile::{PlannedSweep, TargetSelector};

/// The packages a sweep's own selection reaches in the test phase. A `-p` on
/// the command line narrows what runs, never what a configured selector may
/// name.
pub(crate) fn configured_domain<'m>(
    sweep: &PlannedSweep,
    metadata: &'m CargoMetadata,
) -> Vec<&'m CargoPackage> {
    // Cargo's default selection is the default members metadata reports, which
    // encode the root-package rule too.
    let configured = Selection::configured(sweep, SelectionPhase::Test).build_selection();
    WorkspaceMembers::of(metadata)
        .selected(&configured)
        .packages(metadata)
}

/// The members one resolution selects, or `None` when an operand of it
/// selects none: cargo then has to judge the resolution, so nothing may be
/// projected onto it.
pub(super) fn resolution_packages<'m>(
    selection: &Selection,
    metadata: &'m CargoMetadata,
) -> Option<Vec<&'m CargoPackage>> {
    let request = selection.build_selection();
    let members = WorkspaceMembers::of(metadata);
    let selected = members.selected(&request);
    selected
        .unmatched
        .is_empty()
        .then(|| selected.packages(metadata))
}

/// Whether `package` has a target `selector` names.
fn target_present(selector: &CargoTargetSelector, package: &CargoPackage) -> bool {
    match selector {
        CargoTargetSelector::Kind("lib") => TargetSelector::Lib.selects_in(package),
        CargoTargetSelector::Named { kind, name } => package.targets.iter().any(|target| {
            target.kind.iter().any(|k| k == *kind)
                && crate::profile::target_selector_matches(name, &target.name)
        }),
        // Plural flags can legitimately select zero harnesses.
        CargoTargetSelector::Kind(_)
        | CargoTargetSelector::Everything
        | CargoTargetSelector::Nothing => true,
    }
}

/// Refuse a selector that names no target in `domain`. Projection drops a
/// selector from every package that lacks its target, so without this a renamed
/// target would leave the run green and unselected.
pub(crate) fn require_targets(
    sweep: &PlannedSweep,
    selectors: impl IntoIterator<Item = CargoTargetSelector>,
    domain: &[&CargoPackage],
) -> Result<(), DevError> {
    for selector in selectors {
        if domain.iter().any(|p| target_present(&selector, p)) {
            continue;
        }
        let flag = match &selector {
            CargoTargetSelector::Named { kind, name } => format!("--{kind} {name}"),
            _ => "--lib".to_owned(),
        };
        return Err(DevError::Config(format!(
            "sweep '{}': no package it selects has a target for `{flag}` - a stale or \
             misspelled name",
            sweep.label
        )));
    }
    Ok(())
}

/// The configured and forwarded cargo arguments one resolution carries, or
/// `None` when none of the selectors names a target one of its packages has.
/// Cargo accepts a selector that only some of the selected packages have.
pub(super) fn package_selectors(
    sweep: &PlannedSweep,
    forwarded: &ForwardedArgs,
    packages: &[&CargoPackage],
) -> Option<Vec<String>> {
    let mut args: Vec<_> = sweep
        .lane_filters()
        .targets
        .iter()
        .filter(|selector| packages.iter().any(|p| selector.selects_in(p)))
        .flat_map(TargetSelector::cargo_args)
        .collect();
    // A forwarded selector that lost its operand names no target to look for.
    // Its tokens still go to cargo, which diagnoses them.
    let malformed =
        forwarded.has_target_selector() && forwarded.target_selectors().next().is_none();
    let mut selected = !args.is_empty() || malformed;
    args.extend(forwarded.projected_cargo(|selector| {
        let present = packages.iter().any(|p| target_present(selector, p));
        selected |= present;
        present
    }));
    selected.then_some(args)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::profile::{LaneFilters, SweepDecl, TargetName};

    /// A package-mode prebuild carries the selectors its package has - a
    /// `test = false` library is built only when `--lib` names it - and none
    /// it lacks, which cargo would refuse.
    #[test]
    fn a_package_carries_the_selectors_it_has_a_target_for() {
        let json = r#"{
            "packages": [
                {"name": "a", "id": "path+file:///w/a#0.1.0", "targets": [
                    {"name": "a", "kind": ["lib"], "src_path": "/w/a/src/lib.rs"},
                    {"name": "stack", "kind": ["test"], "test": false, "src_path": "/w/a/tests/stack.rs"}]},
                {"name": "b", "id": "path+file:///w/b#0.1.0", "targets": [
                    {"name": "cli", "kind": ["test"], "src_path": "/w/b/tests/cli.rs"}]}
            ],
            "workspace_members": ["path+file:///w/a#0.1.0", "path+file:///w/b#0.1.0"],
            "resolve": null
        }"#;
        let meta: CargoMetadata = serde_json::from_str(json).unwrap();
        let test = |n: &str| TargetSelector::Test(TargetName::new(n));
        let sweep = PlannedSweep::from(SweepDecl {
            packages: vec!["a".into(), "b".into()],
            filters: LaneFilters {
                targets: vec![TargetSelector::Lib, test("st*"), test("cli")],
                ..Default::default()
            },
            ..Default::default()
        });
        let configured = || {
            sweep
                .lane_filters()
                .targets
                .iter()
                .map(CargoTargetSelector::from)
        };
        let none = ForwardedArgs::parse(&[]);
        let domain = configured_domain(&sweep, &meta);
        assert_eq!(domain.len(), 2);
        require_targets(&sweep, configured(), &domain).unwrap();
        assert!(require_targets(&sweep, configured(), &domain[..1]).is_err());

        let plain = PlannedSweep::from(SweepDecl::default());
        let forwarded = ForwardedArgs::parse(&[
            "--test=stack".into(),
            "--test".into(),
            "cli".into(),
            "filter".into(),
        ]);
        require_targets(&plain, forwarded.target_selectors().cloned(), &domain).unwrap();
        assert_eq!(
            package_selectors(&plain, &forwarded, &domain[..1]).unwrap(),
            ["--test=stack", "filter"]
        );
        assert_eq!(
            package_selectors(&plain, &forwarded, &domain[1..]).unwrap(),
            ["--test", "cli", "filter"]
        );
        // A resolution over both carries what either has, each argument once.
        assert_eq!(
            package_selectors(&plain, &forwarded, &domain).unwrap(),
            ["--test=stack", "--test", "cli", "filter"]
        );
        let lib = ForwardedArgs::parse(&["--lib".into()]);
        assert_eq!(package_selectors(&plain, &lib, &domain[1..]), None);
        assert_eq!(
            package_selectors(&plain, &lib, &domain[..1]).unwrap(),
            ["--lib"]
        );
        let malformed = ForwardedArgs::parse(&["--test".into()]);
        assert_eq!(
            package_selectors(&plain, &malformed, &domain[1..]).unwrap(),
            ["--test"]
        );
        let stale = ForwardedArgs::parse(&["--tests".into(), "--test=deleted".into()]);
        assert!(require_targets(&plain, stale.target_selectors().cloned(), &domain).is_err());
        assert_eq!(
            package_selectors(&sweep, &none, &domain[..1]).unwrap(),
            ["--lib", "--test", "st*"]
        );
        assert_eq!(
            package_selectors(&sweep, &none, &domain[1..]).unwrap(),
            ["--test", "cli"]
        );
        // Cargo gets the selector as written, so its grammar decides: `^` in a
        // class is a character, and braces are no alternation.
        for (pattern, found) in [("[^c]li", true), ("[!c]li", false), ("{cli}", false)] {
            let forwarded = ForwardedArgs::parse(&["--test".into(), pattern.into()]);
            let selected = package_selectors(&plain, &forwarded, &domain).is_some();
            assert_eq!(selected, found, "{pattern}");
        }
    }
}
