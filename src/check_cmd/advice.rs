//! What brokkr can see but not judge: a sweep nothing says the reason for, and
//! tests whose builds cost more than they seem worth. The config can have a
//! reason brokkr doesn't know, so these are warnings and never fail a check.
//!
//! A size is said when it is new and again when it has grown by half. The sizes
//! already said are kept in the project's state directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use brokkr_build_plan::Plan;
use brokkr_build_store::TestSpending;

use super::accounting::{AccountingPlan, Inventory};
use crate::build_store::{crowded, crowded_line};
use crate::clean::layout::ProjectState;
use crate::config::{CheckEntry, Resolve};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;

/// A sweep of the config, and the plans of one and the same operation for it.
#[derive(Clone, Copy)]
pub(super) struct Planned<'a> {
    pub(super) check: bool,
    pub(super) entry: &'a CheckEntry,
    pub(super) plans: &'a [Plan],
    /// A dependency rule is judged on this sweep, which is a reason to have it.
    pub(super) ruled: bool,
}

/// The reduced sweeps that at the moment build nothing a full one doesn't, and
/// don't say which feature they are there to keep out.
pub(super) fn unexplained(sweeps: &[Planned<'_>]) -> Vec<String> {
    let full: Vec<(&str, BTreeSet<&Path>)> = sweeps
        .iter()
        .filter(|sweep| {
            sweep.check
                && !filtered(sweep.entry)
                && !reduced(sweep.entry)
                && sweep.entry.packages.is_empty()
        })
        .map(|sweep| (sweep.entry.name.as_str(), directories(sweep)))
        .collect();
    sweeps
        .iter()
        .filter(|sweep| reduced(sweep.entry) && !sweep.ruled && !explained(sweep.entry))
        .filter_map(|sweep| {
            let own = directories(sweep);
            let (name, _) = full
                .iter()
                .find(|(_, all)| !own.is_empty() && own.is_subset(all))?;
            Some(format!(
                "sweep '{}' checks only units also checked by '{name}'. If it must keep features \
                 out, name them in `without`",
                sweep.entry.name
            ))
        })
        .collect()
}

fn directories<'a>(sweep: &Planned<'a>) -> BTreeSet<&'a Path> {
    sweep.plans.iter().flat_map(Plan::directories).collect()
}

fn reduced(entry: &CheckEntry) -> bool {
    entry.no_default_features || matches!(entry.resolve, Some(Resolve::Group | Resolve::Alone))
}

/// Whether the entry states what it proves, or runs its tests in a way of its
/// own.
fn explained(entry: &CheckEntry) -> bool {
    !entry.requires.is_empty()
        || !entry.without.is_empty()
        || !entry.env.is_empty()
        || filtered(entry)
}

fn filtered(entry: &CheckEntry) -> bool {
    entry.doc_only
        || !entry.test_exclude_packages.is_empty()
        || !entry.tests.is_empty()
        || entry.lib_tests
        || !entry.exclude_tests.is_empty()
        || !entry.skip.is_empty()
        || !entry.only.is_empty()
        || !entry.required_tests.is_empty()
}

struct Finding {
    key: String,
    bytes: u64,
    line: String,
}

/// Several lanes can belong to one entry. A missing inventory makes the
/// total unknown even when another lane of the same entry was listed.
fn selected_tests(plan: &AccountingPlan, sweeps: &[PlannedSweep]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let mut unknown = BTreeSet::new();
    for lane in &plan.lanes {
        let name = &sweeps[lane.lane.get()].entry_name;
        match &lane.inventory {
            Inventory::Prepared { executions, .. } => {
                *counts.entry(name.clone()).or_default() += executions.len();
            }
            Inventory::Unavailable(_) => {
                unknown.insert(name);
            }
            Inventory::Skipped(_) | Inventory::DocTests => {}
        }
    }
    for name in unknown {
        counts.remove(name);
    }
    counts
}

