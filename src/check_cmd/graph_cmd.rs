//! `check --graph`: what a check builds and runs, as text to compare.
//!
//! It plans the check of every profile as a run would, or the one check of a
//! config without profiles, and asks cargo's front end about each build the
//! phases would then ask for, with the same arguments. So a key that changes
//! what is linted, tested, documented or left out changes this output. For each
//! sweep and operation it names the roots, every unit below them with its
//! features and dependencies, and what a test operation then starts.
//!
//! Paths, hashes and cargo's unit numbers are left out. They differ between two
//! checkouts, and a unit's hash changes with every manifest edit above it.
//! Units that are the same but for those are counted.
//!
//! Two builds are not here. A complete claim also builds each shape's tests to
//! list them, which runs nothing its lanes don't. And a `[[fixture_lint]]` is
//! about a workspace of its own.

#[cfg(not(test))]
use std::collections::HashMap;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

use brokkr_build_plan::{DepKind, Mode, Plan, TargetKind, Unit};

use super::check_plan::{CheckPlan, Narrator, PlanInputs, plan_check};
use super::conventions::LazyTree;
use super::lanes::{LaneIdx, LaneKind};
use super::prepare::{LaneEnv, direct_selections, serial_selections, sweep_doc_facts};
use super::selection::{
    Attempt, CargoTargetSelector, ForwardedArgs, LaneEntry, PhaseSelection, Resolution,
    ResolutionRun, lane_kind, lane_runs_doctests,
};
use super::{Phase, diagnostics, doctests, member_check, nextest_lane, support};
use crate::build_purpose::environment::{merged_env, sweep_cargo_env};
use crate::config::{LintsConfig, RustdocConfig};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::{Filter, LaneFilters, PlannedSweep};

/// What the plan of a run without profiles is called.
const NO_PROFILE: &str = "check";

pub(crate) fn cmd_check_graph(
    console: &ConsoleSession,
    inputs: &PlanInputs<'_>,
    rustdoc: Option<&RustdocConfig>,
    lints: &LintsConfig,
) -> Result<String, DevError> {
    let graph = walk(console, inputs, rustdoc, lints, None, false)?;
    Ok(graph.render())
}

pub(super) struct Build {
    pub sweep: String,
    pub operation: String,
    pub named_tests: Vec<String>,
    pub plan: Rc<Plan>,
}

/// The selected profile. Partial profiles have no full-check ID.
#[derive(Default)]
pub(super) struct Work {
    pub sweeps: Vec<PlannedSweep>,
    pub scripts: Vec<crate::config::ScriptCheck>,
    pub id: Option<String>,
    pub programs: BTreeSet<(String, Resolution, super::BinaryUnit)>,
}

pub(super) fn builds(
    console: &ConsoleSession,
    inputs: &PlanInputs<'_>,
    cfg: &crate::config::DevConfig,
    evidence: bool,
) -> Result<(Vec<Build>, Work), DevError> {
    let mut result = Vec::new();
    let defaults = LintsConfig::default();
    let graph = walk(
        console,
        inputs,
        cfg.rustdoc.as_ref(),
        cfg.lints.as_ref().unwrap_or(&defaults),
        Some(&mut result),
        evidence,
    )?;
    let work = graph.work;
    Ok((result, work))
}

