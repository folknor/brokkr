//! `binary_with()`'s options table.

use super::args::{list_at, number_text, text_at};
use super::host::CallOptions;
use super::state::{raise_failed, top};
use super::values::handle_index;
use ::dellingr::error::Error;
use ::dellingr::{LuaType, State};
use std::time::Duration;

/// `binary_with()`'s first argument: a plain table of `env`, `reads`,
/// `writes` and `stdin`, every other key refused.
pub(super) fn options_at(state: &mut State, idx: isize) -> Result<CallOptions, Error> {
    if state.typ(idx) != LuaType::Table || handle_index(state, idx)?.is_some() {
        return Err(raise_failed(
            state,
            format!(
                "binary_with()'s first argument is a {}: expected a table of options \
                 (env, reads, writes, stdin, hotpath, stop_at, program, measured, cold, warm, \
                 deadline)",
                state.typ(idx).as_str()
            ),
        ));
    }
    let mut options = CallOptions::default();
    state.push_nil()?;
    while state.table_next(idx)? {
        let key_idx = top(state) - 1;
        let value_idx = top(state);
        let key = if state.typ(key_idx) == LuaType::String {
            text_at(state, key_idx, "an option name")?
        } else {
            String::new()
        };
        match key.as_str() {
            "env" => options.env = env_at(state, value_idx)?,
            "reads" | "writes" | "cold" | "warm" => {
                let what = format!("binary_with(): {key}");
                if state.typ(value_idx) != LuaType::Table
                    || handle_index(state, value_idx)?.is_some()
                {
                    return Err(raise_failed(state, format!("{what} is a list of handles")));
                }
                let handles = list_at(state, value_idx, &what, listed_handle)?;
                match key.as_str() {
                    "reads" => options.reads = handles,
                    "writes" => options.writes = handles,
                    "cold" => options.cold = handles,
                    _ => options.warm = handles,
                }
            }
            "stdin" => {
                options.stdin = Some(listed_handle(state, value_idx, "binary_with(): stdin")?);
            }
            "hotpath" => options.hotpath = Some(stage_at(state, value_idx)?),
            "stop_at" => options.stop_at = Some(stop_marker_at(state, value_idx)?),
            "program" => options.program = Some(program_at(state, value_idx)?),
            "measured" => {
                if state.typ(value_idx) != LuaType::Boolean {
                    return Err(raise_failed(
                        state,
                        format!(
                            "binary_with(): measured is a {}: expected a boolean",
                            state.typ(value_idx).as_str()
                        ),
                    ));
                }
                options.measured = state.to_boolean(value_idx);
            }
            "deadline" => options.deadline = Some(deadline_at(state, value_idx)?),
            _ => {
                let shown = if key.is_empty() {
                    format!("a {} key", state.typ(key_idx).as_str())
                } else {
                    format!("{key:?}")
                };
                return Err(raise_failed(
                    state,
                    format!(
                        "binary_with(): unknown option {shown}: options are env, reads, writes, \
                         stdin, hotpath, stop_at, program, measured, cold, warm and deadline"
                    ),
                ));
            }
        }
        state.pop(1)?;
    }
    state.pop(1)?;
    if options.hotpath.is_some()
        && let Some((name, _)) = options
            .env
            .iter()
            .find(|(n, _)| n.starts_with(brokkr_child_env::HOTPATH_PREFIX))
    {
        let name = name.clone();
        return Err(raise_failed(
            state,
            format!(
                "binary_with(): env name {name} is brokkr's beside hotpath: brokkr sets \
                 HOTPATH_* to capture the report"
            ),
        ));
    }
    Ok(options)
}

/// `hotpath`: a stage name, a param name's grammar.
fn stage_at(state: &mut State, idx: isize) -> Result<String, Error> {
    if state.typ(idx) != LuaType::String {
        return Err(raise_failed(
            state,
            format!(
                "binary_with(): hotpath is a {}: expected a stage name",
                state.typ(idx).as_str()
            ),
        ));
    }
    let stage = text_at(state, idx, "binary_with(): hotpath")?;
    if !crate::config::bench::is_param_name(&stage) {
        return Err(raise_failed(
            state,
            format!(
                "binary_with(): hotpath stage {stage:?} is not a name: lowercase, starting with \
                 a letter, then letters, digits, '_' or '-'"
            ),
        ));
    }
    Ok(stage)
}