/// Only report space after an unscoped run. A narrower selection runs
/// fewer tests than the sweep builds.
pub(super) fn warn_of_sizes(
    console: &ConsoleSession,
    checkout: &Path,
    state_root: &Path,
    plan: &AccountingPlan,
    sweeps: &[PlannedSweep],
) -> Result<(), DevError> {
    let metadata = crate::cargo::metadata::load(
        console,
        checkout,
        crate::cargo::metadata::Query::workspace(),
        &[],
        None,
    )?;
    let Some(spending) = crate::front::test_spending(
        Path::new(&metadata.target_directory),
        Path::new(&metadata.workspace_root),
    )?
    else {
        return Ok(());
    };
    let found = findings(&spending, &selected_tests(plan, sweeps));
    let file = ProjectState::new(state_root).build_advice_file();
    let said = read(&file)?;
    let (lines, now) = news(found, &said);
    for line in lines {
        console.warn(&line);
    }
    if now != said {
        let text = toml::to_string(&now)
            .map_err(|error| DevError::Internal(format!("cannot encode sizes: {error}")))?;
        std::fs::write(&file, text)
            .map_err(|error| DevError::io_at("cannot write", &file, error))?;
    }
    Ok(())
}

fn findings(spending: &TestSpending, selected: &BTreeMap<String, usize>) -> Vec<Finding> {
    const SWEEP_BYTES: u64 = 1_000_000_000;
    let packages = crowded(spending).map(|(package, tests)| Finding {
        key: format!("package {package}"),
        bytes: tests.bytes,
        line: crowded_line(package, tests, spending),
    });
    let sweeps = spending.sweeps.iter().filter_map(|(sweep, tests)| {
        let ran = *selected.get(sweep)?;
        (tests.bytes > SWEEP_BYTES && tests.executables > ran).then(|| Finding {
            key: format!("sweep {sweep}"),
            bytes: tests.bytes,
            line: format!(
                "sweep '{sweep}' builds {} that no other sweep needs, {}, and runs {}; `tests` and \
                 `lib_tests` choose which are built",
                output::count(tests.executables, "test executable"),
                output::format_bytes(tests.bytes),
                output::count(ran, "test"),
            ),
        })
    });
    packages.chain(sweeps).collect()
}

/// The lines to say now, and the sizes said so far. A finding that is gone is
/// forgotten, and new if it comes back.
fn news(found: Vec<Finding>, said: &BTreeMap<String, u64>) -> (Vec<String>, BTreeMap<String, u64>) {
    let mut lines = Vec::new();
    let mut now = BTreeMap::new();
    for finding in found {
        let known = said
            .get(&finding.key)
            .copied()
            .filter(|&before| finding.bytes < before.saturating_add(before.div_ceil(2)));
        if known.is_none() {
            lines.push(finding.line);
        }
        now.insert(finding.key, known.unwrap_or(finding.bytes));
    }
    (lines, now)
}

