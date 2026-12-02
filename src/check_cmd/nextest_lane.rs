// The `harness = "nextest"` lane: the linked nextest engine as a fast
// process-per-test EXECUTOR for a brokkr-configured sweep.
//
// An engine, not a policy source. Everything the lane runs and claims comes
// from brokkr.toml - that is the entire point of brokkr standing over a
// checkout it does not own - so the engine executes under a config brokkr
// SYNTHESIZES per run: retries zero, no default-filter, no test groups, no
// setup scripts, and `slow-timeout` + `terminate-after` set to brokkr's own
// per-test watchdog ceiling, which gives every test the hang kill the other
// lanes have, per process, for free. The project's `.config/nextest.toml` is
// NEVER opened and `NEXTEST_PROFILE` is never read: a foreign config must
// not get a vote in what a brokkr gate runs, and an earlier version of this
// lane that honoured it had to grow a pin/bless/drift apparatus just to
// police the vote it had granted.
//
// What the engine is FOR: dissolving per-test serialization. A sweep that
// needs process isolation (the `isolation = "process"` semantics) is N
// sequential `cargo test -- --exact` spawns on the libtest path; here it is
// the same guarantee executed concurrently. The in-process libtest lanes
// remain the default everywhere else - a shared-process lane is the only
// detector for the process-global-state class, and this lane deliberately
// does not replace it.
//
// The division of labour:
// - Brokkr owns the COMPILE SHAPE. The build is brokkr's cargo invocation
//   (selection, features, unification pin, cargo profile, [lints] allows,
//   sweep env, rustflags plumbing), streamed into nextest's
//   BinaryListBuilder - so a nextest lane and a libtest lane with equal
//   compile inputs share the target dir and the clippy dedupe.
// - Brokkr owns the FILTERS. The sweep's `only`/`skip` map onto nextest's
//   own TestFilterPatterns (identical libtest substring semantics, no
//   filterset string to escape); a package-qualified skip becomes the
//   filterset `not (package(P) & test(~X))`, folding the one predicate
//   brokkr used to evaluate itself back into the tool.
// - Brokkr owns CONCURRENCY: the resolved nextest thread count maps onto the
//   engine's in-flight count (unset or zero uses host logical parallelism).
// - The engine owns execution and rendering: process-per-test scheduling
//   and its reporter. Brokkr wraps it in the usual sweep lines, records the
//   engine's own events (starts, finishes, cancellation) before the reporter
//   sees them, and decides pass/fail from the run's outcome.
//
// One listing, kept: the `TestList` the preparation builds is the one the
// lane executes. Building a second at run time would let the plan and the run
// disagree about what the lane selects, which is the one thing a plan is for.
//
// The linked engine's version is brokkr's pin, not the host's. It is
// recorded below and printed on the lane's header line, so a result says
// which engine produced it.

crate::policy::declare! {
    NEXTEST_LANE_POLICIES in "src/check_cmd/nextest_lane.rs" {
        const NEXTEST_RETRIES: Count(u32) = 0;
        "Nextest test retries";
        const NEXTEST_TIMEOUT_PERIODS: Count(u32) = 1;
        "Nextest slow periods before termination";
        const NEXTEST_GRACE_SECS: Seconds(u64) = 0;
        "Nextest test ceiling termination grace";
        const NEXTEST_MAX_FAILURES: Count(usize) = 1;
        "Nextest failures before the lane stops";
    }
}

use camino::Utf8PathBuf;
use guppy::graph::PackageGraph;
use nextest_filtering::{Filterset, FiltersetKind, ParseContext};
use nextest_runner::{
    cargo_config::{CargoConfigs, EnvironmentMap},
    config::core::{EvaluatableProfile, NextestConfig},
    double_spawn::DoubleSpawnInfo,
    helpers::{ShowTerminalProgress, ThemeCharacters},
    input::InputHandlerKind,
    list::{
        BinaryListBuilder, ListProgressOptions, RustTestArtifact, TestExecuteContext, TestList,
    },
    platform::{BuildPlatforms, HostPlatform, PlatformLibdir},
    reporter::{
        ReporterBuilder, ReporterOutput, ShowProgress,
        events::{
            AbortDescription, CancelReason, ExecutionResultDescription, FailureDescription,
            ReporterEvent, RunFinishedStats, RunOutcome, RunStats, TestEventKind,
        },
        structured::StructuredReporter,
    },
    reuse_build::PathMapper,
    run_mode::NextestRunMode,
    runner::{TestRunnerBuilder, VersionEnvVars, configure_handle_inheritance},
    signal::SignalHandlerKind,
    target_runner::TargetRunner,
    test_filter::{FilterBound, RunIgnored, TestFilter, TestFilterPatterns},
};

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

/// The engine config brokkr synthesizes for one run. Written under the
/// brokkr-owned state dir (never into the code tree) and handed to the
/// engine as its ONLY config file, which is what replaces - not merely
/// shadows - any `.config/nextest.toml` the checkout carries.
fn write_synthesized_config(
    console: &ConsoleSession,
    state_root: &Path,
    ceiling: std::time::Duration,
) -> Result<GeneratedEngineConfig, DevError> {
    let state = crate::clean::layout::ProjectState::new(state_root);
    state.store_dir(state.root())?;
    let path = state.nextest_synth_file();
    let seconds = ceiling.as_secs();
    let nanos = ceiling.subsec_nanos();
    // `terminate-after = 1`: the first time a test crosses the ceiling it is
    // terminated, the exact semantics of the libtest lanes' watchdog.
    //
    // `grace-period = "0s"`: the cap is terminal AT the ceiling. A grace period
    // sends SIGTERM at the ceiling and only SIGKILLs afterwards, so a test that
    // ignores or blocks SIGTERM outlives its budget by exactly that much - and the
    // budget is a hard cap, not a request. The zero grace period also makes
    // engine shutdown use SIGKILL, which engine_result relies on.
    let body = format!(
        "# Generated by brokkr on every nextest-lane run; do not edit.\n\
         [profile.default]\n\
         retries = {NEXTEST_RETRIES}\n\
         slow-timeout = {{ period = \"{seconds}s {nanos}ns\", terminate-after = {NEXTEST_TIMEOUT_PERIODS}, grace-period = \"{NEXTEST_GRACE_SECS}s\" }}\n"
    );
    GeneratedEngineConfig::write(console, &path, body.as_bytes())
}

