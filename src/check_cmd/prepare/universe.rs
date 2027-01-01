//! A build shape's policy universe: every test of the shape, built from the
//! bare shape selection and listed under the launch envelope. A complete
//! claim's coverage is judged against it; enumerating it is preparation's
//! job, and turning the observations into coverage records is coverage's.

use std::collections::{BTreeMap, BTreeSet};

use super::super::accounting::BinaryUnit;
use super::super::artifacts::{BuildRuntimeIndex, TestBinary};
use super::super::cargo_call::test_binaries_as_selected;
use super::super::direct_runtime::{DirectRuntime, binary_list};
use super::super::lanes::{LaneIdx, LaneKind, Lanes};
use super::super::selection::{
    CargoSelectionPurpose, PhaseSelection, Resolution, ResolutionRun, ShapeId,
    cargo_selection_args, lane_kind,
};
use super::super::shape_id;
use super::super::targets::resolution_packages;
use super::{LaneEnv, LaneInputs, PreparedLane, Preparer};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::PlannedSweep;

/// What universe enumeration established about one lane's filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::check_cmd) enum LaneUniverse {
    /// A doc-only lane: no binaries, no universe, nothing judged here.
    NotApplicable,
    /// No sound evidence: the lane was not attempted, did not prepare or has
    /// no inventory, enumeration had stopped, a resolution's universe is
    /// missing, or a selected binary is absent from it. Its filters are
    /// unknown, never dead.
    Unjudged,
    /// Every resolution's universe is known and holds every selected binary.
    Judgeable,
}

/// The policy universes of a certifying run's shapes, as enumeration
/// observed them, for coverage to judge.
pub(in crate::check_cmd) struct UniverseEnumeration {
    /// Each shape resolution enumerated, `None` when its enumeration failed.
    /// Enumerated once, by the first lane that needs it.
    pub(in crate::check_cmd) universes: BTreeMap<(ShapeId, Resolution), Option<Universe>>,
    /// The shape resolutions in first-seen order, with the lane that first
    /// needed each.
    pub(in crate::check_cmd) shape_order: Vec<(ShapeId, Resolution, LaneIdx)>,
    /// One disposition per lane, aligned with the sweeps.
    pub(in crate::check_cmd) lanes: Vec<LaneUniverse>,
    /// Why the plan's universe is incomplete, in the order it was found.
    pub(in crate::check_cmd) incomplete: Vec<String>,
}

