//! `required_tests`: the tests a `[[check]]` entry says its run has to run and
//! pass, each named by its binary and its whole path.
//!
//! A filter says what a sweep runs. It matches by substring over every binary
//! the sweep selects, so a filter written for one test stays live on another
//! after the first is deleted or renamed. An obligation says what must have
//! run, and is met by that test in that binary or not at all.
//!
//! Two questions are kept apart, because the answer to the second must never
//! decide the first:
//!
//! - **Is it owed?** ([`obligations`]) From the config, the invocation's
//!   arguments and the workspace's members, never from what the build held. If
//!   a missing binary could excuse the requirement, deleting the test's target
//!   would switch the check off.
//! - **Was it met?** ([`unmet`]) From the plan and the reconciled journal.
//!
//! The unit is one build of the entry: its declared shape and, under package
//! mode, one resolution. The lanes that run that build answer together, so a
//! profile can split an entry over two lanes by opposing `skip` and `only`.
//! Two builds never answer for each other, since a test can compile in one and
//! not in the other.

use super::accounting::{AccountingPlan, BinaryUnit, Inventory, Outcome, Reconciliation};
use super::lanes::LaneIdx;
use super::prepare::{forwarded_harness_args, lane_filter_args};
use super::selection::{
    CargoTargetSelector, ForwardedArgs, LaneEntry, PhaseSelection, Resolution, Selection, ShapeId,
};
use super::shape_id;
use super::targets::{configured_domain, resolution_packages};
use crate::cargo::metadata::CargoMetadata;
use crate::config::check::{RequiredBinary, RequiredTest};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;
use crate::test_runner::LibtestArgs;

#[cfg(test)]
mod tests;

/// One required test one build of an entry owes this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Obligation {
    entry: String,
    shape: ShapeId,
    resolution: Resolution,
    required: RequiredTest,
    /// The attempted lanes that run this build. Any of them can meet it. Empty
    /// where the entry's own packages leave the binary's out, so none can.
    lanes: Vec<LaneIdx>,
}

/// What a run owes, and a run-log line for each requirement the invocation
/// put out of scope.
#[derive(Debug, Default)]
pub(super) struct Owed {
    pub(super) obligations: Vec<Obligation>,
    pub(super) exempt: Vec<String>,
}

fn named(entry: &str, required: &RequiredTest) -> String {
    format!(
        "`{}` in {} ([[check]] '{entry}')",
        required.test, required.binary
    )
}

