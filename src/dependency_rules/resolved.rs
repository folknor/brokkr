//! Resolved dependency rules: a `[[dependency_rule]]` with `sweep` judges the
//! packages that sweep's own cargo would compile, transitively, rather than
//! the manifest's declared direct edges.
//!
//! THE ORACLE IS THE BUILD PLAN, NOT `cargo tree` AND NOT METADATA.
//! `cargo metadata` resolves every workspace member together and has no `-p`,
//! so a sibling that enables a feature leaks into every member's resolve.
//! `cargo tree -p` resolves the selection, but its printed nodes carry no
//! compile kind: two builds of one crate, one for the host and one for the
//! target, with equal features print identically and can even share a node
//! inside cargo, so a graph rebuilt from its output invents or loses paths.
//! Modelling feature activation over metadata would put cargo's resolver
//! inside brokkr, where a wrong model fails green. A plan (`crate::front`) has
//! the units the sweep's own build would compile, under its own env, rustflags
//! and resolution, and every unit has its own index, so the identity problem
//! cannot arise.
//!
//! WHICH TARGETS. Without dev in `kinds` the graph is cargo's default target
//! selection, the library and binaries; with dev it is `--all-targets`, so dev
//! units enter the feature resolve exactly when the rule asks about dev edges.
//! Resolving with dev units and then dropping dev edges would answer a
//! production question with a graph whose features dev-dependencies donated.
//!
//! WHAT AN EDGE IS. Units link in ways that are not dependency declarations,
//! so [`classify`] projects each unit edge onto a package edge first: a
//! package's link to its own build-script run and the run's link to the
//! script's compile are internal; a build-script compile's link to another
//! library, and a run's link to another package's artifact, are build edges;
//! a run's link to another package's run is cargo handing `links` metadata
//! between build scripts and no dependency at all; an edge into a standard
//! library unit (`-Zbuild-std`) is the toolchain's, not the project's; every
//! other library edge is normal, proc macros included. The projection applies
//! at every depth, so a normal dependency of a build dependency is normal
//! again, and a rule follows only the kinds it names.
//!
//! WHY DEV WITHOUT NORMAL IS REFUSED. In the unit graph a crate declared both
//! normal and dev is one edge, and a library's test harness serializes exactly
//! like the library, so dev edges cannot all be told from normal ones. Every
//! accepted kind set either excludes dev, so dev units are never compiled, or
//! includes normal, so the distinction does not matter. The config loader
//! refuses the other two.
//!
//! SHORTEST BY PACKAGE EDGES. The search is a 0-1 BFS where internal edges
//! cost nothing and each package dependency costs one, so a direct build
//! dependency (root, run, compile, dep) beats a two-hop normal chain. The
//! zero-cost reach of a root is the root package itself and is never a
//! match; another version of the same name is a real dependency and is.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::Deserialize;

use crate::deps::DependencyKind;

/// The kinds a resolved rule follows. Empty `kinds` follows all three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kinds {
    pub normal: bool,
    pub build: bool,
    pub dev: bool,
}

impl Kinds {
    pub fn of(kinds: &[DependencyKind]) -> Self {
        if kinds.is_empty() {
            return Self {
                normal: true,
                build: true,
                dev: true,
            };
        }
        Self {
            normal: kinds.contains(&DependencyKind::Normal),
            build: kinds.contains(&DependencyKind::Build),
            dev: kinds.contains(&DependencyKind::Dev),
        }
    }

    /// The target selection the graph must be resolved under.
    pub fn target_args(self) -> &'static [&'static str] {
        if self.dev { &["--all-targets"] } else { &[] }
    }
}

/// The units a build compiles, the fields the projection reads.
#[derive(Debug, Deserialize)]
pub struct UnitGraph {
    units: Vec<Unit>,
    roots: Vec<usize>,
}

#[derive(Debug, Deserialize)]
struct Unit {
    pkg_id: String,
    target: UnitTarget,
    mode: String,
    /// The target triple, or `None` for the host.
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    is_std: bool,
    dependencies: Vec<UnitDep>,
}

#[derive(Debug, Deserialize)]
struct UnitTarget {
    kind: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct UnitDep {
    index: usize,
}

impl Unit {
    fn is_run(&self) -> bool {
        self.mode == "run-custom-build"
    }

