//! The `harness = "nextest"` lane: the linked nextest engine as a fast
//! process-per-test EXECUTOR for a brokkr-configured sweep.
//!
//! An engine, not a policy source. Everything the lane runs and claims comes
//! from brokkr.toml - that is the entire point of brokkr standing over a
//! checkout it does not own - so the engine executes under a config brokkr
//! SYNTHESIZES per run: retries zero, no default-filter, no test groups, no
//! setup scripts, and `slow-timeout` + `terminate-after` set to brokkr's own
//! per-test watchdog ceiling, which gives every test the hang kill the other
//! lanes have, per process, for free. The project's `.config/nextest.toml` is
//! NEVER opened and `NEXTEST_PROFILE` is never read: a foreign config must
//! not get a vote in what a brokkr gate runs, and an earlier version of this
//! lane that honoured it had to grow a pin/bless/drift apparatus just to
//! police the vote it had granted.
//!
//! What the engine is FOR: dissolving per-test serialization. A sweep that
//! needs process isolation (the `isolation = "process"` semantics) is N
//! sequential launches of the prebuilt binaries on the libtest path; here it is
//! the same guarantee executed concurrently. The in-process libtest lanes
//! remain the default everywhere else - a shared-process lane is the only
//! detector for the process-global-state class, and this lane deliberately
//! does not replace it.
//!
//! The division of labour:
//! - Brokkr owns the COMPILE SHAPE. The build is brokkr's cargo invocation
//!   (selection, features, unification pin, cargo profile, `[lints]` allows,
//!   sweep env, rustflags plumbing), streamed into nextest's
//!   BinaryListBuilder - so a nextest lane and a libtest lane with equal
//!   compile inputs share the target dir and the clippy dedupe.
//! - Brokkr owns the FILTERS. The sweep's `only`/`skip` map onto nextest's
//!   own TestFilterPatterns (identical libtest substring semantics, no
//!   filterset string to escape); a package-qualified skip becomes the
//!   filterset `not (package(P) & test(~X))`, folding the one predicate
//!   brokkr used to evaluate itself back into the tool.
//! - Brokkr owns CONCURRENCY: the resolved nextest thread count maps onto the
//!   engine's in-flight count (unset or zero uses host logical parallelism).
//! - The engine owns process-per-test scheduling, and nothing it does is
//!   printed by it. Brokkr records its typed events (starts, finishes,
//!   cancellation), prints the lane's report from them, and decides pass/fail
//!   from the same record.
//!
//! One listing, kept: the `TestList` the preparation builds is the one the
//! lane executes. Building a second at run time would let the plan and the run
//! disagree about what the lane selects, which is the one thing a plan is for.
//!
//! The linked engine's version is brokkr's pin, not the host's. It is
//! recorded below and printed on the lane's header line, so a result says
//! which engine produced it.
//!
//! This module is the lane's adapter: it builds and assembles the lane for
//! preparation and hands an accepted lane to execution. Its children each own
//! one translation: `engine_config` the only engine profile the lane runs
//! under and the private files it is read from, `filter` the sweep's filters
//! as engine filters, `disposition` the engine's per-testcase verdicts as
//! ledger evidence, `run` an accepted lane's execution and the journal it
//! records, and `report` what that execution prints.

brokkr_policy::declare! {
    pub(crate) NEXTEST_LANE_POLICIES in "src/check_cmd/nextest_lane.rs" {
        const NEXTEST_RETRIES: Count(u32) = 0;
        "Nextest test retries";
        const NEXTEST_TIMEOUT_PERIODS: Count(u32) = 1;
        "Nextest slow periods before termination";
        const NEXTEST_GRACE_SECS: Seconds(u64) = 0;
        "Nextest test ceiling termination grace";
        const NEXTEST_MAX_FAILURES: Count(usize) = 1;
        "Nextest failures before a fail-fast lane stops";
    }
}

mod disposition;
mod engine_config;
mod filter;
mod report;
mod run;

pub(crate) use engine_config::is_generated_config_name;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use camino::Utf8PathBuf;
use guppy::graph::PackageGraph;
use nextest_runner::{
    cargo_config::EnvironmentMap,
    config::core::EvaluatableProfile,
    double_spawn::DoubleSpawnInfo,
    helpers::{ShowTerminalProgress, ThemeCharacters},
    list::{
        BinaryListBuilder, ListProgressOptions, RustTestArtifact, TestExecuteContext, TestList,
    },
    platform::{BuildPlatforms, HostPlatform, PlatformLibdir},
    reporter::ShowProgress,
    reuse_build::PathMapper,
    runner::VersionEnvVars,
    target_runner::TargetRunner,
    test_filter::FilterBound,
};

use super::artifacts::{
    ArtifactStream, TestBinary, drop_excluded, parse_test_binaries, refuse_stale_exclusions,
};
use super::cargo_call::{TestBuild, launch_failure, run_test_build};
use super::diagnostics::note_build_warnings;
use super::prepare::{Digests, LaneEnv, LaneInputs, PreparedBinary, PreparedLane};
use super::report::{UnitCounts, announce_sweep, cargo_line, close_passing_unit};
use super::reporter::describe_sweep;
use super::selection::{
    Attempt, CargoSelectionPurpose, ForwardedArgs, cargo_selection_args,
    reject_direct_execution_args,
};
use super::watchdog::current_phase;
use super::{BinaryUnit, LaneTap, TestTiming};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::PlannedSweep;
use crate::test_runner;
use disposition::{Disposition, LaneInventory, LaneWork, classify};
use nextest_metadata::RustTestKind;

/// The linked nextest-runner version from the embedded dependency resolution.
/// The manifest requirement may admit updates, so only the lock identifies
/// which engine actually produced this binary's results.
fn nextest_engine_version() -> Result<String, DevError> {
    // Cargo.lock identifies the linked engine, including caret updates that
    // leave Cargo.toml unchanged. Never label a run from a hand-copied version.
    let lock: toml::Value = toml::from_str(include_str!("../../Cargo.lock"))
        .map_err(|e| DevError::Config(format!("embedded Cargo.lock: {e}")))?;
    let versions: Vec<_> = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p.get("name").and_then(toml::Value::as_str) == Some("nextest-runner"))
        .filter_map(|p| p.get("version").and_then(toml::Value::as_str))
        .collect();
    match versions.as_slice() {
        [version] => Ok((*version).to_owned()),
        _ => Err(DevError::Config(
            "Cargo.lock must identify exactly one nextest-runner".into(),
        )),
    }
}

/// The engine lane, prepared: the listing it will execute, and everything the
/// runner is built from.
///
/// The `TestList` borrows the package graph, and the profile borrows the
/// config, for as long as either lives - and here that is from the `prepare`
/// phase to the end of the lane, across every other lane's preparation. Both
/// are leaked to get that lifetime: a `brokkr check` run is one process, there
/// is one graph and one config per engine lane, and the alternative - building
/// the list again at run time - is exactly the second listing a plan must not
/// have.
pub(crate) struct NextestPrepared {
    test_list: TestList<'static>,
    profile: EvaluatableProfile<'static>,
    target_runner: TargetRunner,
    double_spawn: DoubleSpawnInfo,
    version_env_vars: VersionEnvVars,
    per_test_timeout: std::time::Duration,
    /// What the listing holds, by the engine's verdicts.
    inventory: LaneInventory,
    /// nextest binary id -> unit, through the artifact index: how the engine's
    /// events are attributed.
    by_id: HashMap<String, BinaryUnit>,
}