/// Second prepare pass, preparation's half: enumerate the policy universe of
/// every shape resolution a prepared lane runs, in lane order, and say per
/// lane whether its filters can be judged. The first pass has already fixed
/// every lane's executable selection and artifact record.
///
/// A stop (an interrupt, the shutdown flag) ends enumeration for the lanes
/// after the one it happened in; that lane's remaining resolutions are still
/// attempted. The first error is kept in `error`.
pub(super) fn enumerate_universes(
    console: &ConsoleSession,
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    lanes: &Lanes<Option<PreparedLane>>,
    preparer: &mut dyn Preparer,
    error: &mut Option<DevError>,
) -> UniverseEnumeration {
    let mut out = UniverseEnumeration {
        universes: BTreeMap::new(),
        shape_order: Vec::new(),
        lanes: Vec::with_capacity(sweeps.len()),
        incomplete: Vec::new(),
    };
    let mut stopped = false;

    for (lane_idx, sweep) in sweeps
        .iter()
        .enumerate()
        .map(|(i, sweep)| (LaneIdx::new(i), sweep))
    {
        if lane_kind(sweep) == LaneKind::DocOnly {
            out.lanes.push(LaneUniverse::NotApplicable);
            continue;
        }
        let prepared = lanes
            .get(lane_idx)
            .and_then(Option::as_ref)
            .filter(|p| p.unavailable.is_none());
        let attempt = selection.attempt(lane_idx);
        let (Some(prepared), Some(attempt)) = (prepared, attempt) else {
            out.lanes.push(LaneUniverse::Unjudged);
            continue;
        };
        if stopped || crate::shutdown::should_unwind() {
            out.lanes.push(LaneUniverse::Unjudged);
            continue;
        }

        let shape = shape_id(sweep);
        let mut lane_ok = true;
        for resolution in &prepared.resolutions {
            let resolution_id = Resolution::from_option(resolution.resolution.as_deref());
            let key = (shape.clone(), resolution_id.clone());
            if !out.universes.contains_key(&key) {
                out.shape_order
                    .push((shape.clone(), resolution_id.clone(), lane_idx));
                let planned = attempt
                    .run_for(resolution.resolution.as_deref())
                    .ok_or_else(|| {
                        DevError::Build(format!(
                            "sweep '{}': no planned request for resolution {:?}",
                            sweep.label, resolution.resolution
                        ))
                    });
                let universe = match planned
                    .and_then(|run| preparer.universe(console, sweep, run, &prepared.env))
                {
                    Ok(universe) => Some(universe),
                    Err(e) => {
                        let reason = if matches!(e.original(), DevError::ReportedDiagnostic(_)) {
                            "could not enumerate the universe".to_owned()
                        } else {
                            format!("universe: {e}")
                        };
                        out.incomplete
                            .push(format!("sweep '{}': {reason}", sweep.label));
                        if matches!(e, DevError::Interrupted) || crate::shutdown::should_unwind() {
                            stopped = true;
                        }
                        if error.is_none() {
                            *error = Some(e);
                        }
                        None
                    }
                };
                out.universes.insert(key.clone(), universe);
            }
            let Some(Some(universe)) = out.universes.get(&key) else {
                lane_ok = false;
                continue;
            };
            for binary in &resolution.binaries {
                if !universe
                    .binaries
                    .iter()
                    .any(|(unit, _, _)| *unit == binary.unit)
                {
                    lane_ok = false;
                    out.incomplete.push(format!(
                        "sweep '{}': {} is not in its shape's universe",
                        sweep.label,
                        binary.unit.id()
                    ));
                }
            }
        }
        out.lanes.push(if lane_ok {
            LaneUniverse::Judgeable
        } else {
            LaneUniverse::Unjudged
        });
    }
    out
}

/// The explicit target selectors of each build shape's lanes, unioned.
pub(crate) type UniverseSelectors = BTreeMap<ShapeId, Vec<crate::profile::TargetSelector>>;

/// The union for inputs that enumerate no universe (a lane's run, fixtures).
pub(crate) static NO_UNIVERSE_SELECTORS: UniverseSelectors = UniverseSelectors::new();

/// Union the target selectors every lane of a shape declares. A shape's
/// universe is enumerated once, with `--tests`, which leaves out a target
/// whose manifest sets `test = false` - one an explicit `--lib` / `--test`
/// still selects. Enumerating the union beside `--tests` puts every target any
/// of the shape's lanes runs into the universe, and nothing more: a
/// `test = false` target no lane names stays out, as it always was.
pub(crate) fn universe_selectors(sweeps: &[PlannedSweep]) -> UniverseSelectors {
    let mut out = UniverseSelectors::new();
    for sweep in sweeps.iter().filter(|s| lane_kind(s) != LaneKind::DocOnly) {
        let union = out.entry(shape_id(sweep)).or_default();
        for selector in &sweep.lane_filters().targets {
            if !union.contains(selector) {
                union.push(selector.clone());
            }
        }
    }
    out
}

/// One shape resolution's universe: every binary, all its names, its ignored
/// names.
#[derive(Debug, Clone, Default)]
pub(crate) struct Universe {
    pub(crate) binaries: Vec<(BinaryUnit, Vec<String>, BTreeSet<String>)>,
}

