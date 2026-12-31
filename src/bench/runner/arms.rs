//! Run a bench without rounds, measuring and publishing its arms in order.

use super::builds::{self, BuildKey, Phase, Recipe};
use super::display::dry_run;
use super::{
    BenchArgs, Destination, Invocation, Revisions, Target, digest_inputs, iteration_container,
    not_run, prepare, prepare_bench, prepare_pure, publish_arm, reap_confirmed, recipe,
    require_bench_hold,
};
use crate::bench::{library, params, view};
use crate::error::DevError;
use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
use crate::project::Detection;
use brokkr_bench_store as store;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

/// `brokkr bench NAME` without `--rounds`: each arm its own run, in order.
#[allow(
    clippy::too_many_lines,
    reason = "The arms share one invocation preparation and input hold."
)]
pub(super) fn run(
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
    let mut libraries = library::Libraries::new();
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
