//! A sweep's `requires` and `without`, judged against the build it would make
//! and before anything is built.
//!
//! A build has three parts, and a claim names those it is about. Production is
//! what the libraries and programs link. From there an edge the manifest calls a
//! build dependency leads into the build part, and one it calls a
//! dev-dependency into the dev part, and everything below stays there. An edge
//! cargo makes itself, such as from a program to its own library, stays where
//! it is. A proc macro is built for the host, but it is a normal dependency of
//! whoever uses it and counts as one.
//!
//! Dev-dependencies lend their features to production code in a build that has
//! tests. So production and build dependencies are read from a plan of the
//! libraries and programs alone, and dev-dependencies from one of every target.

use std::collections::{BTreeMap, BTreeSet};

use brokkr_build_plan::{DepKind, Plan, Unit};

use super::sweep_plans::{EntryPlans, Planner};
use crate::build_purpose::features::FeatureOracle;
use crate::config::{Cadence, FeatureClaim};
use crate::deps::DependencyKind;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};

/// How many claims a check judges.
pub(super) fn count(planner: &Planner<'_>) -> usize {
    entries(planner)
        .map(|entry| entry.requires.len() + entry.without.len())
        .sum()
}

struct Entry<'a> {
    section: &'static str,
    name: &'a str,
    requires: &'a [FeatureClaim],
    without: &'a [FeatureClaim],
}

/// Every sweep that claims something, whichever of them this run builds: a
/// claim is about the config, as a dependency rule is. One switched off is not
/// looked at.
fn entries<'a>(planner: &Planner<'a>) -> impl Iterator<Item = Entry<'a>> + use<'a> {
    let checks = planner.checks.iter().map(|entry| Entry {
        section: "[[check]]",
        name: &entry.name,
        requires: &entry.requires,
        without: &entry.without,
    });
    let lints = planner
        .lint_sweeps
        .iter()
        .filter(|entry| entry.when != Cadence::Off)
        .map(|entry| Entry {
            section: "[[lint_sweep]]",
            name: &entry.name,
            requires: &entry.requires,
            without: &entry.without,
        });
    checks
        .chain(lints)
        .filter(|entry| !(entry.requires.is_empty() && entry.without.is_empty()))
}

/// Every claim that doesn't hold, one line each. A sweep without plans in
/// `planned` is one cargo refused, which is said already.
pub(super) fn judge(
    console: &ConsoleSession,
    planner: &Planner<'_>,
    planned: &[EntryPlans],
    oracle: &FeatureOracle<'_>,
) -> Result<Vec<String>, DevError> {
    let mut findings = Vec::new();
    for entry in entries(planner) {
        let own =
            |plans: &&EntryPlans| plans.section == entry.section && plans.entry.name == entry.name;
        let Some(whole) = planned.iter().find(own) else {
            continue;
        };
        let claims = || entry.requires.iter().chain(entry.without);
        let mut parts: Vec<Parts> = Vec::new();
        for dev in [false, true] {
            let wanted = |kind: &DependencyKind| (*kind == DependencyKind::Dev) == dev;
            if !claims().any(|claim| claim.kinds.iter().any(wanted)) {
                continue;
            }
            let production;
            let plans = if dev {
                &whole.plans
            } else {
                production = planner.plan(console, entry.name, &["check"], "features", oracle)?;
                &production.plans
            };
            for (position, plan) in plans.iter().enumerate() {
                let found = Parts::of(plan, dev);
                match parts.get_mut(position) {
                    Some(parts) => parts.0.extend(found.0),
                    None => parts.push(found),
                }
            }
        }
        let place = format!("{} '{}'", entry.section, entry.name);
        for claim in entry.requires {
            findings.extend(required(&parts, claim).map(|why| format!("{place} requires {why}")));
        }
        for claim in entry.without {
            let kept = unwanted(&parts, claim);
            findings.extend(kept.map(|why| format!("{place} must be without {why}")));
        }
    }
    Ok(findings)
}

/// One build of a package, as far as a claim about it goes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Variant {
    package_id: String,
    features: BTreeSet<String>,
}

/// The packages of one resolution, by the part of the build they are in.
#[derive(Default)]
struct Parts(BTreeSet<(Part, String, Variant)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Production,
    Build,
    Dev,
}

impl Part {
    fn of(kind: DependencyKind) -> Self {
        match kind {
            DependencyKind::Build => Self::Build,
            DependencyKind::Dev => Self::Dev,
            _ => Self::Production,
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Production => "the production build",
            Self::Build => "the build dependencies",
            Self::Dev => "the dev-dependencies",
        }
    }
}

impl Parts {
    /// What `plan` has: its dev part if `dev`, else the other two.
    fn of(plan: &Plan, dev: bool) -> Self {
        let units: BTreeMap<u64, &Unit> = plan.units.iter().map(|u| (u.index, u)).collect();
        let mut seen: BTreeSet<(Part, u64)> = BTreeSet::new();
        let mut todo: Vec<(Part, u64)> = plan
            .roots
            .iter()
            .map(|&root| (Part::Production, root))
            .collect();
        let mut out = Self::default();
        while let Some((part, index)) = todo.pop() {
            let Some(unit) = units.get(&index) else {
                continue;
            };
            if !seen.insert((part, index)) {
                continue;
            }
            if (part == Part::Dev) == dev {
                out.0.insert((
                    part,
                    unit.package.clone(),
                    Variant {
                        package_id: unit.package_id.clone(),
                        features: unit.features.iter().cloned().collect(),
                    },
                ));
            }
            for dep in &unit.deps {
                let kinds: &[DepKind] = if dep.kinds.is_empty() {
                    &[DepKind::Normal]
                } else {
                    &dep.kinds
                };
                todo.extend(kinds.iter().map(|kind| {
                    let into = match kind {
                        DepKind::Normal => part,
                        DepKind::Build => Part::Build,
                        DepKind::Dev => Part::Dev,
                    };
                    (into, dep.unit)
                }));
            }
        }
        out
    }