impl NextestPrepared {
    /// The wrapper the engine puts host binaries under, or `None` when cargo
    /// configures no runner for the host. The same resolution the engine
    /// lists and runs with, so brokkr's own listing can't pick another.
    pub(super) fn host_wrapper(&self) -> Option<super::direct_runtime::HostWrapper> {
        let runner = self.target_runner.host()?;
        Some(
            std::iter::once(runner.binary())
                .chain(runner.args())
                .map(str::to_owned)
                .collect(),
        )
    }
}

/// The engine lane's build, read as brokkr's artifact index.
struct NextestArtifacts {
    binaries: Vec<TestBinary>,
    /// nextest binary id -> unit.
    by_id: HashMap<String, BinaryUnit>,
    /// The runtime index's fingerprint ([`super::artifacts::BuildRuntimeIndex::fingerprint`]):
    /// the build-script facts and support bins the engine's launch env is
    /// derived from, which the lane's re-verification compares against a
    /// fresh build. Without it a nextest lane's
    /// verification checked its test executables only, and a support bin
    /// rebuilt by another lane since the plan ran unnoticed.
    runtime_fingerprint: Option<Vec<String>>,
}

/// Read the engine lane's artifact stream: the units the engine's ids map
/// onto, the executables the plan hashes, and the runtime fingerprint
/// verification needs, with each support bin's digest from `digests` (the
/// lane's snapshot on the checked route).
fn nextest_lane_artifacts(
    stdout: &str,
    digests: Digests<'_>,
    mut engine_line: impl FnMut(&str) -> Result<(), DevError>,
) -> Result<NextestArtifacts, DevError> {
    let (stream, finished) = ArtifactStream::completed(stdout, &mut engine_line)?;
    if finished != Some(Ok(true)) || stream.malformed {
        return Err(DevError::Build(
            "nextest needs valid cargo artifacts and a successful build-finished record".into(),
        ));
    }
    let ArtifactStream {
        binaries, index, ..
    } = stream;
    let by_id = binaries
        .iter()
        .map(|b| {
            let u = BinaryUnit::of(b);
            (u.id(), u)
        })
        .collect();
    let runtime_fingerprint = Some(index.fingerprint_with(&mut |exe| {
        digests.of(exe, crate::test_runner::HashSite::RuntimeIndex)
    })?);
    Ok(NextestArtifacts {
        binaries,
        by_id,
        runtime_fingerprint,
    })
}

/// Prepare one `harness = "nextest"` sweep: build its shape, read the artifact
/// stream into the engine, list under the sweep's filters, and keep the list.
pub(super) fn prepare_nextest(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    env: &LaneEnv,
) -> Result<NextestAssembly, DevError> {
    let built = build_nextest(console, inputs, sweep, attempt, extra_args, env)?;
    assemble_nextest_lane(
        console,
        inputs,
        sweep,
        built.selection.clone(),
        env,
        &built.as_build(),
        Digests::READ,
    )
    .inspect_err(|e| report_certifying_failure(console, inputs, sweep, attempt, e))
}

/// A complete profile stops in preparation, before the test phase can print
/// its usual failure shape. Non-certifying runs defer this to the lane's report
/// in that phase. A stop is not a failure of this lane and gets no failure
/// shape.
pub(super) fn report_certifying_failure(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    e: &DevError,
) {
    if inputs.certifying && !matches!(e, DevError::Interrupted) {
        console.error(&format!(
            "test {}: {}",
            sweep.label,
            describe_sweep(
                sweep,
                true,
                attempt.selection(),
                attempt.described_features()
            )
        ));
    }
}

pub(super) fn raw_args_error(label: &str, args: &[String]) -> DevError {
    DevError::Config(format!(
        "sweep '{label}' runs under the nextest engine, which takes no raw libtest args. \
         Drop the trailing `-- {}`. For a test name, use `brokkr test -p PKG NAME`, \
         which includes ignored tests. Omit -p PKG for the default package. To run other phases too, \
         use `brokkr check -p PKG -- NAME` only if every selected sweep has a match.",
        args.join(" ")
    ))
}

/// The engine lane's build half: its selection, `cargo metadata` and the
/// `cargo test --no-run` artifact stream. No binary runs here.
pub(crate) fn build_nextest(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    extra_args: &[String],
    env: &LaneEnv,
) -> Result<NextestBuilt, DevError> {
    let forwarded = ForwardedArgs::parse(extra_args);
    let libtest_extra = forwarded.libtest();
    if !libtest_extra.is_empty() {
        return Err(raw_args_error(&sweep.label, libtest_extra));
    }
    // The engine executes the prebuilt binaries itself, so the same forwarded
    // flags direct execution cannot honour are refused here (with advice that
    // fits an engine lane, not a parallel one).
    reject_direct_execution_args(sweep, &forwarded)?;
    build_nextest_shape(
        console,
        inputs,
        sweep,
        selection(sweep, attempt, &forwarded, env)?,
        forwarded.positional_test_name(),
        env,
    )
    .inspect_err(|e| report_certifying_failure(console, inputs, sweep, attempt, e))
}

/// What the lane's one build asks cargo for.
pub(super) fn selection(
    sweep: &PlannedSweep,
    attempt: &Attempt,
    forwarded: &ForwardedArgs,
    env: &LaneEnv,
) -> Result<Vec<String>, DevError> {
    let mut selection = env.config_args.clone();
    // The engine lane is one cargo build over the whole selection: it does not
    // run per-package resolutions (config refuses package mode on it).
    let run = attempt.combined_run().ok_or_else(|| {
        DevError::Config(format!(
            "sweep '{}' runs under the nextest engine, which runs one build per sweep, but its \
             selection resolves once per package",
            sweep.label
        ))
    })?;
    selection.extend(cargo_selection_args(
        sweep,
        run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::TestLane,
    ));
    selection.extend(forwarded.cargo().iter().cloned());
    if sweep.lane_filters().targets.is_empty() && !forwarded.has_target_selector() {
        selection.push("--tests".into());
    }
    Ok(selection)
}

/// The engine's build platforms: the host, with the libdir of the compiler
/// cargo runs under the lane's env (unavailable when that probe fails, as
/// nextest records it), plus a target sweep's own triple with the libdir its
/// preflight resolved.
fn build_platforms(
    console: &ConsoleSession,
    project_root: &Path,
    env_refs: &[(&str, &str)],
    target: Option<&crate::target_platform::SweepTarget>,
) -> Result<BuildPlatforms, DevError> {
    let host_libdir = crate::target_platform::host_libdir(
        console,
        project_root,
        crate::rustflags::EffectiveEnv::new(env_refs),
    )
    .ok()
    .as_deref()
    .map(nextest_libdir_bytes);
    let host = HostPlatform::detect(PlatformLibdir::from_rustc_stdout(host_libdir))
        .map_err(|e| DevError::Build(format!("nextest host platform detection failed: {e}")))?;
    let target = target
        .map(|t| {
            let triple = nextest_runner::cargo_config::TargetTriple::deserialize_str(Some(
                t.triple().to_owned(),
            ))
            .map_err(|e| {
                DevError::Build(format!("nextest cannot model target `{}`: {e}", t.triple()))
            })?
            .ok_or_else(|| DevError::Internal("a present triple deserialized to none".into()))?;
            Ok::<_, DevError>(nextest_runner::platform::TargetPlatform::new(
                triple,
                PlatformLibdir::from_rustc_stdout(Some(nextest_libdir_bytes(t.libdir()))),
            ))
        })
        .transpose()?;
    Ok(BuildPlatforms { host, target })
}

