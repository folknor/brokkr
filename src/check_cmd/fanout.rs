//! Compiler outputs in a full check, for test costs and change fanout.
//! Walk each selected plan separately. Only then union physical outputs.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;

use brokkr_build_plan::{Dep, DepKind, Mode, TargetKind, Unit};

use super::PlanInputs;
use super::graph_cmd::{self, Build, kind, mode};
use crate::cargo::metadata::{self, CargoPackage, DependencyKind};
use crate::cli::{FanoutCmd, ProfilingAction, ProfilingCmd};
use crate::config::DevConfig;
use crate::error::DevError;
use crate::output::ConsoleSession;

mod costs;
mod evidence;
mod render;
#[cfg(test)]
mod tests;

pub(crate) struct Snapshot {
    shorter: String,
    workspace: std::sync::Arc<metadata::CargoMetadata>,
    builds: Vec<Build>,
    profile: Option<String>,
    hints: evidence::Cache,
}

pub(crate) fn profiling(
    console: &ConsoleSession,
    root: &Path,
    inputs: &PlanInputs<'_>,
    cfg: &DevConfig,
    query: &ProfilingCmd,
) -> Result<Snapshot, DevError> {
    let profile = super::effective_profile_name(inputs.test_cfg, inputs.profile_name)?;
    let workspace = metadata::load(
        console,
        inputs.project_root,
        metadata::Query::workspace(),
        &[],
        None,
    )?;
    let evidence = if let Some(ProfilingAction::Fanout(fanout)) = &query.action {
        if fanout.package.is_some() {
            sources(&members(&workspace), fanout.package.as_deref())?;
        }
        fanout.package.is_some() || fanout.details
    } else {
        false
    };
    let (builds, sweeps) = graph_cmd::builds(console, inputs, cfg, evidence)?;
    let shorter = if query.action.is_none() {
        super::runtime_budget::shorter(
            root,
            profile.as_deref(),
            &sweeps,
            inputs.script_checks,
            query.details,
        )
    } else {
        String::new()
    };
    let hints = if evidence {
        evidence::snapshot(&builds)
    } else {
        evidence::Cache::new()
    };
    Ok(Snapshot {
        shorter,
        workspace,
        builds,
        profile,
        hints,
    })
}

fn members(workspace: &metadata::CargoMetadata) -> Members<'_> {
    workspace
        .packages
        .iter()
        .filter(|p| workspace.is_member(&p.id))
        .map(|p| (p.id.to_string(), p))
        .collect()
}

impl Snapshot {
    pub(crate) fn print(
        &self,
        console: &ConsoleSession,
        query: &ProfilingCmd,
    ) -> Result<(), DevError> {
        let members = members(&self.workspace);
        let builds = &self.builds;
        let graphs: Vec<_> = builds.iter().map(Graph::new).collect::<Result<_, _>>()?;
        let Some(ProfilingAction::Fanout(query)) = &query.action else {
            let text = costs::report(&graphs, &members, self.profile.as_deref(), query.details)?;
            console.write_stdout(&self.shorter)?;
            return console.write_stdout(&text).map_err(DevError::from);
        };
        let sources = sources(&members, query.package.as_deref())?;
        let mut reports = Vec::new();
        for (id, package) in sources {
            let target = query.target.as_deref();
            let library = package.targets.iter().any(|t| {
                t.kind.iter().any(|k| {
                    matches!(
                        k.as_str(),
                        "lib" | "rlib" | "cdylib" | "dylib" | "staticlib" | "proc-macro"
                    )
                })
            });
            let seed = target.unwrap_or(if library { "library" } else { "programs" });
            let mut report = Report {
                source: &package.name,
                seed,
                script: package
                    .targets
                    .iter()
                    .any(|t| t.kind.iter().any(|k| k == "custom-build")),
                commits: frequency(console, package)?,
                ..Report::default()
            };
            for graph in &graphs {
                graph.trace(&mut report, &members, |u| {
                    u.package_id == *id
                        && target.map_or_else(
                            || {
                                u.kind
                                    == if library {
                                        TargetKind::Lib
                                    } else {
                                        TargetKind::Bin
                                    }
                            },
                            |name| name == target_name(u),
                        )
                })?;
            }
            if target.is_some() && report.outputs.is_empty() {
                return Err(DevError::Refused(format!(
                    "no such compiled target in this check: {seed}"
                )));
            }
            for (dir, hit) in &mut report.outputs {
                hit.extra.unused = self.hints.get(*dir).and_then(Option::as_ref);
            }
            reports.push(report);
        }
        let text = render::reports(
            &reports,
            self.profile.as_deref().unwrap_or("unprofiled"),
            query,
        );
        console.write_stdout(&text).map_err(DevError::from)
    }
}

type Members<'a> = BTreeMap<String, &'a CargoPackage>;

