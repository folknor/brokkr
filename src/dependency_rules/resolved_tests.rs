#![allow(clippy::unwrap_used)]

use super::*;

/// A unit: package, target kind, mode, std flag and dependency indices.
type U = (
    &'static str,
    &'static str,
    &'static str,
    bool,
    &'static [usize],
);

fn graph(units: &[U], roots: &[usize]) -> UnitGraph {
    let units: Vec<String> = units
        .iter()
        .map(|(pkg, kind, mode, is_std, deps)| {
            let deps: Vec<String> = deps.iter().map(|i| format!(r#"{{"index":{i}}}"#)).collect();
            format!(
                r#"{{"pkg_id":"{pkg}","target":{{"kind":["{kind}"]}},"mode":"{mode}","is_std":{is_std},"dependencies":[{}]}}"#,
                deps.join(",")
            )
        })
        .collect();
    let roots: Vec<String> = roots.iter().map(ToString::to_string).collect();
    UnitGraph::parse(&format!(
        r#"{{"version":1,"units":[{}],"roots":[{}]}}"#,
        units.join(","),
        roots.join(",")
    ))
    .unwrap()
}

/// Package IDs here are `name@version`.
fn identity(pkg_id: &str) -> Option<(String, String)> {
    let (name, version) = pkg_id.split_once('@')?;
    Some((name.to_owned(), version.to_owned()))
}

fn paths(g: &UnitGraph, root: &str, kinds: &[DependencyKind], forbid: &[&str]) -> Vec<String> {
    let forbid: BTreeSet<&str> = forbid.iter().copied().collect();
    witnesses(g, root, Kinds::of(kinds), &forbid, &identity)
        .unwrap()
        .iter()
        .map(render_path)
        .collect()
}

const NORMAL: &[DependencyKind] = &[DependencyKind::Normal];
const BUILD: &[DependencyKind] = &[DependencyKind::Build];
const NB: &[DependencyKind] = &[DependencyKind::Normal, DependencyKind::Build];

/// app's lib depends on mid, mid on bad. app's build script depends on cc,
/// cc on helper. A std unit and a links run-to-run edge hang off the side.
fn fixture() -> UnitGraph {
    graph(
        &[
            ("app@0.1.0", "lib", "check", false, &[1, 2, 7]), // 0
            ("mid@1.0.0", "lib", "check", false, &[3]),       // 1
            (
                "app@0.1.0",
                "custom-build",
                "run-custom-build",
                false,
                &[4, 8],
            ), // 2
            ("bad@2.0.0", "lib", "check", false, &[]),        // 3
            ("app@0.1.0", "custom-build", "build", false, &[5]), // 4
            ("cc@1.2.0", "lib", "check", false, &[6]),        // 5
            ("helper@0.3.0", "lib", "check", false, &[]),     // 6
            ("std@0.0.0", "lib", "check", true, &[]),         // 7
            (
                "links-sys@0.1.0",
                "custom-build",
                "run-custom-build",
                false,
                &[],
            ), // 8
        ],
        &[0],
    )
}

#[test]
fn a_transitive_normal_path_is_reported_with_every_hop() {
    assert_eq!(
        paths(&fixture(), "app@0.1.0", NORMAL, &["bad"]),
        ["app 0.1.0 -> mid 1.0.0 -> bad 2.0.0"]
    );
}

#[test]
fn normal_only_never_enters_a_build_script() {
    assert!(paths(&fixture(), "app@0.1.0", NORMAL, &["cc"]).is_empty());
    assert_eq!(
        paths(&fixture(), "app@0.1.0", NB, &["cc"]),
        ["app 0.1.0 -> cc 1.2.0 (build)"]
    );
}

#[test]
fn a_normal_dependency_of_a_build_dependency_is_normal_again() {
    // Build only: cc is reachable, its own normal dependency is not.
    assert_eq!(
        paths(&fixture(), "app@0.1.0", BUILD, &["cc"]),
        ["app 0.1.0 -> cc 1.2.0 (build)"]
    );
    assert!(paths(&fixture(), "app@0.1.0", BUILD, &["helper"]).is_empty());
    assert_eq!(
        paths(&fixture(), "app@0.1.0", NB, &["helper"]),
        ["app 0.1.0 -> cc 1.2.0 (build) -> helper 0.3.0"]
    );
}

#[test]
fn std_units_and_links_handoffs_are_not_dependencies() {
    assert!(paths(&fixture(), "app@0.1.0", NB, &["std"]).is_empty());
    assert!(paths(&fixture(), "app@0.1.0", NB, &["links-sys"]).is_empty());
}

#[test]
fn the_root_itself_never_matches_but_another_version_of_it_does() {
    assert!(paths(&fixture(), "app@0.1.0", NB, &["app"]).is_empty());
    let g = graph(
        &[
            ("app@0.2.0", "lib", "check", false, &[1]),
            ("app@0.1.0", "lib", "check", false, &[]),
        ],
        &[0],
    );
    assert_eq!(
        paths(&g, "app@0.2.0", NORMAL, &["app"]),
        ["app 0.2.0 -> app 0.1.0"]
    );
}

#[test]
fn a_direct_build_dependency_beats_a_longer_normal_chain() {
    // a -> b -> c -> bad (three package edges) and a's build script -> bad
    // (one package edge, three unit edges).
    let g = graph(
        &[
            ("a@1.0.0", "lib", "check", false, &[1, 4]), // 0
            ("b@1.0.0", "lib", "check", false, &[2]),    // 1
            ("c@1.0.0", "lib", "check", false, &[3]),    // 2
            ("bad@1.0.0", "lib", "check", false, &[]),   // 3
            ("a@1.0.0", "custom-build", "run-custom-build", false, &[5]), // 4
            ("a@1.0.0", "custom-build", "build", false, &[3]), // 5
        ],
        &[0],
    );
    assert_eq!(
        paths(&g, "a@1.0.0", NB, &["bad"]),
        ["a 1.0.0 -> bad 1.0.0 (build)"]
    );
}

#[test]
fn each_version_of_a_forbidden_name_gets_its_own_witness() {
    let g = graph(
        &[
            ("app@0.1.0", "lib", "check", false, &[1, 2]),
            ("wgpu@30.0.2", "lib", "check", false, &[]),
            ("wgpu@31.0.1", "lib", "check", false, &[]),
        ],
        &[0],
    );
    assert_eq!(
        paths(&g, "app@0.1.0", NORMAL, &["wgpu"]),
        ["app 0.1.0 -> wgpu 30.0.2", "app 0.1.0 -> wgpu 31.0.1"]
    );
}

#[test]
fn units_of_one_package_keep_their_own_edges() {
    // Two units of stacker, as for a host and a target build: only the one
    // the root actually reaches contributes its dependency.
    let g = graph(
        &[
            ("app@0.1.0", "lib", "check", false, &[1]),
            ("stacker@0.1.0", "lib", "check", false, &[]),
            ("stacker@0.1.0", "lib", "check", false, &[3]),
            ("windows-sys@0.5.0", "lib", "check", false, &[]),
        ],
        &[0],
    );
    assert!(paths(&g, "app@0.1.0", NORMAL, &["windows-sys"]).is_empty());
}

#[test]
fn every_root_unit_of_the_package_starts_the_search() {
    // A test harness root of the same package reaches a dev dependency.
    let g = graph(
        &[
            ("app@0.1.0", "lib", "check", false, &[]),
            ("app@0.1.0", "lib", "check", false, &[2]),
            ("wgpu@31.0.1", "lib", "check", false, &[]),
        ],
        &[0, 1],
    );
    assert_eq!(
        paths(&g, "app@0.1.0", &[], &["wgpu"]),
        ["app 0.1.0 -> wgpu 31.0.1"]
    );
    assert!(g.has_root("app@0.1.0"));
    assert!(!g.has_root("wgpu@31.0.1"));
}

#[test]
fn an_unknown_identity_or_unclassified_edge_refuses() {
    let g = graph(
        &[
            ("app@0.1.0", "lib", "check", false, &[1]),
            ("mystery", "lib", "check", false, &[]),
        ],
        &[0],
    );
    let forbid: BTreeSet<&str> = ["bad"].into_iter().collect();
    let error = witnesses(&g, "app@0.1.0", Kinds::of(NORMAL), &forbid, &identity).unwrap_err();
    assert!(error.contains("mystery"), "{error}");

    // A library edge straight into another package's build-script compile.
    let g = graph(
        &[
            ("app@0.1.0", "lib", "check", false, &[1]),
            ("dep@0.1.0", "custom-build", "build", false, &[]),
        ],
        &[0],
    );
    let error = witnesses(&g, "app@0.1.0", Kinds::of(NORMAL), &forbid, &identity).unwrap_err();
    assert!(error.contains("cannot classify"), "{error}");
}

#[test]
fn an_unknown_root_refuses_even_with_nothing_else_reached() {
    let g = graph(&[("mystery", "lib", "check", false, &[])], &[0]);
    let forbid: BTreeSet<&str> = ["bad"].into_iter().collect();
    let error = witnesses(&g, "mystery", Kinds::of(NORMAL), &forbid, &identity).unwrap_err();
    assert!(error.contains("mystery"), "{error}");
}

#[test]
fn root_platforms_come_from_the_graph() {
    let g = UnitGraph::parse(
        r#"{"version":1,"units":[
            {"pkg_id":"a@1","target":{"kind":["lib"]},"mode":"check","platform":null,"dependencies":[]},
            {"pkg_id":"a@1","target":{"kind":["lib"]},"mode":"check","platform":"wasm32-unknown-unknown","dependencies":[]}
        ],"roots":[0,1]}"#,
    )
    .unwrap();
    assert_eq!(g.root_platforms("a@1"), "host, wasm32-unknown-unknown");
}

#[test]
fn a_malformed_graph_is_refused_before_traversal() {
    let bad_index = r#"{"version":1,"units":[{"pkg_id":"a@1","target":{"kind":["lib"]},"mode":"check","dependencies":[{"index":4}]}],"roots":[0]}"#;
    assert!(UnitGraph::parse(bad_index).unwrap_err().contains("unit 4"));
    let bad_root = r#"{"version":1,"units":[],"roots":[0]}"#;
    assert!(UnitGraph::parse(bad_root).unwrap_err().contains("root 0"));
    let bad_version = r#"{"version":2,"units":[],"roots":[]}"#;
    assert!(
        UnitGraph::parse(bad_version)
            .unwrap_err()
            .contains("version 2")
    );
}

#[test]
fn dev_in_kinds_selects_all_targets() {
    assert_eq!(Kinds::of(NB).target_args(), &[] as &[&str]);
    assert_eq!(Kinds::of(&[]).target_args(), &["--all-targets"]);
    assert_eq!(
        Kinds::of(&[DependencyKind::Normal, DependencyKind::Dev]).target_args(),
        &["--all-targets"]
    );
}
