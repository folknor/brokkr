//! The builtins but `require` and the launches, which have files of their
//! own.

use super::CacheMode;
use super::args::{handle_arg, string_arg, text_at};
use super::extract::{Expansion, value_at};
use super::gate::{require_bench, require_git, with_iteration, with_launch};
use super::host::{Abort, HandleRef, Host, IterationEffects};
use super::state::{Phase, ctx, raise, raise_failed, stop_first, top};
use super::values::{marks, push_handle, push_value};
use crate::bench::json;
use ::dellingr::error::Error;
use ::dellingr::{LuaType, State};

pub(super) fn lua_since<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    let sha = string_arg(state, 1, "since")?;
    require_git::<H>(state, "since")?;
    let answer = with_launch::<H, _>(state, "since", |host| host.since(&sha))?;
    match answer {
        Ok(yes) => {
            state.push_boolean(yes)?;
            Ok(1)
        }
        Err(abort) => Err(raise(state, abort)),
    }
}

pub(super) fn lua_fail<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    let reason = if top(state) >= 1 && state.typ(1) == LuaType::String {
        text_at(state, 1, "fail()'s reason")?
    } else if top(state) >= 1 && state.typ(1) == LuaType::Number {
        String::from_utf8_lossy(&state.tostring_bytes(1)?).into_owned()
    } else {
        String::new()
    };
    let reason = if reason.trim().is_empty() {
        "fail() called without a reason".to_owned()
    } else {
        reason
    };
    Err(raise(state, Abort::Fail(reason)))
}

pub(super) fn lua_output<H: Host>(state: &mut State) -> Result<u8, Error> {
    make_handle::<H>(state, "output", |host, name| host.output(name))
}

pub(super) fn lua_scratch<H: Host>(state: &mut State) -> Result<u8, Error> {
    make_handle::<H>(state, "scratch", |host, name| host.scratch(name))
}

fn make_handle<H: Host>(
    state: &mut State,
    function: &str,
    make: impl FnOnce(&mut dyn IterationEffects, &str) -> Result<HandleRef, Abort>,
) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    require_bench::<H>(state, function)?;
    let name = string_arg(state, 1, function)?;
    let made = with_iteration::<H, _>(state, function, |host| make(host, &name))?;
    let handle = made.map_err(|abort| raise(state, abort))?;
    push_handle(state, &handle)?;
    Ok(1)
}

/// `config()`: a fresh copy of the resolved config each call.
pub(super) fn lua_config<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    let view = match ctx::<H>(state) {
        Some(ctx) => ctx.host.config(),
        None => Err(Abort::Failed("config(): no bench context".into())),
    };
    let view = view.map_err(|abort| raise(state, abort))?;
    let marks = marks::<H>(state)?;
    push_value(state, &view, &marks)?;
    Ok(1)
}

/// `read(h)`: the whole file a handle names, as a string.
pub(super) fn lua_read<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    require_bench::<H>(state, "read")?;
    let handle = handle_arg(state, 1, "read")?;
    let read = with_iteration::<H, _>(state, "read", |host| host.read(handle))?;
    let bytes = read.map_err(|abort| raise(state, abort))?;
    state.push_bytes(&bytes)?;
    Ok(1)
}

/// `write(h, data)`: an output's file replaced by `data`.
pub(super) fn lua_write<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    require_bench::<H>(state, "write")?;
    let handle = handle_arg(state, 1, "write")?;
    if state.typ(2) != LuaType::String {
        return Err(raise_failed(
            state,
            format!(
                "write()'s argument 2 is a {}: expected a string",
                state.typ(2).as_str()
            ),
        ));
    }
    let contents = state.to_bytes(2)?.to_vec();
    let written = with_iteration::<H, _>(state, "write", |host| host.write(handle, &contents))?;
    written.map_err(|abort| raise(state, abort))?;
    Ok(0)
}

/// `filesize(h)`: the size in bytes of the file a handle names.
pub(super) fn lua_filesize<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    require_bench::<H>(state, "filesize")?;
    let handle = handle_arg(state, 1, "filesize")?;
    let size = with_iteration::<H, _>(state, "filesize", |host| host.filesize(handle))?;
    let size = size.map_err(|abort| raise(state, abort))?;
    if size > json::EXACT_INTEGER {
        return Err(raise_failed(
            state,
            format!(
                "filesize(): {size} bytes is past 2^53, which a Lua number cannot hold exactly"
            ),
        ));
    }
    #[allow(clippy::cast_precision_loss)] // At most 2^53, exact.
    state.push_number(size as f64)?;
    Ok(1)
}

/// `page_cache(path, mode)`: nil when a bound input's detectable
/// prerequisites for preparing it `"cold"` or `"warm"` hold, else why not.
/// Inside `preflight()` alone, which has paths, not handles.
pub(super) fn lua_page_cache<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    let phase = ctx::<H>(state).map(|c| c.phase);
    if phase != Some(Phase::Preflight) {
        let place = phase.map_or("at a chunk's top level", Phase::place);
        return Err(raise_failed(
            state,
            format!(
                "page_cache() is only available inside preflight(), not {place}: inside bench() \
                 a call prepares its inputs with cold = {{...}} and warm = {{...}}"
            ),
        ));
    }
    if state.typ(1) != LuaType::String {
        return Err(raise_failed(
            state,
            format!(
                "page_cache()'s argument 1 is a {}: expected a bound input's path",
                state.typ(1).as_str()
            ),
        ));
    }
    let path = text_at(state, 1, "page_cache()'s path")?;
    let mode = match (state.typ(2) == LuaType::String)
        .then(|| text_at(state, 2, "page_cache()'s mode"))
        .transpose()?
        .as_deref()
    {
        Some("cold") => CacheMode::Cold,
        Some("warm") => CacheMode::Warm,
        _ => {
            return Err(raise_failed(
                state,
                "page_cache()'s argument 2 is the mode: \"cold\" or \"warm\"".to_owned(),
            ));
        }
    };
    let answer = match ctx::<H>(state).and_then(|ctx| ctx.host.preflight_effects()) {
        Some(host) => host.page_cache(&path, mode),
        None => Err(Abort::Failed("page_cache(): no preflight host".into())),
    };
    match answer.map_err(|abort| raise(state, abort))? {
        None => state.push_nil()?,
        Some(why) => state.push_bytes(why.as_bytes())?,
    }
    Ok(1)
}

/// `json.encode(v)`: `v` as compact JSON text.
pub(super) fn lua_json_encode<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    if top(state) < 1 {
        state.push_nil()?;
    }
    let marks = marks::<H>(state)?;
    let refused =
        |state: &State, why: String| raise_failed(state, format!("json.encode(): the value {why}"));
    let mut budget = Expansion::new(json::MAX_ENCODED);
    let value = value_at(state, 1, 1, &marks, &mut budget).map_err(|why| refused(state, why))?;
    let text = json::encode(&value).map_err(|why| refused(state, why))?;
    state.push_bytes(&text)?;
    Ok(1)
}

/// `json.decode(s)`: one JSON document as Lua values, every array carrying
/// the array metatable and every null `json.null`.
pub(super) fn lua_json_decode<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    if state.typ(1) != LuaType::String {
        return Err(raise_failed(
            state,
            format!(
                "json.decode()'s argument is a {}: expected a string",
                state.typ(1).as_str()
            ),
        ));
    }
    let text = state.to_bytes(1)?.to_vec();
    let value =
        json::decode(&text).map_err(|why| raise_failed(state, format!("json.decode(): {why}")))?;
    let marks = marks::<H>(state)?;
    push_value(state, &value, &marks)?;
    Ok(1)
}
