//! The name check: which globals a script or module reads that nothing
//! defines, judged from the compiled chunk without running it.

use super::host::{Abort, Host, Value};
use super::script::{CompileError, Script, load_script, mapped};
use super::state::fresh_state;
use crate::bench::script_lines::LineMap;
use ::dellingr::{LuaType, State};
use std::sync::Arc;

/// What [`check`] found in a script that compiles.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct NameCheck {
    /// Each global the script reads but nothing defines, once per name at
    /// its first read, and a script that never assigns `bench`.
    pub(crate) problems: Vec<CompileError>,
    /// The line of the script's first read of `_G`, when it reads it: then
    /// its names were not checked, since a script holding the global table
    /// can define any name through it.
    pub(crate) unchecked_at: Option<u32>,
    /// Whether the script declares `validate`.
    pub(crate) validate: bool,
}

/// Compile `source` without running any of it, then resolve its global
/// names. A script's environment is closed: what a fresh State holds (the
/// builtins and dellingr's library, set up as a sample sets them up) plus
/// what the script assigns. So a bare read of any other name is nil in every
/// run, and is a typo or dead code either way. A name assigned anywhere
/// counts as defined, whether or not it is set by the time it is read. The
/// one way to define a name without assigning it is through `_G`, the only
/// door to the global table, so a script that reads `_G` is not checked.
pub(crate) fn check(source: &[u8], lines: Option<&LineMap>) -> Result<NameCheck, CompileError> {
    let script = load_script(source, None, lines.cloned())?;
    let lines = script.lines.as_deref();
    // In lexical source order, so a name's first read is its first in the
    // script.
    let accesses = script.program.globals();
    let reads: Vec<_> = accesses
        .iter()
        .filter(|a| a.kind == ::dellingr::AccessKind::Read)
        .collect();
    if let Some(global) = reads.iter().find(|a| &*a.name == b"_G") {
        return Ok(NameCheck {
            problems: Vec::new(),
            unchecked_at: Some(mapped(lines, global.line)),
            validate: script.validate,
        });
    }
    let assigned: std::collections::HashSet<&[u8]> = accesses
        .iter()
        .filter(|a| a.kind == ::dellingr::AccessKind::Write)
        .map(|a| &*a.name)
        .collect();
    let mut probe = match fresh_state::<Probe>(None) {
        Ok((state, _, _)) => state,
        Err(error) => {
            return Err(CompileError {
                line: 0,
                message: format!("cannot set up the Lua state its names resolve in: {error}"),
            });
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut problems = Vec::new();
    for read in reads {
        let name: &[u8] = &read.name;
        if assigned.contains(name) || !seen.insert(name) {
            continue;
        }
        if !provided(&mut probe, name) {
            problems.push(CompileError {
                line: mapped(lines, read.line),
                message: format!(
                    "{} is not defined: no builtin or library global has that name, and the \
                     script never assigns it",
                    String::from_utf8_lossy(name)
                ),
            });
        }
    }
    if !assigned.contains(&b"bench"[..]) {
        problems.push(CompileError {
            line: 0,
            message: "the script never assigns bench: define function bench() at its top level"
                .to_owned(),
        });
    }
    Ok(NameCheck {
        problems,
        unchecked_at: None,
        validate: script.validate,
    })
}

#[cfg(test)]
pub(crate) fn check_module(source: &[u8], chunk: &str) -> Result<Vec<CompileError>, CompileError> {
    let script = load_script(source, Some(chunk), None)?;
    check_compiled_module(&script)
}

/// Check the compiled module's globals without running it. A
/// module shares the State of the script that requires it, so the one rule
/// that keeps every file's name check sound on its own is that a module
/// defines no global: it exports through what it returns. So any bare
/// global assignment is a finding, and so is a read of `_G`, the one door
/// to defining a name without assigning it; every other bare read must be
/// a builtin or a library global, since nothing else in the State is the
/// module's to rely on. Returns every finding, in source order.
pub(in crate::bench) fn check_compiled_module(
    script: &Script,
) -> Result<Vec<CompileError>, CompileError> {
    let mut probe = match fresh_state::<Probe>(None) {
        Ok((state, _, _)) => state,
        Err(error) => {
            return Err(CompileError {
                line: 0,
                message: format!("cannot set up the Lua state its names resolve in: {error}"),
            });
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut problems = Vec::new();
    for access in script.program.globals() {
        let name: &[u8] = &access.name;
        let shown = String::from_utf8_lossy(name);
        let problem = match access.kind {
            ::dellingr::AccessKind::Write => format!(
                "assigns the global {shown}: a module defines no global, it exports through \
                 what it returns (make it local)"
            ),
            ::dellingr::AccessKind::Read if name == b"_G" => {
                "reads _G: a module defines no global, so it has no use for the global table"
                    .to_owned()
            }
            ::dellingr::AccessKind::Read if !provided(&mut probe, name) => format!(
                "{shown} is not defined: no builtin or library global has that name, and a \
                 module sees no other"
            ),
            // A read, or an access kind a later dellingr adds: neither
            // defines a name.
            _ => continue,
        };
        if seen.insert((name.to_vec(), access.kind == ::dellingr::AccessKind::Write)) {
            problems.push(CompileError {
                line: access.line,
                message: problem,
            });
        }
    }
    Ok(problems)
}

/// Whether a fresh State holds a non-nil global `name`.
fn provided(state: &mut State, name: &[u8]) -> bool {
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    if state.get_global(name).is_err() {
        return false;
    }
    let held = state.typ(-1) != LuaType::Nil;
    // A failed pop leaves the probe one value deeper, which no later lookup
    // reads past: the answer stands either way.
    match state.pop(1) {
        Ok(()) | Err(_) => held,
    }
}

/// The host a name check's State is built for: it runs nothing, so no
/// builtin is ever called on it.
enum Probe {}

impl Host for Probe {
    fn stop(&mut self) -> Result<(), Abort> {
        match *self {}
    }
    fn stop_requested() -> bool {
        false
    }
    fn config(&mut self) -> Result<Arc<Value>, Abort> {
        match *self {}
    }
}
