//! `require`: a library module loaded once per State.

use super::args::string_arg;
use super::host::Host;
use super::state::{Phase, ctx, raise_failed, stop_first};
use ::dellingr::error::Error;
use ::dellingr::{ArgCount, LuaType, RetCount, State};
use std::sync::Arc;

/// `require(name)`: the export of the library module `name`, loaded on its
/// first `require` in this State, its chunk at top level, and cached
/// for every later one. A module returns exactly one non-nil value; a cycle
/// is refused naming its chain; a module's own error comes back unchanged.
pub(super) fn lua_require<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    let name = string_arg(state, 1, "require")?;
    if !crate::bench::library::is_module_name(&name) {
        return Err(raise_failed(
            state,
            format!(
                "require({name:?}): a module name is dot-separated segments of letters, digits \
                 and _, the module's path under bench_lib without .lua"
            ),
        ));
    }
    let program = match find_module::<H>(state, &name) {
        Ok(Found::Loaded(export)) => {
            state.push_anchor(&export)?;
            return Ok(1);
        }
        Ok(Found::Load(program)) => program,
        Err(why) => return Err(raise_failed(state, why)),
    };
    // A module's chunk runs at top level whatever phase asked for it, so its
    // initialization is the same in every phase; its exported functions run
    // in the phase that later calls them.
    let caller = ctx::<H>(state).map(|c| std::mem::replace(&mut c.phase, Phase::TopLevel));
    let base = state.get_top();
    let ran = state
        .load(&program)
        .and_then(|()| state.call(ArgCount::Fixed(0), RetCount::All));
    if let Some(ctx) = ctx::<H>(state) {
        ctx.modules.loading.pop();
        if let Some(caller) = caller {
            ctx.phase = caller;
        }
    }
    ran?;
    let returned = state.get_top().saturating_sub(base);
    if returned != 1 || state.typ(-1) == LuaType::Nil {
        return Err(raise_failed(
            state,
            format!(
                "require({name:?}): the module returned {returned} value{}: a module returns \
                 exactly one non-nil value, its export",
                if returned == 1 { " (nil)" } else { "s" }
            ),
        ));
    }
    let export = Arc::new(state.anchor()?);
    state.push_anchor(&export)?;
    if let Some(ctx) = ctx::<H>(state) {
        ctx.modules.loaded.insert(name, export);
    }
    Ok(1)
}

/// What `require(name)` finds in this State's context.
enum Found {
    /// Loaded before: its export.
    Loaded(Arc<::dellingr::Anchor>),
    /// To load now: its compiled chunk, the name recorded as attempted and
    /// pushed on the loading chain.
    Load(::dellingr::Program),
}

fn find_module<H: Host>(state: &mut State, name: &str) -> Result<Found, String> {
    let Some(context) = ctx::<H>(state) else {
        return Err("require(): no bench context".into());
    };
    let modules = &mut context.modules;
    if let Some(export) = modules.loaded.get(name) {
        return Ok(Found::Loaded(Arc::clone(export)));
    }
    if modules.loading.iter().any(|loading| loading == name) {
        return Err(format!(
            "require({name:?}): a cycle, {} -> {name}",
            modules.loading.join(" -> ")
        ));
    }
    let Some(library) = modules.library.clone() else {
        return Err(format!(
            "require({name:?}): no bench_lib is configured: set bench_lib = \"dir\" in \
             brokkr.toml to the directory the modules live in"
        ));
    };
    let Some(module) = library.modules.get(name) else {
        if let Some(issue) = library.incomplete_for(name) {
            return Err(format!(
                "require({name:?}): could not finish reading bench_lib at {}: {}",
                crate::output::path(&issue.path),
                issue.problem
            ));
        }
        return Err(format!(
            "require({name:?}): bench_lib {} holds no module {name}",
            crate::output::path(&library.dir)
        ));
    };
    modules.attempted.insert(name.to_owned());
    match &module.compiled {
        Ok(script) => {
            modules.loading.push(name.to_owned());
            Ok(Found::Load(script.program.clone()))
        }
        Err(error) => Err(format!(
            "require({name:?}): {} does not compile: {error}",
            crate::output::path(&module.path)
        )),
    }
}
