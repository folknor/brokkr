//! `brokkr bench NAME`: a script bench's runs, one per arm, end to end.
//!
//! Before any attempt, the bench's params are bound against the resolved
//! view (`super::params`, `super::view`) into every arm they fan out to,
//! every arm's bound files reserved for reading, the script's `preflight`
//! run for every arm when it declares one (`preflight`), and the bound files
//! digested; a refusal there stores nothing, for any arm.
//!
//! Then every distinct build the arms ask for is made, once each (`builds`):
//! the build the bench's TOML asks for (host features folded in), in the
//! `--commit` worktree when given, failing when the tree built is no longer
//! at that commit once it is done. The script's `validate_built`, when it
//! declares one, runs for every arm against the build that arm measures
//! (`built`); a refusal there stores nothing either, failed builds included.
//!
//! Each arm is then one attempt with one document
//! (`reference/bench-store.md`), run in order; one that fails does not stop
//! the rest, a stop or a publication failure ends the invocation. An arm is
//! iterations of its build's snapshot, each a fresh Lua state over one frozen
//! compiled script, an owner lease and its children on the resource protocol
//! (`reference/bench-resources.md`), then one publication to the per-user
//! bench store, local or the configured results server. Whatever the attempt
//! reached is published, a failed build or an interrupted iteration
//! included; the command then fails if any arm did.

use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
mod builds;
mod built;
mod capture;
mod completion;
pub(crate) mod contract;
mod host;
pub(crate) use host::BENCH_HOST_POLICIES;
mod preflight;
mod probe;
mod recipe;
mod rounds;
pub(crate) use rounds::BENCH_ROUND_POLICIES;
#[cfg(test)]
mod run_tests;
mod stored_config;
mod validate;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::document_budget::{self, Budget as DocumentBudget};
use super::lua;
use super::params;
use super::view;
use crate::config::bench::{Bench, BenchScript, BuildRecipe, Domain};
use crate::error::DevError;
use crate::output;
use crate::project::Detection;
use brokkr_bench_store as store;
use builds::{BuildKey, BuildRecord, Built, FailedBuild, Job, Phase, Recipe, RunStart};

/// The CLI flags and unparsed params of a `brokkr bench` invocation.
pub(crate) struct BenchArgs {
    /// The bench to run, or with `--rounds` a comma list of benches; `None`
    /// lists the benches.
    pub(crate) name: Option<String>,
    /// Run each commit's build, in a persistent worktree: at most one
    /// without `--rounds`.
    pub(crate) commits: Vec<String>,
    pub(crate) iterations: Option<std::num::NonZeroU32>,
    /// `--deadline SECONDS`: each iteration's deadline, over the bench's.
    pub(crate) deadline: Option<std::time::Duration>,
    /// `--rounds N`: run the competitors as N interleaved rounds
    /// (`rounds`).
    pub(crate) rounds: Option<std::num::NonZeroU32>,
    /// `--versus PARAM`: the param whose values are the competitors.
    pub(crate) versus: Option<String>,
    /// `--hotpath`: build with the bench's `hotpath_features` and require
    /// every marked call to capture.
    pub(crate) hotpath: bool,
    /// `--alloc`: build with the bench's `alloc_features` and require every
    /// marked call to capture. Exclusive with `hotpath`.
    pub(crate) alloc: bool,
    /// Everything after NAME, unparsed: the bench's own params.
    pub(crate) params: Vec<String>,
    /// `--dry-run`: bind and validate every arm, resolve the commit, check
    /// the inputs and their pins, then stop before anything is built.
    pub(crate) dry_run: bool,
    /// `--test`: run the project's contract tests (`bench_tests`) instead.
    pub(crate) test: bool,
    pub(crate) replay: Option<String>,
}

impl BenchArgs {
    /// Resolve the mode and parse params before dispatch sets up state.
    pub(crate) fn request<'a>(
        &'a self,
        benches: &'a BTreeMap<String, Bench>,
    ) -> Result<Request<'a>, DevError> {
        Ok(Request {
            args: self,
            intent: self.intent(benches)?,
        })
    }

    fn intent<'a>(&'a self, benches: &'a BTreeMap<String, Bench>) -> Result<Intent<'a>, DevError> {
        let has_options = !self.commits.is_empty()
            || self.iterations.is_some()
            || self.deadline.is_some()
            || self.rounds.is_some()
            || self.versus.is_some()
            || self.hotpath
            || self.alloc
            || self.dry_run;
        if let Some(uuid) = self.replay.as_deref() {
            if !store::valid_uuid(uuid) {
                return Err(DevError::Usage(
                    "--replay requires a full lowercase run UUID".into(),
                ));
            }
            return Ok(Intent::Replay(uuid));
        }
        if self.test {
            if has_options || self.name.is_some() || !self.params.is_empty() {
                return Err(DevError::Usage(
                    "--test runs every contract test under bench_tests and takes no bench, \
                     params or other option"
                        .into(),
                ));
            }
            return Ok(Intent::Test);
        }
        let Some(name) = self.name.as_deref() else {
            if has_options {
                return Err(DevError::Usage("bench options require a bench NAME".into()));
            }
            return Ok(Intent::List);
        };
        let measurement = match (self.hotpath, self.alloc) {
            (false, false) => store::Measurement::Timing,
            (true, false) => store::Measurement::Hotpath,
            (false, true) => store::Measurement::Alloc,
            (true, true) => {
                return Err(DevError::Usage(
                    "--hotpath and --alloc exclude each other: a run measures one".into(),
                ));
            }
        };
        if let Some(count) = self.rounds {
            return rounds::intent(self, name, count, benches, measurement).map(Intent::Rounds);
        }
        if let Some(why) = rounds_only(self, name) {
            return Err(DevError::Usage(why));
        }
        let bench = find(benches, name)?;
        check_measurement(bench, measurement)?;
        let target = Target {
            bench,
            given: params::parse(bench, &self.params)?,
        };
        if target.given.help {
            Ok(Intent::Describe(target))
        } else {
            Ok(Intent::Arms(target, measurement))
        }
    }

    fn iteration_count(&self, bench: &Bench) -> u32 {
        self.iterations
            .map_or(bench.iterations, std::num::NonZeroU32::get)
    }

    /// The one `--commit`, outside `--rounds`, where only one is accepted.
    fn commit(&self) -> Option<&str> {
        self.commits.first().map(String::as_str)
    }
}

/// The same parsed request decides whether dispatch takes a hold and what
/// the runner does after dispatch sets up the invocation.
pub(crate) struct Request<'a> {
    args: &'a BenchArgs,
    intent: Intent<'a>,
}

/// Command intent from the command line and the declared bench tables.
/// Binding against the resolved view and running hooks belong to preparation.
enum Intent<'a> {
    List,
    Test,
    Replay(&'a str),
    Describe(Target<'a>),
    Arms(Target<'a>, store::Measurement),
    Rounds(rounds::Intent<'a>),
}

struct Target<'a> {
    bench: &'a Bench,
    given: params::Given,
}

/// `brokkr bench --test`: every contract-test file under `bench_tests`,
/// run as `brokkr check`'s `bench` phase runs them, each failure printed.
fn run_tests(console: &ConsoleSession, detection: &Detection) -> Result<(), DevError> {
    let Some(dir) = detection.config.bench_tests.as_deref() else {
        return Err(DevError::Config(
            "brokkr bench --test: this project's brokkr.toml sets no bench_tests, the \
             directory its contract tests live in"
                .into(),
        ));
    };
    let suite = contract::run_files(
        console,
        contract::Context {
            benches: detection.config.benches.clone(),
            composed: detection.config_sources.composed().clone(),
            project_root: detection.project_root.as_path().to_path_buf(),
            library: detection.config.bench_lib.clone(),
        },
        dir,
    )?;
    let mut findings = suite.discovery;
    findings.extend(suite.execution);
    if findings.is_empty() {
        console.bench_msg(&format!(
            "{} passed",
            output::count(suite.paths.len(), "contract-test file")
        ));
        return Ok(());
    }
    let lines = findings
        .iter()
        .map(ToString::to_string)
        .chain(std::iter::once(format!(
            "{} failed",
            output::count(findings.len(), "contract test")
        )));
    Err(DevError::ReportedDiagnostic(console.report_errors(lines)))
}

brokkr_policy::declare! {
    pub(crate) BENCH_RUNNER_POLICIES in "src/bench/runner/mod.rs" {
        /// The stdout and stderr preview a script sees of each child, in bytes.
        pub(crate) const PREVIEW_BYTES: Bytes(usize) = 1024 * 1024;
        "Bench result preview cap";
    }
}

impl Request<'_> {
    pub(crate) fn reads_only(&self) -> bool {
        self.args.dry_run
            || !matches!(
                self.intent,
                Intent::Arms(..) | Intent::Rounds(_) | Intent::Replay(_)
            )
    }

    pub(crate) fn run(
        self,
        console: &ConsoleSession,
        detection: &Detection,
        invocation: &crate::run_invocation::RunInvocation,
        hold: Option<&LockGuard>,
    ) -> Result<(), DevError> {
        match self.intent {
            Intent::List => {
                list(console, &detection.config.benches);
                Ok(())
            }
            Intent::Test => run_tests(console, detection),
            Intent::Replay(uuid) => {
                require_bench_hold(hold)?;
                let server = detection.config.results_server.as_ref().ok_or_else(|| {
                    DevError::Config(
                        "bench --replay needs the original results_server configured".into(),
                    )
                })?;
                let client = super::remote::Client::new(server)?;
                super::outbox::Outbox::open()?.replay(
                    console,
                    &client,
                    uuid,
                    detection.project.name(),
                )?;
                console.bench_msg(&format!(
                    "run {uuid} stored at results server {}",
                    client.shown()
                ));
                Ok(())
            }
            Intent::Describe(Target { bench, given }) => {
                let hostname = crate::config::hostname()?;
                let view = view::build(
                    detection.config_sources.composed(),
                    &hostname,
                    detection.project_root.as_path(),
                );
                describe(console, bench, detection, &given, &view);
                Ok(())
            }
            Intent::Arms(target, measurement) => run_arms(
                console,
                self.args,
                target,
                measurement,
                detection,
                invocation,
                hold,
            ),
            Intent::Rounds(intent) => {
                rounds::run(console, self.args, intent, detection, invocation, hold)
            }
        }
    }
}

fn require_bench_hold(hold: Option<&LockGuard>) -> Result<&LockGuard, DevError> {
    hold.ok_or_else(|| DevError::Internal("a measured bench requires the brokkr lock".into()))
}

/// `brokkr bench NAME` without `--rounds`: each arm its own run, in order.
#[allow(
    clippy::too_many_lines,
    reason = "The arms share one invocation preparation and input hold."
)]
fn run_arms(
    console: &ConsoleSession,
    args: &BenchArgs,
    target: Target<'_>,
    measurement: store::Measurement,
    detection: &Detection,
    invocation: &crate::run_invocation::RunInvocation,
    hold: Option<&LockGuard>,
) -> Result<(), DevError> {
    let hostname = crate::config::hostname()?;
    let view = view::build(
        detection.config_sources.composed(),
        &hostname,
        detection.project_root.as_path(),
    );
    let config = Arc::new(view.lua());
    let mut libraries = super::library::Libraries::new();
    let mut entry = prepare_bench(console, target, &view, &mut libraries, |error| error)?;
    prepare_pure(console, std::slice::from_mut(&mut entry), &config)?;
    let bench = entry.bench;
    let name = &bench.name;
    let container = iteration_container(console, detection, &hostname)?;
    let revisions = Revisions::resolve(console, args, detection)?;
    let commit = &revisions.commits[0];
    let selected = recipe::select(console, bench, &revisions, 0, measurement)?;
    if args.dry_run {
        digest_inputs(
            console,
            std::slice::from_mut(&mut entry),
            detection,
            params::Depth::PinsOnly,
        )?;
        return dry_run(
            console,
            args,
            measurement,
            &entry,
            selected,
            detection,
            commit,
        );
    }
    let hold = require_bench_hold(hold)?;
    let trims = entry.trims.clone();
    let (mut destination, prepared) = prepare(
        console,
        detection,
        std::slice::from_mut(&mut entry),
        &config,
        &revisions,
        &BTreeSet::from([(0, 0)]),
        &trims,
    )?;
    // The whole invocation from here, worktree setup and publication
    // included: a stop that lands between two children, during a build or
    // while publishing is recorded rather than taking the default action, so
    // the attempt is still published (interrupted, unless something it
    // observed decided it).
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    let selections = BTreeMap::from([((0, 0), selected)]);
    let mut run = Invocation {
        hold,
        detection,
        entries: std::slice::from_ref(&entry),
        selections: &selections,
        revisions: &revisions,
        config: &config,
        hostname: &hostname,
        container: &container,
        iterations: args.iteration_count(bench),
        argv: crate::history::redact_secret_argv(&invocation.argv),
        measurement,
        deadline: args.deadline,
        prepared,
    };
    let labels = &entry.labels;
    let recipes: Vec<Recipe> = (0..labels.len())
        .map(|arm| Recipe {
            bench: 0,
            arm,
            commit: 0,
        })
        .collect();
    let mut keys = Vec::new();
    let build_of: Vec<usize> = entry
        .arms
        .iter()
        .map(|bound| {
            let key = BuildKey::of(console, detection, selected, 0, bound, measurement);
            builds::intern(&mut keys, key)
        })
        .collect();
    let jobs: Vec<(Recipe, Option<String>)> = (0..keys.len())
        .filter_map(|build| {
            let first = build_of.iter().position(|b| *b == build)?;
            let line = (keys.len() > 1)
                .then(|| format!("build {}/{}: {}", build + 1, keys.len(), labels[first]));
            Some((recipes[first], line))
        })
        .collect();
    let phase = run.build_all(console, name, jobs);
    if phase.ended.is_none() {
        let planned: Vec<_> = recipes
            .iter()
            .filter_map(|recipe| Some((*recipe, phase.ready(build_of[recipe.arm])?)))
            .collect();
        if let Err(error) = run.validate_built(console, &planned) {
            phase.report_unstored(console, name);
            return Err(error);
        }
    }
    measure_arms(console, &run, &recipes, &build_of, phase, &mut destination)
}