fn walk<'a, 'b>(
    console: &'a ConsoleSession,
    inputs: &PlanInputs<'a>,
    rustdoc: Option<&RustdocConfig>,
    lints: &LintsConfig,
    builds: Option<&'b mut Vec<Build>>,
    evidence: bool,
) -> Result<Graph<'a, 'b>, DevError> {
    #[cfg(test)]
    let _ = evidence;
    let mut graph = Graph {
        console,
        root: inputs.project_root,
        blocks: Vec::new(),
        work: Work::default(),
        #[cfg(not(test))]
        inspection: crate::front::Inspection::new(console, evidence)?,
        builds,
        #[cfg(not(test))]
        plans: HashMap::new(),
        #[cfg(test)]
        requests: Vec::new(),
    };
    let tree = LazyTree::new(inputs.project_root);
    let selected = if graph.builds.is_some() {
        vec![super::effective_profile_name(
            inputs.test_cfg,
            inputs.profile_name,
        )?]
    } else {
        profiles(inputs)?
    };
    for profile in selected {
        let of_profile = PlanInputs {
            profile_name: profile.as_deref(),
            force_rust: true,
            ..*inputs
        };
        let plan = plan_check(console, &of_profile, &tree, &Narrator::collecting())?;
        let profile = profile.as_deref().unwrap_or(NO_PROFILE);
        graph.lint(&plan, profile, rustdoc, lints)?;
        graph.test(&plan, profile)?;
        for (member, args) in
            member_check::builds(console, inputs.project_root, &plan.selections.members)?
        {
            let mut owner = crate::front::member_owner();
            owner.part = Some(member.clone());
            let plan = graph.plan(&args, Vec::new(), Phase::MemberCheck, owner)?;
            let operation = format!("check -p {member}");
            graph.visit(profile, "[member_check]", &operation, &args, &plan, |_| {});
        }
        if graph.builds.is_some() {
            graph.work.id = (!plan.run.partial()).then(|| plan.work_id());
            graph.work.sweeps = plan.tests.sweeps;
            graph.work.scripts = plan.owed_scripts;
        }
    }
    Ok(graph)
}

/// The profiles a check can run under. `None` is a run without one, which a
/// default profile rules out.
fn profiles(inputs: &PlanInputs<'_>) -> Result<Vec<Option<String>>, DevError> {
    let Some(test) = inputs.test_cfg else {
        return Ok(vec![None]);
    };
    let resolved = crate::profile::resolve_profiles_for_validation(test, inputs.check_entries)?;
    let runnable = resolved
        .into_iter()
        .filter(|(_, sweeps)| !sweeps.is_empty())
        .map(|(name, _)| Some(name));
    let without = test.default_profile.is_none().then_some(None);
    Ok(without.into_iter().chain(runnable).collect())
}

type Env = Vec<(String, String)>;

/// One operation of one sweep, and the profiles that do just this.
struct Block {
    sweep: String,
    operation: String,
    lines: Vec<String>,
    profiles: Vec<String>,
}

struct Graph<'a, 'b> {
    builds: Option<&'b mut Vec<Build>>,
    console: &'a ConsoleSession,
    root: &'a Path,
    blocks: Vec<Block>,
    work: Work,
    #[cfg(not(test))]
    inspection: crate::front::Inspection<'a>,
    /// Profiles share most builds, and each is planned once.
    #[cfg(not(test))]
    plans: HashMap<(Vec<String>, Env), Rc<Plan>>,
    #[cfg(test)]
    requests: Vec<(crate::front::Owner, Vec<String>)>,
}

impl Graph<'_, '_> {
    fn visit(
        &mut self,
        profile: &str,
        sweep: &str,
        operation: &str,
        args: &[String],
        plan: &Rc<Plan>,
        extra: impl FnOnce(&mut Vec<String>),
    ) {
        if let Some(builds) = &mut self.builds {
            builds.push(Build {
                sweep: sweep.to_owned(),
                operation: operation.to_owned(),
                named_tests: ForwardedArgs::parse(args)
                    .target_selectors()
                    .filter_map(|selector| match selector {
                        CargoTargetSelector::Named { kind: "test", name } => Some(name.clone()),
                        _ => None,
                    })
                    .collect(),
                plan: Rc::clone(plan),
            });
        } else {
            let mut lines = describe(plan);
            extra(&mut lines);
            self.add(profile, sweep, operation, lines);
        }
    }

    fn plan(
        &mut self,
        args: &[String],
        env: Env,
        phase: Phase,
        owner: crate::front::Owner,
    ) -> Result<Rc<Plan>, DevError> {
        // Capture before deduplication. Two sweeps can ask for the same
        // arguments and need separate entries in the census.
        #[cfg(test)]
        {
            let _ = (env, phase);
            self.requests.push((owner, args.to_vec()));
            Ok(Rc::new(tests::plan()))
        }
        #[cfg(not(test))]
        {
            let key = (args.to_vec(), env);
            if let Some(plan) = self.plans.get(&key) {
                return Ok(Rc::clone(plan));
            }
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            let env: Vec<_> = key
                .1
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let mut call = crate::front::Call::new(&args, self.root, &env, owner);
            call.phase = Some(phase);
            let plan = Rc::new(self.inspection.plan(&call)?);
            self.plans.insert(key, Rc::clone(&plan));
            Ok(plan)
        }
    }