/// A shape resolution's universe build: its test binaries and runtime index.
/// A universe is the bare shape selection (no target filters - those narrow
/// lanes, and are audited through their selections), listed
/// `--include-ignored` with no filters, and `--ignored` for the ignored
/// subset: built by [`build_universe`], listed by [`list_universe`].
pub(super) struct UniverseBuilt {
    binaries: Vec<TestBinary>,
    index: BuildRuntimeIndex,
}

impl UniverseBuilt {
    pub(super) fn tracked_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = self.binaries.iter().map(|b| b.executable.clone()).collect();
        out.extend(self.index.bin_exe_paths());
        out
    }
}

/// The build half of a universe: the bare shape selection.
pub(super) fn build_universe(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    env: &LaneEnv,
) -> Result<UniverseBuilt, DevError> {
    let mut bare = shape_enumeration_args(sweep, run, env.config_args.clone());
    let union = inputs
        .universe_selectors
        .get(&shape_id(sweep))
        .filter(|selectors| !selectors.is_empty());
    // Explicit `--tests` first, so the build is exactly this argv; with a
    // selector beside it, cargo unions the two.
    bare.push("--tests".into());
    if let Some(selectors) = union {
        // A package-mode resolution takes only the selectors its packages
        // have, as its lanes' own prebuilds do and from the same metadata.
        // Where cargo has to judge the selection it takes none.
        let metadata = match &run.resolution {
            None => None,
            Some(_) => Some(crate::cargo::metadata::load(
                console,
                inputs.project_root,
                crate::cargo::metadata::Query::workspace(),
                &env.refs(),
                None,
            )?),
        };
        let packages = metadata
            .as_deref()
            .map(|meta| resolution_packages(&run.selection, meta).unwrap_or_default());
        bare.extend(
            selectors
                .iter()
                .filter(|s| {
                    packages
                        .as_ref()
                        .is_none_or(|packages| packages.iter().any(|p| s.selects_in(p)))
                })
                .flat_map(crate::profile::TargetSelector::cargo_args),
        );
    }
    let (binaries, index) = test_binaries_as_selected(
        console,
        inputs.project_root,
        &bare,
        &env.refs(),
        inputs.commands,
        &sweep.owner("check", run.resolution.as_deref()),
        // The shape's lanes build the same code and say its warnings.
        None,
    )?;
    Ok(UniverseBuilt { binaries, index })
}

/// The listing half of a universe.
pub(super) fn list_universe(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    env: &LaneEnv,
    built: UniverseBuilt,
) -> Result<Universe, DevError> {
    let env_refs = env.refs();
    let runtime = DirectRuntime::load_with_config(
        console,
        inputs.project_root,
        &env_refs,
        built.index,
        env.launch_config.clone(),
        env.target.clone(),
        env.chain.files()?,
    )?
    // Only an engine lane reaches here with a runner configured: every other
    // lane was refused in preparation. A harness that needs its wrapper lists
    // under the one the engine lists and runs it with.
    .with_host_wrapper(env.host_wrapper.clone());
    universe_from_binaries(console, &built.binaries, &env_refs, &runtime)
}

/// The listing half of [`list_universe`], behind a seam so it can be
/// driven without a cargo build. A complete profile needs every test of the
/// shape named, and the only way to name a custom harness's tests is to run
/// it with `--list`, as enumeration always has: a valid listing is accepted, and
/// anything else fails the enumeration cleanly ([`binary_list`]) rather than
/// contribute an empty set.
pub(super) fn universe_from_binaries(
    console: &ConsoleSession,
    binaries: &[TestBinary],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
) -> Result<Universe, DevError> {
    let mut out = Universe::default();
    for b in binaries {
        let all = binary_list(console, b, &["--include-ignored"], env_refs, runtime)?;
        crate::recording::fact("unfiltered", || {
            serde_json::json!({
                "executable":crate::recording::identity(&b.executable), "program":BinaryUnit::of(b).id(),
                "tests":all.tests.len(), "benchmarks":all.benchmarks.len()
            })
        });
        let ignored = binary_list(console, b, &["--ignored"], env_refs, runtime)?;
        out.binaries.push((
            BinaryUnit::of(b),
            all.tests,
            ignored.tests.into_iter().collect(),
        ));
    }
    Ok(out)
}