/// The arms once the invocation is validated: the failed builds published,
/// one run for each arm a build served, then every arm that has a build
/// measured and published in order.
fn measure_arms(
    console: &ConsoleSession,
    run: &Invocation<'_>,
    recipes: &[Recipe],
    build_of: &[usize],
    phase: Phase,
    destination: &mut Destination,
) -> Result<(), DevError> {
    let entry = &run.entries[0];
    let (name, labels) = (&entry.bench.name, &entry.labels);
    let total = labels.len();
    let mut attempted = vec![false; total];
    let left = |attempted: &[bool]| -> Vec<String> {
        let unattempted = attempted.iter().zip(labels).filter(|(done, _)| !**done);
        unattempted.map(|(_, label)| label.clone()).collect()
    };
    let announce = |arm: usize| {
        let label = labels[arm].as_str();
        if total > 1 {
            console.bench_msg(&format!("arm {}/{total}: {label}", arm + 1));
        }
        if label.is_empty() {
            name.clone()
        } else {
            format!("{name} ({label})")
        }
    };
    let mut failed: Vec<usize> = Vec::new();
    for (build, made) in phase.failed() {
        let served = recipes.iter().filter(|r| build_of[r.arm] == build);
        // A build that failed is every arm's it served. One that was stopped
        // decided nothing for the arms after the first.
        let take = if made.interrupted() { 1 } else { usize::MAX };
        for recipe in served.take(take) {
            let document = match run.failed_build(console, recipe, made, None) {
                Ok(document) => document,
                Err(error) => {
                    not_run(console, name, &left(&attempted));
                    return Err(error);
                }
            };
            attempted[recipe.arm] = true;
            let shown = announce(recipe.arm);
            match publish_arm(console, destination, &document, &shown, made.took) {
                Ok(()) => {}
                // The phase says so below, once every failure is published.
                Err(DevError::Interrupted) if made.interrupted() => {}
                Err(error) => {
                    not_run(console, name, &left(&attempted));
                    return Err(error);
                }
            }
            failed.push(recipe.arm);
        }
    }
    if let Some(error) = phase.ended {
        not_run(console, name, &left(&attempted));
        return Err(error);
    }
    for recipe in recipes {
        let Some(built) = phase.ready(build_of[recipe.arm]) else {
            continue;
        };
        if crate::shutdown::should_unwind() {
            not_run(console, name, &left(&attempted));
            return Err(DevError::Interrupted);
        }
        let shown = announce(recipe.arm);
        let clock = Instant::now();
        let document = match run.measure(console, recipe, built, None) {
            Ok(document) => document,
            Err(error) => {
                not_run(console, name, &left(&attempted));
                return Err(error);
            }
        };
        attempted[recipe.arm] = true;
        if let Err(error) = publish_arm(console, destination, &document, &shown, clock.elapsed())
            .and_then(|()| reap_confirmed(&document))
        {
            not_run(console, name, &left(&attempted));
            return Err(error);
        }
        if matches!(document.outcome, store::RunOutcome::Failed { .. }) {
            failed.push(recipe.arm);
        }
    }
    failed.sort_unstable();
    let failed: Vec<&str> = failed.iter().map(|arm| labels[*arm].as_str()).collect();
    summary(console, name, total, &failed)
}

/// What every arm or cell of an invocation shares once preparation is done.
struct Invocation<'a> {
    hold: &'a LockGuard,
    detection: &'a Detection,
    entries: &'a [PreparedBench<'a>],
    /// The recipe each planned bench builds at each commit.
    selections: &'a BTreeMap<(usize, usize), recipe::Selected<'a>>,
    revisions: &'a Revisions,
    config: &'a Arc<lua::Value>,
    hostname: &'a str,
    container: &'a Path,
    iterations: u32,
    argv: Vec<String>,
    measurement: store::Measurement,
    /// `--deadline`, which overrides every bench's own.
    deadline: Option<Duration>,
    prepared: Prepared,
}

impl Invocation<'_> {
    fn attempt(&self, recipe: &Recipe) -> Attempt<'_> {
        let entry = &self.entries[recipe.bench];
        let bound = &entry.arms[recipe.arm];
        let key = (recipe.bench, recipe.commit);
        Attempt {
            hold: self.hold,
            detection: self.detection,
            bench: entry.bench,
            // Every planned (bench, commit) was selected when the invocation
            // was planned, as its hooks' modules were.
            selected: self.selections[&key],
            frozen: &entry.frozen,
            bound,
            args: bound.args(),
            inputs: bound.inputs(),
            inputs_held: self.prepared.inputs_held.as_deref(),
            config: Arc::clone(self.config),
            committed: !self.revisions.live,
            hostname: self.hostname,
            container: self.container,
            iterations: self.iterations,
            argv: self.argv.clone(),
            measurement: self.measurement,
            hook_modules: &self.prepared.modules[&key][recipe.arm],
            fstrim: self
                .prepared
                .helper
                .as_ref()
                .filter(|_| entry.trims[recipe.arm]),
            deadline: self.deadline.or(entry.bench.deadline),
        }
    }

    fn commit(&self, recipe: &Recipe) -> &crate::git::Commit {
        &self.revisions.commits[recipe.commit]
    }

    /// Make every build, each for the first arm or cell it serves, given
    /// with its console line.
    fn build_all(
        &self,
        console: &ConsoleSession,
        name: &str,
        jobs: Vec<(Recipe, Option<String>)>,
    ) -> Phase {
        Phase::run(
            console,
            name,
            self.revisions.live,
            &self.prepared.tree,
            self.prepared.keep,
            jobs.into_iter().map(|(recipe, line)| Job {
                attempt: self.attempt(&recipe),
                commit: self.commit(&recipe),
                line,
            }),
        )
    }

    /// Run the scripts' `validate_built()` for every planned arm whose build
    /// was made, against that build: any refusal refuses the invocation
    /// whole, before anything is measured or stored, a failed build's run
    /// included. A stop wins over every refusal.
    ///
    /// The bound files were digested before the builds, and these children
    /// are given their paths as strings, as a preflight's are. So once any
    /// ran, every input is digested again and must be what it was: a run's
    /// recorded digest is of the bytes it measured, as far as brokkr can see.
    fn validate_built(
        &mut self,
        console: &ConsoleSession,
        planned: &[(Recipe, &Built)],
    ) -> Result<(), DevError> {
        let ran = self.judge_built(console, planned);
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        ran
    }

    fn judge_built(
        &mut self,
        console: &ConsoleSession,
        planned: &[(Recipe, &Built)],
    ) -> Result<(), DevError> {
        let mut refusals = Vec::new();
        let mut launched = false;
        for (recipe, built) in planned {
            let entry = &self.entries[recipe.bench];
            if !entry.frozen.script.has_validate_built() {
                continue;
            }
            if crate::shutdown::should_unwind() {
                return Err(DevError::Interrupted);
            }
            let host = built::BuiltHost {
                console: console.clone(),
                config: Arc::clone(self.config),
                program: built.program.clone(),
                cwd: self.detection.project_root.as_path().to_path_buf(),
                since: self.prepared.sinces[recipe.commit].clone(),
                launched: false,
            };
            let hook = lua::Hook::ValidateBuilt;
            let bound = &entry.arms[recipe.arm];
            let (ran, host) = preparation_hook(console, hook, &entry.frozen.script, bound, host);
            launched |= host.launched;
            let key = (recipe.bench, recipe.commit);
            if let Some(modules) = self.prepared.modules.get_mut(&key) {
                modules[recipe.arm].extend(ran.modules);
            }
            let name = self.revisions.name_at(&entry.bench.name, recipe.commit);
            let label = shown(&name, &entry.labels[recipe.arm]);
            judge(hook, &label, ran.outcome, &mut refusals)?;
        }
        settle((), refusals)?;
        if !launched {
            return Ok(());
        }
        params::unchanged_since_digested(
            console,
            self.entries.iter().flat_map(|entry| &entry.arms),
            self.prepared.inputs_held.as_deref(),
            self.detection.project_root.as_path(),
            &self.detection.config_sources,
        )
    }

    /// One arm's or cell's run: its document started now under its own uuid,
    /// the build it runs recorded as built, its iterations against that
    /// snapshot.
    fn measure(
        &self,
        console: &ConsoleSession,
        recipe: &Recipe,
        built: &Built,
        schedule: Option<store::Schedule>,
    ) -> Result<store::RunDocument, DevError> {
        let attempt = self.attempt(recipe);
        let record = BuildRecord {
            build: built.build.clone(),
            dirty: built.dirty,
            outcome: store::RunOutcome::Interrupted,
        };
        let start = attempt.start(console);
        let mut document =
            attempt.document(console, self.commit(recipe), start, record, schedule)?;
        let mut modules = attempt.hook_modules.clone();
        attempt.iterate(
            console,
            &built.program,
            &mut document,
            &mut modules,
            self.prepared.sinces[recipe.commit].clone(),
        )?;
        Ok(document)
    }

    /// The run a failed build is stored as, for `recipe`: started when that
    /// build did, under its conditions.
    fn failed_build(
        &self,
        console: &ConsoleSession,
        recipe: &Recipe,
        failed: &FailedBuild,
        schedule: Option<store::Schedule>,
    ) -> Result<store::RunDocument, DevError> {
        let record = BuildRecord {
            build: failed.record.build.clone(),
            dirty: failed.record.dirty,
            outcome: failed.record.outcome.clone(),
        };
        self.attempt(recipe).document(
            console,
            self.commit(recipe),
            failed.start.clone(),
            record,
            schedule,
        )
    }
}

