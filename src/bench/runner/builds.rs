//! The builds of one invocation, made before anything is measured: each
//! distinct one once, whichever arms or cells it serves, so what
//! `validate_built()` judged is the program every iteration of its arm runs.
//!
//! A build is an identity of its own, apart from the runs it serves. What it
//! made or how it failed is kept here (`Made`), and only a measurement or a
//! failed build's publication turns it into a run document, with the
//! conditions of its own start (`RunStart`). A failed build is held rather
//! than published at once: an invocation `validate_built()` refuses stores
//! nothing, that failure included.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::{admit_build, params, recipe};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::project::Detection;
use brokkr_bench_store as store;

/// One thing an invocation measures: which bench, which of its arms, which
/// commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Recipe {
    pub(super) bench: usize,
    pub(super) arm: usize,
    pub(super) commit: usize,
}

/// What makes two builds one: the tree, everything cargo is asked, and the
/// profiling features the bench bars from what cargo resolves, which the
/// build checks for the bench it builds for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BuildKey {
    pub(super) commit: usize,
    pub(super) target: Option<String>,
    pub(super) profile: String,
    pub(super) features: Vec<String>,
    pub(super) default_features: bool,
    hotpath_features: Vec<String>,
    alloc_features: Vec<String>,
    /// The bench's `rustflags` as this arm resolves them.
    pub(super) rustflags: Option<Vec<String>>,
}

impl BuildKey {
    /// The build `bound` runs at commit `commit`. The boundary that chose
    /// the recipe stays out of the key: one build serves every bench and
    /// commit asking cargo the same.
    pub(super) fn of(
        console: &ConsoleSession,
        detection: &Detection,
        selected: recipe::Selected<'_>,
        commit: usize,
        bound: &params::Bound,
        measurement: store::Measurement,
    ) -> Self {
        let chosen = selected.recipe;
        Self {
            commit,
            target: chosen.target.clone(),
            profile: super::profile_of(console, detection, chosen).to_string(),
            features: super::build_features(&detection.config, chosen, measurement),
            default_features: chosen.default_features,
            hotpath_features: chosen.hotpath_features.clone(),
            alloc_features: chosen.alloc_features.clone(),
            rustflags: bound.resolved_flags.clone(),
        }
    }
}

/// Index of `key` in `keys`, appended when new.
pub(super) fn intern<T: PartialEq>(keys: &mut Vec<T>, key: T) -> usize {
    if let Some(at) = keys.iter().position(|k| *k == key) {
        return at;
    }
    keys.push(key);
    keys.len() - 1
}

/// What a run started under: a measured run's as it starts, a failed
/// build's as that build did.
#[derive(Debug, Clone)]
pub(super) struct RunStart {
    pub(super) unix_ms: i64,
    pub(super) conditions: store::Conditions,
}

impl RunStart {
    /// The start time and the command before it, taken as one observation
    /// (`HistoryDb::at_bench_start`), with the host's state now.
    pub(super) fn now(console: &ConsoleSession, captured_env: BTreeMap<String, String>) -> Self {
        let (unix_ms, previous_command) =
            crate::history::HistoryDb::at_bench_start(console, super::unix_ms);
        Self {
            unix_ms,
            conditions: store::Conditions {
                kernel: crate::host::kernel::collect().version,
                cpu_governor: crate::host::cpu::governor(),
                avail_memory_mb: crate::host::memory::host_available_mib(),
                captured_env,
                previous_command,
                fstrim_timer_unix_ms: crate::bench::host_trace::fstrim_timer_unix_ms(),
            },
        }
    }
}

/// What one build is recorded as: what was asked, as far as it got, and how
/// it ended, interrupted until something decides it.
#[derive(Debug)]
pub(super) struct BuildRecord {
    pub(super) build: store::Build,
    /// Clean until read: the live tree is read just before the build and
    /// again once it is done; a `--commit` worktree counts as clean.
    pub(super) dirty: bool,
    pub(super) outcome: store::RunOutcome,
}