/// The enumeration build's selection: the lint allows first, then the shape
/// resolution's selection.
///
/// Prepended rather than appended, matching the process-isolated lane, and a
/// named function rather than two lines at the call site so the property is
/// testable without spawning cargo: the enumeration is assembled from exactly
/// one selection, so an allow that lives in it cannot be dropped on the way.
/// Not optional: enumeration COMPILES (`cargo test --no-run`), and a lint the
/// project's `-Dwarnings` turns into an error kills the build before any
/// diagnostic exists to filter.
///
/// One call per cargo resolution: under package mode the lane runs one cargo
/// command per package and the universe must be enumerated the same way - a
/// batched `-p a -p b` listing would catalogue binaries from a graph no run
/// produced.
pub(super) fn shape_enumeration_args(
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    config_args: Vec<String>,
) -> Vec<String> {
    let mut args = config_args;
    args.extend(cargo_selection_args(
        sweep,
        run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::Shape,
    ));
    args
}

#[cfg(test)]
mod universe_tests {
    #![allow(clippy::unwrap_used)]

    use super::super::super::selection::{PhaseSelection, SelectionPhase};
    use super::super::super::{FeatureOracle, LaneIdx, features};
    use super::super::fixtures::{listing_harness, planned};
    use super::{
        ResolutionRun, shape_enumeration_args, universe_from_binaries, universe_selectors,
    };
    use crate::config::Resolve;
    use crate::profile::{PlannedSweep, SweepDecl};

    #[test]
    fn enumeration_selection_carries_the_lint_allows() {
        let console = &crate::output::ConsoleSession::new();
        // The universe's `cargo test --no-run` compiles, so it is in the test
        // phase's class: a lint the project's `-Dwarnings` turns into an error
        // kills the build before any diagnostic exists to filter.
        let sweep = planned(SweepDecl {
            packages: vec!["pkg".into()],
            ..SweepDecl::default()
        });
        let allows = vec![
            "--config".to_owned(),
            "target.\"cfg(all())\".rustflags=[\"-A\",\"deprecated\"]".to_owned(),
        ];
        let run = planned_run(console, &sweep, None);
        let args = shape_enumeration_args(&sweep, &run, allows.clone());
        // Prepended, and the shape survives intact behind it.
        assert_eq!(args[..2], allows[..]);
        assert_eq!(args[2..], ["--resolve=workspace", "-p", "pkg"]);
        // An env-sink project passes none, and the selection is then the shape
        // alone - no empty-arg residue for cargo to choke on.
        assert_eq!(
            shape_enumeration_args(&sweep, &run, Vec::new()),
            ["--resolve=workspace", "-p", "pkg"]
        );
    }