/// The cargo config set the engine reads, carrying every env var its test
/// processes (and listing runs) must see.
///
/// The engine builds its own child commands, so neither the spawn choke point
/// (`crate::hold::stamp`) nor a `Command::env` can reach them; what it does
/// apply to every process it starts is cargo's `[env]` table. A private generated
/// config file carries:
///
/// - the compilation capability, rustc-info cache switch, orphan-reap token
///   and the lane's one `BROKKR_EXEC` launch cohort (the shared child
///   policy), none of which a sweep value can displace;
/// - the sweep env - `[[check]] env`, a profile's `env`, `BROKKR_TEST_BIN_DIR`,
///   nidhogg's `CARGO_TARGET_TMPDIR`: the same pairs the libtest lanes set on
///   `cargo test`. Before this file existed those pairs reached only
///   `cargo metadata` and the `--no-run` build, and a profile's
///   `env = { BROKKR_TEST_PLATFORM = "1" }` was a silent no-op on this lane.
///
/// Every sweep entry is `force = true`, matching the libtest lanes, where
/// `Command::env` overrides whatever brokkr inherited. `relative = false` keeps
/// Cargo from resolving values as paths. The hold variables and orphan-reap
/// token come from the child policy after sweep values, matching the libtest
/// lanes' final policy stamp.
fn engine_cargo_configs(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    env: &[(&str, &str)],
) -> Result<CargoConfigs, DevError> {
    let sweep_config = write_sweep_env_config(console, state_root, env)?;
    let mut overrides = vec![sweep_config.path.as_str().to_owned()];
    let effective = crate::rustflags::EffectiveEnv::new(env);
    // Supply the files found under the sweep's CARGO_HOME and build root.
    // The engine's ordinary constructor starts from brokkr's process cwd.
    //
    // Nextest canonicalizes each file, which changes the anchor of relative
    // values in a symlinked config. It requires `value` in each `[env]` entry
    // before merging files. A generated merged table still leaves the original
    // files in the parser and changes their precedence. The isolated loader
    // can also rediscover parents if the build root has no `.cargo` directory.
    // TargetRunner reads the embedding process's runner env after CLI files.
    // An API accepting the resolved environment and runners would let brokkr
    // skip this discovery and preserve Cargo's launch semantics.
    for path in crate::rustflags::config_paths_under(project_root, effective)? {
        overrides.push(
            path.to_str()
                .ok_or_else(|| {
                    DevError::Config(format!(
                        "cargo config path is not UTF-8: {}",
                        crate::output::path(&path)
                    ))
                })?
                .to_owned(),
        );
    }
    let root = Utf8PathBuf::from_path_buf(project_root.canonicalize()?).map_err(|p| {
        DevError::Config(format!(
            "build root is not UTF-8: {}",
            crate::output::path(&p)
        ))
    })?;
    let target_paths = effective
        .get_os("RUST_TARGET_PATH")
        .map(|value| {
            std::env::split_paths(&value)
                .map(|path| {
                    Utf8PathBuf::from_path_buf(path).map_err(|p| {
                        DevError::Config(format!(
                            "target path is not UTF-8: {}",
                            crate::output::path(&p)
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    CargoConfigs::new_with_isolation(overrides, &root, &root, target_paths)
        .map_err(|e| DevError::Config(format!("cargo config discovery failed: {e}")))
}

/// The sweep env as a cargo `[env]` config body. Split from the write so the
/// rendering is testable without touching disk.
fn sweep_env_config_body(console: &ConsoleSession, env: &[(&str, &str)]) -> String {
    let mut table = toml_edit::Table::new();
    for (key, value) in env {
        // Some protocol keys are absent from ChildPolicy's rendering when
        // there is no active hold. Filtering even those keys prevents a
        // caller value from standing in for absent process policy.
        if crate::child_env::NEXTEST_POLICY_ENV.contains(key) {
            continue;
        }
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("value", (*value).into());
        entry.insert("force", true.into());
        entry.insert("relative", false.into());
        table[*key] = toml_edit::value(entry);
    }
    // Match the spawn boundary: process policy, including the capability,
    // wins over caller values and is captured in this reader's private file.
    for (key, value) in
        crate::process::spawn::ChildPolicy::test_process().render_env(console, "nextest lane")
    {
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("value", value.into());
        entry.insert("force", true.into());
        entry.insert("relative", false.into());
        table[&key] = toml_edit::value(entry);
    }
    let mut doc = toml_edit::DocumentMut::new();
    doc["env"] = toml_edit::Item::Table(table);
    format!("# Generated by brokkr on every nextest-lane run; do not edit.\n{doc}")
}

/// Whether `name` is a private copy [`GeneratedEngineConfig::write`] makes of
/// `base` (`nextest-synth.toml` gives `nextest-synth.PID-N.toml`): what a
/// killed check leaves, which store maintenance removes
/// (`crate::maintenance`).
pub(crate) fn is_generated_config_name(base: &Path, name: &str) -> bool {
    let Some(stem) = base.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".toml"))
        .is_some_and(crate::maintenance::is_number_pair)
}

/// Each eager config read owns a private file, including callers that hold no
/// command capability. Atomic replacement of a shared name cannot keep another
/// writer's complete environment from being read between write and discovery.
struct GeneratedEngineConfig {
    console: ConsoleSession,
    path: Utf8PathBuf,
}

impl GeneratedEngineConfig {
    fn write(console: &ConsoleSession, base: &Path, body: &[u8]) -> Result<Self, DevError> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // Stale names can survive a killed process. Bound collisions under a
        // reused PID so allocating a name cannot hold up preparation.
        const MAX_NAME_ATTEMPTS: usize = 128;
        for _ in 0..MAX_NAME_ATTEMPTS {
            let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = base.with_extension(format!("{}-{sequence}.toml", std::process::id()));
            let path = Utf8PathBuf::from_path_buf(path).map_err(|p| {
                DevError::Config(format!(
                    "state dir is not UTF-8: {}",
                    crate::output::path(&p)
                ))
            })?;
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut file) => {
                    let config = Self {
                        console: console.clone(),
                        path,
                    };
                    file.write_all(body)?;
                    // Nextest opens the pathname synchronously in this
                    // process. The file has no durability requirement.
                    return Ok(config);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(DevError::Config(format!(
            "could not create a private nextest config beside {} after {MAX_NAME_ATTEMPTS} name collisions",
            output::path(base)
        )))
    }
}

impl Drop for GeneratedEngineConfig {
    fn drop(&mut self) {
        let console = &self.console;
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            console.warn(&format!(
                "could not remove private nextest config {}: {error}",
                output::path(self.path.as_std_path())
            ));
        }
    }
}

/// The engine reads this private file eagerly; its owner removes it after
/// discovery succeeds or fails. Nextest requires a pathname and canonicalizes
/// it before opening it, so a killed process can leave the owner-only file for
/// store maintenance. Sweep values never share a writable pathname.
fn write_sweep_env_config(
    console: &ConsoleSession,
    state_root: &Path,
    env: &[(&str, &str)],
) -> Result<GeneratedEngineConfig, DevError> {
    let state = crate::clean::layout::ProjectState::new(state_root);
    state.store_dir(state.root())?;
    GeneratedEngineConfig::write(
        console,
        &state.nextest_sweep_env_file(),
        sweep_env_config_body(console, env).as_bytes(),
    )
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
    cargo_configs: CargoConfigs,
    target_runner: TargetRunner,
    double_spawn: DoubleSpawnInfo,
    version_env_vars: VersionEnvVars,
    per_test_timeout: std::time::Duration,
    /// nextest binary id -> unit, through the artifact index: how the engine's
    /// events are attributed.
    by_id: HashMap<String, BinaryUnit>,
}

/// The engine lane's build, read as brokkr's artifact index.
struct NextestArtifacts {
    binaries: Vec<TestBinary>,
    /// nextest binary id -> unit.
    by_id: HashMap<String, BinaryUnit>,
    /// The runtime index's fingerprint ([`BuildRuntimeIndex::fingerprint`]):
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
    digests: crate::check_cmd::Digests<'_>,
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
fn prepare_nextest(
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
        crate::check_cmd::Digests::READ,
    )
    .inspect_err(|e| report_certifying_failure(console, inputs, sweep, attempt, e))
}

/// A complete profile stops in preparation, before the test phase can print
/// its usual failure shape. Non-certifying runs defer this to the lane's report
/// in that phase. A stop is not a failure of this lane and gets no failure
/// shape.
fn report_certifying_failure(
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
    let (cargo_extra, libtest_extra) = (forwarded.cargo(), forwarded.libtest());
    if !libtest_extra.is_empty() {
        return Err(DevError::Config(format!(
            "sweep '{}' runs under the nextest engine, which takes no raw libtest args; drop \
             the trailing `-- {}` (use the sweep's `skip`/`only`).",
            sweep.label,
            libtest_extra.join(" ")
        )));
    }
    // The engine executes the prebuilt binaries itself, so the same forwarded
    // flags direct execution cannot honour are refused here (with advice that
    // fits an engine lane, not a parallel one).
    reject_direct_execution_args(sweep, &forwarded)?;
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
    selection.extend(cargo_extra.iter().cloned());
    if sweep.lane_filters().targets.is_empty() && !forwarded.has_target_selector() {
        selection.push("--tests".into());
    }
    build_nextest_shape(
        console,
        inputs,
        sweep,
        selection,
        forwarded.positional_test_name(),
        env,
    )
    .inspect_err(|e| report_certifying_failure(console, inputs, sweep, attempt, e))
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

    let report_launch = |command: &str, e: DevError| {
        if !matches!(e, DevError::Interrupted) {
            DevError::ReportedDiagnostic(console.report_errors([
                format!("sweep '{label}' could not be prepared: {e}"),
                format!("failing command: {command}"),
            ]))
        } else {
            e
        }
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
    .map_err(|e| report_launch(&metadata_command, e))?;
    let metadata_json = metadata
        .raw_json()
        .ok_or_else(|| DevError::Internal("cargo metadata snapshot kept no JSON".into()))?
        .to_owned();

    // The build is brokkr's: the same compile-shape argv every other lane
    // uses, streamed into nextest's builder so the artifact facts (binary
    // ids, build meta, dylib paths) are nextest's own reading of it.
    let mut args: Vec<String> = vec![
        "test".into(),
        "--no-run".into(),
        "--message-format=json".into(),
    ];
    args.extend(selection.iter().cloned());
    let command = output::CommandLine::cargo(project_root, &args)
        .with_environment(env_refs.iter().map(|&(key, _)| key), &[]);
    cargo_line(console, inputs.commands, &command);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let build = run_check_cargo(console, &arg_refs, project_root, &env_refs)
        .map_err(|e| report_launch(&command, e))?;
    if !build.success() {
        let failed = format!("sweep '{label}' could not be prepared: build failed");
        // Keep the compiler report and Cargo stderr together for preparation
        // replay. Warning events go directly to the console, outside capture.
        let mut lines = vec![failed, format!("failing command: {command}")];
        lines.extend(crate::build::compiler_errors(console, &build.stdout));
        lines.push(String::from_utf8_lossy(&build.stderr).into_owned());
        return Err(DevError::ReportedDiagnostic(console.report_errors(lines)));
    }
    // Cargo exited 0; did it actually say anything? Without a `build-finished`
    // record this stdout is not cargo's artifact stream, and an empty case set
    // read from it would be accepted as an empty selection.
    require_build_finished(&build.stdout, &command)?;
    let stdout = String::from_utf8_lossy(&build.stdout).into_owned();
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
fn assemble_nextest_lane(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    selection: Vec<String>,
    env: &LaneEnv,
    build: &NextestBuild<'_>,
    digests: crate::check_cmd::Digests<'_>,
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
    let cargo_configs =
        engine_cargo_configs(console, inputs.project_root, inputs.state_root, &env_refs)?;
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

    // The engine's config is brokkr's own synthesized file, passed as the
    // explicit config source so the checkout's `.config/nextest.toml` (if
    // any) is never consulted, and `NEXTEST_PROFILE` is never read: a
    // foreign config gets no vote in what a brokkr sweep runs.
    let synth = write_synthesized_config(console, inputs.state_root, ceiling)?;
    let pcx = ParseContext::new(graph);
    let config: &'static NextestConfig = Box::leak(Box::new(
        NextestConfig::from_sources(
            workspace_root.clone(),
            &pcx,
            Some(synth.path.as_path()),
            std::iter::empty::<&nextest_runner::config::core::ToolConfigFile>(),
            &std::collections::BTreeSet::new(),
        )
        .map_err(|e| DevError::Config(format!("nextest engine config: {e}")))?,
    ));
    drop(synth);
    let early_profile = config
        .profile(NextestConfig::DEFAULT_PROFILE)
        .map_err(|e| DevError::Config(format!("nextest engine profile: {e}")))?;
    let known_groups = early_profile.known_groups();
    let profile = early_profile.apply_build_platforms(&build_platforms);

    // `only`, the Cargo TESTNAME and unqualified `skip` use nextest's
    // libtest-style substring matching. Package-qualified skips use a filterset.
    refuse_stale_exclusions(label, &sweep.filters, lane_binaries.iter())?;
    let test_filter = sweep_engine_filter(sweep, test_name, &pcx, &known_groups)?;

    // Double-spawn re-invokes the CURRENT executable with a `__double-spawn`
    // subcommand - a protocol cargo-nextest's own binary implements and
    // brokkr does not, so enabling it makes every test command a brokkr clap
    // error. Disabled is a supported nextest mode (NEXTEST_DOUBLE_SPAWN=0);
    // the cost is a narrow unix signal race around spawn, not correctness of
    // results.
    let double_spawn = DoubleSpawnInfo::disabled();
    // The engine launches through a resolved wrapper. DirectRuntime refuses
    // wrappers because its direct lanes cannot reproduce that launch contract.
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

    if test_list.run_count() == 0 {
        return Err(DevError::Config(format!(
            "test {label}: nextest selected no tests to run ({} listed, 0 selected) - the \
             sweep's filters selected no work; treat as a wrong-run.",
            test_list.test_count()
        )));
    }

    // Keep the entire typed selection. A cap here would change which tests
    // the configured lane can run, and an inventory prefix cannot certify it.
    // The engine's per-testcase verdicts, onto brokkr's units. `Selected` is
    // the only executing verdict; `Ignored` already encodes the
    // include-ignored policy; a verdict the ledger has no policy for refuses
    // the lane - an unaudited reason cannot be accounted.
    let mut selected: BTreeMap<BinaryUnit, (Vec<String>, BTreeSet<String>)> = BTreeMap::new();
    for t in test_list.iter_tests() {
        let id = t.id().binary_id.to_string();
        let test = t.id().test_name.to_string();
        let Some(unit) = by_id.get(&id) else {
            return Err(DevError::Build(format!(
                "the engine listed binary {id}, which the build's artifact stream does not hold"
            )));
        };
        let slot = selected.entry(unit.clone()).or_default();
        match nextest_disposition(&t.test_info.filter_match) {
            Disposition::Selected => slot.0.push(test),
            Disposition::Ignored => {
                slot.0.push(test.clone());
                slot.1.insert(test);
            }
            Disposition::Unmatched => {}
            Disposition::Unclassified => {
                return Err(DevError::Build(format!(
                    "the engine reported a filter verdict brokkr has no policy for on {id}::{test} - \
                     an unaudited reason cannot be accounted, so the lane refuses."
                )));
            }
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
        let (names, ignored) = selected.remove(&unit).unwrap_or_default();
        let hash = digests.of(&b.executable, crate::test_runner::HashSite::Nextest)?;
        // No benchmarks: the engine never runs `#[bench]` functions in test mode.
        binaries.push(PreparedBinary {
            binary: b.clone(),
            unit,
            hash,
            unlisted: None,
            selected: names,
            ignored,
            benchmarks: Vec::new(),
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
            cargo_configs,
            target_runner,
            double_spawn,
            version_env_vars,
            per_test_timeout: ceiling,
            by_id,
        },
        selection,
        binaries,
        enumerated: lane_binaries.len(),
        runtime_fingerprint: artifacts.runtime_fingerprint,
        test_name: test_name.map(str::to_owned),
    })
}

/// What the engine lane's assembly hands preparation: the engine payload
/// execution runs from, and the inventory evidence the plan records.
/// Preparation alone turns it into a [`PreparedLane`]
/// (`PreparedLane::from_nextest`), so the generic lane record has one
/// constructor for every lane kind.
struct NextestAssembly {
    /// The retained engine selection; execution never lists again.
    engine: NextestPrepared,
    /// The lane's one cargo selection.
    selection: Vec<String>,
    /// Every binary the lane runs, excluded ones left out, with what the
    /// engine selected and ignored in it.
    binaries: Vec<PreparedBinary>,
    /// Test binaries the build produced before any narrowing.
    enumerated: usize,
    /// The runtime index's fingerprint, for the lane's re-verification.
    runtime_fingerprint: Option<Vec<String>>,
    /// The Cargo TESTNAME the lane was listed with.
    test_name: Option<String>,
}

/// The terminal verdict and, for a Unix abort classified as failed, its signal.
fn engine_result(
    result: &ExecutionResultDescription,
    shutdown_requested: bool,
) -> (TestResult, Option<i32>) {
    use nextest_runner::config::elements::LeakTimeoutResult;
    match result {
        ExecutionResultDescription::Pass
        | ExecutionResultDescription::Leak {
            result: LeakTimeoutResult::Pass,
        } => (TestResult::Ok, None),
        ExecutionResultDescription::Timeout { .. } => (TestResult::TimedOut, None),
        ExecutionResultDescription::Fail {
            failure:
                FailureDescription::Abort {
                    abort: AbortDescription::UnixSignal { signal, .. },
                },
            ..
        } => {
            // Zero-grace shutdown sends SIGKILL. The finish event gives the
            // wait status without the sender, so an independent SIGKILL
            // reported after shutdown starts gets the same verdict.
            if shutdown_requested && *signal == libc::SIGKILL {
                (TestResult::Interrupted, None)
            } else {
                (TestResult::Failed, Some(*signal))
            }
        }
        _ => (TestResult::Failed, None),
    }
}

/// What an engine cancellation is, as a termination cause.
fn cancel_cause(reason: Option<CancelReason>) -> TerminationCause {
    match reason {
        Some(CancelReason::ReportError) => TerminationCause::EngineError,
        Some(CancelReason::GlobalTimeout) => TerminationCause::RunDeadline,
        Some(CancelReason::Signal | CancelReason::Interrupt | CancelReason::SecondSignal) => {
            stop_cause()
        }
        _ => TerminationCause::FailFast,
    }
}

/// Run one prepared `harness = "nextest"` sweep. Returns `Ok(false)` for an
/// ordinary failed test run. A per-test timeout is an `Err` so the phase
/// records and reports the run-wide stop rather than an ordinary red sweep.
fn run_nextest_sweep(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    prepared: &PreparedLane,
    tap: &LaneTap,
    commands: bool,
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
    let crate::profile::LaneExec::Nextest { threads } = sweep.lane_exec else {
        return Err(DevError::Build(format!(
            "sweep '{}' reached the nextest lane with {:?}",
            sweep.label, sweep.lane_exec
        )));
    };
    run_nextest_engine(console, &sweep.label, threads, np, tap)
}

/// Execute a prepared engine lane under the lane's own policy, returning
/// whether it passed.
#[allow(clippy::too_many_lines)]
fn run_nextest_engine(
    console: &ConsoleSession,
    label: &str,
    threads: Option<u32>,
    np: &NextestPrepared,
    tap: &LaneTap,
) -> Result<bool, DevError> {
    let mut runner_builder = TestRunnerBuilder::default();
    // Fail-fast, and this is a trade rather than a preference.
    //
    // Every other brokkr lane enumerates all failures in one run (the libtest
    // lanes' `--no-fail-fast`). But in this engine a timeout is delivered as a
    // failed test, and `MaxFail::All` means "run everything regardless of
    // failures" - so it would run later tests after one exceeded its cap. The
    // engine offers no way to cancel on a timeout without cancelling on an
    // ordinary failure too.
    //
    // So this lane stops at the first failure of any kind. The cost is real: a
    // nextest sweep no longer lists every failing test in one run. A timeout's
    // typed terminal event is promoted to a run-stopping error below; the cap is
    // not negotiable and the failure list is, so the cap wins.
    // `Immediate`, not `Wait`: once the lane is stopping, tests still running are
    // signalled rather than allowed to finish. Waiting would let a sibling keep
    // burning wall time after brokkr has already decided the run is over.
    runner_builder.set_max_fail(nextest_runner::config::elements::MaxFail::Count {
        max_fail: NEXTEST_MAX_FAILURES,
        terminate: nextest_runner::config::elements::TerminateMode::Immediate,
    });
    // Zero and unset keep the OS logical default used by existing sweeps.
    // Use the same snapshot as listing so the engine skips its own probe.
    let count = match threads.filter(|&n| n > 0) {
        Some(n) => usize::try_from(n).map_err(|_| {
            DevError::Config(format!(
                "test_threads = {n} does not fit the engine's count"
            ))
        })?,
        None => crate::cpu_topology::current().os_logical_parallelism(),
    };
    runner_builder.set_test_threads(nextest_runner::config::elements::TestThreads::Count(count));
    console.detail(&format!(
        "nextest sweep {label:?} uses {count} test threads"
    ));
    let run_id = nextest_runner::helpers::force_or_new_run_id();
    let runner = runner_builder
        .build(
            run_id,
            np.version_env_vars.clone(),
            &np.test_list,
            &np.profile,
            crate::startup::cli_argv().unwrap_or_default().to_vec(),
            // The engine's signal handling is process-global and permanent;
            // a unit test that drives a real engine run must not leave it in
            // the test binary.
            if cfg!(test) {
                SignalHandlerKind::Noop
            } else {
                SignalHandlerKind::Standard
            },
            InputHandlerKind::Noop,
            np.double_spawn.clone(),
            np.target_runner.clone(),
        )
        .map_err(|e| DevError::Build(format!("nextest runner: {e}")))?;

    // The terminal reporter owns its live progress display and writes to
    // stderr. Nextest's writer mode drops that display. brokkr records the
    // typed events before forwarding them to the reporter.
    let mut reporter = ReporterBuilder::default().build(
        &np.test_list,
        &np.profile,
        ShowTerminalProgress::from_cargo_configs(&np.cargo_configs, false),
        ReporterOutput::Terminal,
        StructuredReporter::new(),
    );

    configure_handle_inheritance(false)
        .map_err(|e| DevError::Build(format!("nextest handle setup: {e}")))?;
    // Give each binary its own stream so repeated test names in different
    // targets stay distinct in the shared outcome reduction.
    let mut streams = std::collections::HashMap::<String, u64>::new();
    let mut execution = crate::test_runner::ExecutionOutcome::default();
    let mut observe = |unit_id: String, event: ObsEvent, signal: Option<i32>| {
        let stream = *streams
            .entry(unit_id.clone())
            .or_insert_with(crate::test_runner::next_stream_id);
        let origin = match np.by_id.get(&unit_id) {
            Some(unit) => StreamOrigin::Engine {
                resolution: None,
                unit: unit.clone(),
            },
            None => StreamOrigin::Unattributed {
                detail: format!("engine binary {unit_id}"),
            },
        };
        execution.observe_event(stream, crate::test_runner::StreamSource::Engine, &event);
        let lane = tap.lane();
        tap.record(match signal {
            Some(signal) => JournalRecord::ObservedWithSignal {
                lane,
                stream,
                origin,
                event,
                signal,
            },
            None => JournalRecord::Observed {
                lane,
                stream,
                origin,
                event,
            },
        });
    };
    // The run's outcome carries no counts; they ride the engine's own
    // `RunFinished` event, which every completed run emits once.
    let mut finished: Option<RunStats> = None;
    let mut shutdown_requested = false;
    let mut lane_cancel_cause = None;
    let mut timed_out_test = None;
    let outcome = runner.try_execute(|event| {
        // Recorded BEFORE the reporter sees it: a reporter that fails must not
        // take the evidence with it.
        if let ReporterEvent::Test(e) = &event {
            match &e.kind {
                TestEventKind::TestStarted { test_instance, .. }
                | TestEventKind::TestRetryStarted { test_instance, .. } => observe(
                    test_instance.binary_id.to_string(),
                    ObsEvent::Started {
                        name: test_instance.test_name.to_string(),
                    },
                    None,
                ),
                TestEventKind::TestFinished {
                    test_instance,
                    run_statuses,
                    ..
                } => {
                    let (result, signal) =
                        engine_result(&run_statuses.last_status().result, shutdown_requested);
                    let unit_id = test_instance.binary_id.to_string();
                    let test_name = test_instance.test_name.to_string();
                    if result == TestResult::TimedOut {
                        let unit = np.by_id.get(&unit_id).cloned();
                        if timed_out_test.is_none() {
                            let binary = unit.as_ref().map_or_else(
                                || unit_id.clone(),
                                |unit| format!("{} [{} {}]", unit.package, unit.kind, unit.target),
                            );
                            timed_out_test = Some(format!("{binary}::{test_name}"));
                        }
                        // Keep the timeout charge on its binary: test names
                        // can repeat in another target in the same lane.
                        tap.record(JournalRecord::Terminated(Termination {
                            scope: TerminationScope::Lane,
                            lane: Some(tap.lane()),
                            stream: None,
                            cause: TerminationCause::PerTestDeadline,
                            test: Some(test_name.clone()),
                            charged: unit.map(|unit| ChargedTo {
                                resolution: None,
                                unit,
                            }),
                        }));
                    }
                    observe(
                        unit_id,
                        ObsEvent::Finished {
                            name: test_name,
                            result,
                        },
                        signal,
                    );
                }
                TestEventKind::RunBeginCancel { current_stats, .. }
                | TestEventKind::RunBeginKill { current_stats, .. } => {
                    let reason = current_stats.cancel_reason;
                    lane_cancel_cause.get_or_insert_with(|| cancel_cause(reason));
                    // A reporter error or a non-immediate cancellation leaves
                    // running tests alone. A later escalation can signal them.
                    shutdown_requested |= matches!(
                        reason,
                        Some(
                            CancelReason::TestFailureImmediate
                                | CancelReason::GlobalTimeout
                                | CancelReason::Signal
                                | CancelReason::Interrupt
                                | CancelReason::SecondSignal
                        )
                    );
                }
                TestEventKind::RunFinished {
                    run_stats: RunFinishedStats::Single(s),
                    ..
                } => {
                    finished = Some(*s);
                }
                _ => {}
            }
        }
        reporter.report_event(event)
    });
    // `Reporter::finish` is infallible and returns only `ReporterStats`, which
    // this lane does not use.
    let _ = reporter.finish();
    let mut engine_error = None;
    let succeeded = match outcome {
        Ok(outcome) => matches!(outcome, RunOutcome::Success),
        Err(error) => {
            engine_error = Some(error.to_string());
            false
        }
    };
    if lane_cancel_cause == Some(TerminationCause::EngineError) {
        engine_error.get_or_insert_with(|| "the engine reporter failed".into());
    }
    if !succeeded
        && timed_out_test.is_none()
        && execution.failed_tests().is_empty()
        && lane_cancel_cause.is_none()
    {
        engine_error.get_or_insert_with(|| {
            "the engine ended without a test failure or cancellation event".into()
        });
    }
    if succeeded && finished.is_none() {
        engine_error
            .get_or_insert_with(|| "nextest reported success without a run-finished event".into());
    }
    if let Some(detail) = &engine_error {
        let stream = crate::test_runner::next_stream_id();
        let event = termination_event(TerminationCause::EngineError, None);
        execution.observe_event(stream, crate::test_runner::StreamSource::Engine, &event);
        tap.record(JournalRecord::Observed {
            lane: tap.lane(),
            stream,
            origin: StreamOrigin::Unattributed {
                detail: "the nextest engine run".into(),
            },
            event,
        });
        tap.terminate(TerminationScope::Lane, TerminationCause::EngineError, None);
        console.error(&format!("nextest run failed to execute: {detail}"));
    }

    // A timeout's per-test termination is already on its test event and wins
    // over the engine's ensuing fail-fast cancellation.
    if timed_out_test.is_none()
        && engine_error.is_none()
        && let Some(cause) = lane_cancel_cause
    {
        tap.terminate(TerminationScope::Lane, cause, None);
        let stream = crate::test_runner::next_stream_id();
        let event = termination_event(cause, None);
        execution.observe_event(stream, crate::test_runner::StreamSource::Engine, &event);
        tap.record(JournalRecord::Observed {
            lane: tap.lane(),
            stream,
            origin: StreamOrigin::Unattributed {
                detail: "the nextest lane cancellation".into(),
            },
            event,
        });
    }

    let end = if engine_error.is_some() {
        crate::test_runner::StreamEnd::ReadError
    } else {
        crate::test_runner::StreamEnd::Eof
    };
    for (unit_id, stream) in &streams {
        let origin = match np.by_id.get(unit_id) {
            Some(unit) => StreamOrigin::Engine {
                resolution: None,
                unit: unit.clone(),
            },
            None => StreamOrigin::Unattributed {
                detail: format!("engine binary {unit_id}"),
            },
        };
        let event = ObsEvent::StreamEnded { end };
        execution.observe_event(*stream, crate::test_runner::StreamSource::Engine, &event);
        tap.record(JournalRecord::Observed {
            lane: tap.lane(),
            stream: *stream,
            origin,
            event,
        });
    }

    let verdict = crate::test_runner::lane_verdict(&execution);
    if verdict == crate::test_runner::LaneVerdict::BudgetBlown {
        let message = match &timed_out_test {
            Some(test) => format!(
                "test `{test}` exceeded its {} budget in sweep '{label}' - stopping",
                output::format_duration(np.per_test_timeout),
            ),
            None => format!("sweep '{label}' exceeded its run budget - stopping"),
        };
        return Err(DevError::ReportedDiagnostic(console.report_error(message)));
    }
    if verdict == crate::test_runner::LaneVerdict::Stopped {
        return Err(DevError::Interrupted);
    }

    if verdict == crate::test_runner::LaneVerdict::Pass {
        // A success with no `RunFinished` would be a run brokkr cannot count,
        // so it is not passed off as one with zero tests. The missing event is
        // already a typed engine failure above.
        let Some(run_stats) = finished else {
            return Ok(false);
        };
        // Into the grouped test line like every other lane. The engine's
        // `skipped` folds filtered-out and ignored tests into one number, so
        // it goes to the log rather than being passed off as either.
        note_tests(console, run_stats.passed, 0, 0);
        console.detail(&format!(
            "test {label}: {} passed, {} skipped by the engine",
            run_stats.passed, run_stats.skipped
        ));
    }
    Ok(verdict == crate::test_runner::LaneVerdict::Pass)
}

/// A successful cargo status alone cannot establish which binaries were built.
/// Both execution and coverage enumeration need the completed artifact stream.
fn require_build_finished(stdout: &[u8], command: &str) -> Result<(), DevError> {
    let (_, _, complete) = parse_test_binaries(&String::from_utf8_lossy(stdout));
    if complete {
        return Ok(());
    }
    Err(DevError::Build(format!(
        "cargo exited successfully but produced no recognisable artifact stream \
         (expected valid artifacts and a successful build-finished record) for: {command}"
    )))
}

/// The sweep's filters compiled onto the engine's own surfaces - the one
/// place a sweep's selection is translated for the engine, so preparation and
/// execution (which runs the prepared list) cannot disagree.
fn sweep_engine_filter(
    sweep: &PlannedSweep,
    test_name: Option<&str>,
    pcx: &ParseContext<'_>,
    known_groups: &nextest_filtering::KnownGroups,
) -> Result<TestFilter, DevError> {
    let mut patterns = TestFilterPatterns::new(
        sweep
            .filters
            .only()
            .map(|filter| filter.pattern.clone())
            .chain(test_name.map(str::to_owned))
            .collect(),
    );
    let run_ignored = if sweep.filters.include_ignored {
        RunIgnored::All
    } else {
        RunIgnored::default()
    };
    for filter in sweep
        .filters
        .skips()
        .filter(|filter| filter.package.is_none())
    {
        patterns.add_skip_pattern(filter.pattern.clone());
    }
    // ONE filterset: the engine ORs the filtersets it is handed (a test runs if
    // any of them admits it), so one filterset per skip made disjoint skips
    // admit everything - `not A` admits what `not B` excludes. The skips are
    // subtractions that must all hold, so they are one conjunction.
    let mut filtersets: Vec<Filterset> = Vec::new();
    // `exclude_tests` joins the same conjunction: each excluded target is one
    // more subtraction every admitted test must clear. Explicit matcher
    // prefixes (`=` equality, `#` glob), as nextest asks of generated
    // expressions; the names were held to a filterset-safe charset when the
    // config loaded, and to a live target before this filter is compiled -
    // the engine refuses a `binary()` matcher no binary answers to.
    let exclusions: Vec<String> = sweep
        .filters
        .exclude
        .iter()
        .map(|t| format!("not (kind(=test) & binary(#{}))", t.as_str()))
        .collect();
    let skips = qualified_skips_filterset(sweep.filters.skips())?;
    let conjunction: Vec<String> = skips
        .into_iter()
        .chain(exclusions.into_iter().map(|e| format!("({e})")))
        .collect();
    if !conjunction.is_empty() {
        let expr = conjunction.join(" & ");
        let parsed = Filterset::parse(expr.clone(), pcx, FiltersetKind::Test, known_groups)
            .map_err(|e| {
                DevError::Config(format!(
                    "qualified skips and test exclusions `{expr}` did not compile: {e:?}"
                ))
            })?;
        filtersets.push(parsed);
    }
    TestFilter::new(NextestRunMode::Test, run_ignored, patterns, filtersets)
        .map_err(|e| DevError::Config(format!("nextest test filter: {e}")))
}

/// Every package-qualified skip as one filterset: the conjunction of their
/// negations, `None` when there are none.
fn qualified_skips_filterset<'a>(
    skips: impl IntoIterator<Item = &'a crate::profile::Filter>,
) -> Result<Option<String>, DevError> {
    let mut terms = Vec::new();
    for skip in skips {
        let Some(package) = skip.package.as_deref() else {
            continue;
        };
        terms.push(format!(
            "({})",
            qualified_skip_filterset(package, &skip.pattern)?
        ));
    }
    Ok((!terms.is_empty()).then(|| terms.join(" & ")))
}

/// The filterset for one package-qualified skip: exclude tests matching the
/// pattern *within that package only*, exactly the semantics brokkr's own
/// evaluator gives the libtest lanes.
///
/// Values are interpolated into filterset source text, so the charset is
/// restricted to what a test path or package name can contain - anything
/// else is refused rather than escaped, because a wrongly-escaped filter
/// silently changes which tests run.
fn qualified_skip_filterset(package: &str, pattern: &str) -> Result<String, DevError> {
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'))
    };
    if !ok(package) || !ok(pattern) {
        return Err(DevError::Config(format!(
            "qualified skip {{ package = \"{package}\", pattern = \"{pattern}\" }} contains characters the \
             nextest filterset translation does not interpolate; use a libtest entry for this \
             shape."
        )));
    }
    Ok(format!("not (package({package}) & test(~{pattern}))"))
}

#[cfg(test)]
mod nextest_lane_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn generated_configs_are_private_complete_and_owner_only() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt as _;
        let root = crate::test_scratch::scratch("nextest_lane", "atomic_config");
        let path = root.join("config.toml");
        let first = GeneratedEngineConfig::write(console, &path, b"old = true\n").unwrap();
        let second = GeneratedEngineConfig::write(console, &path, b"new = true\n").unwrap();
        assert_ne!(first.path, second.path);
        assert_eq!(
            std::fs::read_to_string(&first.path).unwrap(),
            "old = true\n"
        );
        assert_eq!(
            std::fs::read_to_string(&second.path).unwrap(),
            "new = true\n"
        );
        for config in [&first, &second] {
            assert_eq!(
                std::fs::metadata(&config.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        drop(first);
        drop(second);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    fn planned(declaration: crate::profile::SweepDecl) -> PlannedSweep {
        PlannedSweep::resolve(declaration, false)
    }

    #[test]
    fn the_engine_reader_sees_records_past_a_lookalike_terminator() {
        let terminal = r#"{"reason":"build-finished","success":true}"#;
        let stdout = format!("cargo text\n{terminal}\nlater record\n{terminal}");
        let mut seen = Vec::new();
        nextest_lane_artifacts(&stdout, crate::check_cmd::Digests::READ, |line| {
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
            br#"{"reason":"compiler-artifact"}"#.as_slice(),
            br#"{"reason":"build-finished","success":false}"#,
            br#"{"reason":"build-finished","success":"true"}"#,
            br#"{"nested":{"reason":"build-finished","success":true}}"#,
            b"{\"reason\":\"compiler-artifact\"}\n{\"reason\":\"build-finished\",\"success\":true}",
        ] {
            let err = require_build_finished(invalid, command).unwrap_err();
            let message = err.to_string();
            assert!(
                message.contains("successful build-finished record"),
                "{message}"
            );
            assert!(message.contains(command), "{message}");
        }
        let complete = br#" { "success": true, "reason": "build-finished" } "#;
        assert!(require_build_finished(complete, command).is_ok());
    }

    /// The engine lane's preparation captures the runtime fingerprint from its
    /// own artifact stream - the one `prepare_nextest` stores on the lane -
    /// so a support bin another lane rebuilds since the plan is drift at the
    /// lane's verification. It used to discard the index and store `None`,
    /// and verification then never looked past the test executables.
    #[test]
    fn the_engine_lane_captures_its_runtime_fingerprint() {
        let dir = crate::test_scratch::scratch("nextest_lane", "runtime_fingerprint");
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
        let art =
            nextest_lane_artifacts(&stdout, crate::check_cmd::Digests::READ, |_| Ok(())).unwrap();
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

    // The sweep env must reach the engine's test processes, which only read
    // cargo's `[env]` table. Every entry is forced (a sweep value beats an
    // inherited one, as `Command::env` does on the libtest lanes), awkward
    // keys and values survive quoting, and the hold variables and the
    // orphan-reap token come from the final child policy.
    #[test]
    fn the_sweep_env_renders_as_a_forced_cargo_env_table() {
        let console = &crate::output::ConsoleSession::new();
        use crate::child_env::{
            CAPABILITY_ENV, EXEC_ENV, LEASE_MARKER_ENV, RUSTC_INFO_CACHE_ENV, TEST_RUN_ENV,
        };

        let pairs = [
            ("BROKKR_TEST_PLATFORM", "1"),
            ("WEIRD.KEY", "a \"quoted\" value"),
            (CAPABILITY_ENV, "stale"),
            (TEST_RUN_ENV, "stale"),
            (EXEC_ENV, ""),
            (RUSTC_INFO_CACHE_ENV, "1"),
            (LEASE_MARKER_ENV, "legacy"),
        ];
        let body = sweep_env_config_body(console, &pairs);
        let parsed: toml::Table = toml::from_str(&body).unwrap();
        let env = parsed["env"].as_table().unwrap();
        let platform = env["BROKKR_TEST_PLATFORM"].as_table().unwrap();
        assert_eq!(platform["value"].as_str(), Some("1"));
        assert_eq!(platform["force"].as_bool(), Some(true));
        assert_eq!(platform["relative"].as_bool(), Some(false));
        assert_eq!(
            env["WEIRD.KEY"]["value"].as_str(),
            Some("a \"quoted\" value")
        );
        assert_eq!(env[LEASE_MARKER_ENV]["value"].as_str(), Some("legacy"));
        let without_overrides: toml::Table =
            toml::from_str(&sweep_env_config_body(console, &[])).unwrap();
        let baseline = without_overrides["env"].as_table().unwrap();
        for key in [CAPABILITY_ENV, TEST_RUN_ENV, RUSTC_INFO_CACHE_ENV] {
            assert_eq!(env.get(key), baseline.get(key), "{key}: {body}");
        }
        // Each rendering allocates its own cohort if the test holds a lock.
        assert_eq!(env.contains_key(EXEC_ENV), baseline.contains_key(EXEC_ENV));
        assert_ne!(
            env.get(EXEC_ENV).and_then(|entry| entry["value"].as_str()),
            Some("")
        );
    }

    /// The engine ORs the filtersets it is given (nextest-runner's
    /// `BinaryFilter::check_match` folds them with `logic_or`), so disjoint
    /// qualified skips given one filterset each admit everything: a test
    /// excluded by one skip is admitted by the other's negation. They must be
    /// ONE filterset, the conjunction of the negations.
    #[test]
    fn qualified_skips_are_one_conjunction_of_negations() {
        use crate::profile::{Filter, FilterKind, FilterOrigin};
        let skip = |package: &str, pattern: &str| Filter {
            kind: FilterKind::Skip,
            pattern: pattern.into(),
            package: Some(package.into()),
            origin: FilterOrigin::Entry("e".into()),
        };
        let empty: [Filter; 0] = [];
        assert_eq!(qualified_skips_filterset(empty.iter()).unwrap(), None);
        let one = [skip("a", "slow")];
        assert_eq!(
            qualified_skips_filterset(one.iter()).unwrap().as_deref(),
            Some("(not (package(a) & test(~slow)))")
        );
        let both = [skip("a", "slow"), skip("b", "flaky")];
        let both = qualified_skips_filterset(both.iter()).unwrap().unwrap();
        assert_eq!(
            both,
            "(not (package(a) & test(~slow))) & (not (package(b) & test(~flaky)))"
        );
        assert!(
            !both.contains('|'),
            "no alternative: every skip must hold: {both}"
        );
        // The interpolation rule still holds for every entry.
        let invalid = [skip("a", "slow"), skip("b", "has space")];
        assert!(qualified_skips_filterset(invalid.iter()).is_err());
    }

    /// A one-package workspace laid out under `root`: its `cargo metadata`
    /// document, the artifact stream a build of its one test target would
    /// emit, and that target's executable - a shell script that lists two
    /// tests (`fast`, `slow`) and sleeps far past any ceiling when asked to
    /// run `slow`. Everything the engine reads, with no cargo involved.
    fn engine_fixture(root: &Path) -> (String, String) {
        use std::os::unix::fs::PermissionsExt as _;
        let pkg = root.join("core");
        let deps = root.join("target/debug/deps");
        std::fs::create_dir_all(pkg.join("tests")).unwrap();
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(
            pkg.join("Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[[test]]\nname = \"suite\"\n",
        )
        .unwrap();
        let exe = deps.join("suite-1");
        std::fs::write(
            &exe,
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *--list*--ignored*) exit 0 ;;\n\
             *--list*) echo 'fast: test'; echo 'slow: test'; exit 0 ;;\n\
             esac\n\
             case \"$*\" in\n\
             *slow*) sleep 30 ;;\n\
             esac\n\
             exit 0\n",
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

    /// Wiring through the REAL engine: a test that blows the engine's
    /// per-test cap fails the run and records the stop on the tap, from the
    /// events `run_nextest_engine` collects itself (nothing is injected), and
    /// a lane whose tests finish passes.
    ///
    /// Both selections use private generated config files, so concurrent
    /// preparation cannot substitute another selection's environment. Each
    /// lane runs from the record preparation builds out of the assembly.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_real_engine_run_reports_its_timeout() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("nextest_lane", "real_engine");
        let (metadata, stream) = engine_fixture(&root);
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            &root,
            &root,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );
        let inputs = LaneInputs {
            project: None,
            project_root: &root,
            state_root: &root,
            target_dir: &root,
            allow_flags: &[],
            owners: &owners,
            commands: false,
            certifying: false,
            doctests: false,
            universe_selectors: &NO_UNIVERSE_SELECTORS,
        };
        let assemble = |sweep: &PlannedSweep| {
            assemble_nextest_lane(
                console,
                &inputs,
                sweep,
                vec!["-p".into(), "core".into()],
                &LaneEnv::default(),
                &NextestBuild {
                    metadata_json: &metadata,
                    stdout: &stream,
                    test_name: None,
                    build_platforms: build_platforms(console, &root, &[], None).unwrap(),
                    // One second: the cap the synthesized config carries.
                    ceiling: std::time::Duration::from_secs(1),
                },
                crate::check_cmd::Digests::READ,
            )
            .unwrap()
        };

        // Both tests listed; the slow one runs into the cap.
        let sweep = planned(crate::profile::SweepDecl {
            label: "engine".into(),
            lane_exec: crate::profile::LaneExec::Nextest { threads: Some(1) },
            ..Default::default()
        });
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
        let timed_out = run_nextest_engine(console, "engine", Some(1), np, &tap).unwrap_err();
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
        let passed = run_nextest_engine(
            console,
            "engine",
            Some(1),
            quick.nextest.as_ref().unwrap(),
            &LaneTap::new(0),
        )
        .unwrap();
        assert!(passed);
    }

    /// `exclude_tests` reaches the REAL engine's filterset: excluding the one
    /// target leaves nothing selected (so the expression compiled and the
    /// engine applied it), and a name matching no target is refused as stale.
    #[test]
    fn an_exclusion_reaches_the_engine_filter() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("nextest_lane", "exclusion");
        let (metadata, stream) = engine_fixture(&root);
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            &root,
            &root,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );
        let inputs = LaneInputs {
            project: None,
            project_root: &root,
            state_root: &root,
            target_dir: &root,
            allow_flags: &[],
            owners: &owners,
            commands: false,
            certifying: false,
            doctests: false,
            universe_selectors: &NO_UNIVERSE_SELECTORS,
        };
        let assemble = |exclude: &str| {
            let sweep = planned(crate::profile::SweepDecl {
                label: "engine".into(),
                lane_exec: crate::profile::LaneExec::Nextest { threads: Some(1) },
                filters: crate::profile::LaneFilters {
                    exclude: vec![crate::profile::TargetName::new(exclude)],
                    ..Default::default()
                },
                ..Default::default()
            });
            assemble_nextest_lane(
                console,
                &inputs,
                &sweep,
                vec!["-p".into(), "core".into()],
                &LaneEnv::default(),
                &NextestBuild {
                    metadata_json: &metadata,
                    stdout: &stream,
                    test_name: None,
                    build_platforms: build_platforms(console, &root, &[], None).unwrap(),
                    ceiling: std::time::Duration::from_secs(1),
                },
                crate::check_cmd::Digests::READ,
            )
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

    #[test]
    fn only_sigkill_during_shutdown_can_be_an_interruption() {
        use nextest_runner::config::elements::SlowTimeoutResult;
        let aborted = |signal| ExecutionResultDescription::Fail {
            failure: FailureDescription::Abort {
                abort: AbortDescription::UnixSignal { signal, name: None },
            },
            leaked: false,
        };
        assert_eq!(
            engine_result(&aborted(libc::SIGKILL), true),
            (TestResult::Interrupted, None)
        );
        assert_eq!(
            engine_result(&aborted(libc::SIGKILL), false),
            (TestResult::Failed, Some(libc::SIGKILL)),
        );
        assert_eq!(
            engine_result(&aborted(libc::SIGABRT), true),
            (TestResult::Failed, Some(libc::SIGABRT)),
        );
        assert_eq!(
            engine_result(&aborted(libc::SIGSEGV), true),
            (TestResult::Failed, Some(libc::SIGSEGV)),
        );
        let exited = ExecutionResultDescription::Fail {
            failure: FailureDescription::ExitCode { code: 101 },
            leaked: false,
        };
        assert_eq!(engine_result(&exited, true), (TestResult::Failed, None));
        let lenient = ExecutionResultDescription::Timeout {
            result: SlowTimeoutResult::Pass,
        };
        assert_eq!(engine_result(&lenient, false), (TestResult::TimedOut, None));
        assert_eq!(
            engine_result(&ExecutionResultDescription::Pass, true),
            (TestResult::Ok, None)
        );
        assert_eq!(
            cancel_cause(Some(CancelReason::TestFailureImmediate)),
            TerminationCause::FailFast
        );
        assert_eq!(
            cancel_cause(Some(CancelReason::ReportError)),
            TerminationCause::EngineError
        );
    }
}
