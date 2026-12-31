//! The one conversion from Lua to [`Value`], bounded by an encoded byte
//! budget.

use super::host::Value;
use super::state::{Marks, top};
use super::values::{Marker, exact_index, marker};
use crate::bench::json;
use ::dellingr::error::Error;
use ::dellingr::{LuaType, State};

fn empty(state: &mut State, table: isize) -> Result<bool, Error> {
    state.push_nil()?;
    if state.table_next(table)? {
        state.pop(2)?;
        Ok(false)
    } else {
        state.pop(1)?;
        Ok(true)
    }
}

/// Charge each occurrence before copying it. Every scalar takes at least
/// one byte, every container two, and a key needs quotes and a colon.
/// Escapes, commas and longer tokens are left to the exact writer.
pub(super) struct Expansion {
    remaining: usize,
    pub(super) exceeded: bool,
    ancestors: Vec<isize>,
}

impl Expansion {
    pub(super) fn new(remaining: usize) -> Self {
        Self {
            remaining,
            exceeded: false,
            ancestors: Vec::new(),
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), String> {
        let Some(left) = self.remaining.checked_sub(bytes) else {
            self.exceeded = true;
            return Err("exceeds the encoded byte budget".into());
        };
        self.remaining = left;
        Ok(())
    }
}

/// `record` in the shape the store admits.
pub(super) fn extract_record(
    state: &mut State,
    marks: &Marks,
    budget: &mut Expansion,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    state
        .get_global("record")
        .map_err(|e| format!("cannot be read: {e}"))?;
    if state.typ(-1) != LuaType::Table {
        return Err(format!(
            "is a {}: it must stay a table",
            state.typ(-1).as_str()
        ));
    }
    let at = top(state);
    let value = value_at(state, at, 1, marks, budget)?;
    json::record(&value)
}

/// The value at `idx` (absolute), nested `level` deep (the root is 1), as a
/// [`Value`]: a table with string keys a table, a marked array or a table
/// keyed 1..n a list, an empty plain table an empty table, `json.null` (and
/// nil) a null. A handle, a function, a non-finite number or a string that is
/// not UTF-8 is refused, and so is anything past [`json::MAX_DEPTH`], which
/// also ends a table that holds itself.
pub(super) fn value_at(
    state: &mut State,
    idx: isize,
    level: usize,
    marks: &Marks,
    budget: &mut Expansion,
) -> Result<Value, String> {
    budget.charge(1)?;
    let lua = |e: Error| format!("cannot be read: {e}");
    match state.typ(idx) {
        LuaType::Nil => Ok(Value::Null),
        LuaType::Boolean => Ok(Value::Bool(state.to_boolean(idx))),
        LuaType::Number => {
            let n = state.to_number(idx).map_err(lua)?;
            if n.is_finite() {
                Ok(Value::Number(n))
            } else {
                Err(format!("holds {n}, which JSON cannot"))
            }
        }
        LuaType::String => {
            let bytes = state.to_bytes(idx).map_err(lua)?;
            budget.charge(bytes.len() + 1)?;
            let bytes = bytes.to_vec();
            String::from_utf8(bytes)
                .map(Value::Text)
                .map_err(|_| "holds a string that is not UTF-8".to_owned())
        }
        LuaType::Table => {
            if budget
                .ancestors
                .iter()
                .any(|&parent| state.raw_equal(parent, idx))
            {
                return Err("refers to itself".into());
            }
            budget.ancestors.push(idx);
            let result = table_value(state, idx, level, marks, budget);
            budget.ancestors.pop();
            result
        }
        LuaType::Function => Err(
            "holds a function: only nil, booleans, numbers, strings and tables are stored"
                .to_owned(),
        ),
    }
}

fn table_value(
    state: &mut State,
    idx: isize,
    level: usize,
    marks: &Marks,
    budget: &mut Expansion,
) -> Result<Value, String> {
    budget.charge(1)?;
    let lua = |e: Error| format!("cannot be read: {e}");
    // A handle or json.null is a value, not a container: judged before the
    // depth a container would add.
    let kind = marker(state, idx, Some(marks)).map_err(lua)?;
    if level > json::MAX_DEPTH && matches!(kind, Marker::Array | Marker::Plain) {
        return Err(format!(
            "nests deeper than {} levels or refers to itself",
            json::MAX_DEPTH
        ));
    }
    match kind {
        Marker::Handle(_) => {
            return Err("holds a handle: store or encode its path (h.path) instead".to_owned());
        }
        Marker::Null => {
            return if empty(state, idx).map_err(lua)? {
                Ok(Value::Null)
            } else {
                Err("holds a json.null that has fields set in it".to_owned())
            };
        }
        Marker::Array | Marker::Plain => {}
    }
    let mut object: Vec<(String, Value)> = Vec::new();
    let mut array: Vec<(usize, Value)> = Vec::new();
    state.push_nil().map_err(lua)?;
    while state.table_next(idx).map_err(lua)? {
        let key_idx = top(state) - 1;
        let value_idx = top(state);
        let value = value_at(state, value_idx, level + 1, marks, budget)?;
        match state.typ(key_idx) {
            LuaType::String => {
                let bytes = state.to_bytes(key_idx).map_err(lua)?;
                budget.charge(bytes.len() + 3)?;
                let bytes = bytes.to_vec();
                let key = String::from_utf8(bytes)
                    .map_err(|_| "has a key that is not UTF-8".to_owned())?;
                object.push((key, value));
            }
            LuaType::Number => {
                let n = state.to_number(key_idx).map_err(lua)?;
                let Some(position) = (n >= 1.0).then_some(n).and_then(exact_index) else {
                    return Err(format!("has a key {n} that is no position"));
                };
                array.push((position, value));
            }
            other => {
                return Err(format!(
                    "has a {} key: keys are strings, or positions 1..n",
                    other.as_str()
                ));
            }
        }
        state.pop(1).map_err(lua)?;
    }
    state.pop(1).map_err(lua)?;
    if !object.is_empty() && (kind == Marker::Array || !array.is_empty()) {
        return Err(if kind == Marker::Array {
            "has string keys in a JSON array".to_owned()
        } else {
            "mixes string keys and list positions in one table".to_owned()
        });
    }
    if array.is_empty() && kind == Marker::Plain {
        return Ok(Value::Table(object));
    }
    array.sort_by_key(|(position, _)| *position);
    if array.iter().enumerate().any(|(i, (p, _))| *p != i + 1) {
        return Err("has a list with gaps: positions must run 1..n".to_owned());
    }
    Ok(Value::List(array.into_iter().map(|(_, v)| v).collect()))
}