/// The requirements this invocation owes. `metadata` is the workspace as one
/// sweep's environment reads it, asked for only when a sweep requires a test.
pub(super) fn obligations(
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    forwarded: &ForwardedArgs,
    mut metadata: impl FnMut(&PlannedSweep) -> Result<std::sync::Arc<CargoMetadata>, DevError>,
) -> Result<Owed, DevError> {
    let mut owed = Owed::default();
    let whole = Selection::WorkspaceExcluding(Vec::new());
    for (lane, sweep) in sweeps
        .iter()
        .enumerate()
        .map(|(i, sweep)| (LaneIdx::new(i), sweep))
        .filter(|(_, sweep)| !sweep.required_tests.is_empty())
    {
        let exempt = |owed: &mut Owed, required: &RequiredTest, why: &str| {
            owed.exempt.push(format!(
                "required test {}: not owed by sweep '{}' - {why}",
                named(&sweep.entry_name, required),
                sweep.label
            ));
        };
        let refused = match (selection.attempt(lane), forwarded.build_override()) {
            (None, _) => Some(
                selection
                    .entry(lane)
                    .and_then(LaneEntry::skip_reason)
                    .unwrap_or_else(|| "the lane is not attempted".to_owned()),
            ),
            (_, Some(token)) => Some(format!("the forwarded `{token}` replaces its build")),
            _ => None,
        };
        let Some(attempt) = selection.attempt(lane).filter(|_| refused.is_none()) else {
            for required in &sweep.required_tests {
                exempt(&mut owed, required, refused.as_deref().unwrap_or_default());
            }
            continue;
        };
        let metadata = metadata(sweep)?;
        let shape = shape_id(sweep);
        for required in &sweep.required_tests {
            let package = &required.binary.package;
            // An operand that selects no member is cargo's to refuse, which
            // fails the lane, so the requirement stays owed.
            let reached: Vec<Resolution> = attempt
                .runs()
                .iter()
                .filter(|run| {
                    // Cargo runs the whole workspace for a forwarded
                    // `--workspace` whatever `-p` stands beside it, and still
                    // takes the lane's `--exclude`s out.
                    let selection = match &run.selection {
                        excluding @ Selection::WorkspaceExcluding(_) => excluding,
                        _ if forwarded.selects_workspace() => &whole,
                        selection => selection,
                    };
                    resolution_packages(selection, &metadata)
                        .is_none_or(|packages| packages.iter().any(|p| p.name == *package))
                })
                .map(|run| Resolution::from_option(run.resolution.as_deref()))
                .collect();
            if !reached.is_empty() {
                for resolution in reached {
                    owe(&mut owed.obligations, sweep, &shape, resolution, required).push(lane);
                }
                continue;
            }
            let narrowed = matches!(attempt.selection(), Selection::Override { .. })
                && configured_domain(sweep, &metadata)
                    .iter()
                    .any(|p| p.name == *package);
            if narrowed {
                exempt(&mut owed, required, "`-p` leaves its package out");
            } else {
                owe(
                    &mut owed.obligations,
                    sweep,
                    &shape,
                    Resolution::Combined,
                    required,
                );
            }
        }
    }
    let Owed {
        obligations,
        exempt,
    } = &mut owed;
    obligations.retain(|o| {
        let routed = |forwarded: Option<&ForwardedArgs>| {
            o.lanes
                .iter()
                .filter_map(|lane| sweeps.get(lane.get()))
                .any(|sweep| admits(sweep, forwarded, &o.required))
        };
        // Over the whole group: a lane that never ran the test must not keep
        // it owed when the arguments took away the one route it had, and a
        // lane that lost its route must not excuse one that still has its own.
        let taken_away = routed(None) && !routed(Some(forwarded));
        if taken_away {
            exempt.push(format!(
                "required test {}: not owed - the forwarded arguments exclude it",
                named(&o.entry, &o.required)
            ));
        }
        !taken_away
    });
    Ok(owed)
}

/// The lanes of the obligation this build of `sweep`'s entry owes, added when
/// no earlier lane owed it.
fn owe<'a>(
    obligations: &'a mut Vec<Obligation>,
    sweep: &PlannedSweep,
    shape: &ShapeId,
    resolution: Resolution,
    required: &RequiredTest,
) -> &'a mut Vec<LaneIdx> {
    let at = obligations.iter().position(|o| {
        o.entry == sweep.entry_name
            && o.shape == *shape
            && o.resolution == resolution
            && o.required == *required
    });
    let at = at.unwrap_or_else(|| {
        obligations.push(Obligation {
            entry: sweep.entry_name.clone(),
            shape: shape.clone(),
            resolution,
            required: required.clone(),
            lanes: Vec::new(),
        });
        obligations.len() - 1
    });
    &mut obligations[at].lanes
}

