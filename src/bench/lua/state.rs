//! The State every script runs in: how it is built, the context its
//! builtins reach, and how a builtin raises through it.

use super::builtins::{
    lua_config, lua_fail, lua_filesize, lua_json_decode, lua_json_encode, lua_output,
    lua_page_cache, lua_read, lua_scratch, lua_since, lua_write,
};
use super::console::Console;
use super::host::{Abort, Host};
use super::launch::{lua_binary, lua_binary_with, lua_result_ok};
use super::modules::lua_require;
use super::script::Script;
use crate::output::ConsoleSession;
use ::dellingr::error::{Error, ErrorKind};
use ::dellingr::{RustFnHandle, State};
use std::sync::Arc;

/// The per-State context a builtin reaches through the State's user data.
pub(super) struct Ctx<H> {
    pub(super) host: H,
    pub(super) phase: Phase,
    pub(super) ok: RustFnHandle,
    pub(super) marks: Marks,
    pub(super) modules: Modules,
}

/// What `require` has done in this State: each module loaded, its export
/// anchored so it lives as long as the State; the chain being loaded, so a
/// cycle is refused naming it; and every name it was asked for that the
/// library holds, loaded or not, which the run records.
#[derive(Default)]
pub(super) struct Modules {
    pub(super) library: Option<Arc<crate::bench::library::Library>>,
    pub(super) loaded: std::collections::HashMap<String, Arc<::dellingr::Anchor>>,
    pub(super) loading: Vec<String>,
    pub(super) attempted: std::collections::BTreeSet<String>,
}

impl Modules {
    pub(super) fn of(script: &Script) -> Self {
        Self {
            library: script.library.clone(),
            ..Self::default()
        }
    }
}

/// Where the State is: what decides which builtins may run. A required
/// module's chunk runs at top level whatever phase asked for it; its
/// exported functions run in the phase that calls them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// A chunk's top level, the script's or a module's as `require` runs it:
    /// nothing launches, no handle is made, `since()` is refused. What runs
    /// there is declarations and computation over `config()` and `json`.
    TopLevel,
    /// Inside `validate()`, as soon as the params bind: what the top level
    /// may do, and no more.
    Validate,
    /// Inside `preflight()`, before anything is built: external programs
    /// only, no handle.
    Preflight,
    /// Inside `validate_built()`, once everything is built and before
    /// anything is measured: the build only, no handle.
    ValidateBuilt,
    /// Inside `bench()`: everything.
    Bench,
}

impl Phase {
    /// Where a refused builtin was called, for its message.
    pub(super) fn place(self) -> &'static str {
        match self {
            Self::TopLevel => {
                "at a chunk's top level (the script's, or a module's as require runs it)"
            }
            Self::Validate => "inside validate() or fstrim(), which only judge the params",
            Self::Preflight => "inside preflight(), before anything is built",
            Self::ValidateBuilt => "inside validate_built(), before anything is measured",
            Self::Bench => "inside bench()",
        }
    }
}

/// The values brokkr recognises by identity, held in the State's registry:
/// the one protected metatable every JSON array carries, and `json.null`.
#[derive(Clone)]
pub(super) struct Marks {
    pub(super) array: Arc<::dellingr::Anchor>,
    pub(super) null: Arc<::dellingr::Anchor>,
}

/// A State as every sample starts in, its builtins installed: the one setup
/// a sample and a name check share, so they resolve the same names.
pub(super) fn fresh_state<H: Host>(
    execution: Option<(&Script, ::dellingr::Interrupt, &ConsoleSession)>,
) -> Result<(Box<State>, RustFnHandle, Marks), Error> {
    let mut builder = State::builder();
    if let Some((script, interrupt, console)) = execution {
        builder = builder.interrupt(interrupt).callbacks(Box::new(Console {
            console: console.clone(),
            program: script.program.clone(),
            lines: script.lines.clone(),
        }));
    }
    // dellingr's cost budget meters game actions and leaves structural loops
    // free, even `while true do end`. A finite cost or elapsed-time ceiling
    // would also refuse valid bench work. The VM interrupt follows the host's
    // stop request. A separate fuel mechanism belongs in dellingr.
    let mut state = builder.build();
    let (ok, marks) = install::<H>(&mut state)?;
    Ok((state, ok, marks))
}

