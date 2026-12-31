//! Shared streaming runner for libtest harnesses and rustdoc's doctests.
//!
//! Public paths stay here as a facade; implementation lives by concern in
//! `context`, `events`, `outcome`, `plan`, `deadline`, `libtest_json`,
//! `procgroup`, `run`, `leader` (group signals and reaps), `evidence` (the
//! off-kill-path `/proc` collectors), `hung`, and `output` (the display-only
//! libtest text parser and compact failure rendering). Each harness and each
//! library's rustdoc is a process brokkr starts itself, with a stream of its own.
//!
//! Every libtest lane reads the JSON event stream
//! (`-Z unstable-options --format json`), so nightly is required.

mod budget;
pub(crate) use budget::BUDGET_POLICIES;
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
mod text;
pub(crate) use text::{printable, strip_ansi};

pub(crate) use budget::{Budget, BudgetPermit};
pub(crate) use context::RunContext;
#[cfg(test)]
pub(crate) use context::StopSignal;
pub(crate) use deadline::{
    Attribution, Ceilings, HungTest, TEST_TIMEOUT, TimeoutReason, WallShape,
};
pub(crate) use events::{
    AttributionRefusal, ExecutionFailure, FailureText, KillCause, ObsEvent, Observation,
    ObservationSink, StderrCaptureLoss, StreamEnd, StreamSource, StreamTap, TestResult,
    next_stream_id,
};
pub(crate) use hung::{format_hung_test, is_bare_status_line};
pub(crate) use invocation::LibtestArgs;
#[cfg(test)]
use libtest_json::JsonReconstructor;
pub(crate) use outcome::{
    ExecutionOutcome, LaneVerdict, ProtocolIssue, Reason, ReasonKey, StreamOutcome, lane_verdict,
};
#[cfg(test)]
pub(crate) use output::parse_test_output;
pub(crate) use output::{filter_test, parse_test_output_with_stderr, signal_stderr_tail};
pub(crate) use plan::{
    HashSite, LibraryDoctest, canonical_package_dir, hash_file, hash_file_at, hash_file_until,
    hash_reader_count, hash_report,
};
pub(crate) use run::LISTING_POLICIES;
pub(crate) use run::{
    Launch, LibtestInvocation, Observe, ParallelAbort, effective_test_threads, run_libtest,
    run_listing,
};

// Internal paths shared only among runner modules.
use deadline::{Doorbell, TestTracker, WATCHDOG_POLL, watchdog_loop};
#[cfg(test)]
use deadline::{Expiry, IDLE_TIMEOUT, watchdog_loop_with_timing};
#[cfg(test)]
use hung::sanitize_path_component;
#[cfg(test)]
use leader::LeaderHandle;
use libtest_json::drain_libtest_json;
#[cfg(test)]
use procgroup::DRAIN_GRACE;
#[cfg(test)]
use procgroup::direct_child_pids;
use procgroup::{
    clone_buffer, clone_hung, drain_stderr, drain_to_buffer, join_drains,
    spawn_direct_process_group,
};

/// The framing view of a child line. Keep the original for presentation.
pub(crate) fn line_text(line: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line))
}

#[cfg(test)]
#[path = "test_runner/tests.rs"]
mod tests;
