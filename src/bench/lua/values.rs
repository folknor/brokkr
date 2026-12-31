//! Values pushed into a State, and the tables brokkr recognises there by
//! identity.

use super::host::{HandleRef, Host, Value};
use super::state::{Marks, ctx, protected_metatable, raise_failed, top};
use ::dellingr::error::Error;
use ::dellingr::{LuaType, State};

/// The metatable key a handle carries its index under.
pub(super) const HANDLE_MARK: &str = "__brokkr_handle";

/// A handle's table: `path`, and its index in a protected metatable of its
/// own, under [`HANDLE_MARK`].
pub(super) fn push_handle(state: &mut State, handle: &HandleRef) -> Result<(), Error> {
    state.new_table()?;
    let table = top(state);
    state.push_string("path")?;
    state.push_string(&handle.path)?;
    state.set_table_raw(table)?;
    protected_metatable(state)?;
    let meta = top(state);
    state.push_string(HANDLE_MARK)?;
    state.push_number(f64::from(u32::try_from(handle.index).unwrap_or(u32::MAX)))?;
    state.set_table_raw(meta)?;
    state.set_metatable_of(table)
}

/// The marks, for a builtin.
pub(super) fn marks<H: Host>(state: &mut State) -> Result<Marks, Error> {
    match ctx::<H>(state) {
        Some(ctx) => Ok(ctx.marks.clone()),
        None => Err(raise_failed(state, "no bench context".into())),
    }
}

/// Push `value` as a fresh Lua value. A list carries the JSON array
/// metatable, so an empty one stays a list; a null is `json.null`.
pub(super) fn push_value(state: &mut State, value: &Value, marks: &Marks) -> Result<(), Error> {
    match value {
        Value::Null => state.push_anchor(&marks.null),
        Value::Bool(b) => state.push_boolean(*b),
        Value::Number(n) => state.push_number(*n),
        Value::Text(text) => state.push_string(text),
        Value::Handle(handle) => push_handle(state, handle),
        Value::List(items) => {
            state.new_table()?;
            let table = top(state);
            for (i, item) in items.iter().enumerate() {
                #[allow(clippy::cast_precision_loss)] // A list is far shorter than 2^53.
                state.push_number((i + 1) as f64)?;
                push_value(state, item, marks)?;
                state.set_table_raw(table)?;
            }
            state.push_anchor(&marks.array)?;
            state.set_metatable_of(table)
        }
        Value::Table(fields) => {
            state.new_table()?;
            let table = top(state);
            for (key, item) in fields {
                state.push_string(key)?;
                push_value(state, item, marks)?;
                state.set_table_raw(table)?;
            }
            Ok(())
        }
    }
}

/// What a table is to brokkr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Marker {
    Plain,
    Handle(usize),
    Array,
    Null,
}

/// What the value at `idx` (absolute) is, from its real metatable read raw:
/// a handle by the index its own metatable holds, an array by carrying the
/// anchored array metatable, a null by being the anchored `json.null`. Only
/// a table is ever anything but plain.
pub(super) fn marker(
    state: &mut State,
    idx: isize,
    marks: Option<&Marks>,
) -> Result<Marker, Error> {
    if state.typ(idx) != LuaType::Table {
        return Ok(Marker::Plain);
    }
    if let Some(marks) = marks {
        state.push_anchor(&marks.null)?;
        let null = state.raw_equal(idx, -1);
        state.pop(1)?;
        if null {
            return Ok(Marker::Null);
        }
    }
    state.get_metatable_of(idx)?;
    if state.typ(-1) != LuaType::Table {
        state.pop(1)?;
        return Ok(Marker::Plain);
    }
    let meta = top(state);
    if let Some(marks) = marks {
        state.push_anchor(&marks.array)?;
        let array = state.raw_equal(meta, -1);
        state.pop(1)?;
        if array {
            state.pop(1)?;
            return Ok(Marker::Array);
        }
    }
    state.push_string(HANDLE_MARK)?;
    state.get_table_raw(meta)?;
    let handle = match state.typ(-1) {
        LuaType::Nil => None,
        LuaType::Number => Some(exact_index(state.to_number(-1)?)),
        _ => Some(None),
    };
    state.pop(2)?;
    match handle {
        None => Ok(Marker::Plain),
        Some(Some(index)) => Ok(Marker::Handle(index)),
        Some(None) => Err(raise_failed(
            state,
            "a table whose metatable carries a malformed handle index".into(),
        )),
    }
}

/// An exact non-negative integer below 2^32 as an index.
pub(super) fn exact_index(n: f64) -> Option<usize> {
    (n >= 0.0 && n.fract() == 0.0 && n < 4_294_967_296.0).then(|| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = n as usize;
        n
    })
}

/// The handle index the value at `idx` carries, if it is a handle.
pub(super) fn handle_index(state: &mut State, idx: isize) -> Result<Option<usize>, Error> {
    Ok(match marker(state, idx, None)? {
        Marker::Handle(index) => Some(index),
        _ => None,
    })
}