// PlatformLibdir stores UTF-8 paths and treats raw invalid UTF-8 as an
// unavailable probe. Keep the existing replacement spelling for both
// platforms until the engine can carry OS paths into loader setup.
fn nextest_libdir_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().into_owned().into_bytes()
}

/// The engine lane's build products, read into the engine by
/// [`assemble_nextest_lane`] once nothing else compiles.
pub(crate) struct NextestBuilt {
    pub(crate) selection: Vec<String>,
    test_name: Option<String>,
    metadata_json: String,
    pub(crate) stdout: String,
    build_platforms: BuildPlatforms,
}

impl NextestBuilt {
    pub(crate) fn as_build(&self) -> NextestBuild<'_> {
        NextestBuild {
            metadata_json: &self.metadata_json,
            stdout: &self.stdout,
            test_name: self.test_name.as_deref(),
            build_platforms: self.build_platforms.clone(),
            ceiling: test_runner::TEST_TIMEOUT,
        }
    }
}

/// The engine lane's build from a cargo `selection`: the one place the engine
/// lane is compiled.
fn build_nextest_shape(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    selection: Vec<String>,
    test_name: Option<&str>,
    env: &LaneEnv,
) -> Result<NextestBuilt, DevError> {
    let label = sweep.label.as_str();
    let env_refs = env.refs();
    let project_root = inputs.project_root;

    // The graph feeds config parsing (filterset predicates, test groups) and
    // artifact resolution. `--all-features --filter-platform` mirrors what
    // cargo-nextest itself asks for - the graph is a naming universe, not the
    // build's resolution.
    let build_platforms = build_platforms(console, project_root, &env_refs, env.target.as_ref())?;
    let triple = match &env.target {
        Some(t) => t.triple().to_owned(),
        None => build_platforms.host.platform.triple_str().to_owned(),
    };

    let metadata_query = crate::cargo::metadata::Query {
        platform: Some(triple),
        all_features: true,
        ..Default::default()
    };
    let metadata_command = metadata_query.command_line(project_root, &env_refs);
    cargo_line(console, inputs.commands, &metadata_command);
    let metadata = crate::cargo::metadata::load(
        console,
        project_root,
        metadata_query,
        &env_refs,
        current_phase(),
    )
    .map_err(|e| launch_failure(console, label, &metadata_command, e))?;
    let metadata_json = metadata
        .raw_json()
        .ok_or_else(|| DevError::Internal("cargo metadata snapshot kept no JSON".into()))?
        .to_owned();

    // The build is brokkr's: the same compile-shape argv every other lane
    // uses, streamed into nextest's builder so the artifact facts (binary
    // ids, build meta, dylib paths) are nextest's own reading of it.
    let TestBuild {
        command,
        stdout,
        stderr,
        ..
    } = run_test_build(
        console,
        project_root,
        &selection,
        &env_refs,
        inputs.commands,
        &sweep.owner("check", None),
        Some(label),
    )?;
    // Cargo exited 0; did it actually say anything? Without a `build-finished`
    // record this stdout is not cargo's artifact stream, and an empty case set
    // read from it would be accepted as an empty selection.
    require_build_finished(&stdout, &command)?;
    // The engine runs the binaries, so no later cargo run says these.
    note_build_warnings(
        console,
        "cargo test",
        label,
        &stdout,
        &stderr,
        inputs.owners,
    );
    Ok(NextestBuilt {
        selection,
        test_name: test_name.map(str::to_owned),
        metadata_json,
        stdout,
        build_platforms,
    })
}

/// The engine's preparation inputs: Cargo metadata, the build's artifact
/// stream and platforms, the positional test name, and the per-test cap.
pub(crate) struct NextestBuild<'a> {
    pub(crate) metadata_json: &'a str,
    pub(crate) stdout: &'a str,
    pub(crate) test_name: Option<&'a str>,
    pub(crate) build_platforms: BuildPlatforms,
    pub(crate) ceiling: std::time::Duration,
}

