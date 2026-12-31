//! The seam to the linked dellingr crate, the Lua VM script benches run on.
//!
//! The crate is reached only in this module's files, by its absolute
//! `::dellingr` path; a textlint rule keeps every other file off it, so a
//! change in the crate's API touches nothing outside them.
//!
//! Three uses: [`check`] for `brokkr check`'s `bench` phase, which compiles a
//! script and resolves its global names, running nothing; [`run_sample`]
//! (and [`run_hook`]), one iteration of a script bench in a fresh State; and
//! [`run_suite`], one contract-test file, whose `run(spec)` reaches a
//! [`Driver`] that runs a bench's script on virtual hosts. Every builtin the script sees is marshalled here and decided by the
//! runner through [`Host`], whose types carry no dellingr value: Lua strings
//! cross as bytes, text fields are checked from those exact bytes, and a
//! builtin's failure travels back through Lua as an [`Abort`] inside a host
//! error, recovered by downcast. A pending stop reaches the script two ways:
//! every builtin but `print` asks the host for one before anything else, and
//! while a sample runs a watcher thread polls [`Host::stop_requested`] and
//! triggers the State's interrupt, so a script spinning in pure Lua fails
//! with dellingr's `Interrupted` at its next safepoint (a backward jump or a
//! call); both end the sample interrupted. The same watcher triggers the
//! interrupt when an iteration's [`Deadline`] expires, and that sample fails.
//!
//! What a table is to brokkr is never a data key, so config data and decoded
//! JSON are only data: a JSON array carries one metatable and `json.null` is
//! one table, both made at setup, protected (`__metatable` false, so a
//! script can neither read nor replace a protected metatable) and recognised
//! by identity through the State's registry; a handle carries its index in a
//! protected metatable of its own, read raw. A script can build a lookalike
//! handle on purpose; that gains nothing, since a handle resolves only to one
//! the host gave out.
//!
//! The phase the State is in (top level, `validate()`, `preflight()`,
//! `validate_built()`, `bench()`) decides which builtins a call may reach, so
//! every host is held to the same gate before its own judgement. A module loaded through
//! `require` lives in the same State and is held by `check_module` to
//! defining no global. [`Value`] is the dellingr-free form of
//! `bench(params, keys)`'s arguments, `config()`'s table and JSON, and the
//! one Lua-to-`Value` conversion reads `binary_with()`'s options, `record`
//! and `json.encode` alike.
//!
//! An inline script's line numbers are mapped to its config file's
//! (`super::script_lines`) when the script carries a map: compile errors,
//! every traceback frame of the script's own chunk (never a module's) and
//! the locations of builtin failures and console prints.

mod args;
mod builtins;
mod console;
mod errors;
mod extract;
mod gate;
mod hook;
mod host;
mod launch;
mod modules;
mod names;
mod options;
mod sample;
mod script;
mod state;
mod suite;
mod values;
mod watch;

pub(crate) use brokkr_bench_store::CacheMode;
pub(crate) use console::capture_prints;
pub(crate) use hook::{Hook, HookOutcome, Hooked, run_hook};
pub(crate) use host::{
    Abort, Args, CallOptions, CallOutcome, Capture, HandleRef, Host, IterationEffects,
    LaunchEffects, PreflightEffects, StartFailure, Value, Word,
};
pub(crate) use names::check;
pub(super) use names::check_compiled_module;
pub(crate) use sample::{Deadline, Sample, SampleOutcome, run_sample, run_sample_until};
pub(crate) use script::{CompileError, Script, load_script};
pub(super) use script::{MAX_SOURCE_BYTES, read_source};
pub(crate) use suite::{Driver, SuiteEnd, run_suite};

brokkr_policy::declare! {
    pub(crate) LUA_POLICIES in "src/bench/lua.rs" {
        /// The longest string a script can hold, dellingr's limit: `read()` refuses
        /// a file past it.
        pub(crate) const MAX_STRING_BYTES: Bytes(usize) = ::dellingr::limits::MAX_STRING_BYTES;
        "Lua virtual machine string cap";
        /// How often the watcher asks the host for a pending stop.
        const STOP_POLL: Milliseconds = 10;
        "Lua stop poll";
    }
}

#[cfg(test)]
#[path = "lua_tests.rs"]
mod tests;