    /// The lane's planned request for `resolution`, as the test selection
    /// builds it with no invocation override (a complete claim refuses `-p`).
    fn planned_run(
        console: &crate::output::ConsoleSession,
        sweep: &PlannedSweep,
        resolution: Option<&str>,
    ) -> ResolutionRun {
        let sel = PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            std::slice::from_ref(sweep),
            &[],
            &FeatureOracle::fixed(features::fixture::piners()),
        )
        .unwrap();
        sel.attempt(LaneIdx::new(0))
            .unwrap()
            .run_for(resolution)
            .unwrap()
            .clone()
    }

    /// Package mode enumerates one universe per package, each from the
    /// package's own request: its `-p` alone and only the tokens it routes -
    /// the same features its prebuild compiled.
    #[test]
    fn a_package_mode_universe_is_enumerated_from_the_planned_request() {
        let console = &crate::output::ConsoleSession::new();
        let sweep = planned(SweepDecl {
            packages: vec!["piners-vm".into(), "piners-strategy".into()],
            features: crate::profile::FeatureConfig {
                tokens: vec![
                    "piners-vm/opcode-counts".into(),
                    "piners-strategy/hotpath".into(),
                ],
                ..Default::default()
            },
            resolve: Resolve::Alone,
            ..SweepDecl::default()
        });
        let vm = shape_enumeration_args(
            &sweep,
            &planned_run(console, &sweep, Some("piners-vm")),
            Vec::new(),
        );
        assert!(vm.ends_with(&[
            "-p".to_owned(),
            "piners-vm".to_owned(),
            "--features".to_owned(),
            "piners-vm/opcode-counts".to_owned()
        ]));
        let strategy = shape_enumeration_args(
            &sweep,
            &planned_run(console, &sweep, Some("piners-strategy")),
            Vec::new(),
        );
        assert!(strategy.ends_with(&[
            "--features".to_owned(),
            "piners-vm/opcode-counts,piners-strategy/hotpath".to_owned()
        ]));
    }

    /// Two lanes of one build shape that select different targets: the
    /// shape's universe enumerates both lanes' selectors, so a `test = false`
    /// target either one names is in it. A doc-only lane contributes nothing.
    #[test]
    fn a_shapes_universe_enumerates_every_lanes_selectors() {
        let lane = |label: &str, targets: Vec<crate::profile::TargetSelector>| {
            planned(crate::profile::SweepDecl {
                label: label.into(),
                filters: crate::profile::LaneFilters {
                    targets,
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        let manual =
            crate::profile::TargetSelector::Test(crate::profile::TargetName::new("manual"));
        let sweeps = [
            lane("libs", vec![crate::profile::TargetSelector::Lib]),
            lane(
                "manual",
                vec![manual.clone(), crate::profile::TargetSelector::Lib],
            ),
            lane("plain", Vec::new()),
        ];
        let union = universe_selectors(&sweeps);
        assert_eq!(union.len(), 1, "one build shape");
        assert_eq!(
            union.values().next().unwrap(),
            &vec![crate::profile::TargetSelector::Lib, manual]
        );
    }

    /// Both universe listings run the harness under the lane's wrapper, with
    /// the wrapper's own arguments first. The harness lists only when the
    /// wrapper set the variable it needs.
    #[test]
    fn a_wrapped_lane_lists_its_universe_through_the_wrapper() {
        use std::os::unix::fs::PermissionsExt as _;
        let console = &crate::output::ConsoleSession::new();
        let (root, _, target, runtime) = listing_harness("universe_wrapper");
        let script = |name: &str, body: &str| {
            let path = root.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        };
        let inner = target.executable.clone();
        let mut needy = target;
        needy.executable = script(
            "needy",
            &format!("[ \"$UNDER_WRAPPER\" = yes ] || exit 1\nexec '{inner}' \"$@\"\n"),
        );
        let binaries = std::slice::from_ref(&needy);
        assert!(universe_from_binaries(console, binaries, &[], &runtime).is_err());

        let wrapper = script("wrap", "shift\nexport UNDER_WRAPPER=yes\nexec \"$@\"\n");
        let runtime = runtime.with_host_wrapper(Some(vec![wrapper, "--marker".to_owned()].into()));
        let u = universe_from_binaries(console, binaries, &[], &runtime).unwrap();
        assert_eq!(u.binaries[0].1, vec!["alpha".to_owned()]);
        assert!(u.binaries[0].2.is_empty());
    }

    /// The certifying universe lists every binary of the shape, a custom
    /// harness included.
    #[test]
    fn the_universe_lists_a_harness_false_target() {
        let console = &crate::output::ConsoleSession::new();
        let (_dir, _calls, target, runtime) = listing_harness("universe_harness_listing");
        let u =
            universe_from_binaries(console, std::slice::from_ref(&target), &[], &runtime).unwrap();
        assert_eq!(u.binaries[0].1, vec!["alpha".to_owned()]);
    }
}