/// The builtins, as globals (so dellingr names them in errors), the `json`
/// table and the `record` table. Returns the handle of `result:ok` and the
/// anchored marks.
fn install<H: Host>(state: &mut State) -> Result<(RustFnHandle, Marks), Error> {
    let builtins: [(&str, ::dellingr::RustFunc); 12] = [
        ("page_cache", lua_page_cache::<H>),
        ("require", lua_require::<H>),
        ("binary", lua_binary::<H>),
        ("binary_with", lua_binary_with::<H>),
        ("since", lua_since::<H>),
        ("fail", lua_fail::<H>),
        ("output", lua_output::<H>),
        ("scratch", lua_scratch::<H>),
        ("config", lua_config::<H>),
        ("read", lua_read::<H>),
        ("write", lua_write::<H>),
        ("filesize", lua_filesize::<H>),
    ];
    for (name, function) in builtins {
        let handle = state.add_rust_fn(name, function)?;
        state.push_rust_fn(handle)?;
        state.set_global(name)?;
    }
    state.new_table()?;
    let table = top(state);
    let functions: [(&str, ::dellingr::RustFunc); 2] = [
        ("encode", lua_json_encode::<H>),
        ("decode", lua_json_decode::<H>),
    ];
    for (name, function) in functions {
        let handle = state.add_rust_fn(name, function)?;
        state.push_string(name)?;
        state.push_rust_fn(handle)?;
        state.set_table_raw(table)?;
    }
    // The array metatable and json.null: each a table only brokkr holds a
    // reference to, behind a protected metatable a script cannot read or
    // replace.
    protected_metatable(state)?;
    let array = Arc::new(state.anchor()?);
    state.push_string("null")?;
    state.new_table()?;
    let null = top(state);
    protected_metatable(state)?;
    state.set_metatable_of(null)?;
    let null = Arc::new(state.anchor_at(null)?);
    state.set_table_raw(table)?;
    state.set_global("json")?;
    state.new_table()?;
    state.set_global("record")?;
    let ok = state.add_rust_fn("ok", lua_result_ok::<H>)?;
    Ok((ok, Marks { array, null }))
}

/// Push a fresh empty metatable with `__metatable` false: `getmetatable`
/// answers false and `setmetatable` refuses on whatever carries it.
pub(super) fn protected_metatable(state: &mut State) -> Result<(), Error> {
    state.new_table()?;
    let meta = top(state);
    state.push_string("__metatable")?;
    state.push_boolean(false)?;
    state.set_table_raw(meta)
}

pub(super) fn ctx<H: Host>(state: &mut State) -> Option<&mut Ctx<H>> {
    state
        .user_data_mut::<Option<Ctx<H>>>()
        .and_then(Option::as_mut)
}

/// Raise `abort` through Lua.
pub(super) fn raise(state: &State, abort: Abort) -> Error {
    state.error(ErrorKind::HostError(Box::new(abort)))
}

pub(super) fn raise_failed(state: &State, why: String) -> Error {
    raise(state, Abort::Failed(why))
}

/// Every builtin's first step but `print`'s: a pending stop ends the sample
/// here, the one place a script spinning in Lua meets it.
pub(super) fn stop_first<H: Host>(state: &mut State) -> Result<(), Error> {
    let stopped = match ctx::<H>(state) {
        Some(ctx) => ctx.host.stop(),
        None => Err(Abort::Failed("no bench context".into())),
    };
    stopped.map_err(|abort| raise(state, abort))
}

pub(super) fn top(state: &State) -> isize {
    isize::try_from(state.get_top()).unwrap_or(isize::MAX)
}