/// `stop_at`: an exact marker name, a span end (`FOO_END`) or a point marker
/// alike, matched verbatim. `--stop`'s lenient fallback from `FOO` to
/// `FOO_END` is not offered, so a name matches one marker; the `-FOO`
/// shorthand is refused, a leading `-` being outside the grammar.
fn stop_marker_at(state: &mut State, idx: isize) -> Result<String, Error> {
    let what = "binary_with(): stop_at";
    if state.typ(idx) != LuaType::String {
        return Err(raise_failed(
            state,
            format!(
                "{what} is a {}: expected a marker name",
                state.typ(idx).as_str()
            ),
        ));
    }
    let marker = text_at(state, idx, what)?;
    // Letters, digits and `_` only: a leading `@` or `%` is the FIFO's
    // counter or call-tag syntax, never a process-stream marker.
    let exact = !marker.is_empty()
        && marker
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !exact {
        return Err(raise_failed(
            state,
            format!(
                "{what} {marker:?} is not a marker name: letters, digits and _, matched exactly, \
                 as PASS1_END or PASS1_DONE"
            ),
        ));
    }
    Ok(marker)
}

/// `deadline`: seconds, a finite number above zero, fractions allowed, that
/// a `Duration` holds and that is not below its nanosecond resolution, so a
/// positive bound never becomes zero or saturates.
fn deadline_at(state: &mut State, idx: isize) -> Result<Duration, Error> {
    let what = "binary_with(): deadline";
    if state.typ(idx) != LuaType::Number {
        return Err(raise_failed(
            state,
            format!(
                "{what} is a {}: expected a number of seconds",
                state.typ(idx).as_str()
            ),
        ));
    }
    let seconds = state.to_number(idx)?;
    match Duration::try_from_secs_f64(seconds) {
        Ok(bound) if seconds > 0.0 && !bound.is_zero() => Ok(bound),
        _ => Err(raise_failed(
            state,
            format!("{what} {seconds} is not a number of seconds above zero that brokkr can hold"),
        )),
    }
}

/// `program`: a program name or a path, a non-empty string without NUL.
/// Where it resolves is the host's to decide.
fn program_at(state: &mut State, idx: isize) -> Result<String, Error> {
    let what = "binary_with(): program";
    if state.typ(idx) != LuaType::String {
        return Err(raise_failed(
            state,
            format!(
                "{what} is a {}: expected a program name or a path",
                state.typ(idx).as_str()
            ),
        ));
    }
    let program = text_at(state, idx, what)?;
    if program.is_empty() || program.contains('\0') {
        return Err(raise_failed(
            state,
            format!("{what} {program:?} is empty or holds a NUL byte"),
        ));
    }
    Ok(program)
}

/// A handle in an option, refused when it is anything else (a path string
/// declares nothing).
fn listed_handle(state: &mut State, idx: isize, what: &str) -> Result<usize, Error> {
    match handle_index(state, idx)? {
        Some(index) => Ok(index),
        None => Err(raise_failed(
            state,
            format!(
                "{what} is a {}: expected a handle (a path string declares nothing)",
                state.typ(idx).as_str()
            ),
        )),
    }
}

/// `env`: names `[A-Za-z_][A-Za-z0-9_]*` outside brokkr's `BROKKR_`, values
/// strings or finite numbers, no NUL; sorted by name.
fn env_at(state: &mut State, table: isize) -> Result<Vec<(String, String)>, Error> {
    if state.typ(table) != LuaType::Table || handle_index(state, table)?.is_some() {
        return Err(raise_failed(
            state,
            "binary_with(): env is a table of NAME = value".into(),
        ));
    }
    let mut env = Vec::new();
    state.push_nil()?;
    while state.table_next(table)? {
        let key_idx = top(state) - 1;
        let value_idx = top(state);
        if state.typ(key_idx) != LuaType::String {
            return Err(raise_failed(
                state,
                "binary_with(): env's keys are variable names (strings)".into(),
            ));
        }
        let name = text_at(state, key_idx, "an env name")?;
        let well_formed = name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !well_formed {
            return Err(raise_failed(
                state,
                format!("binary_with(): env name {name:?} is not [A-Za-z_][A-Za-z0-9_]*"),
            ));
        }
        if name.starts_with(brokkr_child_env::BROKKR_PREFIX) {
            return Err(raise_failed(
                state,
                format!(
                    "binary_with(): env name {name} is brokkr's: BROKKR_* carries brokkr's own channel to a child"
                ),
            ));
        }
        let what = format!("binary_with(): env {name}");
        let value = match state.typ(value_idx) {
            LuaType::String => text_at(state, value_idx, &what)?,
            LuaType::Number if state.to_number(value_idx)?.is_finite() => {
                number_text(state, value_idx)?
            }
            other => {
                return Err(raise_failed(
                    state,
                    format!(
                        "{what} is a {}: expected a string or a finite number",
                        other.as_str()
                    ),
                ));
            }
        };
        if value.contains('\0') {
            return Err(raise_failed(state, format!("{what} holds a NUL byte")));
        }
        env.push((name, value));
        state.pop(1)?;
    }
    state.pop(1)?;
    env.sort();
    Ok(env)
}
