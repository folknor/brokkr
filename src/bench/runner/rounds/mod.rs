//! `brokkr bench --rounds N`: an A/B invocation. Its competitors differ on
//! exactly one axis, a param's values (`--versus`), the commit built
//! (`--commit` more than once) or the bench (NAME a comma list); whatever
//! else fans out is the workload, and the competitors of one workload are
//! matched by its key (`plan`). Each workload runs `N` rounds of its
//! competitors back to back, the order reversed in every other round, so
//! over two rounds each competitor takes the same mean position and each
//! pair runs once in each relative order. Nothing is claimed of the
//! transitions across a round's or a workload's boundary.
//!
//! Everything before the first build is the invocation-wide preparation the
//! plain runner makes: bind, validate, hold the union of inputs, preflight
//! (per bench and commit, each commit's `since()` answers kept for its
//! cells), digest. Then every distinct build is made once, up front
//! (`super::builds`), `validate_built()` runs for every planned bench,
//! commit and arm against its build, and every cell of a build runs its
//! snapshot, so no cell pays for or follows a build and a ref or HEAD that
//! moves later cannot make a cell's commit false. A build that fails is
//! stored once, once the invocation is validated, as a build-phase run
//! attributed to the first slot it serves; the slots it serves are blocked
//! and never run. Every cell is its own run carrying the whole plan
//! (`store::Schedule`), so one stored run names every slot planned.

use crate::output::ConsoleSession;
brokkr_policy::declare! {
    pub(crate) BENCH_ROUND_POLICIES in "src/bench/runner/rounds/mod.rs" {
        const DEFAULT_CELL_ITERATIONS: Count(u32) = 1;
        "Bench round cell iteration count" => "bench --iterations";
    }
}

mod plan;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Instant;

use super::builds::{self, BuildKey, Phase, Recipe};
use super::{
    BenchArgs, Destination, Invocation, PreparedBench as Entry, Revisions, Target,
    check_measurement, digest_inputs, find, iteration_container, not_run, prepare, prepare_bench,
    prepare_pure, publish_arm,
};
use crate::bench::{lua, params, view};
use crate::config::bench::Bench;
use crate::error::DevError;
use crate::output;
use crate::project::Detection;
use brokkr_bench_store as store;
use plan::Grid;

/// The invocation, planned and validated, before anything is held or run.
struct Planned<'a> {
    names: &'a str,
    entries: Vec<Entry<'a>>,
    config: std::sync::Arc<lua::Value>,
    hostname: String,
    measurement: store::Measurement,
    revisions: Revisions,
    grid: Grid,
    builds: Vec<BuildKey>,
    /// The recipe each planned bench (index) builds at each commit (index).
    selections: BTreeMap<(usize, usize), super::recipe::Selected<'a>>,
    plan: store::Plan,
    iterations: u32,
    /// `--deadline`, which overrides every bench's own.
    deadline: Option<std::time::Duration>,
}

pub(super) fn run(
    console: &ConsoleSession,
    args: &BenchArgs,
    intent: Intent<'_>,
    detection: &Detection,
    invocation: &crate::run_invocation::RunInvocation,
    hold: Option<&super::LockGuard>,
) -> Result<(), DevError> {
    let mut planned = plan_invocation(console, args, intent, detection)?;
    let container = iteration_container(console, detection, &planned.hostname)?;
    if args.dry_run {
        return dry_run(console, &mut planned, detection);
    }
    let hold = super::require_bench_hold(hold)?;
    execute(console, planned, &container, detection, invocation, hold)
}

enum Axis<'a> {
    Param(&'a str),
    Build,
    Bench,
}

pub(super) struct Intent<'a> {
    names: &'a str,
    count: NonZeroU32,
    axis: Axis<'a>,
    targets: Vec<Target<'a>>,
    measurement: store::Measurement,
}

