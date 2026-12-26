//! Console rendering and child-process supervision.
//!
//! The two halves live in `console` (prefixed messages, the run log, the
//! status line) and `child` (the one supervisor every captured,
//! sidecar and passthrough child runs under, and its typed [`Ending`]). Both
//! are re-exported here. Startup passes a [`ConsoleSession`] to the child
//! supervisor and other output producers. Its printers preserve the run log
//! and clear/redraw a terminal status line. Operator output defaults to
//! stdout; sidecar query provenance uses stderr to keep stdout data clean, as
//! do late bookkeeping warnings after a possible JSON trailer. Forced shutdown
//! messages attempt logging and rendering with bounded mutex waits.
//!
//! The console owns `[result]` framing and supports log-only detail lines.
//! Data printers keep their exact streams and bytes with function-scoped
//! Clippy exceptions. `output::path`, from the `brokkr-paths` crate, renders a
//! project path for an operator line relative to the invocation directory.
//! See `reference/output.md` for the channel contract.

pub(crate) mod child;
mod command;
pub(crate) mod console;
pub(crate) mod table;

pub(crate) use brokkr_paths as paths;

pub(crate) use child::{
    CapturedOutput, Ending, SpawnProfile, run_captured, run_captured_with_env_and_deadline,
    run_captured_with_idle_deadline, run_cargo, run_cargo_unsetting, run_passthrough_in,
};
pub(crate) use command::CommandLine;
pub(crate) use console::*;
pub(crate) use paths::{path, program, set_path_anchor, with_absolute_paths};
