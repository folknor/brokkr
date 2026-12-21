//! The resolved half of the dependency-rules phase: plan each resolved
//! rule's sweep the way check plans it, ask that sweep's own cargo for its
//! unit graph, and judge the graph (`crate::dependency_rules::resolved`,
//! whose module doc says why the oracle is the unit graph).
//!
//! THE SWEEP IS THE DECLARATION, NOT THIS INVOCATION'S LANE. A rule means the
//! same thing whichever sweeps or `-p` this run selected, so the sweep is
//! planned on its own with no invocation overrides: its packages, projected
//! features, unification (`auto` promotion included), profile, target, env
//! and rustflags, through the same planner and selection renderer every
//! compiling phase uses. Only the target selection is the rule's: cargo's
//! default (library and binaries) without dev in `kinds`, `--all-targets`
//! with it. A package-mode sweep is one graph per package, never one batched
//! invocation, whose deduplicated units would belong to no real build.
//!
//! NOTHING PASSES WITHOUT PROOF. A root the graph has no unit for, a cargo
//! that refuses the nightly flags, a graph that does not decode or validate,
//! and a reached package cargo metadata cannot identify all refuse the rule.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use super::lanes::LaneIdx;
use super::selection::{
    CargoSelectionPurpose, ForwardedArgs, PhaseSelection, SelectionPhase, cargo_selection_args,
    resolve_invocation_sweeps,
};
use super::{Phase, cargo_line, is_feature_unification_refusal};
use crate::build_purpose::features::FeatureOracle;
use crate::config::{CheckEntry, DependencyRule, LintSweep};
use crate::dependency_rules::resolved::{self, Kinds, UnitGraph};
use crate::dependency_rules::{ResolvedJob, ResolvedViolation};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;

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
                            DevError::Config(format!(
                                "[[dependency_rule]] {}: {error}",
                                job.label
                            ))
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

/// The sweep's declaration by name: a `[[check]]` or a `[[lint_sweep]]`.
fn declaration(i: &Inputs<'_>, sweep: &str) -> Result<crate::profile::SweepDecl, DevError> {
    if let Some(entry) = i.checks.iter().find(|c| c.name == sweep) {
        return crate::profile::sweep_from_check_entry(entry);
    }
    if let Some(entry) = i.lint_sweeps.iter().find(|l| l.name == sweep) {
        return crate::profile::sweep_from_check_entry(&entry.as_check_entry());
    }
    Err(DevError::Config(format!(
        "no [[check]] or [[lint_sweep]] is named {sweep:?}"
    )))
}

fn graphs_for(
    console: &ConsoleSession,
    i: &Inputs<'_>,
    sweep: &str,
    kinds: Kinds,
    oracle: &FeatureOracle<'_>,
) -> Result<Graphs, DevError> {
    let root = i.project_root;
    let planned = resolve_invocation_sweeps(
        console,
        vec![declaration(i, sweep)?],
        root,
        &[],
        &ForwardedArgs::parse(&[]),
    )?
    .pop()
    .ok_or_else(|| DevError::Config(format!("sweep {sweep:?} did not plan")))?;
    // Clippy's selection: the sweep's build shape, test exclusions aside.
    let selection = PhaseSelection::for_check(
        console,
        SelectionPhase::Clippy,
        std::slice::from_ref(&planned),
        &[],
        oracle,
    )?;
    let attempt = selection.attempt(LaneIdx::new(0)).ok_or_else(|| {
        DevError::Config(format!("sweep {sweep:?} selects nothing to compile"))
    })?;
    let env = sweep_env(console, root, &planned)?;
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut graphs = Vec::new();
    for run in attempt.runs() {
        let mut args: Vec<String> = ["check", "--unit-graph", "-Zunstable-options", "--locked"]
            .into_iter()
            .chain(kinds.target_args().iter().copied())
            .map(str::to_owned)
            .collect();
        args.extend(cargo_selection_args(
            &planned,
            run,
            planned.cargo_profile(),
            CargoSelectionPurpose::Shape,
        ));
        let command = output::CommandLine::cargo(root, &args)
            .with_environment(env.iter().map(|(key, _)| key.as_str()), &[]);
        cargo_line(
            console,
            i.commands,
            &format!("{command} # dependency rules: sweep {sweep}"),
        );
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let captured = output::run_cargo(
            console,
            &arg_refs,
            root,
            &env_refs,
            Some(Phase::DependencyRules),
        )?;
        if !captured.success() {
            let stderr = String::from_utf8_lossy(&captured.stderr);
            if is_feature_unification_refusal(&stderr, false) {
                return Err(DevError::Build(format!(
                    "this cargo refused a nightly flag a resolved rule needs: \
                     -Zunstable-options for --unit-graph, and -Zfeature-unification when the \
                     sweep pins one. Use a nightly toolchain, or omit `sweep` to judge \
                     declared direct dependencies. {}",
                    stderr.trim()
                )));
            }
            return Err(DevError::Build(format!(
                "`{command}` failed: {}",
                stderr.trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&captured.stdout);
        graphs.push(UnitGraph::parse(&stdout).map_err(DevError::Build)?);
    }
    Ok(Graphs {
        shape: shape(&planned),
        graphs,
    })
}

/// The sweep's own env, with its isolated target dir and composed
/// rustflags when it has them: a `--cfg` in them decides which
/// target-specific dependencies exist.
fn sweep_env(
    console: &ConsoleSession,
    root: &Path,
    sweep: &PlannedSweep,
) -> Result<Vec<(String, String)>, DevError> {
    let brokkr_env = if sweep.target_location().is_isolated() {
        let dir = crate::build::project_info(console, root)?.target_dir;
        crate::build_purpose::environment::sweep_cargo_env(sweep, &dir, &[])?
    } else {
        Vec::new()
    };
    Ok(crate::build_purpose::environment::merged_env(
        &sweep.env,
        &brokkr_env,
    ))
}

/// The unification the graphs resolved under. The platform is read from
/// each graph's root units, never the sweep's `target` key alone, since the
/// environment or cargo config can select a target too.
fn shape(sweep: &PlannedSweep) -> String {
    format!(
        "{} unification",
        sweep
            .effective_unification()
            .describe()
            .unwrap_or("ambient")
    )
}
