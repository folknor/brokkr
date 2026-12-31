//! A builtin's arguments read off the stack: text, handles, lists and the
//! argv words of a call.

use super::host::Word;
use super::state::{raise_failed, top};
use super::values::{exact_index, handle_index};
use crate::bench::json;
use ::dellingr::error::Error;
use ::dellingr::{LuaType, State};

/// The exact bytes of the string at `idx` as UTF-8 text.
pub(super) fn text_at(state: &State, idx: isize, what: &str) -> Result<String, Error> {
    let bytes = state.to_bytes(idx)?.to_vec();
    String::from_utf8(bytes).map_err(|_| raise_failed(state, format!("{what} is not UTF-8")))
}

/// A string argument (the name of `output`, `scratch`, the sha of `since`).
pub(super) fn string_arg(state: &mut State, idx: isize, function: &str) -> Result<String, Error> {
    if state.typ(idx) != LuaType::String {
        return Err(raise_failed(
            state,
            format!(
                "{function}()'s argument {idx} is a {}: expected a string",
                state.typ(idx).as_str()
            ),
        ));
    }
    text_at(state, idx, &format!("{function}()'s argument"))
}

/// A handle argument of a file builtin.
pub(super) fn handle_arg(state: &mut State, idx: isize, function: &str) -> Result<usize, Error> {
    match handle_index(state, idx)? {
        Some(index) => Ok(index),
        None => Err(raise_failed(
            state,
            format!(
                "{function}()'s argument {idx} is a {}: expected a handle (a bound file, \
                 output(), or a result's stdout_file)",
                state.typ(idx).as_str()
            ),
        )),
    }
}

/// One argv word from a string, number or handle at `idx`.
fn word_at(state: &mut State, idx: isize, what: &str) -> Result<Word, Error> {
    match state.typ(idx) {
        LuaType::String => Ok(Word::Text(text_at(state, idx, what)?)),
        LuaType::Number => Ok(Word::Text(number_text(state, idx)?)),
        LuaType::Table => match handle_index(state, idx)? {
            Some(index) => Ok(Word::Handle(index)),
            None => Err(raise_failed(
                state,
                format!("{what} is a table that is not a handle"),
            )),
        },
        other => Err(raise_failed(
            state,
            format!(
                "{what} is a {}: expected a string, number or handle",
                other.as_str()
            ),
        )),
    }
}

/// Exact decimal for integral values within 2^53; otherwise Lua spelling.
pub(super) fn number_text(state: &mut State, idx: isize) -> Result<String, Error> {
    let number = state.to_number(idx)?;
    if number.is_finite() && number.fract() == 0.0 && number.abs() <= json::EXACT_INTEGER_F64 {
        // The range is exact in both f64 and i64; also normalise negative zero.
        #[allow(clippy::cast_possible_truncation)]
        let integer = number as i64;
        return Ok(integer.to_string());
    }
    let rendered = state.tostring_bytes(idx)?;
    Ok(String::from_utf8_lossy(&rendered).into_owned())
}

/// The value of one flag of a flag table.
enum Flag {
    Bare,
    Dropped,
    One(Word),
    Many(Vec<Word>),
}

/// A flag table's flags, sorted by key, appended to `words`: `-k` for a
/// one-character key, `--key` otherwise; `true` bare, `false` dropped, a
/// string, number or handle its own following word, a list repeating the
/// flag once per element.
fn flags_at(state: &mut State, table: isize, words: &mut Vec<Word>) -> Result<(), Error> {
    let mut flags: Vec<(String, Flag)> = Vec::new();
    state.push_nil()?;
    while state.table_next(table)? {
        let key_idx = top(state) - 1;
        let value_idx = top(state);
        if state.typ(key_idx) != LuaType::String {
            return Err(raise_failed(
                state,
                "binary(): a flag table's keys are flag names (strings)".into(),
            ));
        }
        let key = text_at(state, key_idx, "a flag name")?;
        if key.is_empty() {
            return Err(raise_failed(state, "binary(): an empty flag name".into()));
        }
        let what = format!("binary(): flag {key}");
        let flag = match state.typ(value_idx) {
            LuaType::Boolean if state.to_boolean(value_idx) => Flag::Bare,
            LuaType::Boolean => Flag::Dropped,
            LuaType::Table if handle_index(state, value_idx)?.is_none() => {
                Flag::Many(list_at(state, value_idx, &what, word_at)?)
            }
            _ => Flag::One(word_at(state, value_idx, &what)?),
        };
        flags.push((key, flag));
        state.pop(1)?;
    }
    // The finished iteration leaves its nil key behind.
    state.pop(1)?;
    flags.sort_by(|a, b| a.0.cmp(&b.0));
    for (key, flag) in flags {
        let spelled = if key.chars().count() == 1 {
            format!("-{key}")
        } else {
            format!("--{key}")
        };
        match flag {
            Flag::Dropped => {}
            Flag::Bare => words.push(Word::Text(spelled)),
            Flag::One(value) => {
                words.push(Word::Text(spelled));
                words.push(value);
            }
            Flag::Many(values) => {
                for value in values {
                    words.push(Word::Text(spelled.clone()));
                    words.push(value);
                }
            }
        }
    }
    Ok(())
}

/// A list's items: exactly the positions 1..n, each read by `item`, in
/// order. A named key or a gap is refused rather than dropped.
pub(super) fn list_at<T>(
    state: &mut State,
    table: isize,
    what: &str,
    item: fn(&mut State, isize, &str) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    let mut items: Vec<(usize, T)> = Vec::new();
    state.push_nil()?;
    while state.table_next(table)? {
        let key_idx = top(state) - 1;
        let value_idx = top(state);
        let position = (state.typ(key_idx) == LuaType::Number)
            .then(|| state.to_number(key_idx))
            .transpose()?
            .filter(|n| *n >= 1.0)
            .and_then(exact_index);
        let Some(position) = position else {
            return Err(raise_failed(
                state,
                format!("{what} is a table that is neither a handle nor a list 1..n"),
            ));
        };
        let read = item(state, value_idx, &format!("{what}[{position}]"))?;
        items.push((position, read));
        state.pop(1)?;
    }
    // The finished iteration leaves its nil key behind.
    state.pop(1)?;
    items.sort_by_key(|(position, _)| *position);
    if items.iter().enumerate().any(|(i, (p, _))| *p != i + 1) {
        return Err(raise_failed(state, format!("{what} is a list with gaps")));
    }
    Ok(items.into_iter().map(|(_, item)| item).collect())
}

/// `binary()`'s argv words from the arguments at `first` and after.
pub(super) fn words_from(state: &mut State, first: isize) -> Result<Vec<Word>, Error> {
    let count = top(state);
    let mut words = Vec::new();
    for idx in first..=count {
        let what = format!("binary()'s argument {}", idx - first + 1);
        if state.typ(idx) == LuaType::Table && handle_index(state, idx)?.is_none() {
            flags_at(state, idx, &mut words)?;
        } else {
            words.push(word_at(state, idx, &what)?);
        }
    }
    Ok(words)
}
