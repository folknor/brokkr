//! `brokkr check` and the investigative `brokkr clippy`.
//!
//! Every `check_cmd/*.rs` file is a real submodule; nothing is spliced in
//! with `include!`. A child reads this module's private items through
//! `super::`, so a conversion that merely compiles proves nothing about
//! ownership: each module owns its invariants behind the operations its
//! siblings call, and the re-exports below are what the rest of the crate,
//! and the siblings that read through this module, name.
//!
//! This stays a module of the `brokkr` package, not a workspace crate: it
//! leans on `output`, `DevError`, `profile`, `test_runner` and `build_purpose`,
//! `config` and `cargo_env` read `Phase` back from it, and `test_cmd` uses its
//! internals throughout, so a crate would be the binary minus `main`. Nothing
//! outside the binary consumes it.

mod activation;
mod advice;
mod selection;
use crate::output::format_duration as fmt_wall;
mod conventions;
pub(crate) use conventions::CONVENTIONS_POLICIES;
mod failures;
mod reporter;
pub(crate) mod runtime_budget;
mod script_ledger;
use script_ledger::ScriptLedger;
mod verdict;
pub(crate) use verdict::CHECK_VERDICT_POLICIES;

pub(crate) use activation::decide_active_sweeps;
use activation::effective_profile_name;
use activation::sweep_of_packages;
use conventions::{
    LazyTree, repair_gremlins, run_bench, run_dependency_rules, run_gremlins, run_header,
    run_manifest, run_publish_cycle, run_script_checks, run_textlint,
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

use verdict::{FinishInput, finish_check, run_stop};
pub(crate) use verdict::{TestTiming, emit_timings};

mod phase_type;
pub use phase_type::Phase;
use phase_type::PhaseFailure;
mod check_plan;
pub(crate) use check_plan::{AuditInputs, CHECK_PLAN_POLICIES, PlanInputs, cmd_check_audit};
mod phase;
mod preflight;
mod scans;
pub(crate) use phase::{cmd_check, cmd_check_selected, select_entries};
pub(crate) use preflight::{
    EarlyInputs, Next, PREFLIGHT_POLICIES, WORKER_ARG, ask_early, early_pass_applies, run_early,
    run_early_selection,
};
pub(crate) use scans::Scans;
mod diagnostics;
use diagnostics::{run_clippy_phase, run_rustdoc_phase};
mod clippy_cmd;
pub(crate) use clippy_cmd::cmd_clippy;
mod test_phase;
use test_phase::{TestPhaseArgs, TestPhaseFailure, run_test_phase};
mod concurrency;
pub(crate) use crate::build_purpose::environment::merged_env;
#[cfg(test)]
use crate::build_purpose::features;
pub(crate) use crate::build_purpose::features::FeatureOracle;
#[cfg(test)]
pub(crate) use crate::build_purpose::features::feature_fixture;
pub(crate) use crate::build_purpose::requests::SupportRequest;
use concurrency::BackgroundScripts;
#[cfg(test)]
pub(crate) use selection::SelectionPhase;
pub(crate) use selection::{
    AdmissionNote, AdmissionRule, Attempt, Excluded, ExclusionCause, GatedPhases, LaneEntry,
    PhaseSelection, Resolution, ResolutionRun, TestPackageSource, plan_sweep,
    resolve_declared_target,
};
pub(crate) use selection::{CargoSelectionPurpose, cargo_selection_args, support_selection_args};
use selection::{lane_runs_doctests, lane_runs_doctests_with_args};
mod targets;
pub(crate) use targets::{configured_domain, require_targets};
mod lanes;
pub(crate) use lanes::{LaneIdx, LaneKind, Lanes};
#[cfg(test)]
pub(crate) use selection::package_args;
mod artifacts;
pub(crate) mod harness;
#[cfg(test)]
pub(crate) use artifacts::test_binary_for_tests;

pub(crate) use artifacts::{BuildRuntimeIndex, TestBinary, drop_excluded, prebuilt_harnesses};
mod cargo_call;
use cargo_call::run_check_build;
mod support;
pub(crate) use reporter::announce_feature_drops;
use reporter::describe_sweep;
pub(crate) use support::{
    SupportArtifact, checked_support_artifacts, support_fingerprint, verify_runtime_dir,
};

#[cfg(test)]
mod argv_contract_tests;
mod binary_timings;
mod isolate;
pub(crate) use binary_timings::BINARY_TIMINGS_POLICIES;
use binary_timings::{AllocInput, Observed, allocate, timings_load, timings_record_now};
mod parallel;
pub(crate) use parallel::PARALLEL_POLICIES;
mod prepare;
use prepare::{
    CargoPreparer, DocFacts, LaneInputs, PreparedBinary, PreparedLane, ProfilePrep, build_profile,
    prepare_profile, sweep_doc_facts, universe_selectors, workspace_doc_metadata,
};
pub(crate) use prepare::{
    DriftCheck, announce_target_hosts, refuse_target_runner, resolve_sweep_target,
    sweep_target_facts,
};
#[cfg(test)]
use prepare::{Existence, PreparedResolution};
mod accounting;

pub(crate) use accounting::*;
mod coverage;
use coverage::{advisory_dead_filters, judge_policy_universes, report_dead_filters, report_policy};
mod dependency_graphs;
mod member_check;
pub(crate) use member_check::{BUILDS as MEMBER_BUILDS, configured_members};
use member_check::{TargetClass, run_member_check_phase};
mod direct_runtime;
mod doctests;
mod fanout;
mod feature_claims;
mod graph_cmd;
pub(crate) use fanout::{Snapshot as FanoutSnapshot, profiling};
pub(crate) use graph_cmd::cmd_check_graph;
mod fixture_lint;
mod required_tests;
mod sweep_plans;
pub(crate) use direct_runtime::{DirectRuntime, launch_env, refuse_configured_runner_with_config};
pub(crate) use sweep_plans::plan_args;
mod nextest_lane;
pub(crate) use nextest_lane::{NEXTEST_LANE_POLICIES, is_generated_config_name};
use nextest_lane::{
    NextestAssembly, NextestBuilt, NextestPrepared, assemble_nextest_lane, build_nextest,
    prepare_nextest, report_certifying_failure,
};
pub(crate) use report::CHECK_REPORT_POLICIES;
mod watchdog;
pub(crate) use watchdog::{
    CHECK_CEILING, CheckWatchdog, WATCHDOG_EXIT_CODE, WATCHDOG_POLICIES, WatchdogDeadline,
    close_run_journal, current_phase, enter_phase, first_cfg_reading_notice,
    first_rustdoc_guess_notice,
};
use watchdog::{CheckRun, active_check_run, phase_elapsed, phase_time_left};
mod report;
use report::{
    announce_sweep, cargo_line, note_empty_unit, note_parallel_slowest, note_pkg_skipped,
    note_tests, phase_inert, phase_ok,
};