/// A build every arm or cell of it runs: the snapshot and the environment
/// cargo computed for it.
pub(super) struct Built {
    pub(super) program: crate::launch::probed::Program,
    pub(super) build: store::Build,
    pub(super) dirty: bool,
}

/// A build that failed or was interrupted, not yet published.
pub(super) struct FailedBuild {
    pub(super) start: RunStart,
    pub(super) record: BuildRecord,
    /// How long the build itself took: it may be published much later.
    pub(super) took: Duration,
}

impl FailedBuild {
    pub(super) fn interrupted(&self) -> bool {
        matches!(self.record.outcome, store::RunOutcome::Interrupted)
    }
}

pub(super) enum Made {
    Ready(Box<Built>),
    Failed(Box<FailedBuild>),
}

/// One build to make: for the first arm or cell it serves, with its line on
/// the console when there is one.
pub(super) struct Job<'a> {
    pub(super) attempt: super::Attempt<'a>,
    pub(super) commit: &'a crate::git::Commit,
    pub(super) line: Option<String>,
}

/// Every build made, in order, and what ended the building early: a stop, or
/// HEAD off the invocation's commit when another live build was due.
pub(super) struct Phase {
    pub(super) made: Vec<Made>,
    pub(super) ended: Option<DevError>,
}

impl Phase {
    /// Make each of `jobs` once. A build that fails does not stop the rest.
    /// HEAD moving during a build fails that build (`built_as_recorded`);
    /// only a later live build needs HEAD back, so with none due the
    /// snapshots already made are still measured.
    pub(super) fn run<'a>(
        console: &ConsoleSession,
        name: &str,
        live: bool,
        tree: &crate::tree_policy::TreePolicy,
        keep: usize,
        jobs: impl IntoIterator<Item = Job<'a>>,
    ) -> Self {
        let mut made = Vec::new();
        for job in jobs {
            if let Err(error) = admit_build(console, name, job.attempt.detection, job.commit, live)
            {
                return Self {
                    made,
                    ended: Some(error),
                };
            }
            if let Some(line) = &job.line {
                console.bench_msg(line);
            }
            let clock = Instant::now();
            let start = job.attempt.start(console);
            let mut record = job.attempt.build_record(console);
            match job
                .attempt
                .build_into(console, job.commit, tree, keep, &mut record)
            {
                Some(program) => made.push(Made::Ready(Box::new(Built {
                    program,
                    build: record.build,
                    dirty: record.dirty,
                }))),
                None => {
                    let failed = FailedBuild {
                        start,
                        record,
                        took: clock.elapsed(),
                    };
                    let interrupted = failed.interrupted();
                    made.push(Made::Failed(Box::new(failed)));
                    if interrupted {
                        return Self {
                            made,
                            ended: Some(DevError::Interrupted),
                        };
                    }
                }
            }
        }
        Self { made, ended: None }
    }

    /// Build `index`, when it was made and can be run.
    pub(super) fn ready(&self, index: usize) -> Option<&Built> {
        match self.made.get(index) {
            Some(Made::Ready(built)) => Some(built),
            Some(Made::Failed(_)) | None => None,
        }
    }

    /// The builds that failed, by index.
    pub(super) fn failed(&self) -> impl Iterator<Item = (usize, &FailedBuild)> {
        self.made
            .iter()
            .enumerate()
            .filter_map(|(index, made)| match made {
                Made::Ready(_) => None,
                Made::Failed(failed) => Some((index, &**failed)),
            })
    }

    /// Name the failed builds a refused invocation leaves unstored.
    pub(super) fn report_unstored(&self, console: &ConsoleSession, name: &str) {
        for (index, failed) in self.failed() {
            if let store::RunOutcome::Failed { reason } = &failed.record.outcome {
                console.error(&format!(
                    "bench {name}: build {}/{} failed too, and is not stored: {reason}",
                    index + 1,
                    self.made.len()
                ));
            }
        }
    }
}