/// Why an invocation without `--rounds` is refused for using what only
/// `--rounds` reads: a bench list, `--commit` twice or `--versus`.
fn rounds_only(args: &BenchArgs, name: &str) -> Option<String> {
    if name.contains(',') {
        Some(format!(
            "bench {name}: a list of benches is the competitors of --rounds, which was not given"
        ))
    } else if args.commits.len() > 1 {
        Some(
            "--commit given more than once names the competitors of --rounds, which was not given"
                .into(),
        )
    } else if args.versus.is_some() {
        Some("--versus names the competitors of --rounds, which was not given".into())
    } else {
        None
    }
}

/// Publish one arm's run and report it. An error stops the invocation: a
/// publish that failed, or an interrupted arm. An arm that failed, its build
/// or worktree included, is reported and does not stop the rest.
fn publish_arm(
    console: &ConsoleSession,
    destination: &mut Destination,
    document: &store::RunDocument,
    shown: &str,
    took: Duration,
) -> Result<(), DevError> {
    // Report the cause once, even if publishing later fails or has to wait.
    // The run is not stored yet, so its id is whole.
    if let store::RunOutcome::Failed { reason } = &document.outcome {
        console.error(&format!(
            "bench {shown} failed: {reason} (run {})",
            document.uuid
        ));
    }
    destination.target.publish(console, document)?;
    // Even an interrupted or over-budget run can now be retrieved.
    destination.published = true;
    destination.ids.stored(&document.uuid);
    report(
        console,
        document,
        destination.ids.short(&document.uuid),
        shown,
        &destination.target.shown(),
        took,
    );
    if matches!(document.outcome, store::RunOutcome::Interrupted) {
        return Err(DevError::Interrupted);
    }
    if matches!(&document.outcome, store::RunOutcome::Failed { reason } if reason == document_budget::REASON)
    {
        return Err(DevError::Refused(format!(
            "bench {shown}: {}",
            document_budget::REASON
        )));
    }
    Ok(())
}

/// Where this host's iterations make their directories:
/// `<scratch>/bench-iterations`, on the drive the typed commands write to.
/// Check for collisions with the project state root before returning the
/// configured spelling.
/// The preflight or build can still prepare the directory, so obstacles
/// that prevent resolving its location are left to the normal warning.
fn iteration_container(
    console: &ConsoleSession,
    detection: &Detection,
    hostname: &str,
) -> Result<PathBuf, DevError> {
    let root = detection.project_root.as_path();
    let scratch = crate::config::resolve_paths(&detection.config, hostname, root).scratch_dir;
    let container = crate::clean::layout::bench_iterations_container(&scratch);
    check_iteration_placement(root, &container)?;
    if let Some(obstacle) = host::container_obstacle(&container) {
        console.warn(&obstacle);
    }
    Ok(container)
}

fn check_iteration_placement(root: &Path, container: &Path) -> Result<(), DevError> {
    let folded_container = fold(container);
    let state = crate::clean::layout::ProjectState::new(root);
    let folded_state = fold(state.root());
    if let Some(resolved) = resolve_placement(container)
        && let Some(state_root) = resolve_placement(state.root())
        && resolved.starts_with(&state_root)
        && resolved != crate::clean::layout::bench_iterations_container(&state_root)
    {
        return Err(DevError::Config(format!(
            "bench iterations at {} would be inside brokkr's state root {}: point scratch \
             outside that root or at {} itself",
            crate::output::path(&resolved),
            crate::output::path(&state_root),
            crate::output::path(&state_root)
        )));
    }
    // At the state root's own container, every directory from the root down
    // must be real, as for brokkr's other stores there: a linked root or
    // `bench-iterations` would put leases and their deletions in another tree.
    // The folded spelling is the one checked, so an alias such as
    // `.brokkr/alias -> .` is caught on the way rather than resolved past.
    if folded_container.starts_with(&folded_state)
        && let Err(e) = crate::clean::layout::ProjectState::existing_store_dir_under(
            &folded_state,
            &folded_container,
        )
    {
        return Err(DevError::Config(format!(
            "scratch puts bench iterations in brokkr's state root, but {e}"
        )));
    }
    // And the spelling admission opens: through `.brokkr/alias/..` the folded
    // path is real while the opened one goes wherever `alias` leads.
    if let Ok(rest) = container.strip_prefix(state.root()) {
        let mut walked = state.root().to_path_buf();
        for component in std::iter::once(None).chain(rest.components().map(Some)) {
            if let Some(component) = component {
                walked.push(component);
            }
            if std::fs::symlink_metadata(&walked).is_ok_and(|meta| meta.is_symlink()) {
                return Err(DevError::Config(format!(
                    "scratch passes through {}, a symlink inside brokkr's \
                     state root: brokkr state directories must be real directories",
                    crate::output::path(&walked)
                )));
            }
        }
    }
    Ok(())
}

/// Follow each existing symlink before processing a later `..`. Treat
/// missing names as directories that can be created. An inaccessible path,
/// non-directory, or dangling symlink leaves placement unknown.
fn resolve_placement(path: &Path) -> Option<PathBuf> {
    use std::io::ErrorKind::NotFound;
    use std::path::Component;

    let mut resolved = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::fs::canonicalize(".").ok()?
    };
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                match resolved.symlink_metadata() {
                    Ok(meta) if meta.is_symlink() => {
                        resolved = resolved.canonicalize().ok()?;
                        if !resolved.is_dir() {
                            return None;
                        }
                    }
                    Ok(meta) if meta.is_dir() => {}
                    Err(error) if error.kind() == NotFound => {}
                    _ => return None,
                }
            }
            root => resolved.push(root),
        }
    }
    Some(resolved)
}

/// `path` with `.` and `..` folded lexically.
fn fold(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other),
        }
    }
    folded
}

/// The bench named `name`, or a refusal naming the ones declared.
fn find<'a>(benches: &'a BTreeMap<String, Bench>, name: &str) -> Result<&'a Bench, DevError> {
    benches.get(name).ok_or_else(|| {
        DevError::Refused(if benches.is_empty() {
            format!("no bench named {name}: this project's brokkr.toml declares none")
        } else {
            format!(
                "no bench named {name}; declared: {}",
                benches.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })
    })
}

/// What the invocation measures: `--hotpath` (`--alloc`) only for a bench
/// that names the features instrumenting its build for it, in its table or
/// in a `before` entry. Which recipe a commit builds is judged once the
/// commits resolve (`recipe::select`), before preflight.
///
/// Those are the only up-front refusals of a profiled run. The mode is never
/// shown to a script, not even to `validate()`: a profile and a timing must
/// describe the same workload, and whether a bench's workload is profilable
/// is usually known only to the built program (pbfhogg's library harness
/// says so in its describe document), which `validate()` and `preflight()`
/// cannot run. A mode-reading `validate()` would make the script duplicate
/// that declaration, so `validate_built()` is not told the mode either: a
/// harness that knows it was built instrumented can refuse there itself. A
/// bench without one saves nothing but an iteration per arm by an earlier
/// refusal: `host::profile_failure` fails the first iteration that marked no
/// call, the arm stops there, and a failed run never pairs.
fn check_measurement(bench: &Bench, measurement: store::Measurement) -> Result<(), DevError> {
    let key = match measurement {
        store::Measurement::Timing => return Ok(()),
        store::Measurement::Hotpath => "hotpath_features",
        store::Measurement::Alloc => "alloc_features",
    };
    if std::iter::once(&bench.recipe)
        .chain(bench.before.iter().map(|b| &b.recipe))
        .all(|recipe| profile_features(recipe, measurement).is_empty())
    {
        return Err(DevError::Refused(format!(
            "bench {0} cannot be profiled with {1}: [bench.{0}] sets no {key}, the features \
             that instrument its build",
            bench.name,
            measurement.flag().unwrap_or_default()
        )));
    }
    Ok(())
}

/// The features `measurement` adds to a recipe's build: none for timing.
fn profile_features(recipe: &BuildRecipe, measurement: store::Measurement) -> &[String] {
    match measurement {
        store::Measurement::Timing => &[],
        store::Measurement::Hotpath => &recipe.hotpath_features,
        store::Measurement::Alloc => &recipe.alloc_features,
    }
}

/// The features a `measurement` build of `recipe` asks cargo for: the
/// host's and the recipe's, then the ones `measurement` adds.
fn build_features(
    config: &crate::config::DevConfig,
    recipe: &BuildRecipe,
    measurement: store::Measurement,
) -> Vec<String> {
    let mut features = crate::command_args::resolve_features(config, &recipe.features);
    for feature in profile_features(recipe, measurement) {
        if !features.contains(feature) {
            features.push(feature.clone());
        }
    }
    features
}

/// How the invocation ends once every arm ran: each failed arm's cause was
/// printed as it failed, so this names them only.
fn summary(
    console: &ConsoleSession,
    name: &str,
    total: usize,
    failed: &[&str],
) -> Result<(), DevError> {
    match failed.len() {
        0 => return Ok(()),
        // publish_arm already reported this arm by name with its cause.
        _ if total == 1 => {}
        n => console.error(&format!(
            "{n} of {total} arms of bench {name} failed: {}",
            failed.join("; ")
        )),
    }
    Err(DevError::ExitCode(crate::error::EXIT_FAILURE))
}

/// The frozen revisions and the invocation-wide identities of later
/// `since()` operands. Each commit under test has its own ancestry cache.
struct Revisions {
    live: bool,
    commits: Vec<crate::git::Commit>,
    refs: Vec<String>,
    repo: PathBuf,
    resolved: host::ResolvedRevisions,
}

impl Revisions {
    fn resolve(
        console: &ConsoleSession,
        args: &BenchArgs,
        detection: &Detection,
    ) -> Result<Self, DevError> {
        let live = args.commits.is_empty();
        let refs = if live {
            vec!["HEAD".to_owned()]
        } else {
            args.commits.clone()
        };
        let repo = detection.build_root.as_path();
        let mut commits = Vec::with_capacity(refs.len());
        for reference in &refs {
            let commit = crate::git::resolve_commit(console, repo, reference)?;
            if let Some(at) = commits.iter().position(|seen| *seen == commit) {
                return Err(DevError::Usage(format!(
                    "--commit {} and --commit {reference} are one commit, {}: competitors must differ",
                    refs[at],
                    commit.as_str()
                )));
            }
            commits.push(commit);
        }
        let resolved = Arc::new(std::sync::Mutex::new(
            refs.iter().cloned().zip(commits.iter().cloned()).collect(),
        ));
        Ok(Self {
            live,
            commits,
            refs,
            repo: repo.to_path_buf(),
            resolved,
        })
    }

    /// The commit `spelling` names for this invocation: resolved the first
    /// time anything asks, `since()` included, and that answer from then on.
    fn freeze(
        &self,
        console: &ConsoleSession,
        spelling: &str,
    ) -> Result<crate::git::Commit, DevError> {
        let mut resolved = self
            .resolved
            .lock()
            .map_err(|_| DevError::Internal("the invocation's revision map is poisoned".into()))?;
        if let Some(commit) = resolved.get(spelling) {
            return Ok(commit.clone());
        }
        let commit = crate::git::resolve_commit(console, &self.repo, spelling)?;
        resolved.insert(spelling.to_owned(), commit.clone());
        Ok(commit)
    }

    /// How a hook's refusal names a bench at commit `index`: with the ref
    /// when there are several.
    fn name_at(&self, bench: &str, index: usize) -> String {
        if self.refs.len() > 1 {
            format!("{bench} at {}", self.refs[index])
        } else {
            bench.to_owned()
        }
    }

