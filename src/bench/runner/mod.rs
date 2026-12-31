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

mod arms;
mod attempt;
mod destination;
mod display;
#[cfg(test)]
mod intent_tests;
mod placement;
mod preparation;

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

use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
use attempt::Attempt;
use destination::{Destination, publish_arm};
use display::{describe, list};
use placement::{check_iteration_placement, iteration_container};
use preparation::{
    digest_inputs, freeze_with_library, judge, preparation_hook, prepare, prepare_bench,
    prepare_pure, pure_hook, pure_hooks, require_validation, resolve_flags, settle, shown,
};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::lua;
use super::params;
use super::view;
use crate::config::bench::{Bench, BuildRecipe};
use crate::error::DevError;
use crate::output;
use crate::project::Detection;
use brokkr_bench_store as store;
use builds::{BuildRecord, Built, FailedBuild, Job, Phase, Recipe};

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
            Intent::Arms(target, measurement) => arms::run(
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