    fn add(&mut self, profile: &str, sweep: &str, operation: &str, lines: Vec<String>) {
        let same = |block: &&mut Block| {
            block.sweep == sweep && block.operation == operation && block.lines == lines
        };
        if let Some(block) = self.blocks.iter_mut().find(same) {
            if !block.profiles.iter().any(|known| known == profile) {
                block.profiles.push(profile.to_owned());
            }
            return;
        }
        self.blocks.push(Block {
            sweep: sweep.to_owned(),
            operation: operation.to_owned(),
            lines,
            profiles: vec![profile.to_owned()],
        });
    }

    fn env(&self, sweep: &PlannedSweep) -> Result<Env, DevError> {
        let own = sweep_cargo_env(self.console, self.root, sweep)?;
        Ok(merged_env(&sweep.env, &own))
    }

    fn lint(
        &mut self,
        plan: &CheckPlan<'_>,
        profile: &str,
        rustdoc: Option<&RustdocConfig>,
        lints: &LintsConfig,
    ) -> Result<(), DevError> {
        let lanes = plan.linted.all();
        let clippy =
            |sweep: &PlannedSweep, run: &ResolutionRun| diagnostics::clippy_args(sweep, run, lints);
        self.diagnostic(lanes, &plan.selections.clippy, profile, &clippy)?;
        if let Some(cfg) = rustdoc {
            let doc =
                |sweep: &PlannedSweep, run: &ResolutionRun| diagnostics::doc_args(sweep, run, cfg);
            self.diagnostic(lanes, &plan.selections.rustdoc, profile, &doc)?;
        }
        Ok(())
    }

    fn diagnostic(
        &mut self,
        lanes: &[PlannedSweep],
        selection: &PhaseSelection,
        profile: &str,
        args: &dyn Fn(&PlannedSweep, &ResolutionRun) -> Vec<String>,
    ) -> Result<(), DevError> {
        let operation = selection.phase().name();
        for (_, sweep, entry) in selection.entries().iter_with(lanes) {
            match entry {
                LaneEntry::Attempt(attempt) => {
                    for run in attempt.runs() {
                        let env = self.env(sweep)?;
                        let args = args(sweep, run);
                        let plan = self.plan(
                            &args,
                            env,
                            Phase::Clippy,
                            sweep.owner("check", run.resolution.as_deref()),
                        )?;
                        let operation = of_resolution(operation, run.resolution.as_deref());
                        self.visit(profile, entry_of(sweep), &operation, &args, &plan, |_| {});
                    }
                }
                LaneEntry::Deduped(folded) => {
                    let onto = lanes.get(folded.onto().get()).map_or("?", entry_of);
                    let line = format!("the same as in {onto}");
                    if onto != entry_of(sweep) {
                        self.add(profile, entry_of(sweep), operation, vec![line]);
                    }
                }
                LaneEntry::Disabled(_) | LaneEntry::Excluded(_) | LaneEntry::NotApplicable(_) => {}
            }
        }
        Ok(())
    }

    fn test(&mut self, plan: &CheckPlan<'_>, profile: &str) -> Result<(), DevError> {
        for (index, sweep) in plan.tests.sweeps.iter().enumerate() {
            let Some(attempt) = plan.tests.selection.attempt(LaneIdx::new(index)) else {
                continue;
            };
            let env = LaneEnv {
                env: self.env(sweep)?,
                ..LaneEnv::default()
            };
            for request in attempt.support() {
                let args = support::pre_build_args(sweep, request, &[]);
                let plan = self.plan(
                    &args,
                    env.env.clone(),
                    Phase::Prepare,
                    sweep.owner("check", sweep.part_of(request.package())),
                )?;
                let operation = format!("build {}", request.package());
                self.visit(profile, entry_of(sweep), &operation, &args, &plan, |_| {});
            }
            self.lane(sweep, attempt, &env, plan.tests.doctests, profile)?;
            if lane_runs_doctests(sweep, plan.tests.doctests) {
                self.doctests(sweep, attempt, &env, profile)?;
            }
        }
        Ok(())
    }

