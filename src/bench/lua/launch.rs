//! `binary()` and `binary_with()`: the call, its result table and
//! `result:ok()`.

use super::args::words_from;
use super::gate::{require_launch, with_launch};
use super::host::{Abort, CallOptions, Capture, Host, Word};
use super::options::options_at;
use super::state::{ctx, raise, raise_failed, stop_first, top};
use super::values::{marks, push_handle, push_value};
use crate::bench::evidence::{STDERR_DISPLAY_CHARS, stderr_diagnostic_line};
use ::dellingr::error::Error;
use ::dellingr::{LuaType, State};

pub(super) fn lua_binary<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    require_launch::<H>(state, "binary", Some(false))?;
    let words = words_from(state, 1)?;
    call_binary::<H>(state, "binary", words, CallOptions::default())
}

pub(super) fn lua_binary_with<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    require_launch::<H>(state, "binary_with", None)?;
    let options = options_at(state, 1)?;
    require_launch::<H>(state, "binary_with", Some(options.program.is_some()))?;
    let words = words_from(state, 2)?;
    call_binary::<H>(state, "binary_with", words, options)
}

/// Run the call and push its result table.
fn call_binary<H: Host>(
    state: &mut State,
    function: &str,
    words: Vec<Word>,
    options: CallOptions,
) -> Result<u8, Error> {
    let ok = ctx::<H>(state).map(|c| c.ok);
    let outcome = with_launch::<H, _>(state, function, |host| host.binary(words, options))?;
    let outcome = outcome.map_err(|abort| raise(state, abort))?;
    state.new_table()?;
    let table = top(state);
    set_str(state, table, "program", outcome.program.as_bytes())?;
    if let Some(failure) = &outcome.start_error {
        set_str(state, table, "start_error", failure.message.as_bytes())?;
        set_str(
            state,
            table,
            "start_operation",
            failure.operation.as_bytes(),
        )?;
        if let Some(errno) = failure.errno {
            set_number(state, table, "start_errno", f64::from(errno))?;
        }
    }
    if let Some(code) = outcome.exit {
        set_number(state, table, "exit", f64::from(code))?;
    }
    if let Some(signal) = outcome.signal {
        set_number(state, table, "signal", f64::from(signal))?;
    }
    if outcome.start_error.is_none() {
        set_str(state, table, "stdout", &outcome.stdout)?;
        set_bool(state, table, "stdout_truncated", outcome.stdout_truncated)?;
        set_str(state, table, "stderr", &outcome.stderr)?;
        set_bool(state, table, "stderr_truncated", outcome.stderr_truncated)?;
        if let Some(tail) = &outcome.stderr_tail {
            set_str(state, table, "stderr_tail", tail)?;
        }
    }
    for (key, spool) in [
        ("stdout_file", &outcome.stdout_file),
        ("stderr_file", &outcome.stderr_file),
    ] {
        if let Some(spool) = spool {
            state.push_string(key)?;
            push_handle(state, spool)?;
            state.set_table_raw(table)?;
        }
    }
    if let Some(marker) = &outcome.stopped_at {
        set_str(state, table, "stopped_at", marker.as_bytes())?;
    }
    if let Some(capture) = &outcome.hotpath {
        set_str(
            state,
            table,
            "hotpath_status",
            capture.status().name().as_bytes(),
        )?;
        if let Capture::Captured { report } = capture {
            let marks = marks::<H>(state)?;
            state.push_string("hotpath")?;
            push_value(state, report, &marks)?;
            state.set_table_raw(table)?;
        }
        if let Some(error) = capture.reason() {
            set_str(state, table, "hotpath_error", error.as_bytes())?;
        }
    }
    if let Some(ok) = ok {
        state.push_string("ok")?;
        state.push_rust_fn(ok)?;
        state.set_table_raw(table)?;
    }
    Ok(1)
}

fn set_str(state: &mut State, table: isize, key: &str, value: &[u8]) -> Result<(), Error> {
    state.push_string(key)?;
    state.push_bytes(value)?;
    state.set_table_raw(table)
}

fn set_number(state: &mut State, table: isize, key: &str, value: f64) -> Result<(), Error> {
    state.push_string(key)?;
    state.push_number(value)?;
    state.set_table_raw(table)
}

fn set_bool(state: &mut State, table: isize, key: &str, value: bool) -> Result<(), Error> {
    state.push_string(key)?;
    state.push_boolean(value)?;
    state.set_table_raw(table)
}

/// `result:ok()`: the result itself when the child exited 0 or was stopped
/// at its `stop_at` marker; otherwise the
/// sample fails, naming how the child ended and its last stderr line.
pub(super) fn lua_result_ok<H: Host>(state: &mut State) -> Result<u8, Error> {
    stop_first::<H>(state)?;
    if state.typ(1) != LuaType::Table {
        return Err(raise_failed(
            state,
            "ok() is a method of a binary() result: call it as r:ok()".into(),
        ));
    }
    let field = |state: &mut State, key: &str| -> Result<(), Error> {
        state.push_string(key)?;
        state.get_table_raw(1)
    };
    field(state, "exit")?;
    let exit = (state.typ(-1) == LuaType::Number)
        .then(|| state.to_number(-1))
        .transpose()?;
    state.pop(1)?;
    field(state, "stopped_at")?;
    let stopped = state.typ(-1) == LuaType::String;
    state.pop(1)?;
    if exit == Some(0.0) || stopped {
        state.push_value(1)?;
        return Ok(1);
    }
    field(state, "program")?;
    let program = if state.typ(-1) == LuaType::String {
        String::from_utf8_lossy(state.to_bytes(-1)?).into_owned()
    } else {
        "the child".to_owned()
    };
    state.pop(1)?;
    field(state, "start_error")?;
    if state.typ(-1) == LuaType::String {
        // The message names the operation already (`resolve: ...`).
        let why = String::from_utf8_lossy(state.to_bytes(-1)?).into_owned();
        state.pop(1)?;
        return Err(raise(
            state,
            Abort::Fail(format!("{program} could not start: {why}")),
        ));
    }
    state.pop(1)?;
    field(state, "signal")?;
    let signal = (state.typ(-1) == LuaType::Number)
        .then(|| state.to_number(-1))
        .transpose()?;
    state.pop(1)?;
    // The end of stderr when brokkr kept it, so a long stderr still names
    // its last line; a preflight's result has only the start.
    field(state, "stderr_tail")?;
    if state.typ(-1) != LuaType::String {
        state.pop(1)?;
        field(state, "stderr")?;
    }
    let excerpt = if state.typ(-1) == LuaType::String {
        String::from_utf8_lossy(state.to_bytes(-1)?)
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .and_then(|line| stderr_diagnostic_line(line, STDERR_DISPLAY_CHARS))
    } else {
        None
    };
    state.pop(1)?;
    let ending = match (exit, signal) {
        (Some(code), _) => format!("exited {code}"),
        (None, Some(signal)) => format!("was killed by signal {signal}"),
        (None, None) => "did not exit".to_owned(),
    };
    let mut why = format!("{program} {ending}");
    if let Some(excerpt) = excerpt {
        why.push_str(": ");
        why.push_str(&excerpt);
    }
    // The script's own verdict on what the child did, as `fail()` is.
    Err(raise(state, Abort::Fail(why)))
}