    fn is_build_script(&self) -> bool {
        !self.is_run() && self.target.kind.iter().any(|k| k == "custom-build")
    }
}

impl UnitGraph {
    /// The units a build of the sweep would compile.
    pub fn from_plan(plan: &brokkr_build_plan::Plan) -> Result<Self, String> {
        use brokkr_build_plan::{Mode, TargetKind};

        let position: BTreeMap<u64, usize> = plan
            .units
            .iter()
            .enumerate()
            .map(|(at, unit)| (unit.index, at))
            .collect();
        let at = |index: u64| {
            position
                .get(&index)
                .copied()
                .ok_or_else(|| format!("the build plan names unit {index} and doesn't have it"))
        };
        let units = plan
            .units
            .iter()
            .map(|unit| {
                Ok(Unit {
                    pkg_id: unit.package_id.clone(),
                    target: UnitTarget {
                        kind: vec![match unit.kind {
                            TargetKind::BuildScript => "custom-build".to_owned(),
                            other => format!("{other:?}").to_lowercase(),
                        }],
                    },
                    mode: if unit.mode == Mode::RunBuildScript {
                        "run-custom-build".to_owned()
                    } else {
                        format!("{:?}", unit.mode).to_lowercase()
                    },
                    platform: Some(unit.platform.clone()),
                    is_std: unit.std,
                    dependencies: unit
                        .deps
                        .iter()
                        .map(|dep| {
                            Ok(UnitDep {
                                index: at(dep.unit)?,
                            })
                        })
                        .collect::<Result<_, String>>()?,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            units,
            roots: plan
                .roots
                .iter()
                .map(|&root| at(root))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Decode cargo's own unit graph: how the tests write theirs.
    #[cfg(test)]
    pub fn parse(json: &str) -> Result<Self, String> {
        let graph: Self = serde_json::from_str(json)
            .map_err(|e| format!("cargo's unit graph did not decode: {e}"))?;
        let len = graph.units.len();
        if let Some(bad) = graph.roots.iter().find(|&&r| r >= len) {
            return Err(format!(
                "cargo's unit graph names root {bad} of {len} units"
            ));
        }
        for (i, unit) in graph.units.iter().enumerate() {
            if let Some(dep) = unit.dependencies.iter().find(|d| d.index >= len) {
                return Err(format!(
                    "cargo's unit graph has unit {i} depending on unit {} of {len}",
                    dep.index
                ));
            }
        }
        Ok(graph)
    }

    /// The root units of one package, by its exact package ID.
    fn roots_of<'a>(&'a self, pkg_id: &'a str) -> impl Iterator<Item = usize> + 'a {
        self.roots
            .iter()
            .copied()
            .filter(move |&r| self.units[r].pkg_id == pkg_id)
    }

    pub fn has_root(&self, pkg_id: &str) -> bool {
        self.roots_of(pkg_id).next().is_some()
    }

    /// The platforms one package's root units compile for, as the graph
    /// says: whatever selected the target (`--target`, `CARGO_BUILD_TARGET`,
    /// `build.target`), this is the build that was judged.
    pub fn root_platforms(&self, pkg_id: &str) -> String {
        let platforms: BTreeSet<&str> = self
            .roots_of(pkg_id)
            .map(|r| self.units[r].platform.as_deref().unwrap_or("host"))
            .collect();
        platforms.into_iter().collect::<Vec<_>>().join(", ")
    }
}

/// One unit edge projected onto a package edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    /// Within one package: a binary or test to its own library, a run to its
    /// own script's compile.
    Internal,
    /// A package to its own build-script run: internal, but the way into
    /// every build edge, so followed only when the rule follows build.
    EnterBuild,
    Normal,
    Build,
    /// Not a dependency: `links` metadata between build-script runs, or the
    /// toolchain's standard library.
    Discard,
}

fn classify(from: &Unit, to: &Unit) -> Result<Edge, String> {
    let same = from.pkg_id == to.pkg_id;
    if to.is_std && !from.is_std {
        return Ok(Edge::Discard);
    }
    if to.is_run() {
        return if from.is_run() {
            Ok(Edge::Discard)
        } else if same {
            Ok(Edge::EnterBuild)
        } else {
            Err(unclassified(from, to))
        };
    }
    if from.is_run() {
        return if same && to.is_build_script() {
            Ok(Edge::Internal)
        } else if !same {
            // An artifact dependency attaches to the run directly.
            Ok(Edge::Build)
        } else {
            Err(unclassified(from, to))
        };
    }
    if to.is_build_script() {
        return Err(unclassified(from, to));
    }
    if from.is_build_script() {
        return if same {
            Err(unclassified(from, to))
        } else {
            Ok(Edge::Build)
        };
    }
    Ok(if same { Edge::Internal } else { Edge::Normal })
}

fn unclassified(from: &Unit, to: &Unit) -> String {
    format!(
        "cargo's unit graph has an edge brokkr cannot classify: {} {} {:?} -> {} {} {:?}",
        from.pkg_id, from.mode, from.target.kind, to.pkg_id, to.mode, to.target.kind
    )
}

/// One package on a witness path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    pub name: String,
    pub version: String,
    /// Reached over a build edge.
    pub build: bool,
}

/// The shortest path from a root package to one forbidden package version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Witness {
    pub hops: Vec<Hop>,
}

/// A package's name and version from its package ID, or `None` when the
/// identity source does not know it.
pub type Identity<'a> = dyn Fn(&str) -> Option<(String, String)> + 'a;

/// Every forbidden package version reachable from `root`, each with its
/// shortest witness, in package ID order. `Err` refuses the rule: an edge the
/// projection cannot classify or a reached unit of unknown identity proves
/// nothing about absence.
pub fn witnesses(
    graph: &UnitGraph,
    root: &str,
    kinds: Kinds,
    forbid: &BTreeSet<&str>,
    identity: &Identity<'_>,
) -> Result<Vec<Witness>, String> {
    let n = graph.units.len();
    let mut dist = vec![u32::MAX; n];
    let mut prev: Vec<Option<(usize, Edge)>> = vec![None; n];
    let mut queue = VecDeque::new();
    for r in graph.roots_of(root) {
        dist[r] = 0;
        queue.push_back(r);
    }
    while let Some(u) = queue.pop_front() {
        let from = &graph.units[u];
        for dep in &from.dependencies {
            let v = dep.index;
            let edge = classify(from, &graph.units[v])?;
            let cost = match edge {
                Edge::Internal => 0,
                Edge::EnterBuild if kinds.build => 0,
                Edge::Normal if kinds.normal => 1,
                Edge::Build if kinds.build => 1,
                _ => continue,
            };
            let d = dist[u] + cost;
            if d < dist[v] {
                dist[v] = d;
                prev[v] = Some((u, edge));
                if cost == 0 {
                    queue.push_front(v);
                } else {
                    queue.push_back(v);
                }
            }
        }
    }

    // The nearest reached unit of each forbidden package version.
    let mut best: BTreeMap<&str, usize> = BTreeMap::new();
    for (v, unit) in graph.units.iter().enumerate() {
        if dist[v] == u32::MAX {
            continue;
        }
        // Identity first: an unknown package proves nothing, the root
        // included.
        let (name, _) = identity(&unit.pkg_id).ok_or_else(|| {
            format!(
                "cargo's unit graph reaches package {}, which cargo metadata does not identify",
                unit.pkg_id
            )
        })?;
        if dist[v] == 0 || !forbid.contains(name.as_str()) {
            continue;
        }
        let entry = best.entry(unit.pkg_id.as_str()).or_insert(v);
        if dist[v] < dist[*entry] {
            *entry = v;
        }
    }
    best.into_values()
        .map(|v| witness(graph, &prev, v, identity))
        .collect()
}

/// Walk back from `v`, one hop per package edge.
fn witness(
    graph: &UnitGraph,
    prev: &[Option<(usize, Edge)>],
    v: usize,
    identity: &Identity<'_>,
) -> Result<Witness, String> {
    let mut hops = Vec::new();
    let mut at = v;
    loop {
        let link = prev[at];
        let crosses = matches!(link, Some((_, Edge::Normal | Edge::Build)) | None);
        if crosses {
            let pkg_id = &graph.units[at].pkg_id;
            let (name, version) = identity(pkg_id).ok_or_else(|| {
                format!("cargo metadata does not identify package {pkg_id} on a witness path")
            })?;
            hops.push(Hop {
                name,
                version,
                build: matches!(link, Some((_, Edge::Build))),
            });
        }
        match link {
            Some((u, _)) => at = u,
            None => break,
        }
    }
    hops.reverse();
    Ok(Witness { hops })
}

pub fn render_path(witness: &Witness) -> String {
    let mut out = String::new();
    for (i, hop) in witness.hops.iter().enumerate() {
        if i > 0 {
            out.push_str(" -> ");
        }
        out.push_str(&format!("{} {}", hop.name, hop.version));
        if hop.build {
            out.push_str(" (build)");
        }
    }
    out
}

#[cfg(test)]
#[path = "resolved_tests.rs"]
mod tests;