/// The engine lane's preparation from a build's products: everything
/// [`prepare_nextest`] does after cargo has run. Split out so the part that
/// reads the build into the engine and lists can be driven without cargo.
#[allow(clippy::too_many_lines)]
// Preparation and execution share this assembly and its retained TestList;
// execution must never set up or enumerate a second engine selection.
pub(super) fn assemble_nextest_lane(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    selection: Vec<String>,
    env: &LaneEnv,
    build: &NextestBuild<'_>,
    digests: Digests<'_>,
) -> Result<NextestAssembly, DevError> {
    let label = sweep.label.as_str();
    let env_refs = env.refs();
    let NextestBuild {
        metadata_json,
        stdout,
        test_name,
        build_platforms,
        ceiling,
    } = build;
    let (stdout, test_name, ceiling) = (*stdout, *test_name, *ceiling);
    let build_platforms = build_platforms.clone();
    let graph: &'static PackageGraph = Box::leak(Box::new(
        PackageGraph::from_json(metadata_json).map_err(|e| {
            DevError::ContractViolation(format!(
                "nextest could not read the cargo metadata snapshot: {e}"
            ))
        })?,
    ));
    let workspace_root: Utf8PathBuf = graph.workspace().root().to_owned();
    let cargo_configs = engine_config::engine_cargo_configs(
        console,
        inputs.project_root,
        inputs.state_root,
        &env_refs,
        build_platforms.host.platform.triple_str(),
    )?;
    let mut builder = BinaryListBuilder::new(graph, build_platforms.clone());
    // Use the typed artifact decoder's terminal record for both readers.
    let artifacts = nextest_lane_artifacts(stdout, digests, |line| {
        builder
            .process_message_line(line)
            .map_err(|e| DevError::Build(format!("nextest could not read the build: {e}")))
    })?;
    let binary_list = std::sync::Arc::new(builder.finish());
    let lane_binaries = artifacts.binaries;
    let by_id = artifacts.by_id;

    let (profile, known_groups) =
        engine_config::fixed_profile(console, inputs.state_root, ceiling, graph, &build_platforms)?;

    // `only`, the Cargo TESTNAME and unqualified `skip` use nextest's
    // libtest-style substring matching. Package-qualified skips use a filterset.
    refuse_stale_exclusions(label, &sweep.filters, lane_binaries.iter())?;
    let test_filter = filter::sweep_engine_filter(sweep, test_name, graph, &known_groups)?;

    // Double-spawn re-invokes the CURRENT executable with a `__double-spawn`
    // subcommand - a protocol cargo-nextest's own binary implements and
    // brokkr does not, so enabling it makes every test command a brokkr clap
    // error. Disabled is a supported nextest mode (NEXTEST_DOUBLE_SPAWN=0);
    // the cost is a narrow unix signal race around spawn, not correctness of
    // results.
    let double_spawn = DoubleSpawnInfo::disabled();
    // The engine launches through a resolved wrapper. The direct lanes refuse
    // one, and the policy universe of this lane lists through this same
    // resolution (`NextestPrepared::host_wrapper`).
    let target_runner = TargetRunner::new(&cargo_configs, &build_platforms)
        .map_err(|e| DevError::Config(format!("nextest target runner resolution failed: {e}")))?;
    let version_env_vars = VersionEnvVars {
        current_version: nextest_engine_version()?
            .parse()
            .map_err(|e| DevError::Config(format!("linked nextest version: {e}")))?,
        required_version: None,
        recommended_version: None,
    };
    let ctx = TestExecuteContext {
        run_id: nextest_runner::helpers::force_or_new_run_id(),
        version_env_vars: &version_env_vars,
        profile_name: profile.name(),
        double_spawn: &double_spawn,
        target_runner: &target_runner,
    };
    let path_mapper = PathMapper::noop();
    let rust_build_meta = binary_list.rust_build_meta.map_paths(&path_mapper);
    let test_artifacts = RustTestArtifact::from_binary_list(
        graph,
        std::sync::Arc::clone(&binary_list),
        &rust_build_meta,
        &path_mapper,
        None,
    )
    .map_err(|e| DevError::Build(format!("nextest artifact resolution: {e}")))?;
    let env_map = EnvironmentMap::new(&cargo_configs);
    // The engine owns both listing processes for each binary (all and ignored).
    // Its slow-timeout applies to test execution. TestList::new takes no child
    // deadline, so the prepare phase watchdog bounds the listing. A finer limit
    // needs engine support to kill and reap its listing children and settle
    // their pipes while preserving the engine's wrapper and environment setup.
    let listing = crate::recording::span("listing");
    let test_list = TestList::new(
        &ctx,
        test_artifacts,
        rust_build_meta,
        &test_filter,
        None,
        workspace_root,
        env_map,
        &profile,
        // `All`, explicitly: the synthesized config has no default-filter,
        // and the concept must never re-enter through a bound.
        FilterBound::All,
        crate::cpu_topology::current().os_logical_parallelism(),
        ListProgressOptions::new(
            ShowProgress::None,
            ShowTerminalProgress::from_cargo_configs(&cargo_configs, false),
            ThemeCharacters::default(),
            false,
        ),
    )
    .map_err(|e| DevError::Build(format!("nextest listing failed: {e}")))?;
    drop(listing);

    // Keep the entire typed selection. A cap here would change which tests
    // the configured lane can run, and an inventory prefix cannot certify it.
    // The engine's per-testcase verdicts, onto brokkr's units. `Selected` is
    // the only executing verdict; `Ignored` already encodes the
    // include-ignored policy; a verdict the ledger has no policy for refuses
    // the lane - an unaudited reason cannot be accounted.
    let mut inventory = LaneInventory {
        binaries: lane_binaries.len(),
        skipped_binaries: test_list.skip_counts().skipped_binaries,
        ..LaneInventory::default()
    };
    let mut listed: BTreeMap<BinaryUnit, ListedNames> = BTreeMap::new();
    for t in test_list.iter_tests() {
        let id = t.id().binary_id.to_string();
        let test = t.id().test_name.to_string();
        let Some(unit) = by_id.get(&id) else {
            return Err(DevError::Build(format!(
                "the engine listed binary {id}, which the build's artifact stream does not hold"
            )));
        };
        let ignored = match classify(&t.test_info.filter_match) {
            Disposition::Selected => {
                inventory.runnable += 1;
                false
            }
            Disposition::Ignored if names_admit(sweep, test_name, &unit.package, &test) => {
                inventory.ignored += 1;
                true
            }
            Disposition::Ignored => {
                inventory.unmatched_ignored += 1;
                continue;
            }
            Disposition::Unmatched => {
                inventory.unmatched += 1;
                continue;
            }
            Disposition::Unclassified => {
                return Err(DevError::Build(format!(
                    "the engine reported a filter verdict brokkr has no policy for on {id}::{test} - \
                     an unaudited reason cannot be accounted, so the lane refuses."
                )));
            }
        };
        let names = listed.entry(unit.clone()).or_default();
        // The engine runs a `#[bench]` function as a test: libtest without
        // `--bench` calls its body once. It runs and can fail the lane, but
        // the claim is about tests, as on the libtest lanes.
        if t.test_info.kind.as_ref() == Some(&RustTestKind::BENCH) {
            names.benchmarks.push(test);
            continue;
        }
        if ignored {
            names.ignored.insert(test.clone());
        }
        names.selected.push(test);
    }
    match inventory.work() {
        LaneWork::Runnable | LaneWork::Empty => {}
        LaneWork::FilteredOut => {
            return Err(DevError::Config(format!(
                "test {label}: nextest selected no tests to run ({} listed, 0 selected) - the \
                 sweep's filters selected no work; treat as a wrong-run.",
                test_list.test_count()
            )));
        }
        LaneWork::NoBinaries => {
            return Err(DevError::Config(format!(
                "test {label}: the build produced no test binaries, so nextest has nothing to \
                 run; treat as a wrong-run."
            )));
        }
    }
    let mut binaries = Vec::new();
    for b in drop_excluded(lane_binaries.iter().collect(), &sweep.filters) {
        // An excluded binary never enters the prepared set: the filterset
        // keeps the engine from running it, and leaving it out here keeps its
        // tests out of the lane's filter-liveness candidates - an `only`
        // matching only an excluded target must read as dead. Its pairs stay
        // in the shape's universe, audited as not run.
        let unit = BinaryUnit::of(b);
        let names = listed.remove(&unit).unwrap_or_default();
        let hash = digests.of(&b.executable, crate::test_runner::HashSite::Nextest)?;
        binaries.push(PreparedBinary {
            binary: b.clone(),
            unit,
            hash,
            unlisted: None,
            selected: names.selected,
            ignored: names.ignored,
            benchmarks: names.benchmarks,
            // A lane listing is never existence evidence on the engine path:
            // a package-scoped filterset reports a whole suite as skipped
            // with no testcases (see nextest.rs), so its filters stay unknown
            // outside a certifying universe.
            existence: None,
        });
    }

    Ok(NextestAssembly {
        engine: NextestPrepared {
            test_list,
            profile,
            target_runner,
            double_spawn,
            version_env_vars,
            per_test_timeout: ceiling,
            inventory,
            by_id,
        },
        selection,
        binaries,
        enumerated: lane_binaries.len(),
        runtime_fingerprint: artifacts.runtime_fingerprint,
        test_name: test_name.map(str::to_owned),
    })
}

/// The names the engine listed in one binary and the lane admits.
#[derive(Default)]
struct ListedNames {
    selected: Vec<String>,
    /// The `#[ignore]`d names among `selected`.
    ignored: BTreeSet<String>,
    benchmarks: Vec<String>,
}

