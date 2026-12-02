//! `brokkr check` and the investigative `brokkr clippy`.
//!
//! The files declared with `mod` below are real submodules. Every other
//! `check_cmd/*.rs` file is `include!`d into this one module and shares its
//! imports and private items, so a file in that set can't hide an item from
//! the rest, and an import one file drops may still be read by another. The
//! included files open with a plain `//` comment, since an inner doc comment
//! is not allowed there.
//!
//! A file becomes a submodule when it owns its invariants behind a small
//! interface, as the execution accounting, the nextest verdict classifier and
//! the per-test timing store do. The spliced files are one implementation
//! spread over files: splitting them would need `use super::*` and widened
//! visibility on every side, which enforces nothing.

use crate::output::ConsoleSession;
mod activation;
pub(crate) mod selection;
use crate::output::format_duration as fmt_wall;
mod conventions;
pub(crate) use conventions::CONVENTIONS_POLICIES;
mod reporter;
pub(crate) mod runtime_budget;
mod verdict;
pub(crate) use verdict::CHECK_VERDICT_POLICIES;

pub(crate) use activation::decide_active_sweeps;
use activation::{build_clippy_sweep, effective_profile_name};
use conventions::{
    LazyTree, print_script_notes, report_script_stage, run_bench, run_dependency_rules, run_fmt,
    run_gremlins, run_header, run_manifest, run_publish_cycle, run_script_checks, run_textlint,
    scope_order,
};
/// What the `bench` phase checks: every `[bench.*]` by name, as config
/// loading leaves them, the `bench_scripts` registry when set, and the
/// `bench_tests` contract tests when set, which run against the composed
/// config and project root a run's view derives from.
#[derive(Clone, Copy)]
pub(crate) struct Benches<'a> {
    pub(crate) benches: &'a std::collections::BTreeMap<String, crate::config::bench::Bench>,
    pub(crate) registry: Option<&'a crate::config::bench::Registry>,
    pub(crate) tests: Option<&'a std::path::Path>,
    pub(crate) composed: Option<&'a toml::Table>,
    pub(crate) project_root: &'a std::path::Path,
    /// `bench_lib`, which a config with no bench carries on none of them.
    pub(crate) library: Option<&'a std::path::Path>,
}

impl Benches<'_> {
    /// Whether the phase has anything to check: a bench, a registry, which
    /// refuses an unregistered script even with no bench declared, or
    /// contract tests.
    pub(crate) fn active(&self) -> bool {
        !self.benches.is_empty() || self.registry.is_some() || self.tests.is_some()
    }
}
use reporter::Reporter;

#[cfg(test)]
use crate::test_runner::hash_file;
use crate::test_runner::{HashSite, hash_file_at};
#[cfg(test)]
use verdict::verdict_context;
use verdict::{FinishInput, finish_check, run_stop};
pub(crate) use verdict::{TestTiming, emit_timings};