/// A file that can't be parsed only means that a warning is said again.
fn read(file: &Path) -> Result<BTreeMap<String, u64>, DevError> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(toml::from_str(&text).unwrap_or_default()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(DevError::io_at("cannot read", file, error)),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use brokkr_build_plan::{Mode, TargetKind, Unit};
    use brokkr_build_store::TestSpace;

    use super::*;

    fn plan(dirs: &[&str]) -> Plan {
        let units = dirs.iter().zip(0..).map(|(dir, index)| Unit {
            index,
            package_id: String::new(),
            package: String::new(),
            target: String::new(),
            kind: TargetKind::Lib,
            mode: Mode::Check,
            platform: String::new(),
            std: false,
            profile: String::new(),
            features: Vec::new(),
            hash: String::new(),
            dir: dir.into(),
            shared_dir: false,
            doc_variant: None,
            incremental: None,
            outputs: Vec::new(),
            deps: Vec::new(),
        });
        Plan {
            cargo: String::new(),
            rustc: String::new(),
            domain_roots: 0,
            domain_units: 0,
            widened: false,
            unmatched: Vec::new(),
            roots: Vec::new(),
            units: units.collect(),
        }
    }

    #[test]
    fn a_reduced_sweep_inside_a_full_one_has_to_say_why() {
        let entry = |text: &str| -> CheckEntry { toml::from_str(text).unwrap() };
        let full = entry("name = 'full'\nresolve = 'workspace'");
        let all = [plan(&["a", "b", "c"])];
        let lines = |text: &str, dirs: &[&str], ruled| {
            let (reduced, plans) = (entry(text), [plan(dirs)]);
            unexplained(&[
                Planned {
                    check: true,
                    entry: &full,
                    plans: &all,
                    ruled: false,
                },
                Planned {
                    check: true,
                    entry: &reduced,
                    plans: &plans,
                    ruled,
                },
            ])
        };
        let alone = "name = 'r'\nresolve = 'alone'\npackages = ['a']";
        let said = lines(alone, &["a", "b"], false);
        assert_eq!(said.len(), 1);
        assert!(
            said[0].contains("'r'") && said[0].contains("'full'"),
            "{said:?}"
        );
        assert!(lines(alone, &["a", "d"], false).is_empty());
        assert!(lines(alone, &["a"], true).is_empty());
        assert!(lines(&format!("{alone}\nwithout = ['a/x']"), &["a"], false).is_empty());
        assert!(lines(&format!("{alone}\nlib_tests = true"), &["a"], false).is_empty());
        assert!(lines(&format!("{alone}\ndoc_only = true"), &["a"], false).is_empty());
        let reduced = entry(alone);
        let mut pair = [
            Planned {
                check: false,
                entry: &full,
                plans: &all,
                ruled: false,
            },
            Planned {
                check: true,
                entry: &reduced,
                plans: &all,
                ruled: false,
            },
        ];
        assert!(unexplained(&pair).is_empty());
        let mut limited = full.clone();
        limited.test_exclude_packages.push("a".into());
        pair[0].check = true;
        pair[0].entry = &limited;
        assert!(unexplained(&pair).is_empty());
        // The whole workspace's graph is no reduction.
        let part = "name = 'r'\nresolve = 'workspace'\npackages = ['a']";
        assert!(lines(part, &["a"], false).is_empty());
    }

    #[test]
    fn counts_are_per_entry_and_need_every_lane_inventory() {
        use crate::check_cmd::accounting::{BinaryUnit, LaneRecord, PairId, UnavailableReason};
        use crate::check_cmd::{LaneIdx, LaneKind, Resolution, test_binary_for_tests};
        use crate::profile::SweepDecl;

        let sweep = PlannedSweep::from(SweepDecl {
            entry_name: "both".into(),
            ..SweepDecl::default()
        });
        let sweeps = [sweep.clone(), sweep];
        let lane = |index| LaneRecord {
            inventory: Inventory::Prepared {
                executions: vec![PairId {
                    shape: "s".into(),
                    resolution: Resolution::Combined,
                    unit: BinaryUnit::of(&test_binary_for_tests("pkg", "lib", "pkg")),
                    test: "example".into(),
                }],
                ignored_selected: Vec::new(),
                outside_claim: Vec::new(),
                artifacts: Vec::new(),
                unlisted: Vec::new(),
            },
            ..LaneRecord::empty(
                LaneIdx::new(index),
                format!("lane{index}"),
                LaneKind::Serial,
                "s".into(),
            )
        };
        let mut plan = AccountingPlan {
            lanes: vec![lane(0), lane(1)],
            ..AccountingPlan::default()
        };
        assert_eq!(selected_tests(&plan, &sweeps)["both"], 2);
        plan.lanes[0].inventory = Inventory::Unavailable(UnavailableReason::Stopped);
        assert!(selected_tests(&plan, &sweeps).is_empty());
    }

    #[test]
    fn a_sweep_with_more_executables_than_tests_is_found() {
        let of = |executables, bytes, ran: Option<usize>| {
            let spending = TestSpending {
                bytes,
                packages: BTreeMap::new(),
                sweeps: [("s".to_owned(), TestSpace { executables, bytes })].into(),
            };
            let selected = ran.map(|ran| ("s".to_owned(), ran)).into_iter().collect();
            findings(&spending, &selected).len()
        };
        assert_eq!(of(5, 2_000_000_000, Some(4)), 1);
        assert_eq!(of(5, 2_000_000_000, Some(5)), 0);
        assert_eq!(of(5, 900_000_000, Some(4)), 0);
        assert_eq!(of(5, 2_000_000_000, None), 0);
    }

    #[test]
    fn a_size_is_said_again_only_when_it_grew_by_half() {
        let mut said = BTreeMap::new();
        let mut say = |bytes: Option<u64>| {
            let found = bytes.map(|bytes| Finding {
                key: "k".to_owned(),
                bytes,
                line: String::new(),
            });
            let (lines, now) = news(found.into_iter().collect(), &said);
            said = now;
            lines.len()
        };
        // Slow growth adds up: it is measured from what was said.
        let sizes = [
            Some(100),
            Some(149),
            Some(150),
            Some(200),
            Some(225),
            None,
            Some(100),
        ];
        assert_eq!(sizes.map(&mut say), [1, 0, 1, 0, 1, 0, 1]);
    }
}
