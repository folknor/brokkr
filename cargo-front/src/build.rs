//! One request from start to end.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use brokkr_build_plan::{
    Action, Launch, Outcome, Request,
    timing::{OUTCOME, Timings, now},
};
use cargo::GlobalContext;
use cargo::compiler::{BuildContext, BuildRunner, Executor, UnitInterner};
use cargo::context::WarningHandling;
use cargo::ops;
use cargo::util::CargoResult;

use crate::domain::Selection;
use crate::watch::{self, Watch};
use crate::{domain, environment, launch, plan};

/// Do what `request` asks and write the outcome. `false` means cargo or a
/// compiler failed and has said why. An error is the front end's own.
pub fn run(request: &Request) -> anyhow::Result<bool> {
    // Files from an earlier build must not pass for this one's if it is killed.
    for path in [&request.plan, &request.outcome] {
        remove(path)?;
    }
    environment::prepare(request)?;
    // Cargo's own program does this for the git repositories in its home.
    // SAFETY: no other thread uses libgit2 yet.
    unsafe { git2::opts::set_verify_owner_validation(false) }?;
    let mut gctx = GlobalContext::default()?;
    let mut outcome = Outcome {
        timings: request.outcome.ends_with(OUTCOME).then(|| Timings {
            planning: (now(), 0),
            compilers: Vec::new(),
        }),
        error: None,
        compiled: Vec::new(),
        programs: Vec::new(),
        doctests: Vec::new(),
    };
    if let Err(error) =
        domain::configure(&mut gctx, request).and_then(|()| build(&gctx, request, &mut outcome))
    {
        if let Some(t) = &mut outcome.timings
            && t.planning.1 == 0
        {
            t.planning.1 = now();
        }
        cargo::display_error(&error, &mut gctx.shell());
        outcome.error = Some(format!("{error:#}"));
    }
    brokkr_build_plan::write(&request.outcome, &outcome)?;
    Ok(outcome.error.is_none())
}

fn remove(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// `ops::compile`, with the selection and the plan between its two halves.
///
/// It leaves out cargo's record of when it last used the target directory.
/// Cargo's own cleanup goes by that record, and this directory is brokkr's to
/// clean.
fn build(gctx: &GlobalContext, request: &Request, outcome: &mut Outcome) -> CargoResult<()> {
    // Live attempts under one hold can overlap. Serialize documentation
    // through save, including the gap between Cargo's two directory locks.
    let _docs_lock = if request.action == Action::Compile
        && matches!(request.operation, brokkr_build_plan::Operation::Doc { .. })
    {
        std::fs::create_dir_all(&request.target_dir)?;
        let dir = std::fs::File::open(&request.target_dir)?;
        dir.lock()?;
        Some(dir)
    } else {
        None
    };
    let ws = domain::workspace(gctx, request)?;
    let options = domain::options(gctx, request)?;
    let manifests = cargo::diagnostics::passes::emit_parse_diagnostics(
        &ws,
        cargo::diagnostics::rules::PARSE_PASS_RULES,
    )?;
    let interner = UnitInterner::new();
    let mut bcx = ops::create_bcx(&ws, &options, &interner, None)?;
    let selection = domain::select(&mut bcx, &request.domain, &request.select)?;
    let (plan, runner) = plan::make(&bcx, &selection, &request.operation)?;
    brokkr_build_plan::write(&request.plan, &plan)?;
    if let Some(t) = &mut outcome.timings {
        t.planning.1 = now();
    }
    if request.action != Action::Compile {
        return Ok(());
    }
    let mut cache = crate::freshness::Cache::new();
    let mut docs = crate::docs::Variants::new(&runner, &plan)?;
    docs.restore(&request.target_dir)?;
    let inputs = crate::freshness::Inputs::check(&runner, &request.operation, &mut cache)?;
    drop(runner);
    let watch = Arc::new(Watch::new(&plan, outcome.timings.take()));
    let executor: Arc<dyn Executor> = Arc::<Watch>::clone(&watch);
    let built = watch::run(|| compile(&bcx, &selection, &executor));
    // A failed build has compiled something too.
    (outcome.compiled, outcome.timings) = watch.finish();
    if built.is_ok() {
        for input in inputs {
            input.finish(gctx, &mut cache)?;
        }
    }
    docs.save(built.is_ok())?;
    let built = built?;
    if gctx.warning_handling()? == WarningHandling::Deny
        && built.lint_warnings + manifests.lint_warning_count > 0
    {
        anyhow::bail!("warnings are denied by `build.warnings` configuration");
    }
    outcome.programs = built.programs;
    outcome.doctests = built.doctests;
    Ok(())
}

struct Built {
    lint_warnings: usize,
    programs: Vec<Launch>,
    doctests: Vec<Launch>,
}

fn compile(
    bcx: &BuildContext<'_, '_>,
    selection: &Selection,
    executor: &Arc<dyn Executor>,
) -> CargoResult<Built> {
    let mut runner = BuildRunner::new(bcx)?;
    // Cargo reports the unused dependencies of its roots. These weren't asked
    // for, and the whole domain wouldn't judge them by this unit.
    for package in &selection.borrowed {
        runner.unused_dep_state.states.shift_remove(package);
    }
    let compilation = runner.compile(executor)?;
    Ok(Built {
        lint_warnings: compilation.lint_warning_count,
        programs: launch::programs(bcx, selection, &compilation)?,
        doctests: launch::doctests(bcx, &compilation)?,
    })
}
