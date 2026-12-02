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
use activation::effective_profile_name;
use conventions::{
    LazyTree, run_bench, run_dependency_rules, run_gremlins, run_header, run_manifest,
    run_publish_cycle, run_script_checks, run_textlint,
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

#[cfg(test)]
use crate::test_runner::hash_file;
use verdict::{FinishInput, finish_check, run_stop};
pub(crate) use verdict::{TestTiming, emit_timings};

mod phase_type;
pub use phase_type::Phase;
use phase_type::PhaseFailure;
mod check_plan;
pub(crate) use check_plan::{AuditInputs, CHECK_PLAN_POLICIES, PlanInputs, cmd_check_audit};
mod phase;
use phase::RunReport;
pub(crate) use phase::{cmd_check, cmd_check_selected};
// What the fragments still spliced below (prepare, coverage, test_phase and
// nextest_lane) read through the shared namespace.
use crate::config::{LintsConfig, QuarantineEntry, SitedAllow};
use crate::diagnostic::OwnerIndex;
use crate::error::DevError;
use crate::output;
use crate::profile::{DeclaredFilter, FilterKind, LaneExec, PlannedSweep};
use crate::project::Project;
use crate::{build, test_runner};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
mod diagnostics;
use diagnostics::{run_clippy_phase, run_rustdoc_phase};
mod clippy_cmd;
pub(crate) use clippy_cmd::cmd_clippy;
include!("check_cmd/test_phase.rs");
mod concurrency;
pub(crate) use crate::build_purpose::environment::{merged_env, sweep_runtime_env};
#[cfg(test)]
use crate::build_purpose::features;
pub(crate) use crate::build_purpose::features::FeatureOracle;
#[cfg(test)]
pub(crate) use crate::build_purpose::features::feature_fixture;
pub(crate) use crate::build_purpose::requests::SupportRequest;
use concurrency::BackgroundScripts;
#[cfg(test)]
use selection::RunSweeps;
pub(crate) use selection::{
    AdmissionNote, AdmissionRule, Attempt, Excluded, ExclusionCause, ForwardedArgs, GatedPhases,
    LaneEntry, PhaseSelection, ReachLedger, Resolution, ResolutionRun, Selection, SelectionPhase,
    ShapeId, TestPackageSource, plan_sweep, reject_direct_execution_args,
};
pub(crate) use selection::{
    CargoSelectionPurpose, cargo_selection_args, lane_kind, support_selection_args,
};
#[cfg(test)]
pub(crate) use selection::{package_args, resolve_planned_sweep, resolve_unification};
mod artifacts;
#[cfg(test)]
pub(crate) use artifacts::test_binary_for_tests;
use artifacts::{ArtifactStream, parse_test_binaries};
pub(crate) use artifacts::{
    BuildRuntimeIndex, CargoRecord, TestBinary, drop_excluded, prebuilt_harnesses,
    refuse_stale_exclusions,
};
mod cargo_call;
use cargo_call::run_check_cargo;
pub(crate) use cargo_call::{cargo_build_status, is_feature_unification_refusal};
mod support;
pub(crate) use reporter::announce_feature_drops;
use reporter::describe_sweep;
use support::run_sweep_pre_build;
pub(crate) use support::{SupportArtifact, checked_support_artifacts, support_fingerprint};
mod serial_lane;
pub(crate) use serial_lane::BUILD_VERIFIER_POLICIES;
use serial_lane::{
    GateCheck, SerialObserve, SerialPlan, SerialShim, run_one_test_sweep,
    serial_shim_fallback_with_config,
};
#[cfg(test)]
mod argv_contract_tests;
mod isolate;
use isolate::run_isolated_sweep;
mod binary_timings;
pub(crate) use binary_timings::BINARY_TIMINGS_POLICIES;
use binary_timings::{AllocInput, Observed, allocate, timings_load, timings_record_now};
mod parallel;
pub(crate) use parallel::PARALLEL_POLICIES;
use parallel::run_parallel_sweep;
mod prepare;
use prepare::{
    CargoPreparer, Digests, DocFacts, LaneEnv, LaneInputs, NO_UNIVERSE_SELECTORS, PreparedBinary,
    PreparedLane, PreparedResolution, Preparer, ProfilePrep, TestAllowPlacement, Universe,
    build_profile, drift_error, lane_drift_of, lane_env, prepare_lane, prepare_profile,
    refuse_target_sweep_args, snapshot_drift, sweep_doc_facts, universe_selectors,
    workspace_doc_metadata,
};
pub(crate) use prepare::{
    DriftCheck, announce_target_hosts, refuse_target_runner, resolve_sweep_target,
    sweep_target_facts,
};
#[cfg(test)]
use prepare::{Existence, verify_lane_with};
mod accounting;
use crate::test_runner::{ObsEvent, TestResult};
pub(crate) use accounting::*;
include!("check_cmd/coverage.rs");
mod member_check;
use member_check::{TargetClass, run_member_check_phase};
mod direct_runtime;
mod fixture_lint;
pub(crate) use direct_runtime::{DirectRuntime, refuse_configured_runner_with_config};
mod nextest;
use nextest::{Disposition, nextest_disposition};
include!("check_cmd/nextest_lane.rs");
mod watchdog;
pub(crate) use watchdog::{
    CHECK_CEILING, CheckWatchdog, WATCHDOG_EXIT_CODE, WATCHDOG_POLICIES, WatchdogDeadline,
    close_run_journal, current_phase, enter_phase, first_cfg_reading_notice,
    first_rustdoc_guess_notice, watchdog_fired,
};
use watchdog::{CheckRun, active_check_run, phase_elapsed, phase_time_left};
mod report;
use report::{
    announce_sweep, cargo_line, flush_warnings, note_empty_unit, note_parallel_slowest,
    note_pkg_skipped, note_tests, phase_inert, phase_ok, print_test_line,
};

// Never compiled: rustfmt does not follow `include!`, but it follows module
// declarations whatever their cfg, so these put every file included above in
// the walk of `brokkr fmt`. A new `include!` here needs its declaration too.
#[cfg(false)]
#[path = "check_cmd/coverage.rs"]
mod coverage_source;
#[cfg(false)]
#[path = "check_cmd/nextest_lane.rs"]
mod nextest_lane_source;
#[cfg(false)]
#[path = "check_cmd/test_phase.rs"]
mod test_phase_source;