/// Whether the lane's name filters admit `test`. Asked only about an ignored
/// test, whose verdict from the engine says nothing about them.
fn names_admit(sweep: &PlannedSweep, test_name: Option<&str>, package: &str, test: &str) -> bool {
    let filters = &sweep.filters;
    let mut wanted = filters
        .only()
        .map(|filter| filter.pattern.as_str())
        .chain(test_name)
        .peekable();
    (wanted.peek().is_none() || wanted.any(|pattern| test.contains(pattern)))
        && !filters.skips().any(|skip| skip.matches(package, test))
}

/// What the engine lane's assembly hands preparation: the engine payload
/// execution runs from, and the inventory evidence the plan records.
/// Preparation alone turns it into a [`PreparedLane`]
/// (`PreparedLane::from_nextest`), so the generic lane record has one
/// constructor for every lane kind.
pub(super) struct NextestAssembly {
    /// The retained engine selection; execution never lists again.
    pub(super) engine: NextestPrepared,
    /// The lane's one cargo selection.
    pub(super) selection: Vec<String>,
    /// Every binary the lane runs, excluded ones left out, with what the
    /// engine selected and ignored in it.
    pub(super) binaries: Vec<PreparedBinary>,
    /// Test binaries the build produced before any narrowing.
    pub(super) enumerated: usize,
    /// The runtime index's fingerprint, for the lane's re-verification.
    pub(super) runtime_fingerprint: Option<Vec<String>>,
    /// The Cargo TESTNAME the lane was listed with.
    pub(super) test_name: Option<String>,
}

/// Run one prepared `harness = "nextest"` sweep. Returns `Ok(false)` for an
/// ordinary failed test run. A lane with nothing to run passes without
/// starting the engine, which reads a run of no tests as a failure. A per-test timeout is an `Err` so the phase
/// records and reports the run-wide stop rather than an ordinary red sweep.
pub(super) fn run_nextest_sweep(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    prepared: &PreparedLane,
    tap: &LaneTap,
    commands: bool,
    timings: Option<&mut Vec<TestTiming>>,
) -> Result<bool, DevError> {
    let Some(np) = &prepared.nextest else {
        return Err(DevError::Build(format!(
            "sweep '{}' reached the engine lane unprepared",
            sweep.label
        )));
    };
    announce_sweep(
        console,
        &format!(
            "test {}: {}, nextest engine {}, process-per-test, brokkr-owned config",
            sweep.label,
            describe_sweep(
                sweep,
                true,
                attempt.selection(),
                attempt.described_features()
            ),
            nextest_engine_version()?
        ),
        None,
        commands,
    );
    let crate::profile::LaneExec::Nextest { threads, fail_fast } = sweep.lane_exec else {
        return Err(DevError::Build(format!(
            "sweep '{}' reached the nextest lane with {:?}",
            sweep.label, sweep.lane_exec
        )));
    };
    let policy = run::EnginePolicy { threads, fail_fast };
    let passed = match np.inventory.work() {
        LaneWork::Runnable => {
            let _tests = crate::recording::span("nextest");
            let ran = run::run_nextest_engine(
                console,
                &sweep.label,
                policy,
                np,
                tap,
                timings,
                &run::observed_stop,
            )?;
            match ran {
                Some(passed) => passed,
                None => return Ok(false),
            }
        }
        // Assembly refused the other two.
        LaneWork::Empty | LaneWork::FilteredOut | LaneWork::NoBinaries => 0,
    };
    close_passing_unit(
        console,
        &sweep.label,
        None,
        attempt.selection(),
        UnitCounts {
            passed,
            ignored: np.inventory.ignored,
            filtered_out: np.inventory.filtered_out(),
        },
    );
    Ok(true)
}

/// A successful cargo status alone cannot establish which binaries were built.
/// Both execution and coverage enumeration need the completed artifact stream.
fn require_build_finished(stdout: &str, command: &str) -> Result<(), DevError> {
    let (_, _, complete) = parse_test_binaries(stdout);
    if complete {
        return Ok(());
    }
    Err(DevError::Build(format!(
        "cargo exited successfully but produced no recognisable artifact stream \
         (expected valid artifacts and a successful build-finished record) for: {command}"
    )))
}