/// Whether a lane's configured selection, with `forwarded` added when given,
/// would run a test of this binary and path if there is one. Read from the
/// selectors and filters as written, not from what the packages hold today.
fn admits(
    sweep: &PlannedSweep,
    forwarded: Option<&ForwardedArgs>,
    required: &RequiredTest,
) -> bool {
    let filters = sweep.lane_filters();
    let RequiredBinary {
        package,
        kind,
        target,
    } = &required.binary;
    // The library has no name of its own to match: no selector takes one.
    let target = target.as_deref().unwrap_or_default();
    let mut selectors = filters
        .targets
        .iter()
        .map(CargoTargetSelector::from)
        .chain(
            forwarded
                .into_iter()
                .flat_map(|f| f.target_selectors().cloned()),
        )
        .peekable();
    let runs_target = (selectors.peek().is_none() || selectors.any(|s| s.selects(kind, target)))
        && !filters.excludes(kind, target);
    let extra = forwarded.map(forwarded_harness_args).unwrap_or_default();
    // A package-qualified skip is applied after the listing, so the argv
    // doesn't hold it.
    let package_skips = filters
        .skips()
        .any(|skip| skip.package.is_some() && skip.matches(package, &required.test));
    runs_target
        && !package_skips
        && LibtestArgs::admits(&lane_filter_args(sweep, &extra), &required.test)
}

fn is_binary(wanted: &RequiredBinary, unit: &BinaryUnit) -> bool {
    unit.package == wanted.package
        && unit.kind == wanted.kind
        && wanted.target.as_ref().is_none_or(|t| *t == unit.target)
}

/// What one lane says about an obligation.
enum Evidence {
    /// The lane runs the test, which ended as the journal says.
    Selected(Option<Outcome>),
    /// The lane does not run it, and why as far as the plan can tell.
    Absent(String),
    /// The lane can't say.
    Unknown(String),
}

fn evidence(
    o: &Obligation,
    lane: LaneIdx,
    sweep: &PlannedSweep,
    plan: &AccountingPlan,
    recon: &Reconciliation,
) -> Evidence {
    // The lane ran another build than the one planned, so the plan says
    // nothing about it in either direction.
    if let Some(why) = recon.superseded.get(&lane.get()) {
        return Evidence::Unknown(format!("the plan stopped describing the lane: {why}"));
    }
    let (executions, ignored, benchmarks, artifacts, unlisted) =
        match plan.lane(lane).map(|record| &record.inventory) {
            Some(Inventory::Prepared {
                executions,
                ignored_selected,
                outside_claim,
                artifacts,
                unlisted,
            }) => (
                executions,
                ignored_selected,
                outside_claim,
                artifacts,
                unlisted,
            ),
            Some(Inventory::Unavailable(why)) => return Evidence::Unknown(why.to_string()),
            Some(Inventory::Skipped(why)) => return Evidence::Unknown(why.clone()),
            Some(Inventory::DocTests) | None => {
                return Evidence::Unknown("the lane has no test inventory".into());
            }
        };
    let binary = &o.required.binary;
    let find = |pairs: &'_ [super::PairId]| {
        pairs
            .iter()
            .find(|pair| {
                pair.resolution == o.resolution
                    && pair.test == o.required.test.as_str()
                    && is_binary(binary, &pair.unit)
            })
            .cloned()
    };
    if let Some(pair) = find(executions) {
        let outcome = recon
            .accounted
            .iter()
            .find(|a| a.id.lane == lane && a.id.pair == pair)
            .map(|a| a.outcome);
        return Evidence::Selected(outcome);
    }
    let id = binary.to_string();
    if let Some((_, why)) = unlisted.iter().find(|(unit, _)| unit.to_string() == id) {
        return Evidence::Unknown(format!("the binary's tests can't be listed: {why}"));
    }
    let held = artifacts
        .iter()
        .any(|a| a.resolution == o.resolution && is_binary(binary, &a.unit));
    Evidence::Absent(if !held {
        "the sweep runs no such binary".into()
    } else if find(ignored).is_some() {
        "it is `#[ignore]`d, and the sweep doesn't run ignored tests".into()
    } else if find(benchmarks).is_some() {
        "it is a benchmark, not a test".into()
    } else if let Some(filter) = excluding_filter(sweep, &o.required) {
        filter
    } else {
        "the sweep selects no such test in that binary".into()
    })
}