    /// The test programs of one lane.
    fn lane(
        &mut self,
        sweep: &PlannedSweep,
        attempt: &Attempt,
        env: &LaneEnv,
        doctests: bool,
        profile: &str,
    ) -> Result<(), DevError> {
        let none = ForwardedArgs::parse(&[]);
        let (console, root) = (self.console, self.root);
        let selections = match lane_kind(sweep) {
            LaneKind::DocOnly => return Ok(()),
            LaneKind::Nextest => {
                vec![Some(nextest_lane::selection(sweep, attempt, &none, env)?)]
            }
            LaneKind::Serial => {
                serial_selections(console, root, sweep, attempt, &none, env, doctests)?
            }
            LaneKind::Parallel | LaneKind::Isolated => {
                direct_selections(console, root, sweep, attempt, &none, env)?
            }
        };
        for (run, selection) in attempt.runs().iter().zip(selections) {
            let Some(selection) = selection else {
                continue;
            };
            let mut args = vec!["test".to_owned(), "--no-run".to_owned()];
            args.extend(selection);
            let plan = self.plan(
                &args,
                env.env.clone(),
                Phase::Prepare,
                sweep.owner("check", run.resolution.as_deref()),
            )?;
            if self.builds.is_some() {
                for u in test_programs(&plan, sweep.lane_filters()) {
                    let unit = super::BinaryUnit {
                        package_id: u.package_id.clone(),
                        package: u.package.clone(),
                        kind: kind(u.kind).into(),
                        target: u.target.clone(),
                    };
                    self.work.programs.insert((
                        sweep.label.clone(),
                        Resolution::from_option(run.resolution.as_deref()),
                        unit,
                    ));
                }
            }
            let operation = of_resolution("test", run.resolution.as_deref());
            self.visit(
                profile,
                entry_of(sweep),
                &operation,
                &args,
                &plan,
                |lines| {
                    lines.extend(programs(test_programs(&plan, sweep.lane_filters())));
                    lines.extend(policy(sweep));
                },
            );
        }
        Ok(())
    }

    fn doctests(
        &mut self,
        sweep: &PlannedSweep,
        attempt: &Attempt,
        env: &LaneEnv,
        profile: &str,
    ) -> Result<(), DevError> {
        // A derived carrier runs what owes doctests, and a configured lane
        // whatever `--doc` finds (`doctests::run_doctests`).
        let owed = if sweep.origin.is_derived_carrier() {
            Some(sweep_doc_facts(self.console, self.root, sweep)?)
        } else {
            None
        };
        for run in attempt.runs() {
            let resolution = Resolution::from_option(run.resolution.as_deref());
            if owed
                .as_ref()
                .is_some_and(|facts| !facts.obliged_resolutions(attempt).contains(&resolution))
            {
                continue;
            }
            let mut args = vec!["test".to_owned(), "--no-run".to_owned()];
            args.extend(doctests::selection(
                sweep,
                run,
                &ForwardedArgs::parse(&[]),
                &[],
            ));
            let plan = self.plan(
                &args,
                env.env.clone(),
                Phase::Test,
                sweep.owner("check", run.resolution.as_deref()),
            )?;
            let declined: BTreeSet<String> = owed
                .iter()
                .flat_map(|facts| facts.rustdoc_dispositions().into_values())
                .filter(|library| !library.doctested)
                .map(|library| library.package)
                .collect();
            let operation = of_resolution("doctest", run.resolution.as_deref());
            self.visit(
                profile,
                entry_of(sweep),
                &operation,
                &args,
                &plan,
                |lines| {
                    lines.extend(programs(roots(&plan).filter(|unit| {
                        unit.mode == Mode::Doctest && !declined.contains(&unit.package)
                    })));
                },
            );
        }
        Ok(())
    }

    fn render(&self) -> String {
        let mut text = String::new();
        for block in &self.blocks {
            let profiles = block.profiles.join(", ");
            for line in &block.lines {
                text.push_str(&format!(
                    "{} {} [{profiles}] {line}\n",
                    block.sweep, block.operation
                ));
            }
        }
        text
    }
}