include!("check_cmd/phase_type.rs");
include!("check_cmd/check_plan.rs");
include!("check_cmd/phase.rs");
include!("check_cmd/diagnostics.rs");
include!("check_cmd/clippy_cmd.rs");
include!("check_cmd/test_phase.rs");
include!("check_cmd/concurrency.rs");
#[cfg(test)]
pub(crate) use crate::build_purpose::environment::build_test_env;
pub(crate) use crate::build_purpose::environment::{
    isolated_target_dir, merged_env, sweep_cargo_env, sweep_runtime_env,
};
#[cfg(test)]
use crate::build_purpose::features;
pub(crate) use crate::build_purpose::features::FeatureOracle;
#[cfg(test)]
pub(crate) use crate::build_purpose::features::feature_fixture;
pub(crate) use crate::build_purpose::requests::SupportRequest;
pub(crate) use selection::{
    AdmissionNote, AdmissionRule, Attempt, CheckSelections, DeclaredShape, Excluded,
    ExclusionCause, ForwardedArgs, GatedPhases, LaneEntry, MemberSelection, PhaseSelection,
    ReachLedger, ReproLine, Resolution, ResolutionRun, RunSweeps, Selection, SelectionPhase,
    ShapeId, TestPackageSource, derive_doctest_carriers, feature_drop_lines, join_notes,
    plan_sweep, reject_direct_execution_args, reject_forwarded_package_selectors,
    resolve_invocation_sweeps,
};
#[cfg(test)]
pub(crate) use selection::{package_args, resolve_planned_sweep, resolve_unification};
include!("check_cmd/test_execution.rs");
include!("check_cmd/test_execution_tests.rs");
include!("check_cmd/isolate.rs");
mod binary_timings;
pub(crate) use binary_timings::BINARY_TIMINGS_POLICIES;
use binary_timings::{AllocInput, Observed, allocate, timings_load, timings_record_now};
include!("check_cmd/parallel.rs");
include!("check_cmd/prepare.rs");
mod accounting;
use crate::test_runner::{ObsEvent, TestResult};
pub(crate) use accounting::*;
include!("check_cmd/continuation.rs");
include!("check_cmd/coverage.rs");
include!("check_cmd/member_check.rs");
mod fixture_lint;
use fixture_lint::run_fixture_lint_phase;
include!("check_cmd/binaries.rs");
include!("check_cmd/direct_runtime.rs");
mod nextest;
use nextest::{Disposition, nextest_disposition};
include!("check_cmd/nextest_lane.rs");
include!("check_cmd/watchdog.rs");
include!("check_cmd/report.rs");

// Never compiled: rustfmt does not follow `include!`, but it follows module
// declarations whatever their cfg, so these put every file included above in
// the walk of `brokkr fmt` and check's `fmt` phase. A new `include!` here
// needs its declaration too.
#[cfg(false)]
#[path = "check_cmd/binaries.rs"]
mod binaries_source;
#[cfg(false)]
#[path = "check_cmd/check_plan.rs"]
mod check_plan_source;
#[cfg(false)]
#[path = "check_cmd/clippy_cmd.rs"]
mod clippy_cmd_source;
#[cfg(false)]
#[path = "check_cmd/concurrency.rs"]
mod concurrency_source;
#[cfg(false)]
#[path = "check_cmd/continuation.rs"]
mod continuation_source;
#[cfg(false)]
#[path = "check_cmd/coverage.rs"]
mod coverage_source;
#[cfg(false)]
#[path = "check_cmd/diagnostics.rs"]
mod diagnostics_source;
#[cfg(false)]
#[path = "check_cmd/direct_runtime.rs"]
mod direct_runtime_source;
#[cfg(false)]
#[path = "check_cmd/isolate.rs"]
mod isolate_source;
#[cfg(false)]
#[path = "check_cmd/member_check.rs"]
mod member_check_source;
#[cfg(false)]
#[path = "check_cmd/nextest_lane.rs"]
mod nextest_lane_source;
#[cfg(false)]
#[path = "check_cmd/parallel.rs"]
mod parallel_source;
#[cfg(false)]
#[path = "check_cmd/phase.rs"]
mod phase_source;
#[cfg(false)]
#[path = "check_cmd/phase_type.rs"]
mod phase_type_source;
#[cfg(false)]
#[path = "check_cmd/prepare.rs"]
mod prepare_source;
#[cfg(false)]
#[path = "check_cmd/report.rs"]
mod report_source;
#[cfg(false)]
#[path = "check_cmd/test_execution.rs"]
mod test_execution_source;
#[cfg(false)]
#[path = "check_cmd/test_execution_tests.rs"]
mod test_execution_tests_source;
#[cfg(false)]
#[path = "check_cmd/test_phase.rs"]
mod test_phase_source;
#[cfg(false)]
#[path = "check_cmd/watchdog.rs"]
mod watchdog_source;
