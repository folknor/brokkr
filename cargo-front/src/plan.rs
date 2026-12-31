//! Where cargo will put each unit, asked before anything is built.

use anyhow::Context as _;
use brokkr_build_plan::{Dep, Mode, Output, Plan, Unit as PlannedUnit};
use cargo::compiler::{BuildContext, BuildRunner, CompileMode, Unit};
use cargo::util::CargoResult;

use crate::domain::{Selection, kind};
use crate::lto;

/// A unit's incremental state, beside its `out` and `fingerprint`.
pub const INCREMENTAL: &str = "incremental";

/// The plan for what `bcx` still holds after the selection.
///
/// The runner made here compiles nothing. It is dropped on return, since it
/// and the one that builds both take cargo's lock on the build directory.
pub fn make(bcx: &BuildContext<'_, '_>, selection: Selection) -> CargoResult<Plan> {
    let mut runner = BuildRunner::new(bcx)?;
    runner.lto = lto::generate(bcx)?;
    runner.prepare_units()?;
    let mut units = bcx
        .unit_graph
        .keys()
        .map(|unit| planned(bcx, &runner, unit))
        .collect::<CargoResult<Vec<_>>>()?;
    units.sort_unstable_by_key(|unit| unit.index);
    let mut roots: Vec<u64> = bcx
        .roots
        .iter()
        .map(|root| bcx.unit_to_index[root].0)
        .collect();
    roots.sort_unstable();
    roots.dedup();
    Ok(Plan {
        cargo: cargo::version().to_string(),
        rustc: bcx.rustc().verbose_version.clone(),
        domain_roots: selection.domain_roots,
        domain_units: selection.domain_units,
        widened: selection.widened,
        unmatched: selection.unmatched,
        roots,
        units,
    })
}

fn planned(
    bcx: &BuildContext<'_, '_>,
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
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
            })
            .collect(),
    })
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