/// Check the one axis and parse every target before dispatch takes a hold.
pub(super) fn intent<'a>(
    args: &'a BenchArgs,
    names: &'a str,
    count: NonZeroU32,
    declared: &'a BTreeMap<String, Bench>,
    measurement: store::Measurement,
) -> Result<Intent<'a>, DevError> {
    if count.get() > store::MAX_ROUNDS {
        return Err(DevError::Usage(format!(
            "--rounds takes at most {}",
            store::MAX_ROUNDS
        )));
    }
    let mut seen = BTreeSet::new();
    let mut benches = Vec::new();
    for name in names.split(',') {
        if name.is_empty() {
            return Err(DevError::Usage(format!(
                "bench {names}: an empty name in the list"
            )));
        }
        if !seen.insert(name) {
            return Err(DevError::Usage(format!(
                "bench {names}: {name} is listed twice"
            )));
        }
        benches.push(find(declared, name)?);
    }
    let axis = match (
        benches.len() > 1,
        args.commits.len() > 1,
        args.versus.as_deref(),
    ) {
        (true, false, None) => Axis::Bench,
        (false, true, None) => Axis::Build,
        (false, false, Some(param)) => Axis::Param(param),
        (false, false, None) => {
            return Err(DevError::Usage(
                "--rounds needs competitors on one axis: --versus PARAM with that param's values, \
                 --commit given more than once, or NAME a comma list of benches"
                    .into(),
            ));
        }
        _ => {
            return Err(DevError::Usage(
                "--rounds takes competitors on one axis only: --versus, several --commit or a \
                 bench list, not more than one of them"
                    .into(),
            ));
        }
    };
    for bench in &benches {
        check_measurement(bench, measurement)?;
    }
    // Under `--versus` the arms hold every competitor; on the other axes each
    // competitor runs every workload, and a bench's arms are the workloads.
    let per_arm = match axis {
        Axis::Param(_) => 1,
        Axis::Build => args.commits.len(),
        Axis::Bench => benches.len(),
    };
    let mut targets = Vec::with_capacity(benches.len());
    for bench in benches {
        let mut given =
            params::parse(bench, &args.params).map_err(|error| shared_params(error, &axis))?;
        if given.help {
            return Err(DevError::Usage(format!(
                "bench {}: --help describes a bench without --rounds",
                bench.name
            )));
        }
        if let Axis::Param(param) = &axis {
            plan::check_versus(bench, &given, param)?;
        }
        given.limit_arms(
            most_arms(count, per_arm),
            format!(
                "over {count} rounds they make more than the {} cells an invocation may plan",
                store::MAX_SLOTS
            ),
        );
        targets.push(Target { bench, given });
    }
    Ok(Intent {
        names,
        count,
        axis,
        targets,
        measurement,
    })
}

/// The most arms one bench may bind when each is `per_arm` cells a round. An
/// arm past it is past the plan's cells too, or leaves a plan refused for
/// arms it cannot match, so it is refused before the arms are laid out.
fn most_arms(rounds: NonZeroU32, per_arm: usize) -> usize {
    let per_arm = u64::try_from(per_arm).unwrap_or(u64::MAX).max(1);
    let cells = u64::from(rounds.get()).saturating_mul(per_arm);
    usize::try_from(store::MAX_SLOTS / cells).unwrap_or(usize::MAX)
}

fn shared_params(error: DevError, axis: &Axis<'_>) -> DevError {
    match (error, axis) {
        (DevError::Usage(why), Axis::Bench) => DevError::Usage(format!(
            "{why}; the params after a bench list are bound by every bench in it, so a param \
             only some take cannot be given"
        )),
        (DevError::Config(why), Axis::Bench) => DevError::Config(format!(
            "{why}; the params after a bench list are bound by every bench in it"
        )),
        (other, _) => other,
    }
}