/// The configured filter that would keep a test of this path out, whether or
/// not the binary has one.
fn excluding_filter(sweep: &PlannedSweep, required: &RequiredTest) -> Option<String> {
    let filters = sweep.lane_filters();
    let package = &required.binary.package;
    if let Some(skip) = filters
        .skips()
        .find(|skip| skip.matches(package, &required.test))
    {
        return Some(format!(
            "{} in {} excludes that name",
            skip.label(),
            skip.origin.display() // display-contract: filter origin label
        ));
    }
    let mut only = filters.only().peekable();
    (only.peek().is_some() && !only.any(|f| f.matches(package, &required.test)))
        .then(|| "none of the sweep's `only` filters matches that name".into())
}

/// One line per obligation the run did not meet.
///
/// On a failed test phase that is only what the plan settles by itself: every
/// lane of the build is known and none selects the test. What a stopped or
/// failing run left unrun says nothing about the config. A complete claim's
/// accounting already lists each expected execution that did not pass, so
/// there too only the selection is judged here.
pub(super) fn unmet(
    obligations: &[Obligation],
    sweeps: &[PlannedSweep],
    plan: &AccountingPlan,
    recon: &Reconciliation,
    tests_green: bool,
) -> Vec<String> {
    // A record with a hole in it could be missing the line that takes a
    // lane's plan back.
    let journal = recon.journal_closed && recon.journal_errors.is_empty();
    obligations
        .iter()
        .filter_map(|o| {
            let why = if o.lanes.is_empty() {
                format!(
                    "the sweep's packages don't include {}",
                    o.required.binary.package
                )
            } else {
                let lanes: Vec<(&PlannedSweep, Evidence)> = o
                    .lanes
                    .iter()
                    .filter_map(|lane| {
                        let sweep = sweeps.get(lane.get())?;
                        Some((sweep, evidence(o, *lane, sweep, plan, recon)))
                    })
                    .collect();
                shortfall(&lanes, journal, tests_green, plan.certifying)?
            };
            let scope = o
                .resolution
                .as_option()
                .map(|package| format!(", resolving {package}"))
                .unwrap_or_default();
            Some(format!(
                "required test: {}{scope} - {why}",
                named(&o.entry, &o.required)
            ))
        })
        .collect()
}

/// Why no lane met an obligation, or `None` when one did or this run is not
/// the one to say.
fn shortfall(
    lanes: &[(&PlannedSweep, Evidence)],
    journal: bool,
    tests_green: bool,
    certifying: bool,
) -> Option<String> {
    let mut selected = None;
    let mut unknown = Vec::new();
    let mut absent = Vec::new();
    for (sweep, evidence) in lanes {
        match evidence {
            Evidence::Selected(Some(Outcome::Passed)) if journal => return None,
            Evidence::Selected(outcome) => selected = Some((*sweep, *outcome)),
            Evidence::Unknown(why) => unknown.push(format!("sweep '{}': {why}", sweep.label)),
            Evidence::Absent(why) => absent.push(format!("sweep '{}': {why}", sweep.label)),
        }
    }
    if let Some((sweep, outcome)) = selected {
        return (tests_green && !certifying).then(|| match outcome {
            Some(outcome) if journal => format!(
                "sweep '{}' selected it and recorded it as {}, not passed",
                sweep.label,
                outcome.as_str()
            ),
            _ => format!(
                "sweep '{}' selected it, and the run has no complete record that it passed",
                sweep.label
            ),
        });
    }
    if unknown.is_empty() {
        return Some(absent.join("; "));
    }
    tests_green.then(|| {
        unknown.extend(absent);
        format!("can't be shown to have run - {}", unknown.join("; "))
    })
}

/// Print the findings and what they mean for the run.
pub(super) fn report(console: &ConsoleSession, unmet: &[String]) {
    for line in unmet {
        console.error(line);
    }
    if !unmet.is_empty() {
        console.error(&format!(
            "{} not met: the entry promises that exactly that test, in that binary, runs and \
             passes. Restore the test, or change `required_tests` if it moved.",
            output::count(unmet.len(), "required test")
        ));
    }
}