fn sources<'a>(
    members: &'a Members<'_>,
    name: Option<&str>,
) -> Result<Vec<(&'a String, &'a CargoPackage)>, DevError> {
    let all = members.iter().map(|(id, &p)| (id, p));
    let Some(name) = name else {
        return Ok(all.collect());
    };
    let suffix = format!("-{name}");
    let exact = all.clone().any(|(_, p)| p.name == name);
    let found: Vec<_> = all
        .filter(|(_, p)| p.name == name || (!exact && p.name.ends_with(&suffix)))
        .collect();
    match found.len() {
        1 => Ok(found),
        0 => Err(DevError::Refused(format!(
            "unknown workspace package '{name}'"
        ))),
        _ => Err(DevError::Refused(format!(
            "ambiguous workspace package '{name}'"
        ))),
    }
}

fn frequency(console: &ConsoleSession, package: &CargoPackage) -> Result<Option<u64>, DevError> {
    let Some(dir) = Path::new(&package.manifest_path).parent() else {
        return Ok(None);
    };
    if !dir.join("src").is_dir() {
        return Ok(None);
    }
    let git = |args: &[&str]| match crate::git::run(console, dir, "read source history", args) {
        Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
        Err(DevError::Interrupted) => Err(DevError::Interrupted),
        Err(_) => Ok(None),
    };
    if git(&["rev-parse", "--is-shallow-repository"])?.as_deref() != Some("false\n") {
        return Ok(None);
    }
    Ok(git(&[
        "rev-list",
        "--count",
        "--since-as-filter=90 days ago",
        "--until=now",
        "--no-merges",
        "HEAD",
        "--",
        "src/",
    ])?
    .and_then(|n| n.trim().parse().ok()))
}

fn target_name(unit: &Unit) -> String {
    format!("{}:{}", kind(unit.kind), unit.target)
}

#[derive(Default)]
struct Report<'a> {
    source: &'a str,
    seed: &'a str,
    commits: Option<u64>,
    script: bool,
    outputs: Outputs<'a, Branches<'a>>,
    scripts: BTreeSet<&'a Path>,
    docs: usize,
    doctests: usize,
}

type Outputs<'a, T = ()> = BTreeMap<&'a Path, Output<'a, T>>;
type Exposure<'a> = Output<'a, Branches<'a>>;

struct Output<'a, T> {
    unit: &'a Unit,
    requests: BTreeSet<(&'a str, &'a str)>,
    extra: T,
}

#[derive(Default)]
struct Branches<'a> {
    unused: Option<&'a BTreeSet<String>>,
    routes: BTreeSet<Route<'a>>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Route<'a> {
    id: &'a str,
    name: &'a str,
    label: String,
    dev_only: bool,
    dev: bool,
    declared: bool,
    witness: String,
}

struct Graph<'a> {
    build: &'a Build,
    units: HashMap<u64, &'a Unit>,
    parents: HashMap<u64, Vec<u64>>,
}

impl<'a> Graph<'a> {
    fn new(build: &'a Build) -> Result<Self, DevError> {
        let units: HashMap<_, _> = build.plan.units.iter().map(|u| (u.index, u)).collect();
        let mut parents = HashMap::<_, Vec<_>>::new();
        for unit in &build.plan.units {
            for edge in &unit.deps {
                let child = units
                    .get(&edge.unit)
                    .ok_or_else(|| DevError::ContractViolation("missing plan dependency".into()))?;
                if child.kind == TargetKind::Bin {
                    // Cargo schedules this binary for the test to run but
                    // excludes it from the test's fingerprint.
                    if unit.package_id == child.package_id
                        && edge.kinds.is_empty()
                        && matches!(unit.kind, TargetKind::Test | TargetKind::Bench)
                    {
                        continue;
                    }
                    return Err(DevError::Refused(format!(
                        "unsupported binary dependency on {}",
                        child.target
                    )));
                }
                parents.entry(edge.unit).or_default().push(unit.index);
            }
        }
        Ok(Self {
            build,
            units,
            parents,
        })
    }