/// Bind, validate and plan the invocation: refused whole, nothing stored,
/// when any of it fails.
fn plan_invocation<'a>(
    console: &ConsoleSession,
    args: &BenchArgs,
    Intent {
        names,
        count,
        axis,
        targets,
        measurement,
    }: Intent<'a>,
    detection: &'a Detection,
) -> Result<Planned<'a>, DevError> {
    let hostname = crate::config::hostname()?;
    let view = view::build(
        detection.config_sources.composed(),
        &hostname,
        detection.project_root.as_path(),
    );
    let config = std::sync::Arc::new(view.lua());
    let mut libraries = crate::bench::library::Libraries::new();
    let mut entries = targets
        .into_iter()
        .map(|target| {
            prepare_bench(console, target, &view, &mut libraries, |error| {
                shared_params(error, &axis)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    prepare_pure(console, &mut entries, &config)?;
    let revisions = Revisions::resolve(console, args, detection)?;
    let commit_labels: Vec<_> = revisions
        .refs
        .iter()
        .zip(&revisions.commits)
        .map(|(reference, commit)| {
            let short = crate::uuid::short_uuid(commit.as_str());
            if commit.as_str().starts_with(&reference.to_ascii_lowercase()) {
                short
            } else {
                format!("{short} ({reference})")
            }
        })
        .collect();
    let grid = match axis {
        Axis::Param(param) => plan::by_param(&entries[0], param)?,
        Axis::Build => plan::by_build(&entries[0], &commit_labels)?,
        Axis::Bench => plan::by_bench(&entries)?,
    };
    trims_agree(&grid, &entries)?;
    // One build per distinct tree and cargo request, in the order the cells
    // first need them, workload by workload.
    let mut builds: Vec<BuildKey> = Vec::new();
    let mut build_of: Vec<Vec<u32>> = Vec::with_capacity(grid.recipes.len());
    // Each planned bench and commit's recipe, chosen once before preflight;
    // the plan's build keys and the attempts that make them read this one.
    let mut selections = BTreeMap::new();
    for row in &grid.recipes {
        let mut indices = Vec::with_capacity(row.len());
        for recipe in row {
            let entry = &entries[recipe.bench];
            let selected = match selections.entry((recipe.bench, recipe.commit)) {
                std::collections::btree_map::Entry::Occupied(found) => *found.get(),
                std::collections::btree_map::Entry::Vacant(slot) => {
                    *slot.insert(super::recipe::select(
                        console,
                        entry.bench,
                        &revisions,
                        recipe.commit,
                        measurement,
                    )?)
                }
            };
            let key = BuildKey::of(
                console,
                detection,
                selected,
                recipe.commit,
                &entry.arms[recipe.arm],
                measurement,
            );
            indices.push(u32::try_from(builds::intern(&mut builds, key)).unwrap_or(u32::MAX));
        }
        build_of.push(indices);
    }
    let plan = store::Plan {
        axis: grid.axis.clone(),
        competitors: grid.competitors.clone(),
        workloads: grid.workloads.clone(),
        rounds: count.get(),
        builds: build_of,
    };
    within_slots(&plan)?;
    Ok(Planned {
        names,
        entries,
        config,
        hostname,
        measurement,
        revisions,
        grid,
        builds,
        selections,
        plan,
        // A round is the repetition: a cell runs once unless asked.
        iterations: args
            .iterations
            .map_or(DEFAULT_CELL_ITERATIONS, NonZeroU32::get),
        deadline: args.deadline,
    })
}

/// A workload's competitors are compared cell against cell: they all start
/// trimmed or none does, else the comparison measures the trim.
fn trims_agree(grid: &plan::Grid, entries: &[Entry<'_>]) -> Result<(), DevError> {
    for (w, row) in grid.recipes.iter().enumerate() {
        let answers: BTreeSet<bool> = row.iter().map(|r| entries[r.bench].trims[r.arm]).collect();
        if answers.len() > 1 {
            return Err(DevError::Refused(format!(
                "--rounds: in workload {} ({}), fstrim() answers true for some competitors and \
                 false for others; competitors compared cell against cell must all trim or all \
                 not",
                w + 1,
                grid.workloads.get(w).map_or("", String::as_str)
            )));
        }
    }
    Ok(())
}

/// Refused past the cells one invocation may plan, which the store refuses
/// too.
fn within_slots(plan: &store::Plan) -> Result<(), DevError> {
    if plan.slots().is_none_or(|n| n > store::MAX_SLOTS) {
        return Err(DevError::Usage(format!(
            "--rounds: {} workloads, {} competitors and {} rounds make more than the {} cells an \
             invocation may plan",
            plan.workloads.len(),
            plan.competitors.len(),
            plan.rounds,
            store::MAX_SLOTS
        )));
    }
    Ok(())
}

/// `--dry-run`: the plan printed, every bound file's shape and pin checked,
/// nothing held, preflighted, built or stored.
fn dry_run(
    console: &ConsoleSession,
    planned: &mut Planned<'_>,
    detection: &Detection,
) -> Result<(), DevError> {
    digest_inputs(
        console,
        &mut planned.entries,
        detection,
        params::Depth::PinsOnly,
    )?;
    let (grid, plan) = (&planned.grid, &planned.plan);
    console.dry_run_msg(&format!(
        "bench {}: {} rounds of {} competitors by {} in {}, {} each, {}",
        planned.names,
        plan.rounds,
        grid.competitors.len(),
        grid.axis.name(),
        output::count(grid.workloads.len(), "workload"),
        output::count(
            usize::try_from(planned.iterations).unwrap_or(usize::MAX),
            "iteration"
        ),
        output::count(planned.builds.len(), "build")
    ));
    let uniform = plan.builds.windows(2).all(|pair| pair[0] == pair[1]);
    for (c, competitor) in grid.competitors.iter().enumerate() {
        let build = if uniform {
            format!(", build {}", plan.builds[0][c] + 1)
        } else {
            String::new()
        };
        console.dry_run_msg(&format!(
            "competitor {}/{}: {competitor}{build}",
            c + 1,
            grid.competitors.len(),
        ));
    }
    for (w, workload) in grid.workloads.iter().enumerate() {
        let builds = if uniform {
            String::new()
        } else {
            format!(", {}", builds_line(&plan.builds[w]))
        };
        if !workload.is_empty() || !builds.is_empty() {
            console.dry_run_msg(&format!(
                "workload {}/{}: {workload}{builds}",
                w + 1,
                grid.workloads.len()
            ));
        }
    }
    // Every competitor of a workload answers alike (`trims_agree`), so its
    // first speaks for it; named even for an unlabelled workload.
    for (w, row) in grid.recipes.iter().enumerate() {
        if row
            .first()
            .is_some_and(|r| planned.entries[r.bench].trims[r.arm])
        {
            console.dry_run_msg(&format!(
                "workload {}/{}: trims scratch before each iteration of every cell",
                w + 1,
                grid.workloads.len()
            ));
        }
    }
    for (index, build) in planned.builds.iter().enumerate() {
        let mut flags = String::new();
        if !build.default_features {
            flags.push_str(", no default features");
        }
        if let Some(tokens) = &build.rustflags {
            flags.push_str(&format!(", rustflags [{}]", tokens.join(" ")));
        }
        console.dry_run_msg(&format!(
            "build {}/{}: {} ({}, features [{}]{flags}) at {}{}",
            index + 1,
            planned.builds.len(),
            build.target.as_deref().unwrap_or("[bin] default"),
            build.profile,
            build.features.join(", "),
            crate::uuid::short_uuid(planned.revisions.commits[build.commit].as_str()),
            if planned.revisions.live {
                ""
            } else {
                " in a worktree"
            }
        ));
    }
    // Which `before` entry chose a recipe is not part of a build, which
    // several selections can share, so it is named per bench and commit.
    for (&(bench, commit), selected) in &planned.selections {
        if let Some(boundary) = selected.boundary {
            console.dry_run_msg(&format!(
                "bench {} at {}: the recipe of its before entry {boundary:?}",
                planned.entries[bench].bench.name,
                crate::uuid::short_uuid(planned.revisions.commits[commit].as_str()),
            ));
        }
    }
    console.dry_run_msg("ok");
    Ok(())
}

/// One workload's builds, competitor by competitor: `builds 1, 2`.
fn builds_line(row: &[u32]) -> String {
    let numbers: Vec<String> = row.iter().map(|b| (b + 1).to_string()).collect();
    format!("builds {}", numbers.join(", "))
}

/// What every cell and build shares once preparation is done.
struct Run<'p, 'a> {
    planned: &'p Planned<'a>,
    shared: Invocation<'p>,
    invocation: String,
}

impl Run<'_, '_> {
    fn schedule(&self, slot: store::Slot, phase: store::Phase) -> store::Schedule {
        store::Schedule {
            invocation: self.invocation.clone(),
            plan: self.planned.plan.clone(),
            slot,
            phase,
        }
    }

    fn slot(&self, workload: usize, competitor: usize, round: u32) -> store::Slot {
        let count = u32::try_from(self.planned.grid.competitors.len()).unwrap_or(u32::MAX);
        let competitor = u32::try_from(competitor).unwrap_or(u32::MAX);
        store::Slot {
            workload: u32::try_from(workload).unwrap_or(u32::MAX),
            competitor,
            round,
            position: store::position(competitor, count, round),
        }
    }

    fn bench_name(&self, recipe: &Recipe) -> &str {
        &self.planned.entries[recipe.bench].bench.name
    }
}

fn execute(
    console: &ConsoleSession,
    mut planned: Planned<'_>,
    container: &Path,
    detection: &Detection,
    invocation: &crate::run_invocation::RunInvocation,
    hold: &super::LockGuard,
) -> Result<(), DevError> {
    let recipes = planned.grid.recipes.iter().flatten();
    // Only the arms a cell runs count: an arm no workload plans never trims.
    let trims: Vec<bool> = recipes
        .clone()
        .map(|r| planned.entries[r.bench].trims[r.arm])
        .collect();
    let needed = recipes.map(|r| (r.bench, r.commit)).collect();
    let (mut destination, prepared) = prepare(
        console,
        detection,
        &mut planned.entries,
        &planned.config,
        &planned.revisions,
        &needed,
        &trims,
    )?;
    let id = crate::uuid::generate_uuid()?;
    let shown = destination.short_invocation(detection.project.name(), &id);
    // Worktree setup, builds, validation, iterations and publication: a stop
    // is recorded, so the run in flight is still published.
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    let mut run = Run {
        planned: &planned,
        shared: Invocation {
            hold,
            detection,
            entries: &planned.entries,
            selections: &planned.selections,
            revisions: &planned.revisions,
            config: &planned.config,
            hostname: &planned.hostname,
            container,
            iterations: planned.iterations,
            argv: crate::history::redact_secret_argv(&invocation.argv),
            measurement: planned.measurement,
            deadline: planned.deadline,
            prepared,
        },
        invocation: id,
    };
    let phase = build_all(console, &run);
    if phase.ended.is_none() {
        // Each slot is its own (bench, commit, arm), so each is asked once
        // however many rounds it runs.
        let built: Vec<_> = planned
            .grid
            .recipes
            .iter()
            .zip(&planned.plan.builds)
            .flat_map(|(row, builds)| row.iter().zip(builds))
            .filter_map(|(recipe, build)| Some((*recipe, phase.ready(*build as usize)?)))
            .collect();
        if let Err(error) = run.shared.validate_built(console, &built) {
            phase.report_unstored(console, planned.names);
            return Err(error);
        }
    }
    let result = finish(console, &run, phase, &mut destination);
    if destination.published {
        console.bench_msg(&format!(
            "invocation {shown}: `brokkr results --invocation {shown}` summarizes it"
        ));
    }
    result
}

/// Publish failed builds and run cells. The caller prints the retrieval hint
/// even when a stop or a later publication failure ends the invocation.
fn finish(
    console: &ConsoleSession,
    run: &Run<'_, '_>,
    phase: Phase,
    destination: &mut Destination,
) -> Result<(), DevError> {
    let planned = run.planned;
    let mut failed: Vec<String> = Vec::new();
    publish_failed(console, run, &phase, destination, &mut failed)?;
    if let Some(error) = phase.ended {
        not_run(console, planned.names, &["every cell".to_owned()]);
        return Err(error);
    }
    run_cells(console, run, &phase, destination, &mut failed)?;
    if failed.is_empty() {
        return Ok(());
    }
    console.error(&format!(
        "bench {}: {} failed: {}",
        planned.names,
        failed.len(),
        failed.join("; ")
    ));
    Err(DevError::ExitCode(crate::error::EXIT_FAILURE))
}

/// The first cell build `index` serves, as its workload and competitor.
fn first_cell(planned: &Planned<'_>, index: usize) -> (usize, usize) {
    planned
        .plan
        .first_cell_of(u32::try_from(index).unwrap_or(u32::MAX))
        .map_or((0, 0), |(w, c)| (w as usize, c as usize))
}

/// Every build, once each, for the first cell it serves.
fn build_all(console: &ConsoleSession, run: &Run<'_, '_>) -> Phase {
    let planned = run.planned;
    let jobs = (0..planned.builds.len())
        .map(|index| {
            let (workload, competitor) = first_cell(planned, index);
            let recipe = planned.grid.recipes[workload][competitor];
            let workload_label = &planned.grid.workloads[workload];
            let line = format!(
                "build {}/{}: {} for {}{}",
                index + 1,
                planned.builds.len(),
                run.bench_name(&recipe),
                planned.grid.competitors[competitor],
                if workload_label.is_empty() {
                    String::new()
                } else {
                    format!(" [{workload_label}]")
                }
            );
            (recipe, Some(line))
        })
        .collect();
    run.shared.build_all(console, planned.names, jobs)
}

/// Store each failed build once, as the build it was: every slot of it is
/// blocked.
fn publish_failed(
    console: &ConsoleSession,
    run: &Run<'_, '_>,
    phase: &Phase,
    destination: &mut Destination,
    failed: &mut Vec<String>,
) -> Result<(), DevError> {
    let planned = run.planned;
    for (index, build) in phase.failed() {
        let (workload, competitor) = first_cell(planned, index);
        let recipe = planned.grid.recipes[workload][competitor];
        let schedule = run.schedule(
            run.slot(workload, competitor, 0),
            store::Phase::Build {
                build: u32::try_from(index).unwrap_or(u32::MAX),
            },
        );
        let mut document = run
            .shared
            .failed_build(console, &recipe, build, Some(schedule))?;
        // The first cell's attempt named its own `before` entry, if any;
        // every other selection this shared build served is named too, so
        // a blocked bench's entry is never lost to the order of the cells.
        let others = shared_origins(planned, index, &recipe);
        if let (store::RunOutcome::Failed { reason }, false) =
            (&mut document.outcome, others.is_empty())
        {
            reason.push_str(&format!(
                "; it was also the recipe of {}",
                others.join(", ")
            ));
        }
        let shown = format!("{} (build {})", run.bench_name(&recipe), index + 1);
        match publish_arm(console, destination, &document, &shown, build.took) {
            Ok(()) => {}
            // The phase says so, once every failure is published.
            Err(DevError::Interrupted) if build.interrupted() => {}
            Err(error) => {
                not_run(console, planned.names, &["every cell".to_owned()]);
                return Err(error);
            }
        }
        failed.push(format!("build {}", index + 1));
    }
    Ok(())
}

/// The `before` entries, other than `first`'s own, whose recipe is build
/// `index`: each as `bench NAME's before entry "REV"`, once.
fn shared_origins(planned: &Planned<'_>, index: usize, first: &Recipe) -> Vec<String> {
    let first_key = (first.bench, first.commit);
    let mut seen = BTreeSet::new();
    for (w, row) in planned.grid.recipes.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            let key = (cell.bench, cell.commit);
            if planned.plan.builds[w][c] as usize != index || key == first_key {
                continue;
            }
            if let Some(boundary) = planned.selections[&key].boundary {
                seen.insert(format!(
                    "bench {}'s before entry {boundary:?}",
                    planned.entries[cell.bench].bench.name
                ));
            }
        }
    }
    seen.into_iter().collect()
}

/// Every cell, workload by workload, round by round, each round's order
/// reversed from the last; a blocked slot is skipped, a failed cell does not
/// stop the rest, a stop or a publication failure does.
fn run_cells(
    console: &ConsoleSession,
    run: &Run<'_, '_>,
    phase: &Phase,
    destination: &mut Destination,
    failed: &mut Vec<String>,
) -> Result<(), DevError> {
    let planned = run.planned;
    if phase.failed().count() == phase.made.len() {
        return Ok(());
    }
    let grid = &planned.grid;
    let rounds = planned.plan.rounds;
    let count = u32::try_from(grid.competitors.len()).unwrap_or(u32::MAX);
    let total = grid.workloads.len()
        * usize::try_from(rounds).unwrap_or(usize::MAX)
        * grid.competitors.len();
    let mut done = 0usize;
    for (w, row) in grid.recipes.iter().enumerate() {
        for round in 0..rounds {
            for position in 0..count {
                // The position map is its own inverse.
                let c = store::position(position, count, round) as usize;
                let recipe = row[c];
                done += 1;
                let Some(built) = phase.ready(planned.plan.builds[w][c] as usize) else {
                    continue;
                };
                let label = cell_label(grid, w, c, round, rounds);
                if crate::shutdown::should_unwind() {
                    not_run(
                        console,
                        planned.names,
                        &[format!("{} cells from {label}", total - done + 1)],
                    );
                    return Err(DevError::Interrupted);
                }
                console.bench_msg(&format!("cell {done}/{total}: {label}"));
                let clock = Instant::now();
                let schedule = run.schedule(run.slot(w, c, round), store::Phase::Measure);
                let document = run
                    .shared
                    .measure(console, &recipe, built, Some(schedule))?;
                let shown = format!("{} ({label})", run.bench_name(&recipe));
                let took = clock.elapsed();
                if let Err(error) = publish_arm(console, destination, &document, &shown, took)
                    .and_then(|()| super::reap_confirmed(&document))
                {
                    if done < total {
                        not_run(
                            console,
                            planned.names,
                            &[format!("{} cells after {label}", total - done)],
                        );
                    }
                    return Err(error);
                }
                if matches!(document.outcome, store::RunOutcome::Failed { .. }) {
                    failed.push(label);
                }
            }
        }
    }
    Ok(())
}

/// How a cell is named: its competitor, its workload when there are
/// several, its round.
fn cell_label(grid: &Grid, w: usize, c: usize, round: u32, rounds: u32) -> String {
    let workload = &grid.workloads[w];
    format!(
        "{}{}, round {}/{rounds}",
        grid.competitors[c],
        if workload.is_empty() {
            String::new()
        } else {
            format!(" [{workload}]")
        },
        round + 1
    )
}