    fn since(&self, index: usize) -> host::Since {
        host::Since::with_revisions(
            &self.repo,
            self.commits[index].clone(),
            Arc::clone(&self.resolved),
        )
    }
}

struct PreparedBench<'a> {
    bench: &'a Bench,
    given: params::Given,
    frozen: Frozen,
    arms: Vec<params::Bound>,
    labels: Vec<String>,
    validated: Vec<BTreeSet<String>>,
    trims: Vec<bool>,
}

fn prepare_bench<'a>(
    console: &ConsoleSession,
    Target { bench, given }: Target<'a>,
    view: &view::View,
    libraries: &mut super::library::Libraries,
    bind_error: impl FnOnce(DevError) -> DevError,
) -> Result<PreparedBench<'a>, DevError> {
    let mut arms = params::bind(bench, &given, view).map_err(bind_error)?;
    let frozen = freeze_with_library(console, bench, libraries)
        .map_err(|error| Arc::try_unwrap(error).unwrap_or_else(|e| DevError::from_shared(&e)))?;
    require_validation(bench, &frozen.script)?;
    let labels = params::arm_labels(&arms);
    resolve_flags(bench, &mut arms, &labels)?;
    Ok(PreparedBench {
        bench,
        given,
        frozen,
        validated: vec![BTreeSet::new(); arms.len()],
        trims: vec![false; arms.len()],
        arms,
        labels,
    })
}

/// Finish each pure phase across the invocation before advancing.
fn prepare_pure(
    console: &ConsoleSession,
    entries: &mut [PreparedBench<'_>],
    config: &Arc<lua::Value>,
) -> Result<(), DevError> {
    let guard = crate::shutdown::SigtermGuard::install(console);
    let ran = (|| {
        for hook in PURE_HOOKS {
            let mut refusals = Vec::new();
            for entry in &mut *entries {
                let script = &entry.frozen.script;
                if !pure_hooks(script).any(|declared| declared == hook) {
                    continue;
                }
                for (index, bound) in entry.arms.iter().enumerate() {
                    if crate::shutdown::should_unwind() {
                        return Err(DevError::Interrupted);
                    }
                    let ran = pure_hook(console, hook, script, bound, config);
                    entry.validated[index].extend(ran.modules);
                    if let lua::HookOutcome::Decided(trim) = ran.outcome {
                        entry.trims[index] = trim;
                    }
                    judge(
                        hook,
                        &shown(&entry.bench.name, &entry.labels[index]),
                        ran.outcome,
                        &mut refusals,
                    )?;
                }
            }
            settle((), refusals)?;
        }
        Ok(())
    })();
    if guard.leave() {
        return Err(DevError::Interrupted);
    }
    ran
}

const PURE_HOOKS: [lua::Hook; 2] = [lua::Hook::Validate, lua::Hook::Fstrim];

fn pure_hooks(script: &lua::Script) -> impl Iterator<Item = lua::Hook> + '_ {
    PURE_HOOKS.into_iter().filter(move |hook| match hook {
        lua::Hook::Validate => script.has_validate(),
        lua::Hook::Fstrim => script.has_fstrim(),
        lua::Hook::Preflight | lua::Hook::ValidateBuilt => false,
    })
}

fn pure_hook(
    console: &ConsoleSession,
    hook: lua::Hook,
    script: &lua::Script,
    bound: &params::Bound,
    config: &Arc<lua::Value>,
) -> lua::Hooked {
    preparation_hook(
        console,
        hook,
        script,
        bound,
        validate::ValidateHost {
            config: Arc::clone(config),
        },
    )
    .0
}

fn preparation_hook<H: lua::Host>(
    console: &ConsoleSession,
    hook: lua::Hook,
    script: &lua::Script,
    bound: &params::Bound,
    host: H,
) -> (lua::Hooked, H) {
    lua::run_hook(console, hook, script, &bound.preflight_args(), host)
}

fn require_validation(bench: &Bench, script: &lua::Script) -> Result<(), DevError> {
    match super::unvalidated(bench, script.has_validate()) {
        Some(why) => Err(DevError::Config(format!("[bench.{}] {why}", bench.name))),
        None => Ok(()),
    }
}

fn resolve_flags(
    bench: &Bench,
    arms: &mut [params::Bound],
    labels: &[String],
) -> Result<(), DevError> {
    let mut refusals = Vec::new();
    for (bound, label) in arms.iter_mut().zip(labels) {
        match bound.rustflags(bench.rustflags.as_deref()) {
            Ok(flags) => bound.resolved_flags = flags,
            Err(why) => refusals.push(format!("{}: {why}", shown(&bench.name, label))),
        }
    }
    match refusals.len() {
        0 => Ok(()),
        1 => Err(DevError::Config(refusals.concat())),
        _ => Err(DevError::Preflight(refusals)),
    }
}

/// Each bench and commit's per-arm library modules its hooks asked for.
type Modules = BTreeMap<(usize, usize), Vec<BTreeSet<String>>>;

/// The effects held through execution and publication of a prepared invocation.
struct Prepared {
    inputs_held: Option<Arc<crate::reservations::ReadHold>>,
    helper: Option<crate::fstrim::Helper>,
    keep: usize,
    tree: crate::tree_policy::TreePolicy,
    modules: Modules,
    sinces: Vec<host::Since>,
}