    fn builds<'a>(&'a self, part: Part, package: &'a str) -> impl Iterator<Item = &'a Variant> {
        self.0
            .iter()
            .filter(move |(at, name, _)| *at == part && name == package)
            .map(|(_, _, variant)| variant)
    }
}

/// Why `claim` isn't met, for each part it is about. Every build of the package
/// has to have the feature, in whichever resolutions have the package.
fn required<'a>(parts: &'a [Parts], claim: &'a FeatureClaim) -> impl Iterator<Item = String> + 'a {
    claim.kinds.iter().filter_map(move |&kind| {
        let part = Part::of(kind);
        let mut builds = parts
            .iter()
            .flat_map(|parts| parts.builds(part, &claim.package))
            .peekable();
        if builds.peek().is_none() {
            return Some(format!(
                "{claim}, but {} has no {}",
                part.describe(),
                claim.package
            ));
        }
        let off: BTreeSet<&str> = builds
            .filter(|build| !build.features.contains(&claim.feature))
            .map(|build| build.package_id.as_str())
            .collect();
        (!off.is_empty()).then(|| {
            format!(
                "{claim}, but {} has it without: {}",
                part.describe(),
                off.into_iter().collect::<Vec<_>>().join(", ")
            )
        })
    })
}

/// Why `claim` isn't met, for each part it is about.
fn unwanted<'a>(parts: &'a [Parts], claim: &'a FeatureClaim) -> impl Iterator<Item = String> + 'a {
    claim.kinds.iter().filter_map(move |&kind| {
        let part = Part::of(kind);
        let on: BTreeSet<&str> = parts
            .iter()
            .flat_map(|parts| parts.builds(part, &claim.package))
            .filter(|build| build.features.contains(&claim.feature))
            .map(|build| build.package_id.as_str())
            .collect();
        (!on.is_empty()).then(|| {
            format!(
                "{claim}, but {} has it on in: {}",
                part.describe(),
                on.into_iter().collect::<Vec<_>>().join(", ")
            )
        })
    })
}

/// The phase's count for its green line.
pub(super) fn counted(claims: usize) -> String {
    output::count(claims, "feature claim")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use brokkr_build_plan::{Dep, Mode, TargetKind};

    use super::*;

    fn unit(index: u64, package: &str, features: &[&str], deps: &[(u64, &[DepKind])]) -> Unit {
        Unit {
            index,
            package_id: format!("{package}@1"),
            package: package.to_owned(),
            target: package.to_owned(),
            kind: TargetKind::Lib,
            mode: Mode::Check,
            platform: "host".to_owned(),
            std: false,
            profile: "dev".to_owned(),
            features: features.iter().map(|f| (*f).to_owned()).collect(),
            hash: String::new(),
            dir: "/t".into(),
            shared_dir: false,
            doc_variant: None,
            incremental: None,
            outputs: Vec::new(),
            deps: deps
                .iter()
                .map(|&(unit, kinds)| Dep {
                    unit,
                    name: String::new(),
                    kinds: kinds.to_vec(),
                })
                .collect(),
        }
    }

    fn claim(name: &str, kind: DependencyKind) -> FeatureClaim {
        let (package, feature) = name.split_once('/').unwrap();
        FeatureClaim {
            package: package.to_owned(),
            feature: feature.to_owned(),
            kinds: vec![kind],
        }
    }

    /// app uses serde, its build script uses syn with `full`, and a test
    /// dependency turns on `rc`.
    fn parts(dev: bool) -> Vec<Parts> {
        let plan = Plan {
            cargo: String::new(),
            rustc: String::new(),
            domain_roots: 1,
            domain_units: 6,
            widened: false,
            unmatched: Vec::new(),
            roots: vec![0],
            units: vec![
                unit(
                    0,
                    "app",
                    &[],
                    &[(1, &[DepKind::Normal]), (2, &[]), (4, &[DepKind::Dev])],
                ),
                unit(1, "serde", &["std"], &[]),
                unit(2, "app", &[], &[(3, &[DepKind::Build])]),
                unit(3, "syn", &["full"], &[]),
                unit(4, "serde", &["rc", "std"], &[]),
            ],
        };
        vec![Parts::of(&plan, dev)]
    }

    #[test]
    fn a_claim_is_judged_in_its_own_part_of_the_build() {
        use DependencyKind::{Build, Dev, Normal};
        let unmet = |name: &str, kind| {
            let parts = parts(kind == Dev);
            let claim = claim(name, kind);
            (
                required(&parts, &claim).next().is_some(),
                unwanted(&parts, &claim).next().is_some(),
            )
        };
        assert_eq!(unmet("serde/std", Normal), (false, true));
        // Only a test asks for it, so production is without.
        assert_eq!(unmet("serde/rc", Normal), (true, false));
        assert_eq!(unmet("serde/rc", Dev), (false, true));
        assert_eq!(unmet("syn/full", Build), (false, true));
        // A package that isn't there has nothing on, and fails `requires`.
        assert_eq!(unmet("syn/full", Normal), (true, false));
    }
}
