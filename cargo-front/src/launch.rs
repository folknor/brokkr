//! How to start what was built. `cargo test` compiles from roots it picks
//! itself, so brokkr starts test programs and doctests, with the commands cargo
//! would have used.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use brokkr_build_plan::Launch;
use cargo::compiler::{BuildContext, Compilation, Doctest, Unit, UnitOutput};
use cargo::util::{CargoResult, add_path_args};
use cargo::workspace::profiles::PanicStrategy;
use cargo_util::ProcessBuilder;

use crate::domain::Selection;

/// The selected roots that are programs, tests included. Cargo also lists a
/// program that was only checked or documented, with whatever file that made.
pub fn programs(
    bcx: &BuildContext<'_, '_>,
    selection: &Selection,
    compilation: &Compilation<'_>,
) -> CargoResult<Vec<Launch>> {
    let mut launches = compilation
        .tests
        .iter()
        .chain(&compilation.binaries)
        .filter(|output| {
            output.unit.mode.generates_executable() && selection.roots.contains(&output.unit)
        })
        .map(|output| {
            let UnitOutput {
                unit,
                path,
                script_metas,
                env,
            } = output;
            let mut cmd =
                compilation.target_process(path, unit.kind, &unit.pkg, script_metas.as_ref())?;
            for (name, value) in env {
                cmd.env(name, value);
            }
            launch(bcx, unit, path.clone(), &cmd)
        })
        .collect::<CargoResult<Vec<_>>>()?;
    launches.sort_by_key(|launch| launch.unit);
    Ok(launches)
}

/// The selected libraries' doctests: cargo's private `run_doc_tests` up to the
/// point where it starts rustdoc.
pub fn doctests(
    bcx: &BuildContext<'_, '_>,
    compilation: &Compilation<'_>,
) -> CargoResult<Vec<Launch>> {
    let mut launches = compilation
        .to_doc_test
        .iter()
        .map(|doctest| {
            let cmd = doctest_process(bcx, compilation, doctest)?;
            let unit = &doctest.unit;
            let source = unit
                .target
                .src_path()
                .path()
                .context("a doctest without a source file")?;
            launch(bcx, unit, source.to_owned(), &cmd)
        })
        .collect::<CargoResult<Vec<_>>>()?;
    launches.sort_by_key(|launch| launch.unit);
    Ok(launches)
}

fn doctest_process(
    bcx: &BuildContext<'_, '_>,
    compilation: &Compilation<'_>,
    doctest: &Doctest,
) -> CargoResult<ProcessBuilder> {
    let Doctest {
        unit,
        args,
        unstable_opts,
        linker,
        script_metas,
        env,
    } = doctest;
    let mut cmd = compilation.rustdoc_process(unit, script_metas.as_ref())?;
    for (name, value) in env {
        cmd.env(name, value);
    }
    cmd.arg("--crate-name").arg(unit.target.crate_name());
    cmd.arg("--test");
    add_path_args(bcx.ws, unit, &mut cmd);
    cmd.arg("--test-run-directory").arg(unit.pkg.root());
    unit.kind.add_target_arg(&mut cmd);
    if let Some((runtool, runtool_args)) = compilation.target_runner(unit.kind) {
        cmd.arg("--test-runtool").arg(runtool);
        for arg in runtool_args {
            cmd.arg("--test-runtool-arg").arg(arg);
        }
    }
    if let Some(linker) = linker {
        let mut arg = OsString::from("linker=");
        arg.push(linker);
        cmd.arg("-C").arg(arg);
    }
    if unit.profile.panic != PanicStrategy::Unwind {
        cmd.arg("-C").arg(format!("panic={}", unit.profile.panic));
    }
    for dir in &compilation.native_dirs {
        cmd.arg("-L").arg(dir);
    }
    cmd.args(unit.pkg.manifest().lint_rustflags());
    cmd.args(args);
    if *unstable_opts {
        cmd.arg("-Zunstable-options");
    }
    Ok(cmd)
}

fn launch(
    bcx: &BuildContext<'_, '_>,
    unit: &Unit,
    subject: PathBuf,
    cmd: &ProcessBuilder,
) -> CargoResult<Launch> {
    Ok(Launch {
        unit: bcx.unit_to_index[unit].0,
        subject,
        argv: std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .map(|arg| text(arg))
            .collect::<CargoResult<_>>()?,
        cwd: cmd
            .get_cwd()
            .map_or_else(|| bcx.gctx.cwd().to_owned(), Path::to_owned),
        env: cmd
            .get_envs()
            .iter()
            .map(|(name, value)| Ok((name.clone(), value.as_deref().map(text).transpose()?)))
            .collect::<CargoResult<_>>()?,
    })
}

fn text(value: &OsStr) -> CargoResult<String> {
    value
        .to_str()
        .map(str::to_owned)
        .with_context(|| format!("{} is not UTF-8", value.display()))
}
