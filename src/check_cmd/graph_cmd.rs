//! `check --graph`: what every configured sweep builds, as text to compare.
//!
//! For each sweep and operation it names the roots, then every unit below them
//! with its features and dependencies, then the programs the operation starts.
//! Paths, hashes and cargo's unit numbers are left out. They differ between two
//! checkouts, and a unit's hash changes with every manifest edit above it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use brokkr_build_plan::{Mode, Plan, TargetKind, Unit};

use super::Phase;
use super::sweep_plans::Planner;
use crate::build_purpose::features::FeatureOracle;
use crate::config::{CheckEntry, LintSweep};
use crate::error::DevError;
use crate::output::ConsoleSession;

/// An operation's name and the start of its cargo command line.
type Operation = (&'static str, &'static [&'static str]);

const LINT: [Operation; 2] = [
    ("clippy", &["clippy", "--all-targets"]),
    ("rustdoc", &["doc", "--no-deps"]),
];
const TEST: Operation = ("test", &["test", "--no-run", "--tests"]);
const DOCTEST: Operation = ("doctest", &["test", "--doc"]);

pub(crate) fn cmd_check_graph(
    console: &ConsoleSession,
    project_root: &Path,
    checks: &[CheckEntry],
    lint_sweeps: &[LintSweep],
) -> Result<(), DevError> {
    let planner = Planner {
        project_root,
        checks,
        lint_sweeps,
        commands: false,
        phase: Phase::DependencyRules,
    };
    let oracle = FeatureOracle::at(project_root);
    let sweeps = checks
        .iter()
        .map(|entry| {
            let tests = if entry.doc_only { DOCTEST } else { TEST };
            (entry.name.as_str(), Some(tests))
        })
        .chain(lint_sweeps.iter().map(|entry| (entry.name.as_str(), None)));
    let mut text = String::new();
    for (sweep, tests) in sweeps {
        for (operation, leading) in LINT.into_iter().chain(tests) {
            let planned = planner.plan(console, sweep, leading, "graph", &oracle)?;
            for plan in &planned.plans {
                for line in describe(plan) {
                    text.push_str(&format!("{sweep} {operation} {line}\n"));
                }
            }
        }
    }
    if text.is_empty() {
        return Err(DevError::Refused(
            "this project has no [[check]] or [[lint_sweep]] to describe".into(),
        ));
    }
    console.write_stdout(&text).map_err(DevError::from)
}

fn describe(plan: &Plan) -> Vec<String> {
    let names: BTreeMap<u64, String> = plan.units.iter().map(|u| (u.index, name(u))).collect();
    let name_of = |index: &u64| names.get(index).map_or("?", String::as_str);
    let roots: BTreeSet<&str> = plan.roots.iter().map(name_of).collect();
    let mut lines: Vec<String> = roots.iter().map(|root| format!("root {root}")).collect();
    let mut units: BTreeSet<String> = BTreeSet::new();
    for unit in &plan.units {
        let deps: BTreeSet<&str> = unit.deps.iter().map(|dep| name_of(&dep.unit)).collect();
        units.insert(format!(
            "unit {} needs [{}]",
            name_of(&unit.index),
            join(deps)
        ));
    }
    lines.extend(units);
    let programs: BTreeSet<&str> = plan
        .units
        .iter()
        .filter(|unit| {
            plan.roots.contains(&unit.index) && matches!(unit.mode, Mode::Test | Mode::Doctest)
        })
        .map(|unit| name_of(&unit.index))
        .collect();
    lines.extend(
        programs
            .into_iter()
            .map(|program| format!("runs {program}")),
    );
    lines
}

/// What a unit is: enough to tell two variants of a package apart.
fn name(unit: &Unit) -> String {
    let kind = match unit.kind {
        TargetKind::Lib => "lib",
        TargetKind::Bin => "bin",
        TargetKind::Example => "example",
        TargetKind::Test => "test",
        TargetKind::Bench => "bench",
        TargetKind::BuildScript => "build-script",
    };
    let mode = match unit.mode {
        Mode::Build => "build",
        Mode::Test => "test",
        Mode::Check => "check",
        Mode::CheckTest => "check-test",
        Mode::Doc => "doc",
        Mode::Doctest => "doctest",
        Mode::DocScrape => "doc-scrape",
        Mode::RunBuildScript => "run",
    };
    let version = unit
        .package_id
        .rsplit_once(['#', '@'])
        .map_or("", |(_, version)| version);
    format!(
        "{}@{version} {kind}:{} {mode} {} {}{{{}}}",
        unit.package,
        unit.target,
        unit.profile,
        unit.platform,
        join(unit.features.iter().map(String::as_str).collect())
    )
}

fn join(names: BTreeSet<&str>) -> String {
    names.into_iter().collect::<Vec<_>>().join(", ")
}