fn prepare(
    console: &ConsoleSession,
    detection: &Detection,
    entries: &mut [PreparedBench<'_>],
    config: &Arc<lua::Value>,
    revisions: &Revisions,
    needed: &BTreeSet<(usize, usize)>,
    trims: &[bool],
) -> Result<(Destination, Prepared), DevError> {
    let destination = Destination::open(console, detection)?;
    let union = params::union_inputs(entries.iter().flat_map(|entry| &entry.arms));
    let inputs_held = if union.is_empty() {
        None
    } else {
        Some(Arc::new(crate::reservations::hold_reads(
            console,
            &union,
            detection.project_root.as_path(),
        )?))
    };
    let helper = trim_helper(console, trims)?;
    let keep = crate::context::worktree_keep(&detection.config)?;
    let tree = crate::tree_policy::TreePolicy::of(&detection.config);
    crate::serve::refuse_measurement(console, "a script bench")?;
    let guard = crate::shutdown::SigtermGuard::install(console);
    let ran = (|| {
        let mut modules = BTreeMap::new();
        // Each commit's ancestry answers are shared with its iterations.
        let sinces: Vec<_> = (0..revisions.commits.len())
            .map(|index| revisions.since(index))
            .collect();
        let mut refusals = Vec::new();
        for &(b, k) in needed {
            let entry = &entries[b];
            let name = revisions.name_at(&entry.bench.name, k);
            let mut found = preflight_arms(
                console,
                (&name, entry),
                config,
                detection,
                &sinces[k],
                inputs_held.as_ref(),
                &mut refusals,
            )?;
            for (found, validated) in found.iter_mut().zip(&entry.validated) {
                found.extend(validated.iter().cloned());
            }
            modules.insert((b, k), found);
        }
        settle((modules, sinces), refusals)
    })();
    if guard.leave() {
        return Err(DevError::Interrupted);
    }
    let (modules, sinces) = ran?;
    digest_inputs(
        console,
        entries,
        detection,
        params::Depth::Every(inputs_held.as_deref()),
    )?;
    let prepared = Prepared {
        inputs_held,
        helper,
        keep,
        tree,
        modules,
        sinces,
    };
    Ok((destination, prepared))
}

fn digest_inputs(
    console: &ConsoleSession,
    entries: &mut [PreparedBench<'_>],
    detection: &Detection,
    depth: params::Depth<'_>,
) -> Result<(), DevError> {
    params::digest_arms(
        console,
        entries.iter_mut().flat_map(|entry| &mut entry.arms),
        depth,
        detection.project_root.as_path(),
        &detection.config_sources,
    )
}

/// Refuse to go on once a run stored a reset whose helper brokkr could not
/// confirm had exited: it may still be trimming on the lock this
/// invocation holds, which keeps no later arm or cell of this process out.
/// The run itself is already published.
fn reap_confirmed(document: &store::RunDocument) -> Result<(), DevError> {
    if document
        .iterations
        .iter()
        .any(|i| i.reset.as_ref().is_some_and(|r| r.reap_unconfirmed))
    {
        return Err(DevError::Refused(
            "brokkr could not confirm the trim helper exited, so this invocation runs nothing \
             more; the lock stays held until the helper does exit"
                .to_owned(),
        ));
    }
    Ok(())
}

/// The pinned trim helper when any arm's `fstrim()` answered true, probed
/// before anything is built. The scratch path and retained-iteration scan
/// belong to reset admission. Preflight or the build can prepare the path
/// or release a directory that it still contains now.
fn trim_helper(
    console: &ConsoleSession,
    trims: &[bool],
) -> Result<Option<crate::fstrim::Helper>, DevError> {
    if !trims.contains(&true) {
        return Ok(None);
    }
    crate::fstrim::require_ready(console)
        .map(Some)
        .map_err(|why| DevError::Refused(format!("fstrim() asks for a trimmed scratch: {why}")))
}

/// How one arm is named in a hook's refusal.
fn shown(name: &str, label: &str) -> String {
    match label {
        "" => format!("bench {name}"),
        label => format!("bench {name} ({label})"),
    }
}

/// One arm's hook outcome: a refusal or a script error joins `refusals`, so
/// every arm is judged; an interrupt or brokkr's own failure ends the hooks
/// there, since every later arm would meet the same machinery.
fn judge(
    hook: lua::Hook,
    shown: &str,
    outcome: lua::HookOutcome,
    refusals: &mut Vec<String>,
) -> Result<(), DevError> {
    let name = hook.name();
    match outcome {
        lua::HookOutcome::Passed | lua::HookOutcome::Decided(_) => Ok(()),
        lua::HookOutcome::Interrupted => Err(DevError::Interrupted),
        lua::HookOutcome::Refused(why) => {
            refusals.push(format!("{shown}: {name} refused: {why}"));
            Ok(())
        }
        lua::HookOutcome::Broken(why) => {
            refusals.push(format!("{shown}: {name} script error: {why}"));
            Ok(())
        }
        lua::HookOutcome::Failed(why) => Err(DevError::Preflight(vec![format!(
            "{shown}: {name} could not run: {why}"
        )])),
    }
}

/// Every arm's hook run: a stop the last one did not see wins over its
/// refusals, and any refusal refuses the invocation whole.
fn settle<T>(value: T, refusals: Vec<String>) -> Result<T, DevError> {
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    if refusals.is_empty() {
        Ok(value)
    } else {
        Err(DevError::Preflight(refusals))
    }
}

/// `brokkr bench NAME --dry-run`, once every arm bound and validated: the
/// commit resolved, every bound file's shape checked and a pinned one held
/// to its pin, each arm and what it would build named. A dry run leaves
/// the inputs unreserved so it can run alongside other commands without
/// writing a lease. It skips preflight because preflight may launch programs.
fn dry_run(
    console: &ConsoleSession,
    args: &BenchArgs,
    measurement: store::Measurement,
    entry: &PreparedBench<'_>,
    selected: recipe::Selected<'_>,
    detection: &Detection,
    commit: &crate::git::Commit,
) -> Result<(), DevError> {
    let PreparedBench {
        bench,
        frozen,
        arms,
        labels,
        trims,
        ..
    } = entry;
    let name = &bench.name;
    let profile = profile_of(console, detection, selected.recipe);
    let features = build_features(&detection.config, selected.recipe, measurement);
    console.dry_run_msg(&format!(
        "bench {name}: would build {} ({profile}, features [{}]{}){} at {}{}, {} of {}",
        selected.recipe.target.as_deref().unwrap_or("[bin] default"),
        features.join(", "),
        if selected.recipe.default_features {
            ""
        } else {
            ", no default features"
        },
        selected.origin(),
        crate::uuid::short_uuid(commit.as_str()),
        if args.commit().is_some() {
            " in a worktree"
        } else {
            ""
        },
        output::count(
            usize::try_from(args.iteration_count(bench)).unwrap_or(usize::MAX),
            "iteration"
        ),
        output::count(arms.len(), "arm"),
    ));
    if frozen.script.has_preflight() {
        console.dry_run_msg("preflight not run: it may launch programs, so the run makes it");
    }
    if frozen.script.has_validate_built() {
        console
            .dry_run_msg("validate_built not run: it runs the build, which a dry run never makes");
    }
    for (index, arm) in arms.iter().enumerate() {
        let shown: Vec<String> = arm
            .document()
            .into_iter()
            .map(|(param, bound)| {
                let keys: Vec<String> = bound.values.into_iter().map(|v| v.key).collect();
                // An unsplit param's commas are its values' own, so each
                // value is its own flag.
                if !keys.is_empty() && bench.params.get(param.as_str()).is_some_and(|p| !p.split) {
                    keys.iter()
                        .map(|key| format!("--{param} {key}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    format!("--{param} {}", keys.join(","))
                }
            })
            .collect();
        let label = match labels.get(index).map(String::as_str) {
            None | Some("") => String::new(),
            Some(label) => format!(" ({label})"),
        };
        let mut flags = arm
            .resolved_flags
            .as_ref()
            .map_or_else(String::new, |flags| {
                format!(", rustflags [{}]", flags.join(" "))
            });
        if trims.get(index).copied().unwrap_or(false) {
            flags.push_str(", trims scratch before each iteration");
        }
        console.dry_run_msg(&format!(
            "arm {}/{}{label}: {}{flags}",
            index + 1,
            arms.len(),
            if shown.is_empty() {
                "no params".to_owned()
            } else {
                shown.join(" ")
            }
        ));
    }
    console.dry_run_msg("ok");
    Ok(())
}

/// Run the script's preflight, when it declares one, for every arm in a
/// fresh State, before anything is built: each arm's refusal is collected,
/// and any refuses the invocation whole, storing nothing. Passing means every
/// arm passed before the build began, not that what it checked still holds
/// when the arm runs. Returns each arm's library modules its preflight asked
/// for, which that arm's document records.
fn preflight_arms(
    console: &ConsoleSession,
    (name, entry): (&str, &PreparedBench<'_>),
    config: &Arc<lua::Value>,
    detection: &Detection,
    since: &host::Since,
    inputs_held: Option<&Arc<crate::reservations::ReadHold>>,
    refusals: &mut Vec<String>,
) -> Result<Vec<BTreeSet<String>>, DevError> {
    let PreparedBench {
        frozen,
        arms,
        labels,
        ..
    } = entry;
    if !frozen.script.has_preflight() {
        return Ok(vec![BTreeSet::new(); arms.len()]);
    }
    let mut modules = Vec::with_capacity(arms.len());
    for (index, bound) in arms.iter().enumerate() {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        let host = preflight::PreflightHost {
            console: console.clone(),
            config: std::sync::Arc::clone(config),
            cwd: detection.project_root.as_path().to_path_buf(),
            since: since.clone(),
            inputs: bound.inputs(),
            inputs_held: inputs_held.cloned(),
        };
        let (ran, _) = preparation_hook(console, lua::Hook::Preflight, &frozen.script, bound, host);
        modules.push(ran.modules);
        let label = shown(name, &labels[index]);
        judge(lua::Hook::Preflight, &label, ran.outcome, refusals)?;
    }
    Ok(modules)
}

/// Live builds must start at the commit frozen for the invocation.
fn admit_build(
    console: &ConsoleSession,
    name: &str,
    detection: &Detection,
    commit: &crate::git::Commit,
    live: bool,
) -> Result<(), DevError> {
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    if live {
        let head = crate::git::resolve_commit(console, detection.build_root.as_path(), "HEAD")?;
        if head != *commit {
            return Err(DevError::Refused(format!(
                "bench {name}: HEAD moved from {} to {} during the run, so the next live build would be recorded \
                 under a commit it did not build",
                commit.as_str(),
                head.as_str()
            )));
        }
    }
    Ok(())
}

/// Name the arms a stop or a refusal left unattempted.
fn not_run(console: &ConsoleSession, name: &str, labels: &[String]) {
    if !labels.is_empty() {
        console.warn(&format!(
            "bench {name}: not run, so not stored: {}",
            labels.join("; ")
        ));
    }
}

/// The bare index: every bench, its target and where its script lives.
///
/// Bare is the listing's one spelling: a `--list` option was weighed and
/// declined, being this index under a second name with nothing new to show.
fn list(console: &ConsoleSession, benches: &BTreeMap<String, Bench>) {
    if benches.is_empty() {
        console.bench_msg("this project's brokkr.toml declares no [bench.*] tables");
        return;
    }
    let mut lines = vec![format!(
        "{} declared:",
        output::count(benches.len(), "bench")
    )];
    for bench in benches.values() {
        let notes = &bench.annotations;
        let version = notes
            .version
            .value()
            .map_or_else(String::new, |v| format!(" v{v}"));
        let description = notes.description.value().map_or_else(String::new, |d| {
            format!(": {}", crate::config::bench_annotations::first_line(d))
        });
        lines.push(format!(
            "  {}{version} (target {}{}, {}){description}",
            bench.name,
            bench.recipe.target.as_deref().unwrap_or("[bin] default"),
            match bench.before.len() {
                0 => String::new(),
                n => format!(" and {}", output::count(n, "older recipe")),
            },
            script_origin(bench)
        ));
    }
    lines.push(
        "run one with `brokkr bench <name>`; `brokkr bench <name> --help` describes it".into(),
    );
    console.bench_msg(&lines.join("\n"));
}

/// `brokkr bench NAME --help`: the bench's build settings and its params,
/// each `from` param with the keys it takes on this host, its parents chosen
/// from the command line, else their defaults.
fn describe(
    console: &ConsoleSession,
    bench: &Bench,
    detection: &Detection,
    given: &params::Given,
    view: &view::View,
) {
    let mut lines = vec![format!("bench {}: {}", bench.name, script_origin(bench))];
    // The devs' notes under the bench's name, before its build settings.
    lines.extend(bench.annotations.help_lines());
    describe_recipe(console, detection, "  ", &bench.recipe, &mut lines);
    for before in &bench.before {
        lines.push(format!(
            "  a commit without {} builds instead:",
            before.commit
        ));
        describe_recipe(console, detection, "    ", &before.recipe, &mut lines);
    }
    if bench.params.is_empty() {
        lines.push("  no params".into());
    }
    for (name, param) in &bench.params {
        let mut line = format!("  --{name}");
        match &param.domain {
            Domain::From(from) => line.push_str(&format!(" (a key under {})", from.as_str())),
            Domain::Choices(choices) => line.push_str(&format!(" ({})", choices.join(" | "))),
            Domain::Validated => line.push_str(" (checked by the script's validate())"),
            Domain::Free => line.push_str(" (any value)"),
            Domain::Integer(int) => {
                line.push_str(&format!(
                    " (an integer {}..{}, {})",
                    int.min, int.max, int.width
                ));
            }
            Domain::Number { min, max } => line.push_str(&match (min, max) {
                (None, None) => " (a finite number)".to_owned(),
                _ => format!(
                    " (a finite number {})",
                    crate::config::bench::number_range(*min, *max)
                ),
            }),
            Domain::Bbox => line.push_str(" (a bbox lon_min,lat_min,lon_max,lat_max)"),
        }
        if let Some(default) = &param.default {
            line.push_str(&format!(" [default {default}]"));
        }
        if param.default_only {
            line.push_str(" [default the only key]");
        }
        if param.required {
            line.push_str(" (required)");
        }
        if param.many {
            line.push_str(" (a collection)");
        }
        if !param.split {
            line.push_str(" (one value per flag, commas included)");
        }
        if let Some(help) = &param.help {
            line.push_str(&format!(": {help}"));
        }
        lines.push(line);
        if let Some(paths) = params::values_for(bench, given, view, name) {
            let several = paths.len() > 1;
            for listing in paths {
                match listing {
                    Err(why) => lines.push(format!("      keys unknown: {why}")),
                    Ok(listed) => {
                        let under = if several {
                            format!(" under {}", listed.path)
                        } else {
                            String::new()
                        };
                        lines.push(match (listed.keys.is_empty(), &listed.host) {
                            (true, Some(host)) => format!("      no keys{under} on {host}"),
                            (true, None) => format!("      no keys{under}"),
                            (false, _) => format!("      keys{under}: {}", listed.keys.join(", ")),
                        });
                    }
                }
            }
        }
    }
    console.bench_msg(&lines.join("\n"));
}

/// One recipe's lines in `--help`, each led by `indent`.
fn describe_recipe(
    console: &ConsoleSession,
    detection: &Detection,
    indent: &str,
    recipe: &BuildRecipe,
    lines: &mut Vec<String>,
) {
    lines.push(format!(
        "{indent}target {}, profile {}, features [{}]{}",
        recipe.target.as_deref().unwrap_or("[bin] default"),
        profile_of(console, detection, recipe),
        crate::command_args::resolve_features(&detection.config, &recipe.features).join(", "),
        if recipe.default_features {
            ""
        } else {
            ", no default features"
        }
    ));
    if !recipe.hotpath_features.is_empty() {
        lines.push(format!(
            "{indent}profiled with --hotpath: features [{}] added",
            recipe.hotpath_features.join(", ")
        ));
    }
    if !recipe.alloc_features.is_empty() {
        lines.push(format!(
            "{indent}profiled with --alloc: features [{}] added",
            recipe.alloc_features.join(", ")
        ));
    }
}

fn script_origin(bench: &Bench) -> String {
    match &bench.script {
        BenchScript::Inline { declared_in, .. } => {
            format!("inline script in {}", output::path(declared_in))
        }
        BenchScript::File { path, .. } => format!("script {}", output::path(path)),
    }
}

/// The script as this run executes it, read once: every iteration runs this
/// one compiled program, and the stored config records these bytes.
pub(super) struct Frozen {
    pub(super) bytes: Vec<u8>,
    /// The `.lua` file, or the config file holding the inline script.
    pub(super) origin: PathBuf,
    pub(super) script: lua::Script,
    /// The `bench_lib` modules as read when the run began, which `require`
    /// loads and the stored config records.
    pub(super) library: Option<std::sync::Arc<super::library::Library>>,
}

fn read_script_file(name: &str, path: &Path, declared_in: &Path) -> Result<Vec<u8>, DevError> {
    super::read_script_file(path).map_err(|why| {
        DevError::Config(format!(
            "[bench.{name}] script_file {} (set in {}) cannot be read: {why}",
            output::path(path),
            output::path(declared_in)
        ))
    })
}

/// Compile the bench before asking for its library.
fn freeze_with_library(
    console: &ConsoleSession,
    bench: &Bench,
    libraries: &mut super::library::Libraries,
) -> Result<Frozen, Arc<DevError>> {
    let (bytes, origin, chunk, lines) = match &bench.script {
        BenchScript::Inline {
            source,
            declared_in,
            lines,
        } => (
            source.as_bytes().to_vec(),
            declared_in.clone(),
            None,
            Some(crate::output::with_absolute_paths(|| {
                super::InlineLines::of(&bench.name, declared_in, lines)
            })),
        ),
        BenchScript::File { path, declared_in } => (
            read_script_file(&bench.name, path, declared_in)?,
            path.clone(),
            Some(crate::output::with_absolute_paths(|| {
                crate::output::path(path).to_string()
            })),
            None,
        ),
    };
    // An inline script is named by its config file, and numbered by that
    // file's lines, when they can be mapped; the map is frozen with it.
    let chunk = match (&chunk, &lines) {
        (Some(chunk), _) => chunk.clone(),
        (None, Some(lines)) => lines.chunk.clone(),
        (None, None) => format!("[bench.{}] script", bench.name),
    };
    let map = lines.as_ref().and_then(|l| l.lines.clone());
    let script = lua::load_script(&bytes, Some(&chunk), map).map_err(|e| {
        let problem = match &lines {
            Some(lines) => lines.problem(&e),
            None => e.to_string(),
        };
        DevError::Config(format!(
            "[bench.{}] {}: {problem}",
            bench.name,
            crate::output::path(&origin)
        ))
    })?;
    if let Some(why) = lines.as_ref().and_then(super::InlineLines::why_not) {
        console.warn(&format!(
            "[bench.{}] script errors count lines from the script string, since {why}",
            bench.name
        ));
    }
    let library = bench
        .library
        .as_deref()
        .map(|dir| super::library::snapshot(libraries, dir))
        .transpose()?;
    let script = match &library {
        Some(library) => script.with_library(std::sync::Arc::clone(library)),
        None => script,
    };
    Ok(Frozen {
        bytes,
        origin,
        script,
        library,
    })
}

/// Signed milliseconds since the Unix epoch: a clock before the epoch reads
/// negative rather than as the epoch itself.
fn unix_ms() -> i64 {
    let ms = crate::wall_clock::unix_millis(std::time::SystemTime::now());
    i64::try_from(ms).unwrap_or(if ms < 0 { i64::MIN } else { i64::MAX })
}

/// The profile `recipe` builds with: its own, else the project's default.
fn profile_of(
    console: &ConsoleSession,
    detection: &Detection,
    recipe: &BuildRecipe,
) -> crate::build::RustProfile {
    recipe.profile.clone().unwrap_or_else(|| {
        crate::runnables::build_profile(console, detection.config.bin.as_ref(), None)
    })
}

/// An iteration's timing and verdict, or its interruption. The run reports
/// any failure with its iteration label when it reaches publication.
fn report_iteration(console: &ConsoleSession, label: &str, iteration: &store::Iteration) {
    match (&iteration.outcome, iteration.wall_us) {
        (store::IterationOutcome::Completed { verdict }, Some(wall)) => {
            let wall = std::time::Duration::from_micros(u64::try_from(wall).unwrap_or(0));
            console.bench_msg(&format!(
                "{label}: {} (bench block){}",
                output::format_duration(wall),
                verdict
                    .as_ref()
                    .map(|v| format!(", verdict {v:?}"))
                    .unwrap_or_default()
            ));
        }
        (store::IterationOutcome::Interrupted, _) => console.warn(&format!("{label} interrupted")),
        _ => {}
    }
}

/// Everything one attempt is made of before it runs.
struct Attempt<'a> {
    hold: &'a LockGuard,
    detection: &'a Detection,
    bench: &'a Bench,
    /// The recipe the bench builds at this attempt's commit.
    selected: recipe::Selected<'a>,
    frozen: &'a Frozen,
    bound: &'a params::Bound,
    /// `bench()`'s arguments, the inputs their handles index, `config()`.
    args: lua::Args,
    inputs: Vec<PathBuf>,
    inputs_held: Option<&'a crate::reservations::ReadHold>,
    config: std::sync::Arc<lua::Value>,
    committed: bool,
    hostname: &'a str,
    /// Where the iterations make their directories: under the host's scratch.
    container: &'a Path,
    iterations: u32,
    argv: Vec<String>,
    measurement: store::Measurement,
    /// The library modules this arm's hooks asked for.
    hook_modules: &'a BTreeSet<String>,
    /// The pinned trim helper when this arm's `fstrim()` answered true.
    fstrim: Option<&'a crate::fstrim::Helper>,
    /// Each iteration's deadline: `--deadline`, else the bench's.
    deadline: Option<std::time::Duration>,
}

impl Attempt<'_> {
    /// The worktree when the attempt has a commit, then the build into
    /// `document`, its record: the snapshot every child runs, or `None` with
    /// the record's outcome decided. The iterations run after the worktree is
    /// released: they run the snapshot from the live project root with the
    /// environment recorded before the worktree stage ends.
    fn build_into(
        &self,
        console: &ConsoleSession,
        commit: &crate::git::Commit,
        tree: &crate::tree_policy::TreePolicy,
        keep: usize,
        document: &mut BuildRecord,
    ) -> Option<crate::launch::probed::Program> {
        let mut program = None;
        let worktree = crate::context::with_worktree(
            console,
            Some(&self.detection.project),
            &self.detection.project_root,
            &self.detection.build_root,
            // The sha resolved once, so the tree built is the commit recorded
            // even if the ref moves meanwhile.
            self.committed.then_some(commit.as_str()),
            false,
            tree,
            keep,
            None,
            |build_root| {
                document.build.lfs_pointers = build_root.lfs_pointers().map(|found| {
                    found
                        .iter()
                        .map(|p| store::LfsPointer {
                            path: p.path.clone(),
                            oid: p.oid.clone(),
                        })
                        .collect()
                });
                let source = build_root.lock_source();
                document.build.lockfile = Some(store::Lockfile {
                    source: lock_source(source),
                    digest: None,
                });
                program = self.execute(console, build_root.as_path(), source, commit, document);
                Ok(())
            },
        );
        if let Err(error) = worktree {
            // A git call cut short by the stop reports a spawn or subprocess
            // error, not an interrupt.
            document.outcome =
                if matches!(error, DevError::Interrupted) || crate::shutdown::should_unwind() {
                    store::RunOutcome::Interrupted
                } else {
                    store::RunOutcome::Failed {
                        reason: format!("worktree: {}", reason_of(&error)),
                    }
                };
            return None;
        }
        program
    }

    fn start(&self, console: &ConsoleSession) -> RunStart {
        RunStart::now(console, config_env(&self.detection.config))
    }

    /// The build as asked for, before any of it is made.
    fn build_record(&self, console: &ConsoleSession) -> BuildRecord {
        let recipe = self.selected.recipe;
        BuildRecord {
            build: store::Build {
                target: recipe.target.clone(),
                profile: self.profile(console).to_string(),
                features: build_features(&self.detection.config, recipe, self.measurement),
                default_features: recipe.default_features,
                resolved: None,
                artifact: None,
                lfs_pointers: None,
                lockfile: None,
                rustflags: self
                    .bound
                    .resolved_flags
                    .clone()
                    .map(|additions| store::Rustflags {
                        additions,
                        placement: None,
                    }),
            },
            dirty: false,
            outcome: store::RunOutcome::Interrupted,
        }
    }

    /// A run's document before any iteration, under a uuid of its own: its
    /// identity, the conditions it started under and the build it runs or
    /// failed at. Encoding and fixed-evidence size errors stop here, before
    /// any measurement.
    fn document(
        &self,
        console: &ConsoleSession,
        commit: &crate::git::Commit,
        start: RunStart,
        record: BuildRecord,
        schedule: Option<store::Schedule>,
    ) -> Result<store::RunDocument, DevError> {
        let live = self.detection.build_root.as_path();
        let document = store::RunDocument {
            format: store::DOCUMENT_FORMAT,
            uuid: crate::uuid::generate_uuid()?,
            project: self.detection.project.name().to_owned(),
            bench: self.bench.name.clone(),
            // Results display this label. Rounds compare the label only
            // within one invocation, where every build shares the root.
            checkout: live.display().to_string(), // display-contract: stored checkout key
            hostname: self.hostname.to_owned(),
            commit: commit.as_str().to_owned(),
            dirty: record.dirty,
            subject: crate::git::commit_subject(console, live, commit).ok(),
            started_unix_ms: start.unix_ms,
            brokkr_version: env!("CARGO_PKG_VERSION").to_owned(),
            argv: self.argv.clone(),
            conditions: start.conditions,
            build: record.build,
            measurement: self.measurement,
            params: self.bound.document(),
            config: stored_config::render(
                self.detection,
                &self.bench.name,
                self.frozen,
                self.hook_modules,
            )?,
            iterations_requested: self.iterations,
            outcome: record.outcome,
            iterations: Vec::new(),
            schedule,
        };
        if self.detection.config.results_server.is_some() {
            DocumentBudget::start(&document)?;
        }
        Ok(document)
    }

    /// Build in `build_root` (the live checkout or the `--commit` worktree):
    /// the snapshot, or `None` with the record's outcome decided.
    fn execute(
        &self,
        console: &ConsoleSession,
        build_root: &Path,
        source: crate::worktree_lock::Source,
        commit: &crate::git::Commit,
        document: &mut BuildRecord,
    ) -> Option<crate::launch::probed::Program> {
        // The live tree's first dirt reading, bracketed by HEAD reads and
        // recorded only once both match, so a reading taken while another
        // commit was checked out never enters the record. A checkout away
        // and back between two reads is not seen. A `--commit` worktree reads
        // no dirt.
        if !self.committed {
            let during = "the dirt check before the build";
            let so = "that dirt reading cannot be attributed to the recorded commit";
            if !Self::head_still_at(console, build_root, commit, during, so, document) {
                return None;
            }
            let dirty = self.live_dirty(console);
            if !Self::head_still_at(console, build_root, commit, during, so, document) {
                return None;
            }
            document.dirty = dirty;
        }
        let profile = self.profile(console);
        let features = document.build.features.clone();
        let program = match self.build(console, build_root, source, &profile, &features, document) {
            Ok(program) => program,
            Err(error) => {
                document.outcome =
                    if matches!(error, DevError::Interrupted) || crate::shutdown::should_unwind() {
                        store::RunOutcome::Interrupted
                    } else {
                        // The build report retains the full Cargo transcript.
                        // Store its headline to keep the run document bounded.
                        let reason = match error.original() {
                            DevError::ReportedDiagnostic(report) => report
                                .message()
                                .lines()
                                .next()
                                .unwrap_or_default()
                                .to_owned(),
                            _ => reason_of(&error),
                        };
                        store::RunOutcome::Failed {
                            reason: format!("build{}: {reason}", self.chosen(document)),
                        }
                    };
                return None;
            }
        };
        self.built_as_recorded(console, build_root, commit, document)
            .then_some(program)
    }

    /// Whether the build just made is still what the document records,
    /// observed again once it and its snapshot are done: the tree built must
    /// still be at the recorded commit, else the arm fails with no iteration
    /// run, and the live tree is dirty if it was before the build or is now,
    /// each dirt read bracketed by HEAD reads. Two dirt observations, so a
    /// change present at neither is not seen.
    fn built_as_recorded(
        &self,
        console: &ConsoleSession,
        build_root: &Path,
        commit: &crate::git::Commit,
        document: &mut BuildRecord,
    ) -> bool {
        // No iteration would run; a git read now would be cut short anyway.
        if crate::shutdown::should_unwind() {
            document.outcome = store::RunOutcome::Interrupted;
            return false;
        }
        if !Self::head_still_at(
            console,
            build_root,
            commit,
            "the build",
            "what the build read cannot be verified as the commit recorded",
            document,
        ) {
            return false;
        }
        if !self.committed {
            // Read even when already dirty, then joined once HEAD is read
            // again and unmoved: once dirty, a run stays dirty, since the
            // build may have read what was there, and the second HEAD read
            // keeps another commit's dirt out of this commit's record. A
            // `--commit` worktree reads no dirt, so its one HEAD read stands.
            let dirty_after = self.live_dirty(console);
            if !Self::head_still_at(
                console,
                build_root,
                commit,
                "the dirt check after the build",
                "that dirt reading cannot be attributed to the recorded commit",
                document,
            ) {
                return false;
            }
            document.dirty = document.dirty || dirty_after;
        }
        true
    }

    /// Whether `build_root`'s HEAD is still `commit`, deciding the
    /// document's outcome when it is not or cannot be read. `during` names
    /// what the move would have happened across, `so` what it costs.
    fn head_still_at(
        console: &ConsoleSession,
        build_root: &Path,
        commit: &crate::git::Commit,
        during: &str,
        so: &str,
        document: &mut BuildRecord,
    ) -> bool {
        let head = match crate::git::resolve_commit(console, build_root, "HEAD") {
            Ok(head) => head,
            Err(error) => {
                document.outcome = if crate::shutdown::should_unwind() {
                    store::RunOutcome::Interrupted
                } else {
                    store::RunOutcome::Failed {
                        reason: format!(
                            "HEAD could not be read after {during}: {}",
                            reason_of(&error)
                        ),
                    }
                };
                return false;
            }
        };
        // An observed move fails the arm whatever a stop does meanwhile: what
        // was read across it may belong to either commit.
        if head != *commit {
            document.outcome = store::RunOutcome::Failed {
                reason: format!(
                    "HEAD moved from {} to {} during {during}, so {so}",
                    commit.as_str(),
                    head.as_str()
                ),
            };
            return false;
        }
        true
    }

    /// The live tree under the measurement policy, its config files exempt;
    /// a tree git cannot read counts as dirty.
    fn live_dirty(&self, console: &ConsoleSession) -> bool {
        !crate::git::TreeState::read_for_measurement(
            console,
            self.detection.build_root.as_path(),
            &self.detection.config.included_config_files,
            crate::git::sluggrs_baseline_root(self.detection),
        )
        .is_some_and(|state| !state.for_measurement(console))
    }

    /// How a build failure names a recipe a `before` entry chose, so the
    /// operator sees which entry to correct: empty for the table's own,
    /// whose target and features the stored build already names.
    fn chosen(&self, document: &BuildRecord) -> String {
        match self.selected.boundary {
            None => String::new(),
            Some(boundary) => format!(
                " of {} (features [{}]) from the before entry {boundary:?}",
                self.selected
                    .recipe
                    .target
                    .as_deref()
                    .unwrap_or("[bin] default"),
                document.build.features.join(", ")
            ),
        }
    }

    fn profile(&self, console: &ConsoleSession) -> crate::build::RustProfile {
        profile_of(console, self.detection, self.selected.recipe)
    }

    /// Resolve and build the target, snapshot it, and fill in the document's
    /// build as far as it got. Returns the snapshot every child runs.
    fn build(
        &self,
        console: &ConsoleSession,
        build_root: &Path,
        source: crate::worktree_lock::Source,
        profile: &crate::build::RustProfile,
        features: &[String],
        document: &mut BuildRecord,
    ) -> Result<crate::launch::probed::Program, DevError> {
        let config = &self.detection.config;
        let recipe = self.selected.recipe;
        let (package, target, example) = crate::runnables::resolve_build_target(
            console,
            build_root,
            config.bin.as_ref(),
            recipe.target.as_deref(),
        )?;
        let build = crate::build::BuildConfig {
            package: Some(package),
            bin: (!example).then(|| target.clone()),
            example: example.then(|| target.clone()),
            features: features.to_vec(),
            default_features: recipe.default_features,
            all_features: false,
            profile: profile.clone(),
        };
        let artifacts =
            crate::clean::layout::ProjectState::new(self.detection.project_root.as_path())
                .artifacts_dir();
        let ledger = crate::build_ledger::dir_beside(&artifacts);
        let mut built = match document.build.rustflags.as_mut() {
            None => crate::build::cargo_build_probed(
                console,
                self.hold,
                &build,
                build_root,
                crate::build::ProbedFlags::Bench(None),
                Some(&ledger),
            )?,
            Some(recipe) => {
                let injection = crate::build::RustflagsInjection::place(
                    console,
                    build_root,
                    &recipe.additions,
                )?;
                recipe.placement = Some(match &injection.placement {
                    crate::build::Injected::None => store::Placement::None,
                    crate::build::Injected::Env { key, value } => store::Placement::Env {
                        key: key.clone(),
                        value: value.clone(),
                    },
                    crate::build::Injected::Config { args } => {
                        store::Placement::Config { args: args.clone() }
                    }
                });
                crate::build::cargo_build_probed(
                    console,
                    self.hold,
                    &build,
                    build_root,
                    crate::build::ProbedFlags::Bench(Some(&injection)),
                    Some(&ledger),
                )?
            }
        };
        // The bytes cargo built against, read once it succeeded: a seed may
        // have been amended to fit the manifests.
        if let Some(lock) = &mut document.build.lockfile {
            lock.digest = crate::worktree_lock::digest(console, build_root, source);
        }
        document.build.resolved = Some(store::ResolvedBuild {
            bin: built.target.clone(),
            features: built.unit_features.clone(),
        });
        // The timing recipe is the bench's features without its hotpath or
        // alloc ones, and the hotpath recipe without the alloc ones it does
        // not share, judged on what cargo resolved in the tree built: a
        // default or another feature that enables one is caught here.
        let barred: Vec<&String> = match self.measurement {
            store::Measurement::Timing => recipe
                .hotpath_features
                .iter()
                .chain(&recipe.alloc_features)
                .collect(),
            store::Measurement::Hotpath => recipe
                .alloc_features
                .iter()
                .filter(|f| !recipe.hotpath_features.contains(f))
                .collect(),
            store::Measurement::Alloc => Vec::new(),
        };
        if let Some(on) = barred.into_iter().find(|f| built.unit_features.contains(f)) {
            let (build, fix) = match self.measurement {
                store::Measurement::Hotpath => ("hotpath", "with --alloc"),
                _ => ("timing", "with --hotpath or --alloc"),
            };
            return Err(DevError::Refused(format!(
                "the {build} build resolved profiling feature {on:?}, which instruments it: run \
                 {fix}, or keep {on:?} out of the bench's features and their defaults"
            )));
        }
        let (program, digest) = built.snapshot(console, self.hold, build_root, &artifacts)?;
        document.build.artifact = Some(digest);
        let env = built.probe(console, self.hold, &program)?;
        Ok(crate::launch::probed::Program { path: program, env })
    }

    /// Every iteration, stopping at the first that does not complete, and
    /// the run's outcome from them.
    ///
    /// Each iteration uses the same script, arguments, configuration,
    /// executable snapshot and input pins. Admission checks that each
    /// input's pathname still names the pinned object. Hashing each time
    /// would still leave ungated writers free to write during the sample.
    ///
    /// `since` answers the script's `since()` for the commit under test and
    /// is handed back with what it learned, so the runs of one commit in one
    /// invocation share one set of answers.
    fn iterate(
        &self,
        console: &ConsoleSession,
        program: &crate::launch::probed::Program,
        document: &mut store::RunDocument,
        modules: &mut BTreeSet<String>,
        mut since: host::Since,
    ) -> Result<host::Since, DevError> {
        let mut budget = host::Budget::RUN;
        let mut bytes = self
            .detection
            .config
            .results_server
            .is_some()
            .then(|| DocumentBudget::start(document))
            .transpose()?;
        let total = self.iterations;
        for index in 0..total {
            if crate::shutdown::should_unwind() {
                document.outcome = store::RunOutcome::Interrupted;
                return Ok(since);
            }
            budget.record = bytes.as_ref().map(|bytes| Ok(bytes.remaining()));
            let (iteration, returned, budget_left, required) = host::run_iteration(
                console,
                host::IterationSetup {
                    script: &self.frozen.script,
                    args: &self.args,
                    inputs: &self.inputs,
                    inputs_held: self.inputs_held,
                    config: std::sync::Arc::clone(&self.config),
                    program,
                    project_root: self.detection.project_root.as_path(),
                    container: self.container,
                    index: usize::try_from(index).unwrap_or(usize::MAX),
                    since,
                    measurement: self.measurement,
                    budget,
                    run: document,
                    fstrim: self.fstrim,
                    deadline: self.deadline,
                },
            );
            since = returned;
            budget = budget_left;
            if matches!(budget.record, Some(Err(()))) && !crate::shutdown::should_unwind() {
                document.outcome = DocumentBudget::overflow();
                return Ok(since);
            }
            let known = modules.len();
            modules.extend(required);
            let config = (modules.len() != known)
                .then(|| {
                    stored_config::render(self.detection, &self.bench.name, self.frozen, modules)
                })
                .transpose()?;
            if let Some(bytes) = &mut bytes
                && !bytes.admit(document, &iteration, config.as_deref())?
            {
                document.outcome = DocumentBudget::overflow();
                return Ok(since);
            }
            if let Some(config) = config {
                document.config = config;
            }
            let label = format!("iteration {}/{total}", index + 1);
            let outcome = iteration.outcome.clone();
            report_iteration(console, &label, &iteration);
            document.iterations.push(iteration);
            match outcome {
                store::IterationOutcome::Completed { .. } => {}
                store::IterationOutcome::Failed { reason } => {
                    let failed = store::RunOutcome::Failed {
                        reason: format!("{label}: {reason}"),
                    };
                    document.outcome = match &bytes {
                        Some(bytes) => bytes.finish(failed)?,
                        None => failed,
                    };
                    return Ok(since);
                }
                store::IterationOutcome::Interrupted => {
                    document.outcome = store::RunOutcome::Interrupted;
                    return Ok(since);
                }
            }
        }
        let outcome = collected_outcome(document);
        document.outcome = match &bytes {
            Some(bytes) => bytes.finish(outcome)?,
            None => outcome,
        };
        Ok(since)
    }
}

/// Decide the outcome when every requested iteration completed.
fn collected_outcome(document: &store::RunDocument) -> store::RunOutcome {
    let verdict_of = |i: &store::Iteration| match &i.outcome {
        store::IterationOutcome::Completed { verdict } => verdict.clone(),
        _ => None,
    };
    let first = document.iterations.first().and_then(verdict_of);
    let marked: Vec<bool> = document
        .iterations
        .iter()
        .map(|i| i.measured_child().is_some())
        .collect();
    if marked.contains(&true) && marked.contains(&false) {
        let without: Vec<String> = marked
            .iter()
            .enumerate()
            .filter(|(_, m)| !**m)
            .map(|(i, _)| (i + 1).to_string())
            .collect();
        store::RunOutcome::Failed {
            reason: format!(
                "the iterations disagree on a measured call: iteration {} marked none",
                without.join(", ")
            ),
        }
    } else if document.iterations.iter().all(|i| verdict_of(i) == first) {
        store::RunOutcome::Completed
    } else {
        let seen: Vec<String> = document
            .iterations
            .iter()
            .map(|i| verdict_of(i).map_or_else(|| "nil".to_owned(), |v| format!("{v:?}")))
            .collect();
        store::RunOutcome::Failed {
            reason: format!(
                "the iterations disagree on the verdict: {}",
                seen.join(", ")
            ),
        }
    }
}

/// `capture_env` as the document stores it: credential values redacted.
fn config_env(config: &crate::config::DevConfig) -> BTreeMap<String, String> {
    super::evidence::redacted_env(&crate::config::captured_env_map(config))
}

/// The stored form of a build root's lock source.
fn lock_source(source: crate::worktree_lock::Source) -> store::LockSource {
    use crate::worktree_lock::Source;
    match source {
        Source::Live => store::LockSource::Live,
        Source::Tracked => store::LockSource::Tracked,
        Source::Seeded => store::LockSource::Seeded,
        Source::Retained => store::LockSource::Retained,
        Source::Fresh => store::LockSource::Fresh,
        Source::Unmanaged => store::LockSource::Unmanaged,
    }
}

/// The stored failure reason, never empty: rendered with absolute paths, so
/// it reads the same whichever directory brokkr was invoked from.
fn reason_of(error: &DevError) -> String {
    output::with_absolute_paths(|| {
        let shown = error.to_string();
        if shown.trim().is_empty() {
            format!("{error:?}")
        } else {
            shown
        }
    })
}

/// Where a run is published: the local bench store, or the results server
/// the user-wide config names.
struct Destination {
    target: StoreTarget,
    published: bool,
    /// The project's runs before this invocation, and those it published. A
    /// run another client published meanwhile is not among them, so a short
    /// id can already be ambiguous when it is printed, but names no other
    /// run. Asking again after each run would put that exchange between
    /// measured cells.
    ids: super::run_ids::RunIds,
}

impl Destination {
    fn open(console: &ConsoleSession, detection: &Detection) -> Result<Self, DevError> {
        let target = StoreTarget::open(console, &detection.config)?;
        let project = detection.project.name();
        // Only how ids print rests on this read, so its failure stops nothing.
        let ids = target
            .select(store::RunFilter {
                project: project.to_owned(),
                hidden: true,
                ..store::RunFilter::default()
            })
            .map(|uuids| super::run_ids::RunIds::new(project, &uuids))
            .unwrap_or_default();
        Ok(Self {
            target,
            published: false,
            ids,
        })
    }

    /// The short form of a new invocation's id, read before it has any run.
    fn short_invocation(&self, project: &str, id: &str) -> String {
        super::run_ids::short_invocation(id, &[], |prefix| {
            self.target.select(store::RunFilter {
                project: project.to_owned(),
                hidden: true,
                invocation_prefix: Some(prefix.to_owned()),
                ..store::RunFilter::default()
            })
        })
        .unwrap_or_else(|| id.to_owned())
    }
}

enum StoreTarget {
    Local {
        store: store::Store,
        path: PathBuf,
    },
    Remote {
        client: super::remote::Client,
        outbox: super::outbox::Outbox,
    },
}

impl StoreTarget {
    // Dry runs skip this: SQLite can create or migrate the store, and a
    // server identity response can't establish that it will accept a write.
    fn open(console: &ConsoleSession, config: &crate::config::DevConfig) -> Result<Self, DevError> {
        if let Some(server) = &config.results_server {
            let client = super::remote::Client::new(server)?;
            client.probe(console)?;
            return Ok(Self::Remote {
                client,
                outbox: super::outbox::Outbox::open()?,
            });
        }
        let path = super::evidence::store_path()?;
        Ok(Self::Local {
            store: super::evidence::open_store(&path)?,
            path,
        })
    }

    /// The runs `filter` selects now, `None` when the store cannot say.
    fn select(&self, filter: store::RunFilter) -> Option<Vec<String>> {
        match self {
            Self::Local { store, .. } => Some(store.select(&filter, None).ok()?.uuids),
            Self::Remote { client, .. } => {
                let request = store::wire::Request::Select { filter, at: None };
                match client.request(&request).ok()? {
                    store::wire::Answer::Selected(selection) => Some(selection.uuids),
                    _ => None,
                }
            }
        }
    }

    fn shown(&self) -> String {
        match self {
            Self::Local { path, .. } => output::path(path).to_string(),
            Self::Remote { client, .. } => format!("results server {}", client.shown()),
        }
    }

    /// Publish `document`, latching uncertainty: once an attempt's outcome
    /// is unknown, only a success settles it (`super::publication`).
    fn publish(
        &mut self,
        console: &ConsoleSession,
        document: &store::RunDocument,
    ) -> Result<(), DevError> {
        document.validate_sidecar_budget().map_err(|error| {
            DevError::Internal(format!(
                "bench run {} was not stored: {error}",
                document.uuid
            ))
        })?;
        match self {
            Self::Local { store, path } => {
                let place = output::path(path).to_string();
                super::publication::publish(
                    console,
                    &document.uuid,
                    &place,
                    super::publication::Policy::LOCAL,
                    |_| {
                        let published = store.publish(document);
                        super::publication::local_attempt(published.as_ref().map(drop))
                    },
                )
            }
            Self::Remote { client, outbox } => outbox.publish(console, client, document),
        }
    }
}

/// The run's one result line, never quiet-suppressed: its uuid is the only
/// handle `brokkr results` finds it by.
fn report(
    console: &ConsoleSession,
    document: &store::RunDocument,
    id: &str,
    shown: &str,
    place: &str,
    took: Duration,
) {
    let outcome = match &document.outcome {
        store::RunOutcome::Completed => {
            let best = document.result_wall_us().map_or_else(String::new, |us| {
                format!(
                    ", best {} of {}{}",
                    output::format_duration(std::time::Duration::from_micros(
                        u64::try_from(us).unwrap_or(0)
                    )),
                    document.iterations.len(),
                    if document.child_measured() {
                        " (measured call)"
                    } else {
                        ""
                    }
                )
            });
            format!("completed{best}")
        }
        store::RunOutcome::Failed { .. } => "failed".to_owned(),
        store::RunOutcome::Interrupted => "interrupted".to_owned(),
    };
    console.result_msg(&format!(
        "bench {shown}: run {id} {outcome}{} in {} ({}); `brokkr results {id}` shows it",
        if document.dirty { ", dirty tree" } else { "" },
        output::format_duration(took),
        place,
    ));
}

#[cfg(test)]
mod intent_tests {
    use super::*;
    use crate::cli::{Cli, Command, CommandId, LockPolicy};
    use clap::Parser as _;

    #[test]
    #[allow(clippy::too_many_lines)] // One table of CLI inputs, outcomes and side effects.
    fn bench_intent_controls_the_lock_and_log() -> Result<(), Box<dyn std::error::Error>> {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("bench_intent", "cli");
        std::fs::write(
            root.join("brokkr.toml"),
            r#"project = "p"
[bench.cat]
script = "function bench() end"
hotpath_features = ["hotpath"]
params.tool = { free = true }
params.items = { free = true, many = true }
[bench.dog]
script = "function bench() end"
"#,
        )?;
        let (_, config, _, _) = crate::config::load_with_sources(console, &root)?;
        let spec = CommandId::Bench.spec();
        let cases: &[(&[&str], &str, bool)] = &[
            (&[], "list", false),
            (&["--test"], "test", false),
            (
                &["--replay", "0123456789abcdef0123456789abcdef"],
                "replay",
                true,
            ),
            (
                &["--replay", "abc"],
                "requires a full lowercase run UUID",
                false,
            ),
            (&["cat", "--help"], "describe", false),
            (&["--commit", "ref", "cat", "-h"], "describe", false),
            (&["cat", "--tool", "--help"], "arms", true),
            (&["--hotpath", "cat"], "arms", true),
            (&["--commit", "ref", "cat"], "arms", true),
            (&["--dry-run", "cat"], "arms", false),
            (&["--rounds", "2", "cat,dog"], "rounds", true),
            (&["--dry-run", "--rounds", "2", "cat,dog"], "rounds", false),
            (
                &["--rounds", "2", "--commit", "a", "--commit", "b", "cat"],
                "rounds",
                true,
            ),
            (
                &[
                    "--rounds",
                    "2",
                    "--commit",
                    "a",
                    "--versus",
                    "tool",
                    "cat",
                    "--tool=a,b",
                ],
                "rounds",
                true,
            ),
            (&["--test", "--iterations", "2"], "takes no bench", false),
            (&["--test", "cat"], "takes no bench", false),
            (&["--iterations", "2"], "require a bench NAME", false),
            (&["--commit", "ref"], "require a bench NAME", false),
            (&["--hotpath"], "require a bench NAME", false),
            (&["--alloc"], "require a bench NAME", false),
            (&["--dry-run"], "require a bench NAME", false),
            (&["fox"], "no bench named fox", false),
            (&["cat", "--tool"], "needs a value", false),
            (&["--alloc", "cat"], "sets no alloc_features", false),
            (&["cat,dog"], "which was not given", false),
            (&["--rounds", "2", "cat"], "needs competitors", false),
            (&["--rounds", "2", "cat,cat"], "listed twice", false),
            (&["--rounds", "2", "cat,"], "empty name", false),
            (&["--rounds", "10001", "cat,dog"], "takes at most", false),
            (
                &["--rounds", "2", "--versus", "tool", "cat,dog"],
                "one axis only",
                false,
            ),
            (
                &["--rounds", "2", "cat,dog", "--help"],
                "without --rounds",
                false,
            ),
            (
                &["--rounds", "2", "cat,dog", "--tool=a,b"],
                "bound by every bench",
                false,
            ),
            (
                &["--rounds", "2", "--versus", "tool", "cat"],
                "give the competing values",
                false,
            ),
            (
                &["--rounds", "2", "--versus", "fox", "cat"],
                "declares no param",
                false,
            ),
            (
                &["--rounds", "2", "--versus", "items", "cat", "--items=a,b"],
                "is a collection",
                false,
            ),
        ];
        for &(words, expected, runs) in cases {
            let command =
                Cli::try_parse_from(["brokkr", "bench"].into_iter().chain(words.iter().copied()))?
                    .command;
            let Command::Bench(bench) = &command else {
                return Err(DevError::Internal("expected bench command".into()).into());
            };
            let args = BenchArgs::from(bench);
            let request = args.request(&config.benches);
            let reads_only = request.as_ref().map_or(true, Request::reads_only);
            let intent = match request.map(|request| request.intent) {
                Ok(Intent::List) => "list".to_owned(),
                Ok(Intent::Test) => "test".to_owned(),
                Ok(Intent::Replay(_)) => "replay".to_owned(),
                Ok(Intent::Describe(_)) => "describe".to_owned(),
                Ok(Intent::Arms(..)) => "arms".to_owned(),
                Ok(Intent::Rounds(_)) => "rounds".to_owned(),
                Err(error) => {
                    assert!(error.to_string().contains(expected), "{words:?}: {error}");
                    expected.to_owned()
                }
            };
            assert_eq!(intent, expected, "{words:?}");
            assert_eq!(reads_only, !runs, "{words:?}");
            assert_eq!(
                matches!(spec.lock_for(reads_only), LockPolicy::Blocking(_)),
                runs,
                "{words:?}"
            );
            assert_eq!(spec.run_log_for(reads_only).is_some(), runs, "{words:?}");
        }
        Ok(())
    }

    #[test]
    fn scratch_placement_refuses_a_state_subdirectory_without_creating_it() -> Result<(), DevError>
    {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("bench_intent", "placement");
        let state = crate::clean::layout::PROJECT_STATE_DIR;
        std::fs::write(
            root.join("brokkr.toml"),
            format!(
                "project = \"p\"\n[host.allowed]\nscratch = \"{state}\"\n[host.blocked]\nscratch = \"{state}/cache\"\n[host.alias]\nscratch = \"alias\"\n"
            ),
        )?;
        let detection = Detection::load(console, root.clone(), root.clone())?;
        let allowed = iteration_container(console, &detection, "allowed")?;
        assert_eq!(allowed, root.join(state).join("bench-iterations"));
        assert!(matches!(
            iteration_container(console, &detection, "blocked"),
            Err(error) if error.to_string().contains("inside brokkr's state root")
        ));
        assert!(!root.join(state).exists());
        std::fs::create_dir_all(root.join(state).join("cache"))?;
        std::os::unix::fs::symlink(root.join(state).join("cache"), root.join("alias"))?;
        assert!(matches!(
            iteration_container(console, &detection, "alias"),
            Err(error) if error.to_string().contains("inside brokkr's state root")
        ));
        Ok(())
    }

    #[test]
    fn script_file_accepts_a_link_to_lua_and_refuses_a_directory() -> Result<(), DevError> {
        let root = crate::test_scratch::SCRATCH.dir("bench_intent", "script_file");
        let declared_in = root.join("brokkr.toml");
        let lua = b"function bench() end\n";
        std::fs::write(root.join("source.lua"), lua)?;
        let link = root.join("linked.lua");
        std::os::unix::fs::symlink("source.lua", &link)?;
        assert_eq!(read_script_file("cat", &link, &declared_in)?, lua);
        assert!(matches!(
            read_script_file("cat", &root, &declared_in),
            Err(error) if error.to_string().contains("it names a directory")
                && error.to_string().contains("brokkr.toml")
        ));
        Ok(())
    }
}