/// The config entry a sweep is, whichever profile gave it another label.
fn entry_of(sweep: &PlannedSweep) -> &str {
    if sweep.entry_name.is_empty() {
        &sweep.label
    } else {
        &sweep.entry_name
    }
}

fn of_resolution(operation: &str, package: Option<&str>) -> String {
    match package {
        Some(package) => format!("{operation} -p {package}"),
        None => operation.to_owned(),
    }
}

/// How a lane's tests run beyond which programs hold them.
fn policy(sweep: &PlannedSweep) -> Vec<String> {
    let filters = sweep.lane_filters();
    let mut lines = vec![format!("lane {:?}", lane_kind(sweep))];
    let names: BTreeSet<String> = filters.filters.iter().map(Filter::label).collect();
    lines.extend(names.into_iter().map(|filter| format!("filter {filter}")));
    if filters.include_ignored {
        lines.push("filter include_ignored".to_owned());
    }
    lines
}

/// The test programs a lane starts: a package without the selected targets is
/// built and not run, and so is what `exclude_tests` names.
fn test_programs<'a>(plan: &'a Plan, filters: &'a LaneFilters) -> impl Iterator<Item = &'a Unit> {
    let selectors: Vec<_> = filters
        .targets
        .iter()
        .map(CargoTargetSelector::from)
        .collect();
    roots(plan).filter(move |unit| {
        let kind = kind(unit.kind);
        unit.mode == Mode::Test
            && !filters.excludes(kind, &unit.target)
            && (selectors.is_empty() || selectors.iter().any(|s| s.selects(kind, &unit.target)))
    })
}

fn roots(plan: &Plan) -> impl Iterator<Item = &Unit> {
    plan.units
        .iter()
        .filter(|unit| plan.roots.contains(&unit.index))
}

fn programs<'a>(units: impl Iterator<Item = &'a Unit>) -> Vec<String> {
    let names: BTreeSet<_> = units.map(|unit| format!("runs {}", name(unit))).collect();
    names.into_iter().collect()
}

fn describe(plan: &Plan) -> Vec<String> {
    let names: BTreeMap<u64, String> = plan.units.iter().map(|u| (u.index, name(u))).collect();
    let name_of = |index: &u64| names.get(index).map_or("?", String::as_str);
    let mut lines = counted(
        plan.roots
            .iter()
            .map(|root| format!("root {}", name_of(root))),
    );
    lines.extend(counted(plan.units.iter().map(|unit| {
        let deps: BTreeSet<String> = unit
            .deps
            .iter()
            .map(|dep| format!("{}{}", name_of(&dep.unit), edge(&dep.kinds)))
            .collect();
        let deps: Vec<String> = deps.into_iter().collect();
        format!("unit {} needs [{}]", name_of(&unit.index), deps.join(", "))
    })));
    lines
}

/// `lines` sorted, each once, with how often it came when that is more.
fn counted(lines: impl Iterator<Item = String>) -> Vec<String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for line in lines {
        *counts.entry(line).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(line, count)| {
            if count > 1 {
                format!("{line} x{count}")
            } else {
                line
            }
        })
        .collect()
}

/// The manifest tables an edge comes from, unless it is a normal one or one
/// cargo makes itself.
fn edge(kinds: &[DepKind]) -> String {
    if matches!(kinds, [] | [DepKind::Normal]) {
        return String::new();
    }
    let names: Vec<&str> = kinds
        .iter()
        .map(|kind| match kind {
            DepKind::Normal => "normal",
            DepKind::Dev => "dev",
            DepKind::Build => "build",
        })
        .collect();
    format!(" ({})", names.join(", "))
}

pub(super) fn kind(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Lib => "lib",
        TargetKind::Bin => "bin",
        TargetKind::Example => "example",
        TargetKind::Test => "test",
        TargetKind::Bench => "bench",
        TargetKind::BuildScript => "build-script",
    }
}

