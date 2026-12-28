//! Shared streaming runner for cargo libtest invocations.
//!
//! Public paths stay here as a facade; implementation lives by concern in
//! `context`, `events`, `outcome`, `plan`, `deadline`, `libtest_json`,
//! `procgroup`, `run`, `leader` (group signals and reaps), `evidence` (the
//! off-kill-path `/proc` collectors), `hung`, and `output` (the display-only
//! libtest text parser and compact failure rendering). `harness_shim` isolates each
//! cargo-launched harness and rustdoc stream; startup checks for its entry
//! point first (`run_harness_shim`).
//!
//! Every libtest lane reads the JSON event stream
//! (`-Z unstable-options --format json`), so nightly is required.

mod budget;
pub(crate) use budget::BUDGET_POLICIES;
mod cargo_stderr;
pub(crate) mod ceilings;
mod context;
mod deadline;
pub(crate) mod discovery;
mod events;
mod evidence;
pub(crate) use evidence::EVIDENCE_POLICIES;
mod hung;
mod invocation;
mod leader;
mod libtest_json;
mod outcome;
mod output;
mod plan;
pub(crate) use plan::PLAN_POLICIES;
mod procgroup;
pub(crate) use procgroup::PROCGROUP_POLICIES;
mod run;

#[path = "test_runner/harness_shim.rs"]
mod harness_shim;
pub(crate) use harness_shim::HARNESS_SHIM_POLICIES;

pub(crate) use budget::{Budget, BudgetPermit};
pub(crate) use cargo_stderr::{CargoLine, printable, strip_ansi};
pub(crate) use context::RunContext;
#[cfg(test)]
pub(crate) use context::StopSignal;
pub(crate) use deadline::{
    Attribution, Ceilings, HungTest, IDLE_TIMEOUT, TEST_TIMEOUT, TimeoutReason, WallShape,
};
pub(crate) use events::{
    AttributionRefusal, ExecutionFailure, FailureText, KillCause, ObsEvent, Observation,
    ObservationSink, StderrCaptureLoss, StreamEnd, StreamSource, StreamTap, TestResult,
    next_stream_id,
};
#[cfg(test)]
pub(crate) use harness_shim::is_session_dir_name;
pub(crate) use harness_shim::{
    RUNNER_ARG, RUSTDOC_LINK, ShimInvocation, run_invocation as run_harness_shim,
    scan_leftovers as scan_shim_leftovers, unavailable_on_host as shim_unavailable_on_host,
};
pub(crate) use hung::{format_hung_test, is_bare_status_line};
pub(crate) use invocation::LibtestArgs;
use libtest_json::JsonReconstructor;
pub(crate) use outcome::{
    ExecutionOutcome, LaneVerdict, ProtocolIssue, Reason, ReasonKey, StreamOutcome, lane_verdict,
};
#[cfg(test)]
pub(crate) use output::parse_test_output;
pub(crate) use output::{
    filter_cargo_test, filter_test, parse_test_output_with_stderr, signal_stderr_tail,
};
pub(crate) use plan::{
    BuildGate, GATE_PENDING_BOUND, GateState, HashSite, LibraryDoctest, StrictPlan,
    canonical_package_dir, hash_file, hash_file_at, hash_file_until, hash_reader_count,
    hash_report,
};
pub(crate) use run::LISTING_POLICIES;
pub(crate) use run::{
    Launch, Leader, LibtestInvocation, LibtestRun, Observe, ParallelAbort, ShimMode, StdoutEvent,
    effective_test_threads, run_libtest, run_libtest_with_stdout_cancel, run_listing,
};

/// Environment supplied to libtest, with Cargo's text evaluator kept at
/// the Cargo entry point and native values available for direct launches.
#[derive(Clone, Copy)]
pub(crate) enum LibtestEnv<'a> {
    Cargo(&'a [(&'a str, &'a str)]),
    Direct(&'a [(&'a str, &'a std::ffi::OsStr)]),
}

// Internal paths shared only among runner modules and the harness shim.
use deadline::{
    DeadlineReading, Doorbell, Enforcement, TestTracker, WATCHDOG_POLL, candidates,
    enforce_deadline, watchdog_loop,
};
#[cfg(test)]
use deadline::{Expiry, watchdog_loop_with_timing};
#[cfg(test)]
use hung::sanitize_path_component;
use leader::LeaderHandle;
use libtest_json::drain_libtest_json;
#[cfg(test)]
use procgroup::DRAIN_GRACE;
#[cfg(test)]
use procgroup::direct_child_pids;
use procgroup::{
    clone_buffer, clone_hung, drain_stderr, drain_to_buffer, join_drains,
    spawn_cargo_process_group, spawn_direct_process_group,
};

/// The framing view of a child line. Keep the original for presentation.
pub(crate) fn line_text(line: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line))
}

#[cfg(test)]
#[path = "test_runner/tests.rs"]
mod tests;