    fn trace(
        &self,
        report: &mut Report<'a>,
        members: &Members<'_>,
        seed: impl Fn(&Unit) -> bool,
    ) -> Result<(), DevError> {
        // One shortest witness per node suffices. Inspect *every* direct
        // branch afterwards, including those that lost the race to a node.
        let mut next = HashMap::new();
        let mut queue = VecDeque::new();
        for u in self.build.plan.units.iter().filter(|u| seed(u)) {
            next.insert(u.index, None);
            queue.push_back(u.index);
        }
        while let Some(index) = queue.pop_front() {
            for &parent in self.parents.get(&index).into_iter().flatten() {
                if let std::collections::hash_map::Entry::Vacant(entry) = next.entry(parent) {
                    entry.insert(Some(index));
                    queue.push_back(parent);
                }
            }
        }
        for (&index, step) in &next {
            let unit = self.units[&index];
            match unit.mode {
                Mode::Doc | Mode::DocScrape => report.docs += 1,
                Mode::Doctest => report.doctests += 1,
                Mode::RunBuildScript => {
                    report.scripts.insert(&unit.dir);
                }
                Mode::Build | Mode::Test | Mode::Check | Mode::CheckTest => {
                    let exposure = record(&mut report.outputs, unit, self.build)?;
                    if step.is_some() {
                        for edge in &unit.deps {
                            let dep = self.units[&edge.unit];
                            if next.contains_key(&edge.unit) && dep.kind != TargetKind::Bin {
                                let route = self.route(unit, edge, members, &next);
                                exposure.extra.routes.insert(route);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// One shortest witness per ordinary library unit in this resolution.
    /// Fanout stops at the first. Costs need every variant.
    fn normal_paths(
        &self,
        dep: &Unit,
        consumer: &str,
    ) -> impl Iterator<Item = (&'a Unit, Vec<&'a str>)> {
        let mut previous = HashMap::from([(dep.index, None)]);
        let mut pending = VecDeque::from([dep.index]);
        std::iter::from_fn(move || {
            while let Some(index) = pending.pop_front() {
                let unit = self.units[&index];
                for edge in &unit.deps {
                    if edge.kinds.contains(&DepKind::Normal)
                        && let std::collections::hash_map::Entry::Vacant(entry) =
                            previous.entry(edge.unit)
                    {
                        entry.insert(Some(index));
                        pending.push_back(edge.unit);
                    }
                }
                if unit.package_id == consumer
                    && unit.kind == TargetKind::Lib
                    && matches!(unit.mode, Mode::Build | Mode::Check)
                {
                    let mut path = Vec::new();
                    let mut cursor = Some(index);
                    while let Some(i) = cursor {
                        path.push(self.units[&i].package.as_str());
                        cursor = previous[&i];
                    }
                    path.reverse();
                    return Some((unit, path));
                }
            }
            None
        })
    }

    fn route(
        &self,
        unit: &Unit,
        edge: &'a Dep,
        members: &Members<'_>,
        next: &HashMap<u64, Option<u64>>,
    ) -> Route<'a> {
        let dep = self.units[&edge.unit];
        let mut witness = dep.package.clone();
        let mut node = dep;
        while let Some(i) = next[&node.index] {
            let child = self.units[&i];
            if node.package_id != child.package_id {
                witness.push_str(&format!(" -> {}", child.package));
            }
            node = child;
        }
        let mut label = edge
            .kinds
            .iter()
            .map(|k| match k {
                DepKind::Normal => "normal",
                DepKind::Dev => "dev",
                DepKind::Build => "build",
            })
            .collect::<Vec<_>>()
            .join("+");
        if label.is_empty() {
            label = format!("own {}", kind(dep.kind));
        } else {
            if dep.package_id == unit.package_id {
                label.push_str(" self");
            }
            label.push_str(&format!(" {}", edge.name));
            if edge.kinds.contains(&DepKind::Dev)
                && dep.package_id != unit.package_id
                && self.normal_paths(dep, &unit.package_id).next().is_some()
            {
                label.push_str(" (normal path back)");
            }
            if edge.kinds.contains(&DepKind::Dev)
                && let Some(package) = members.get(&unit.package_id)
            {
                let features: BTreeSet<_> = package
                    .dependencies
                    .iter()
                    .filter(|d| {
                        d.kind == DependencyKind::Dev
                            && d.name == dep.package
                            && d.rename
                                .as_ref()
                                .is_none_or(|alias| alias.replace('-', "_") == edge.name)
                    })
                    .flat_map(|d| &d.features)
                    .filter(|f| dep.features.contains(f))
                    .map(String::as_str)
                    .collect();
                if !features.is_empty() {
                    label.push_str(&format!(
                        " requests {}",
                        features.into_iter().collect::<Vec<_>>().join(",")
                    ));
                }
            }
        }
        Route {
            id: &dep.package_id,
            name: &edge.name,
            label,
            dev_only: edge.kinds == [DepKind::Dev],
            dev: edge.kinds.contains(&DepKind::Dev),
            declared: !edge.kinds.is_empty(),
            witness,
        }
    }
}

fn record<'a, 'b, T: Default>(
    outputs: &'b mut Outputs<'a, T>,
    unit: &'a Unit,
    build: &'a Build,
) -> Result<&'b mut Output<'a, T>, DevError> {
    let exposure = outputs.entry(&unit.dir).or_insert_with(|| Output {
        unit,
        extra: T::default(),
        requests: BTreeSet::new(),
    });
    let prev = exposure.unit;
    if unit.shared_dir
        || prev.package_id != unit.package_id
        || prev.kind != unit.kind
        || prev.target != unit.target
        || prev.mode != unit.mode
        || prev.hash != unit.hash
        || !prev
            .outputs
            .iter()
            .map(|o| &o.path)
            .eq(unit.outputs.iter().map(|o| &o.path))
    {
        return Err(DevError::ContractViolation(format!(
            "ambiguous compiler output for {}",
            target_name(unit)
        )));
    }
    exposure.requests.insert((&build.sweep, &build.operation));
    Ok(exposure)
}