pub(super) fn mode(mode: Mode) -> &'static str {
    match mode {
        Mode::Build => "build",
        Mode::Test => "test",
        Mode::Check => "check",
        Mode::CheckTest => "check-test",
        Mode::Doc => "doc",
        Mode::Doctest => "doctest",
        Mode::DocScrape => "doc-scrape",
        Mode::RunBuildScript => "run",
    }
}

/// What a unit is: enough to tell two variants of a package apart.
fn name(unit: &Unit) -> String {
    let mode = mode(unit.mode);
    let version = unit
        .package_id
        .rsplit_once(['#', '@'])
        .map_or("", |(_, version)| version);
    let features: BTreeSet<&str> = unit.features.iter().map(String::as_str).collect();
    let features: Vec<&str> = features.into_iter().collect();
    format!(
        "{}@{version} {}:{} {mode} {} {}{{{}}}",
        unit.package,
        kind(unit.kind),
        unit.target,
        unit.profile,
        unit.platform,
        features.join(", ")
    )
}

#[cfg(test)]
pub(super) fn requests(
    console: &ConsoleSession,
    inputs: &PlanInputs<'_>,
    cfg: &crate::config::DevConfig,
) -> Result<Vec<(crate::front::Owner, Vec<String>)>, DevError> {
    Ok(walk(
        console,
        inputs,
        cfg.rustdoc.as_ref(),
        &LintsConfig::default(),
        None,
        false,
    )?
    .requests)
}

#[cfg(test)]
mod tests {
    use brokkr_build_plan::Dep;

    use super::*;
    use crate::profile::{TargetName, TargetSelector};

    fn unit(index: u64, target: &str, kind: TargetKind, mode: Mode, deps: Vec<Dep>) -> Unit {
        Unit {
            index,
            package_id: "path+file:///w/a#0.1.0".to_owned(),
            package: "a".to_owned(),
            target: target.to_owned(),
            kind,
            mode,
            platform: "host".to_owned(),
            std: false,
            profile: "test".to_owned(),
            features: Vec::new(),
            hash: String::new(),
            dir: "/t".into(),
            shared_dir: false,
            doc_variant: None,
            incremental: None,
            outputs: Vec::new(),
            deps,
        }
    }

    pub(super) fn plan() -> Plan {
        let dep = |unit, kinds: &[DepKind]| Dep {
            unit,
            name: String::new(),
            kinds: kinds.to_vec(),
        };
        let lib = |index, deps| unit(index, "a", TargetKind::Lib, Mode::Build, deps);
        Plan {
            cargo: String::new(),
            rustc: String::new(),
            domain_roots: 2,
            domain_units: 4,
            widened: false,
            unmatched: Vec::new(),
            roots: vec![0, 1],
            units: vec![
                unit(0, "a", TargetKind::Lib, Mode::Test, Vec::new()),
                unit(
                    1,
                    "cli",
                    TargetKind::Test,
                    Mode::Test,
                    vec![dep(2, &[]), dep(3, &[DepKind::Dev])],
                ),
                lib(2, Vec::new()),
                lib(3, Vec::new()),
            ],
        }
    }

    #[test]
    fn units_are_counted_and_edges_say_their_table() {
        let lines = describe(&plan());
        assert!(
            lines.contains(&"unit a@0.1.0 lib:a build test host{} needs [] x2".to_owned()),
            "{lines:?}"
        );
        let edge = "needs [a@0.1.0 lib:a build test host{}, a@0.1.0 lib:a build test host{} (dev)]";
        assert!(lines.iter().any(|line| line.ends_with(edge)), "{lines:?}");
    }

    #[test]
    fn only_the_programs_a_lane_starts_are_run() {
        let of = |filters: LaneFilters| programs(test_programs(&plan(), &filters));
        let (lib, cli) = (
            "runs a@0.1.0 lib:a test test host{}",
            "runs a@0.1.0 test:cli test test host{}",
        );
        assert_eq!(of(LaneFilters::default()), [lib, cli]);
        assert_eq!(
            of(LaneFilters {
                targets: vec![TargetSelector::Lib],
                ..LaneFilters::default()
            }),
            [lib]
        );
        assert_eq!(
            of(LaneFilters {
                exclude: vec![TargetName::new("cl*")],
                ..LaneFilters::default()
            }),
            [lib]
        );
    }
}