#[cfg(test)]
mod nextest_lane_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::check_cmd::prepare::{NO_UNIVERSE_SELECTORS, PreparedResolution, verify_lane_with};
    use crate::check_cmd::{
        AccountingPlan, FeatureOracle, Inventory, LaneIdx, LaneKind, LaneRecord, PhaseSelection,
        SelectionPhase, TerminationCause, reconcile, shape_id,
    };
    use crate::test_runner::hash_file;

    fn planned(declaration: crate::profile::SweepDecl) -> PlannedSweep {
        PlannedSweep::literal(declaration)
    }

    #[test]
    fn the_engine_reader_sees_records_past_a_lookalike_terminator() {
        let terminal = r#"{"reason":"build-finished","success":true}"#;
        let stdout = format!("cargo text\n{terminal}\nlater record\n{terminal}");
        let mut seen = Vec::new();
        nextest_lane_artifacts(&stdout, Digests::READ, |line| {
            seen.push(line.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, ["cargo text", terminal, "later record", terminal]);
    }

    #[test]
    fn artifact_stream_requires_build_finished() {
        let command = "(cd -- /tree && cargo test --no-run)";
        for invalid in [
            r#"{"reason":"compiler-artifact"}"#,
            r#"{"reason":"build-finished","success":false}"#,
            r#"{"reason":"build-finished","success":"true"}"#,
            r#"{"nested":{"reason":"build-finished","success":true}}"#,
            "{\"reason\":\"compiler-artifact\"}\n{\"reason\":\"build-finished\",\"success\":true}",
        ] {
            let err = require_build_finished(invalid, command).unwrap_err();
            let message = err.to_string();
            assert!(
                message.contains("successful build-finished record"),
                "{message}"
            );
            assert!(message.contains(command), "{message}");
        }
        let complete = r#" { "success": true, "reason": "build-finished" } "#;
        assert!(require_build_finished(complete, command).is_ok());
    }

    /// The engine lane's preparation captures the runtime fingerprint from its
    /// own artifact stream - the one `prepare_nextest` stores on the lane -
    /// so a support bin another lane rebuilds since the plan is drift at the
    /// lane's verification. It used to discard the index and store `None`,
    /// and verification then never looked past the test executables.
    #[test]
    fn the_engine_lane_captures_its_runtime_fingerprint() {
        let dir = crate::test_scratch::SCRATCH.dir("nextest_lane", "runtime_fingerprint");
        let support = dir.join("servebin");
        std::fs::write(&support, b"planned server").unwrap();
        let exe = dir.join("suite-1");
        std::fs::write(&exe, b"suite").unwrap();
        let stdout = format!(
            "{}\n{}\n{}\n",
            format_args!(
                r#"{{"reason":"compiler-artifact","package_id":"path+file:///x/a#pkg-a@0.1.0","manifest_path":"/x/a/Cargo.toml","target":{{"name":"servebin","kind":["bin"]}},"profile":{{"test":false}},"executable":"{}"}}"#,
                support.display()
            ),
            format_args!(
                r#"{{"reason":"compiler-artifact","package_id":"path+file:///x/a#pkg-a@0.1.0","manifest_path":"/x/a/Cargo.toml","target":{{"name":"suite","kind":["test"]}},"profile":{{"test":true}},"executable":"{}"}}"#,
                exe.display()
            ),
            r#"{"reason":"build-finished","success":true}"#,
        );
        let art = nextest_lane_artifacts(&stdout, Digests::READ, |_| Ok(())).unwrap();
        let fp = art.runtime_fingerprint.clone().unwrap();
        assert!(
            fp.iter()
                .any(|l| l.starts_with("bin ") && l.contains("servebin")),
            "{fp:?}"
        );
        assert_eq!(art.binaries.len(), 1);

        // Through the lane's verification: the same stream verifies, and the
        // support bin rebuilt with other content is drift.
        let b = art.binaries[0].clone();
        let mut p = PreparedLane::bare(LaneEnv::default());
        p.runtime_fingerprint = art.runtime_fingerprint;
        p.resolutions.push(PreparedResolution {
            resolution: None,
            selection: Vec::new(),
            binaries: vec![PreparedBinary {
                unit: BinaryUnit::of(&b),
                hash: hash_file(Path::new(&b.executable)).unwrap(),
                unlisted: None,
                binary: b,
                selected: vec!["t".into()],
                ignored: BTreeSet::new(),
                benchmarks: Vec::new(),
                existence: None,
            }],
        });
        let sweep = planned(crate::profile::SweepDecl {
            label: "engine".into(),
            ..Default::default()
        });
        let rebuild = |_: &PreparedResolution| {
            let (bins, index, _) = parse_test_binaries(&stdout);
            Ok((bins, index))
        };
        verify_lane_with(&sweep, &p, rebuild, &[]).unwrap();
        std::fs::write(&support, b"another lane's server").unwrap();
        let err = verify_lane_with(&sweep, &p, rebuild, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("launch envelope"), "{err}");
    }

    /// A one-package workspace laid out under `root`: its `cargo metadata`
    /// document, the artifact stream a build of its one test target would
    /// emit, and that target's executable - a shell script that lists `tests`
    /// and acts on the one it is asked to run by name: `slow` sleeps far past
    /// any ceiling, `bad` fails with a message of several lines, `leak`
    /// passes and leaves a process holding its output, `dies` creates
    /// [`started_marker`] and is then killed by SIGKILL, any other passes. A
    /// name starting `ignored` is listed as `#[ignore]`d, and one starting
    /// `bench` or `ignored_bench` as a benchmark function.
    /// Everything the engine reads, with no cargo involved.
    pub(super) fn engine_fixture(root: &Path, tests: &[&str]) -> (String, String) {
        use std::os::unix::fs::PermissionsExt as _;
        let pkg = root.join("core");
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers=['core']\n").unwrap();
        let deps = root.join("target/debug/deps");
        std::fs::create_dir_all(pkg.join("tests")).unwrap();
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(
            pkg.join("Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[[test]]\nname = \"suite\"\n",
        )
        .unwrap();
        let exe = deps.join("suite-1");
        let listing = |only_ignored: bool| -> String {
            tests
                .iter()
                .filter(|test| !only_ignored || test.starts_with("ignored"))
                .map(|test| {
                    let name = test.strip_prefix("ignored_").unwrap_or(test);
                    let kind = if name.starts_with("bench") {
                        "benchmark"
                    } else {
                        "test"
                    };
                    format!("echo '{test}: {kind}'; ")
                })
                .collect()
        };
        let (all, ignored) = (listing(false), listing(true));
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                 *--list*--ignored*) {ignored}exit 0 ;;\n\
                 *--list*) {all}exit 0 ;;\n\
                 esac\n\
                 case \"$*\" in\n\
                 *slow*) sleep 30 ;;\n\
                 *bad*) echo 'printed by the test'\n\
                 echo 'panicked: first line' >&2; echo 'second line' >&2; exit 101 ;;\n\
                 *leak*) sleep 2 & ;;\n\
                 *dies*) : > \"$0.started\"; sleep 0.5; kill -9 $$ ;;\n\
                 esac\n\
                 exit 0\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (root_s, id) = (
            root.display().to_string(),
            format!("path+file://{}/core#core@0.1.0", root.display()),
        );
        let target = format!(
            r#"{{"kind":["test"],"crate_types":["bin"],"name":"suite","src_path":"{root_s}/core/tests/suite.rs","edition":"2021","doc":false,"doctest":false,"test":true}}"#
        );
        let metadata = format!(
            r#"{{"packages":[{{"name":"core","version":"0.1.0","id":"{id}","license":null,"license_file":null,"description":null,"source":null,"dependencies":[],"targets":[{target}],"features":{{}},"manifest_path":"{root_s}/core/Cargo.toml","metadata":null,"publish":null,"authors":[],"categories":[],"keywords":[],"readme":null,"repository":null,"homepage":null,"documentation":null,"edition":"2021","links":null,"default_run":null,"rust_version":null}}],"workspace_members":["{id}"],"workspace_default_members":["{id}"],"resolve":{{"nodes":[{{"id":"{id}","dependencies":[],"deps":[],"features":[]}}],"root":"{id}"}},"target_directory":"{root_s}/target","version":1,"workspace_root":"{root_s}/core","metadata":null}}"#
        );
        let stream = format!(
            "{}\n{}\n",
            format_args!(
                r#"{{"reason":"compiler-artifact","package_id":"{id}","manifest_path":"{root_s}/core/Cargo.toml","target":{target},"profile":{{"opt_level":"0","debuginfo":2,"debug_assertions":true,"overflow_checks":true,"test":true}},"features":[],"filenames":["{exe}"],"executable":"{exe}","fresh":true}}"#,
                exe = exe.display()
            ),
            r#"{"reason":"build-finished","success":true}"#,
        );
        (metadata, stream)
    }

    fn sweep_with(filters: crate::profile::LaneFilters) -> PlannedSweep {
        planned(crate::profile::SweepDecl {
            label: "engine".into(),
            lane_exec: crate::profile::LaneExec::Nextest {
                threads: Some(1),
                fail_fast: true,
            },
            filters,
            ..Default::default()
        })
    }

    fn name_filter(kind: crate::profile::FilterKind, pattern: &str) -> crate::profile::LaneFilters {
        crate::profile::LaneFilters {
            filters: vec![crate::profile::Filter {
                kind,
                pattern: pattern.into(),
                package: None,
                origin: crate::profile::FilterOrigin::Entry("engine".into()),
            }],
            ..Default::default()
        }
    }

    /// Assemble a lane over `tests` with the REAL engine's listing.
    fn assemble(
        console: &ConsoleSession,
        root: &Path,
        tests: &[&str],
        sweep: &PlannedSweep,
    ) -> Result<NextestAssembly, DevError> {
        let (metadata, stream) = engine_fixture(root, tests);
        assemble_built(console, root, &metadata, &stream, sweep)
    }

    fn assemble_built(
        console: &ConsoleSession,
        root: &Path,
        metadata: &str,
        stream: &str,
        sweep: &PlannedSweep,
    ) -> Result<NextestAssembly, DevError> {
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            root,
            root,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );
        let inputs = LaneInputs {
            project: None,
            project_root: root,
            state_root: root,
            target_dir: root,
            allow_flags: &[],
            owners: &owners,
            commands: false,
            certifying: false,
            doctests: false,
            universe_selectors: &NO_UNIVERSE_SELECTORS,
        };
        assemble_nextest_lane(
            console,
            &inputs,
            sweep,
            vec!["-p".into(), "core".into()],
            &LaneEnv::default(),
            &NextestBuild {
                metadata_json: metadata,
                stdout: stream,
                test_name: None,
                build_platforms: build_platforms(console, root, &[], None)?,
                ceiling: std::time::Duration::from_secs(1),
            },
            Digests::READ,
        )
    }

    /// What a `dies` fixture test creates once it is running.
    pub(super) fn started_marker(root: &Path) -> std::path::PathBuf {
        root.join("target/debug/deps/suite-1.started")
    }

    /// [`run_engine_lane_until`] with a run nothing stops.
    pub(super) fn run_engine_lane(
        name: &str,
        tests: &[&str],
        fail_fast: bool,
    ) -> (
        Result<Option<usize>, DevError>,
        String,
        LaneTap,
        Vec<String>,
    ) {
        run_engine_lane_until(name, tests, fail_fast, &|_| None)
    }

    /// Run `tests` through the REAL engine one at a time, asking `stop` with
    /// the fixture's root whether brokkr wants the run stopped. Returns the
    /// lane's result, its run log, its tap and its timing list's names.
    pub(super) fn run_engine_lane_until(
        name: &str,
        tests: &[&str],
        fail_fast: bool,
        stop: &(dyn Fn(&Path) -> Option<TerminationCause> + Sync),
    ) -> (
        Result<Option<usize>, DevError>,
        String,
        LaneTap,
        Vec<String>,
    ) {
        let console = crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("nextest_lane", name);
        let log = root.join("run.log");
        console.open_run_log(std::fs::File::create(&log).unwrap());
        let sweep = sweep_with(crate::profile::LaneFilters::default());
        let assembled = assemble(&console, &root, tests, &sweep).unwrap();
        let tap = LaneTap::new(0);
        let mut timings = Vec::new();
        let result = run::run_nextest_engine(
            &console,
            "engine",
            run::EnginePolicy {
                threads: Some(1),
                fail_fast,
            },
            &assembled.engine,
            &tap,
            Some(&mut timings),
            &|| stop(&root),
        );
        console.close_run_log();
        let timed = timings.into_iter().map(|t| t.name).collect();
        (result, std::fs::read_to_string(log).unwrap(), tap, timed)
    }

    /// Run a whole sweep over `tests` as the test phase does, with `-p core`.
    /// Returns its result and its run log.
    fn run_sweep(name: &str, tests: &[&str]) -> (Result<bool, DevError>, String, PreparedLane) {
        let console = crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("nextest_lane", name);
        let log = root.join("run.log");
        console.open_run_log(std::fs::File::create(&log).unwrap());
        let sweep = sweep_with(crate::profile::LaneFilters::default());
        let assembled = assemble(&console, &root, tests, &sweep).unwrap();
        let prepared = PreparedLane::from_nextest(&LaneEnv::default(), &sweep, assembled);
        let selection = PhaseSelection::for_check(
            &console,
            SelectionPhase::Test,
            std::slice::from_ref(&sweep),
            &["core".to_owned()],
            &FeatureOracle::unavailable(),
        )
        .unwrap();
        let attempt = selection.attempt(LaneIdx::new(0)).unwrap();
        let tap = LaneTap::new(0);
        let result = run_nextest_sweep(&console, &sweep, attempt, &prepared, &tap, false, None);
        console.close_run_log();
        (result, std::fs::read_to_string(log).unwrap(), prepared)
    }

    /// A suite with nothing to run passes without starting the engine, and
    /// says so. The hand-typed `-p` warns when the package holds no test.
    #[test]
    fn a_suite_with_nothing_to_run_passes_and_is_named() {
        let (result, log, prepared) = run_sweep("empty", &[]);
        assert!(result.unwrap(), "{log}");
        assert!(
            log.contains("test engine (core): 0 passed, 0 ignored, 0 filtered out"),
            "{log}"
        );
        assert!(log.contains("`-p core` ran no tests"), "{log}");
        let binaries = &prepared.resolutions[0].binaries;
        assert_eq!(binaries.len(), 1, "the binary stays in the plan");
        assert!(binaries[0].selected.is_empty());

        let (result, log, prepared) = run_sweep("all_ignored", &["ignored_a", "ignored_b"]);
        assert!(result.unwrap(), "{log}");
        assert!(
            log.contains("test engine (core): 0 passed, 2 ignored, 0 filtered out"),
            "{log}"
        );
        assert!(!log.contains("ran no tests"), "{log}");
        assert_eq!(prepared.resolutions[0].binaries[0].ignored.len(), 2);
    }

    /// The plan an empty lane leaves, and the two records it journals, hold
    /// the green invariant.
    #[test]
    fn an_empty_lane_is_accounted_green() {
        use crate::check_cmd::JournalRecord;
        let sweep = sweep_with(crate::profile::LaneFilters::default());
        let mut lane = LaneRecord::empty(
            LaneIdx::new(0),
            sweep.label.clone(),
            LaneKind::Nextest,
            shape_id(&sweep),
        );
        lane.inventory = Inventory::Prepared {
            executions: Vec::new(),
            ignored_selected: Vec::new(),
            outside_claim: Vec::new(),
            artifacts: Vec::new(),
            unlisted: Vec::new(),
        };
        let plan = AccountingPlan {
            complete: true,
            lanes: vec![lane],
            ..AccountingPlan::default()
        };
        let records = [
            JournalRecord::LaneStarted { lane: 0 },
            JournalRecord::LaneFinished {
                lane: 0,
                passed: true,
            },
            JournalRecord::Closed,
        ];
        assert!(reconcile(&plan, &records, true, Vec::new()).green());
    }

    /// Filters that leave no work refuse the lane, however the rest of the
    /// suite reads: a runnable test filtered away, or an ignored one no
    /// filter names.
    #[test]
    fn filters_that_leave_no_work_refuse_the_lane() {
        use crate::profile::FilterKind;
        let console = &crate::output::ConsoleSession::new();
        let only = || sweep_with(name_filter(FilterKind::Only, "absent"));
        let cases: [(&str, &[&str]); 3] = [
            ("only_runnable", &["a", "b"]),
            ("only_mixed", &["a", "ignored_b"]),
            ("only_ignored", &["ignored_a"]),
        ];
        for (name, tests) in cases {
            let root = crate::test_scratch::SCRATCH.dir("nextest_lane", name);
            let err = assemble(console, &root, tests, &only()).err().unwrap();
            assert!(err.to_string().contains("selected no tests"), "{err}");
        }
        let root = crate::test_scratch::SCRATCH.dir("nextest_lane", "only_empty");
        let empty = assemble(console, &root, &[], &only()).unwrap();
        assert_eq!(empty.engine.inventory.work(), LaneWork::Empty);
    }

    /// An ignored test the name filters reject is filtered out, as libtest
    /// counts it, though the engine calls it ignored.
    #[test]
    fn an_ignored_test_outside_the_filters_is_filtered_out() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("nextest_lane", "ignored_filtered");
        let sweep = sweep_with(name_filter(crate::profile::FilterKind::Skip, "slow"));
        let lane = assemble(
            console,
            &root,
            &["fast", "ignored_live", "ignored_slow", "slow"],
            &sweep,
        )
        .unwrap();
        let inventory = lane.engine.inventory;
        assert_eq!((inventory.runnable, inventory.ignored), (1, 1));
        assert_eq!(inventory.filtered_out(), 2);
        assert_eq!(lane.binaries[0].selected, ["fast", "ignored_live"]);
        assert_eq!(lane.binaries[0].ignored.len(), 1);
    }

    /// The lane's record carries the runner the engine resolved, arguments
    /// included, for the listing of its policy universe.
    #[test]
    fn a_lane_record_carries_the_engines_runner() {
        use std::os::unix::fs::PermissionsExt as _;
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("nextest_lane", "host_wrapper");
        let sweep = sweep_with(crate::profile::LaneFilters::default());
        let record = || {
            let assembled = assemble(console, &root, &["a"], &sweep).unwrap();
            PreparedLane::from_nextest(&LaneEnv::default(), &sweep, assembled)
        };

        let wrapper = root.join("wrap").to_str().unwrap().to_owned();
        std::fs::write(&wrapper, "#!/bin/sh\nshift\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let platforms = build_platforms(console, &root, &[], None).unwrap();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            format!(
                "[target.{}]\nrunner = ['{wrapper}', '--marker']\n",
                platforms.host.platform.triple_str()
            ),
        )
        .unwrap();
        let wrapped = record();
        assert_eq!(wrapped.resolutions[0].binaries[0].selected, ["a"]);
        assert_eq!(
            wrapped.env.host_wrapper.as_deref().unwrap(),
            [wrapper, "--marker".to_owned()]
        );
    }

    /// A benchmark function runs once, as a test would, and stays outside the
    /// lane's claim. One that fails still fails the lane.
    #[test]
    fn benchmarks_run_outside_the_claim() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("nextest_lane", "bench_claim");
        let sweep = sweep_with(crate::profile::LaneFilters::default());
        let tests = ["a", "bench_parse", "ignored_bench_slow"];
        let lane = assemble(console, &root, &tests, &sweep).unwrap();
        assert_eq!(lane.binaries[0].selected, ["a"]);
        assert!(lane.binaries[0].ignored.is_empty());
        assert_eq!(
            lane.binaries[0].benchmarks,
            ["bench_parse", "ignored_bench_slow"]
        );

        let (result, log, _, _) = run_engine_lane("bench_only", &["bench_parse"], true);
        assert_eq!(result.unwrap(), Some(1), "{log}");
        let (result, log, _, _) = run_engine_lane("bench_fails", &["bench_bad"], true);
        assert_eq!(result.unwrap(), None, "{log}");
    }

    /// Wiring through the REAL engine: a test that blows the engine's
    /// per-test cap fails the run and records the stop on the tap, from the
    /// events `run_nextest_engine` collects itself (nothing is injected), and
    /// a lane whose tests finish passes.
    ///
    /// Both selections use private generated config files, so concurrent
    /// preparation cannot substitute another selection's environment. Each
    /// lane runs from the record preparation builds out of the assembly.
    #[test]
    fn a_real_engine_run_reports_its_timeout() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("nextest_lane", "real_engine");
        let (metadata, stream) = engine_fixture(&root, &["fast", "slow"]);
        let assemble = |sweep: &PlannedSweep| {
            assemble_built(console, &root, &metadata, &stream, sweep).unwrap()
        };

        // Both tests listed; the slow one runs into the cap.
        let sweep = planned(crate::profile::SweepDecl {
            label: "engine".into(),
            ..Default::default()
        });
        let policy = run::EnginePolicy {
            threads: Some(1),
            fail_fast: true,
        };
        // Preparation accepts the assembly as the lane record execution reads.
        let assembled = assemble(&sweep);
        let fingerprint = assembled.runtime_fingerprint.clone();
        assert!(fingerprint.is_some());
        let prepared = PreparedLane::from_nextest(&LaneEnv::default(), &sweep, assembled);
        assert_eq!(
            prepared.resolutions[0].binaries[0].selected,
            ["fast", "slow"]
        );
        assert_eq!(prepared.resolutions[0].selection, ["-p", "core"]);
        assert_eq!(prepared.runtime_fingerprint, fingerprint);
        assert!(prepared.libtest_extra.is_empty(), "no Cargo TESTNAME given");
        assert_eq!(prepared.enumerated, 1);
        let np = prepared.nextest.as_ref().expect("an engine lane");
        let tap = LaneTap::new(0);
        let timed_out =
            run::run_nextest_engine(console, "engine", policy, np, &tap, None, &|| None)
                .unwrap_err();
        assert!(matches!(timed_out, DevError::ReportedDiagnostic(_)));
        assert_eq!(
            tap.decisive_termination().map(|t| t.cause),
            Some(TerminationCause::PerTestDeadline),
            "the timeout, rather than its ensuing fail-fast cancellation, decides the run",
        );

        // A selection that never reaches the slow test finishes clean.
        let fast = planned(crate::profile::SweepDecl {
            filters: crate::profile::LaneFilters {
                filters: vec![crate::profile::Filter {
                    kind: crate::profile::FilterKind::Only,
                    pattern: "fast".into(),
                    package: None,
                    origin: crate::profile::FilterOrigin::Entry("engine".into()),
                }],
                ..Default::default()
            },
            ..sweep.declaration().clone()
        });
        // The record takes the TESTNAME from the assembly, and the ignored
        // mode and the exclusions its re-verification holds out from the sweep.
        let mut assembled = assemble(&fast);
        assembled.test_name = Some("fast".into());
        let recorded = planned(crate::profile::SweepDecl {
            filters: crate::profile::LaneFilters {
                include_ignored: true,
                exclude: vec![crate::profile::TargetName::new("held_out")],
                ..fast.filters.clone()
            },
            ..fast.declaration().clone()
        });
        let quick = PreparedLane::from_nextest(&LaneEnv::default(), &recorded, assembled);
        assert_eq!(quick.libtest_extra, ["fast"]);
        assert!(quick.include_ignored);
        assert_eq!(
            quick.target_exclusions,
            [crate::profile::TargetName::new("held_out")]
        );
        let passed = run::run_nextest_engine(
            console,
            "engine",
            policy,
            quick.nextest.as_ref().unwrap(),
            &LaneTap::new(0),
            None,
            &|| None,
        )
        .unwrap();
        assert_eq!(passed, Some(1));
    }

    /// `exclude_tests` reaches the REAL engine's filterset: excluding the one
    /// target leaves nothing selected (so the expression compiled and the
    /// engine applied it), and a name matching no target is refused as stale.
    #[test]
    fn an_exclusion_reaches_the_engine_filter() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("nextest_lane", "exclusion");
        let (metadata, stream) = engine_fixture(&root, &["fast", "slow"]);
        let assemble = |exclude: &str| {
            let sweep = sweep_with(crate::profile::LaneFilters {
                exclude: vec![crate::profile::TargetName::new(exclude)],
                ..Default::default()
            });
            assemble_built(console, &root, &metadata, &stream, &sweep)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default()
        };
        let excluded = assemble("sui*");
        assert!(excluded.contains("selected no tests"), "got: {excluded}");
        let stale = assemble("nope");
        assert!(
            stale.contains("matches no integration-test target"),
            "got: {stale}"
        );
    }
}
