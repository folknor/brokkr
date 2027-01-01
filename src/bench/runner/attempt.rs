//! One attempt, from worktree admission and build evidence through the last iteration.

use super::builds::{BuildRecord, Recipe, RunStart};
use super::{Frozen, Invocation, build_features, host, profile_of, recipe, stored_config};
use crate::bench::{document_budget::Budget as DocumentBudget, lua, params};
use crate::config::bench::Bench;
use crate::error::DevError;
use crate::lockfile::LockGuard;
use crate::output;
use crate::output::ConsoleSession;
use crate::project::Detection;
use brokkr_bench_store as store;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
pub(super) struct Attempt<'a> {
    hold: &'a LockGuard,
    pub(super) detection: &'a Detection,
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
    pub(super) hook_modules: &'a BTreeSet<String>,
    /// The pinned trim helper when this arm's `fstrim()` answered true.
    fstrim: Option<&'a crate::fstrim::Helper>,
    /// Each iteration's deadline: `--deadline`, else the bench's.
    deadline: Option<std::time::Duration>,
}

impl Invocation<'_> {
    pub(super) fn attempt(&self, recipe: &Recipe) -> Attempt<'_> {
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
}

impl Attempt<'_> {
    /// The worktree when the attempt has a commit, then the build into
    /// `document`, its record: the snapshot every child runs, or `None` with
    /// the record's outcome decided. The iterations run after the worktree is
    /// released: they run the snapshot from the live project root with the
    /// environment recorded before the worktree stage ends.
    pub(super) fn build_into(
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

    pub(super) fn start(&self, console: &ConsoleSession) -> RunStart {
        RunStart::now(console, config_env(&self.detection.config))
    }

    /// The build as asked for, before any of it is made.
    pub(super) fn build_record(&self, console: &ConsoleSession) -> BuildRecord {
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
    pub(super) fn document(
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
        let crate::runnables::BenchTarget {
            package,
            target,
            example,
            workspace_root,
        } = crate::runnables::resolve_build_target(
            console,
            build_root,
            config.bin.as_ref(),
            recipe.target.as_deref(),
        )?;
        let source = crate::worktree_lock::workspace_source(
            console,
            build_root,
            &workspace_root,
            source,
            self.committed,
        );
        if let Some(lock) = &mut document.build.lockfile {
            lock.source = lock_source(source);
        }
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
                    self.hold,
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
            lock.digest = crate::worktree_lock::digest(console, &workspace_root, source);
        }
        document.build.resolved = Some(store::ResolvedBuild {
            bin: built.target.clone(),
            features: built.unit_features.clone(),
        });
        self.check_features(&built.unit_features)?;
        let (program, digest) = built.snapshot(console, self.hold, build_root, &artifacts)?;
        document.build.artifact = Some(digest);
        let env = built.probe(console, self.hold, &program)?;
        Ok(crate::launch::probed::Program { path: program, env })
    }

    fn check_features(&self, features: &[String]) -> Result<(), DevError> {
        let recipe = self.selected.recipe;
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
        if let Some(on) = barred.into_iter().find(|f| features.contains(f)) {
            let (build, fix) = match self.measurement {
                store::Measurement::Hotpath => ("hotpath", "with --alloc"),
                _ => ("timing", "with --hotpath or --alloc"),
            };
            return Err(DevError::Refused(format!(
                "the {build} build resolved profiling feature {on:?}, which instruments it: run \
                 {fix}, or keep {on:?} out of the bench's features and their defaults"
            )));
        }
        Ok(())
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
    pub(super) fn iterate(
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
    crate::bench::evidence::redacted_env(&crate::config::captured_env_map(config))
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
