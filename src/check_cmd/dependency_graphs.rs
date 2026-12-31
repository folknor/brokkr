//! The resolved half of the dependency-rules phase: plan each resolved rule's
//! sweep ([`super::sweep_plans`]), and judge the plan
//! (`crate::dependency_rules::resolved`, whose module doc says why that is the
//! oracle). A rule means the same thing whichever sweeps or `-p` this run
//! selected. The target selection is the rule's: cargo's default (library and
//! binaries) without dev in `kinds`, `--all-targets` with it.
//!
//! NOTHING PASSES WITHOUT PROOF. A root the plan has no unit for, a request
//! cargo refuses, and a reached package cargo metadata cannot identify all
//! refuse the rule.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use super::sweep_plans::Planner;
use super::{Phase, cargo_line};
use crate::build_purpose::features::FeatureOracle;
use crate::config::{CheckEntry, DependencyRule, LintSweep};
use crate::dependency_rules::resolved::{self, Kinds, UnitGraph};
use crate::dependency_rules::{ResolvedJob, ResolvedViolation};
use crate::error::DevError;
use crate::output::ConsoleSession;

/// What the resolved rules found: violations from every rule that could be
/// judged, and the first refusal.
pub(super) struct Outcome {
    pub(super) violations: Vec<ResolvedViolation>,
    pub(super) refusal: Option<DevError>,
}

/// One sweep's graphs under one target selection, with the shape they came
/// from.
struct Graphs {
    shape: String,
    graphs: Vec<UnitGraph>,
}

pub(super) struct Inputs<'a> {
    pub(super) project_root: &'a Path,
    pub(super) rules: &'a [DependencyRule],
    pub(super) checks: &'a [CheckEntry],
    pub(super) lint_sweeps: &'a [LintSweep],
    pub(super) commands: bool,
}

/// Judge every resolved job. `Err` only for an interrupt; everything else a
/// rule cannot prove is its refusal, and the other rules still run.
pub(super) fn judge(
    console: &ConsoleSession,
    i: &Inputs<'_>,
    jobs: &[ResolvedJob],
) -> Result<Outcome, DevError> {
    let mut outcome = Outcome {
        violations: Vec::new(),
        refusal: None,
    };
    if jobs.is_empty() {
        return Ok(outcome);
    }
    let identities = match identities(console, i) {
        Ok(map) => map,
        Err(error) => return refuse(outcome, error),
    };
    let identity = |pkg_id: &str| identities.get(pkg_id).cloned();
    let oracle = FeatureOracle::at(i.project_root);
    let mut cache: BTreeMap<(String, bool), Result<Graphs, String>> = BTreeMap::new();
    for job in jobs {
        let rule = &i.rules[job.index];
        let (Some(sweep), Some(forbid)) = (rule.sweep.as_deref(), rule.forbid.as_deref()) else {
            continue;
        };
        let kinds = Kinds::of(&rule.kinds);
        let key = (sweep.to_owned(), kinds.dev);
        if !cache.contains_key(&key) {
            let graphs = match graphs_for(console, i, sweep, kinds, &oracle) {
                Err(DevError::Interrupted) => return Err(DevError::Interrupted),
                other => other.map_err(|e| e.to_string()),
            };
            cache.insert(key.clone(), graphs);
        }
        let graphs = match &cache[&key] {
            Ok(graphs) => graphs,
            Err(error) => {
                outcome.refusal.get_or_insert_with(|| {
                    DevError::Config(format!(
                        "[[dependency_rule]] {}: cannot resolve sweep {sweep:?}: {error}",
                        job.label
                    ))
                });
                continue;
            }
        };
        let forbid: BTreeSet<&str> = forbid.iter().map(String::as_str).collect();
        for (root_id, root_name) in &job.roots {
            let mut found = false;
            for graph in graphs.graphs.iter().filter(|g| g.has_root(root_id)) {
                found = true;
                match resolved::witnesses(graph, root_id, kinds, &forbid, &identity) {
                    Ok(witnesses) => {
                        let shape = format!("{}, {}", graphs.shape, graph.root_platforms(root_id));
                        outcome
                            .violations
                            .extend(witnesses.into_iter().map(|witness| ResolvedViolation {
                                rule: rule.name.clone(),
                                sweep: sweep.to_owned(),
                                shape: shape.clone(),
                                witness,
                            }));
                    }
                    Err(error) => {
                        outcome.refusal.get_or_insert_with(|| {
                            DevError::Config(format!("[[dependency_rule]] {}: {error}", job.label))
                        });
                    }
                }
            }
            if !found {
                outcome.refusal.get_or_insert_with(|| {
                    DevError::Config(format!(
                        "[[dependency_rule]] {}: sweep {sweep:?} ({}) compiles no unit of package \
                         '{root_name}' under the rule's target selection, so nothing proves what \
                         it would reach",
                        job.label, graphs.shape
                    ))
                });
            }
        }
    }
    Ok(outcome)
}

fn refuse(mut outcome: Outcome, error: DevError) -> Result<Outcome, DevError> {
    if matches!(error, DevError::Interrupted) {
        return Err(error);
    }
    outcome.refusal = Some(error);
    Ok(outcome)
}

/// Every package's name and version by package ID, from one resolve with
/// every feature on, so an optional dependency a sweep's features activate is
/// known too. A unit ID outside it refuses the rule that reaches it.
fn identities(
    console: &ConsoleSession,
    i: &Inputs<'_>,
) -> Result<HashMap<String, (String, String)>, DevError> {
    let query = crate::cargo::metadata::Query {
        locked: true,
        all_features: true,
        ..crate::cargo::metadata::Query::resolving()
    };
    cargo_line(
        console,
        i.commands,
        &format!(
            "{} # dependency rules: package identities",
            query.command_line(i.project_root, &[])
        ),
    );
    let metadata = crate::cargo::metadata::load(
        console,
        i.project_root,
        query,
        &[],
        Some(Phase::DependencyRules),
    )?;
    Ok(metadata
        .packages
        .iter()
        .map(|p| (p.id.to_string(), (p.name.clone(), p.version.clone())))
        .collect())
}

fn graphs_for(
    console: &ConsoleSession,
    i: &Inputs<'_>,
    sweep: &str,
    kinds: Kinds,
    oracle: &FeatureOracle<'_>,
) -> Result<Graphs, DevError> {
    let mut leading = vec!["check", "--locked"];
    leading.extend(kinds.target_args());
    let planned = Planner {
        project_root: i.project_root,
        checks: i.checks,
        lint_sweeps: i.lint_sweeps,
        commands: i.commands,
        phase: Phase::DependencyRules,
    }
    .plan(console, sweep, &leading, "dependency rules", oracle)?;
    // The platform is read from each graph's root units, never the sweep's
    // `target` key alone, since the environment or cargo config can select a
    // target too.
    Ok(Graphs {
        shape: format!("resolve {}", planned.sweep.resolve.as_str()),
        graphs: planned
            .plans
            .iter()
            .map(UnitGraph::from_plan)
            .collect::<Result<_, _>>()
            .map_err(DevError::Build)?,
    })
}
