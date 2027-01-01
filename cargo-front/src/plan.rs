//! Where cargo will put each unit, asked before anything is built.

use anyhow::Context as _;
use brokkr_build_plan::{Dep, DepKind, Mode, Operation, Output, Plan, Unit as PlannedUnit};
use cargo::compiler::unit_graph::UnitDep;
use cargo::compiler::{BuildContext, BuildRunner, CompileMode, Unit};
use cargo::util::CargoResult;

use crate::domain::{Selection, kind};
use crate::lto;

/// A unit's incremental state, beside its `out` and `fingerprint`.
pub const INCREMENTAL: &str = "incremental";

/// The plan for what `bcx` still holds after the selection.
///
/// The runner made here compiles nothing. Drop it after checking inputs, since it
/// and the one that builds both take cargo's lock on the build directory.
pub fn make<'a, 'g>(
    bcx: &'a BuildContext<'a, 'g>,
    selection: &Selection,
    operation: &Operation,
) -> CargoResult<(Plan, BuildRunner<'a, 'g>)> {
    let mut runner = BuildRunner::new(bcx)?;
    runner.lto = lto::generate(bcx)?;
    runner.prepare_units()?;
    let mut units = bcx
        .unit_graph
        .keys()
        .map(|unit| planned(bcx, &runner, unit, operation))
        .collect::<CargoResult<Vec<_>>>()?;
    units.sort_unstable_by_key(|unit| unit.index);
    let mut roots: Vec<u64> = selection
        .roots
        .iter()
        .map(|root| bcx.unit_to_index[root].0)
        .collect();
    roots.sort_unstable();
    roots.dedup();
    Ok((
        Plan {
            cargo: cargo::version().to_string(),
            rustc: bcx.rustc().verbose_version.clone(),
            domain_roots: selection.domain_roots,
            domain_units: selection.domain_units,
            widened: selection.widened,
            unmatched: selection.unmatched.clone(),
            roots,
            units,
        },
        runner,
    ))
}

fn planned(
    bcx: &BuildContext<'_, '_>,
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    operation: &Operation,
) -> CargoResult<PlannedUnit> {
    let files = runner.files();
    let fingerprint = files.fingerprint_dir(unit);
    let dir = fingerprint
        .parent()
        .context("cargo gave a unit no directory")?
        .to_path_buf();
    let compiled = matches!(
        unit.mode,
        CompileMode::Build | CompileMode::Test | CompileMode::Check { .. }
    );
    Ok(PlannedUnit {
        index: bcx.unit_to_index[unit].0,
        package_id: unit.pkg.package_id().to_spec().to_string(),
        package: unit.pkg.name().to_string(),
        target: unit.target.name().to_owned(),
        kind: kind(unit),
        mode: mode(unit.mode),
        platform: bcx.target_data.short_name(&unit.kind).to_owned(),
        std: unit.is_std,
        profile: unit.profile.name.to_string(),
        features: unit.features.iter().map(ToString::to_string).collect(),
        hash: files.unit_hash(unit),
        shared_dir: files.metadata(unit).pkg_dir().is_none(),
        incremental: (compiled && unit.profile.incremental).then(|| dir.join(INCREMENTAL)),
        doc_variant: (unit.mode == CompileMode::Doc
            && matches!(
                operation,
                Operation::Doc {
                    diagnostics: true,
                    ..
                }
            ))
        .then(|| {
            // Cargo omits the entire rustdocflags list from the unit ID
            // when a path remap is present. Keep --check distinct even then.
            let hash =
                cargo::util::short_hash(&(files.metadata(unit).unit_id(), &unit.rustdocflags));
            dir.with_file_name(hash)
        }),
        dir,
        outputs: runner
            .outputs(unit)?
            .iter()
            .map(|output| Output {
                path: output.path.clone(),
                uplifted: output.hardlink.clone(),
            })
            .collect(),
        deps: bcx.unit_graph[unit]
            .iter()
            .map(|dep| Dep {
                unit: bcx.unit_to_index[&dep.unit].0,
                name: dep.extern_crate_name.to_string(),
                kinds: dep_kinds(dep),
            })
            .collect(),
    })
}

/// Which tables of the dependent's manifest the edge comes from.
fn dep_kinds(dep: &UnitDep) -> Vec<DepKind> {
    let declared = dep.manifest_deps.0.as_deref().unwrap_or_default();
    [
        (
            cargo::workspace::dependency::DepKind::Normal,
            DepKind::Normal,
        ),
        (
            cargo::workspace::dependency::DepKind::Development,
            DepKind::Dev,
        ),
        (cargo::workspace::dependency::DepKind::Build, DepKind::Build),
    ]
    .into_iter()
    .filter(|(cargos, _)| declared.iter().any(|dep| dep.kind() == *cargos))
    .map(|(_, kind)| kind)
    .collect()
}

fn mode(mode: CompileMode) -> Mode {
    match mode {
        CompileMode::Build => Mode::Build,
        CompileMode::Test => Mode::Test,
        CompileMode::Check { test: false } => Mode::Check,
        CompileMode::Check { test: true } => Mode::CheckTest,
        CompileMode::Doc => Mode::Doc,
        CompileMode::Doctest => Mode::Doctest,
        CompileMode::Docscrape => Mode::DocScrape,
        CompileMode::RunCustomBuild => Mode::RunBuildScript,
    }
}
