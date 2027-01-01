//! Price edits only where the check history, execution plan and timeline
//! describe the same completed work. Nothing here runs during a check.

mod overlap;
#[cfg(test)]
mod tests;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{
    judge::{MIN_BASELINE_SAMPLES as MIN_RUNS, Sample},
    store::{duration, recent},
};
use crate::check_cmd::{AccountingPlan, PLAN_BYTES, accounting_base, is_run_id, shape_id};
use crate::config::{ScriptCheck, Stage};
use crate::profile::PlannedSweep;
use crate::recording::{self, Interval, label};

const SECOND: u64 = 1_000_000;

struct Check {
    sample: Sample,
    spans: Vec<Interval>,
    plan: AccountingPlan,
    cargo_us: u64,
}

impl Check {
    fn load(
        root: &Path,
        sample: Sample,
        sweeps: &[PlannedSweep],
        scripts: &[ScriptCheck],
    ) -> Option<Self> {
        let run = sample.measurements.accounting_run.as_deref()?;
        if !is_run_id(run) {
            return None;
        }
        let (spans, cargo_us) =
            recording::check(root, sample.measurements.recording.as_deref()?, run)?;
        let path = accounting_base(root).join(run).join("plan.json");
        let bytes = crate::fs_probe::read_regular(
            &path,
            crate::fs_probe::LeafSymlinks::Reject,
            PLAN_BYTES as u64,
        )
        .ok()??;
        let plan: AccountingPlan = serde_json::from_slice(&bytes).ok()?;
        if plan.run_id != run
            || plan.lanes.len() != sweeps.len()
            || !plan.lanes.iter().zip(sweeps).all(|(lane, sweep)| {
                lane.label == sweep.label
                    && lane.kind == crate::check_cmd::selection::lane_kind(sweep)
                    && lane.shape == shape_id(sweep)
            })
        {
            return None;
        }
        let check = Self {
            sample,
            spans,
            plan,
            cargo_us,
        };
        for s in check.events("script") {
            let script = scripts
                .iter()
                .find(|c| label(&c.name) == s.detail["label"])?;
            if s.detail["stage"] != format!("{:?}", script.stage)
                || s.detail["may_write"] != script.may_write()
                || s.detail["runs_unlocked"] != script.runs_unlocked()
            {
                return None;
            }
        }
        Some(check)
    }

    fn events(&self, kind: &'static str) -> impl Iterator<Item = &Interval> {
        self.spans.iter().filter(move |s| s.kind == kind)
    }

    fn phase(&self, name: &str) -> u64 {
        self.events("phase")
            .filter(|s| s.detail["phase"] == name)
            .map(wall)
            .sum()
    }

    // Completions and background starts can arrive in different orders.
    fn signature(&self) -> Vec<String> {
        let mut signature = Vec::new();
        for s in &self.spans {
            match s.kind.as_str() {
                "script" | "group" | "inventory" | "empty_listing" | "support" | "phase" => {
                    signature.push(format!("{} {}", s.kind, s.detail));
                }
                _ => {}
            }
        }
        signature.sort();
        signature
    }
}

fn wall(s: &Interval) -> u64 {
    s.end_us - s.start_us
}

struct Finding {
    us: u64,
    text: String,
}

fn median(mut times: Vec<u64>) -> u64 {
    times.sort_unstable();
    let middle = times.len() / 2;
    if times.len().is_multiple_of(2) {
        times[middle - 1].midpoint(times[middle])
    } else {
        times[middle]
    }
}

fn estimate(times: Vec<u64>, text: &str) -> Option<Finding> {
    let low = times.iter().min()?;
    let high = times.iter().max()?;
    if *low < SECOND / 2 {
        return None;
    }
    let text = format!(
        "estimated saving ({} to {} across runs)  {text}",
        duration(*low),
        duration(*high)
    );
    Some(Finding {
        us: median(times),
        text,
    })
}

pub(in crate::check_cmd) fn shorter(
    root: &Path,
    profile: Option<&str>,
    sweeps: &[PlannedSweep],
    scripts: &[ScriptCheck],
    details: bool,
) -> String {
    let Ok(samples) = recent(root, profile.unwrap_or_default()) else {
        return "Cannot read check history. See brokkr check-history --details.\n\n".into();
    };
    let mut checks: Vec<Check> = Vec::new();
    let mut signature = None;
    for sample in samples {
        let Some(check) = Check::load(root, sample, sweeps, scripts) else {
            continue;
        };
        if checks
            .first()
            .is_some_and(|latest| !latest.sample.same_work(&check.sample))
        {
            continue;
        }
        let shape = check.signature();
        if signature.as_ref().is_some_and(|s| s != &shape) {
            continue;
        }
        signature = Some(shape);
        checks.push(check);
    }
    let n = checks.len();
    if n < MIN_RUNS {
        let flag = profile.map_or_else(String::new, |p| format!(" --profile {p}"));
        return format!(
            "Found {n} comparable warm checks. Run brokkr check{flag} on a clean tree until three full checks pass without rebuilding.\n\n"
        );
    }
    let typical = |cost: fn(&Check) -> u64| duration(median(checks.iter().map(cost).collect()));
    let mut lines = vec![
        format!(
            "Where checks could be shorter | {n} comparable warm checks on this host | medians"
        ),
        format!(
            "{} per check, {} in tests, {} in Cargo build calls including planning (zero rebuilt)",
            typical(|c| c.sample.wall),
            typical(|c| c.phase("test")),
            typical(|c| c.cargo_us)
        ),
    ];
    let mut rows = overlap::opportunities(&checks, sweeps);
    rows.extend(background(&checks, scripts));
    let edits = !rows.is_empty();
    rows.extend(background_wait(&checks));
    let waits = tails(&checks);
    if details {
        rows.extend(waits);
    } else {
        rows.extend(waits.into_iter().max_by_key(|row| row.us));
    }
    rows.sort_by_key(|row| Reverse(row.us));
    if rows.is_empty() {
        lines.push("No consistent large opportunity in these recordings.".into());
    } else {
        for row in rows.iter().take(if details { rows.len() } else { 5 }) {
            lines.push(format!("  {:>8}  {}", duration(row.us), row.text));
        }
        if edits {
            lines.push("Times can overlap. Try one brokkr.toml change at a time and compare warm checks and test coverage.".into());
        }
    }
    empty(&checks, &mut lines, details);
    if details {
        breakdown(&checks, &mut lines);
    }
    format!("{}\n\n", lines.join("\n"))
}

// Moving the foreground earlier can just make it reach the same
// outstanding background job sooner. Charge only time on the critical path.
fn joining(c: &Check) -> Option<&Interval> {
    let key = label(crate::check_cmd::concurrency::BACKGROUND_JOIN);
    c.events("phase")
        .find(|s| s.detail["phase"] == "script_check" && s.detail["label"] == key)
}

fn background_wait(checks: &[Check]) -> Option<Finding> {
    let mut times = Vec::new();
    let mut name = None;
    for c in checks {
        let join = joining(c)?;
        let mut jobs: Vec<_> = c
            .events("script")
            .filter(|s| s.detail["stage"] == "Background")
            .collect();
        jobs.sort_by_key(|s| Reverse(s.end_us));
        let last = jobs.first()?;
        let key = last.detail["label"].as_str()?;
        let start = jobs
            .get(1)
            .map_or(join.start_us, |s| join.start_us.max(s.end_us));
        let wait = last
            .end_us
            .min(join.end_us)
            .saturating_sub(start.max(last.start_us));
        if wait < SECOND || name.replace(key).is_some_and(|n| n != key) {
            return None;
        }
        times.push(wait);
    }
    let key = name?;
    Some(Finding {
        us: median(times),
        text: format!(
            "observed wait  Only the background script {key} was still running before test listing. Inspect that script first. Savings unknown."
        ),
    })
}

fn background(checks: &[Check], scripts: &[ScriptCheck]) -> Option<Finding> {
    let mut costs = vec![Vec::new(); checks.len()];
    let mut names = Vec::new();
    for script in scripts {
        if !matches!(script.stage, Stage::PreTest | Stage::PreClippy) {
            continue;
        }
        let key = label(&script.name);
        let Some(times) = checks
            .iter()
            .map(|check| {
                check
                    .events("script")
                    .find(|s| s.detail["label"] == key)
                    .map(wall)
            })
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let us = median(times.clone());
        if us < 150_000 {
            continue;
        }
        for (cost, time) in costs.iter_mut().zip(times) {
            cost.push(time);
        }
        let caution = if script.may_write() {
            ", keep writes = true and verify private scratch"
        } else if script.runs_unlocked() {
            ""
        } else {
            ", check for build inputs"
        };
        names.push((
            Reverse(us),
            format!("{} ({}{caution})", script.name, duration(us)),
        ));
    }
    if names.is_empty() {
        return None;
    }
    names.sort();
    let names = names
        .into_iter()
        .map(|(_, name)| name)
        .collect::<Vec<_>>()
        .join("\n              ");
    let gains = checks
        .iter()
        .zip(costs)
        .map(|(c, cost)| {
            let window = c.phase("clippy") + c.phase("rustdoc");
            let join = cost
                .iter()
                .max()
                .copied()
                .unwrap_or_default()
                .saturating_sub(window);
            let saving = cost.iter().sum::<u64>().saturating_sub(join);
            let last = c
                .events("script")
                .filter(|s| s.detail["stage"] == "Background")
                .map(|s| s.end_us)
                .max();
            last.map_or(saving, |end| {
                joining(c).map_or(0, |s| saving.min(s.start_us.saturating_sub(end)))
            })
        })
        .collect();
    estimate(
        gains,
        &format!(
            "Try stage = \"background\" for these [[script_check]] entries\n              {names}\n            Check independence from builds and each other, even on a cold run. Keep early failure gates in front.\n            Contention and refreshing metadata can reduce the gain."
        ),
    )
}

fn tails(checks: &[Check]) -> Vec<Finding> {
    let mut waits = BTreeMap::new();
    for c in checks {
        for group in c.events("group") {
            let mut programs: Vec<_> = c
                .events("program")
                .filter(|p| p.start_us >= group.start_us && p.end_us <= group.end_us)
                .collect();
            programs.sort_by_key(|p| Reverse(p.end_us));
            let Some(p) = programs.first() else {
                continue;
            };
            let start = programs
                .get(1)
                .map_or(p.start_us, |s| s.end_us.max(p.start_us));
            let Some(lane) = p.detail["lane"].as_str() else {
                continue;
            };
            let Some(id) = p.detail["program"].as_str() else {
                continue;
            };
            let longest = c
                .sample
                .tests
                .iter()
                .filter(|t| {
                    t.binary == id
                        && label(&t.lane) == lane
                        && serde_json::json!(t.resolution.as_deref().map(recording::identity))
                            == p.detail["resolution"]
                })
                .max_by_key(|t| t.micros);
            let Some(test) = longest else { continue };
            let alone = p.end_us - start;
            if alone < 2 * SECOND {
                continue;
            }
            waits
                .entry((test.lane.as_str(), id, test.resolution.as_deref()))
                .or_insert_with(Vec::new)
                .push((
                    alone,
                    test,
                    wall(p),
                    p.detail["slots"].as_u64().unwrap_or_default(),
                ));
        }
    }
    waits
        .into_iter()
        .filter_map(|((lane, id, _), times)| {
            if times.len() != checks.len() {
                return None;
            }
            let alone = median(times.iter().map(|t| t.0).collect());
            let name = &times[0].1.name;
            let reason = if times
                .iter()
                .all(|(_, t, program, _)| &t.name == name && t.micros >= program / 2)
            {
                let cost = duration(median(times.iter().map(|t| t.1.micros).collect()));
                format!("Inspect {name:?} ({cost}). More threads cannot split that test.")
            } else {
                let slots = median(times.iter().map(|t| t.3).collect());
                format!("The program held {slots} slots. Inspect its longest tests with --details.")
            };
            let text = format!(
                "observed wait  {id} in {lane} ran alone at the end of its group\n            {reason} Savings unknown."
            );
            Some(Finding { us: alone, text })
        })
        .collect()
}

// A selected count of zero alone is ambiguous. Charge only the measured
// listing work, never an inferred fraction of a build or a link.
fn empty(checks: &[Check], lines: &mut Vec<String>, details: bool) {
    let mut rows = BTreeMap::new();
    for c in checks {
        for s in c.events("inventory") {
            let d = &s.detail;
            if d["listed"] != true || d["selected"] != 0 || d["benchmarks"] != 0 {
                continue;
            }
            let (Some(lane), Some(program)) = (d["lane"].as_str(), d["program"].as_str()) else {
                continue;
            };
            let Some(l) = c.events("empty_listing").find(|l| {
                l.detail["lane"] == lane
                    && l.detail["program"] == program
                    && l.detail["executable"] == d["executable"]
            }) else {
                continue;
            };
            rows.entry((lane, program))
                .or_insert_with(Vec::new)
                .push(wall(l));
        }
    }
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter(|(_, times)| times.len() == checks.len())
        .map(|(key, times)| (Reverse(median(times)), key))
        .collect();
    if rows.is_empty() {
        return;
    }
    rows.sort_unstable();
    lines.push("Empty unfiltered listings (listing time only). Check feature gates before adding required-features in Cargo.toml. Explicit --test can fail.".into());
    if !details {
        rows.truncate(3);
    }
    for (Reverse(us), (lane, id)) in rows {
        lines.push(format!("  {}  {lane}  {id}", duration(us)));
    }
}

fn breakdown(checks: &[Check], lines: &mut Vec<String>) {
    let mut tests = BTreeMap::new();
    let mut owners = BTreeMap::<_, BTreeSet<_>>::new();
    for c in checks {
        for t in &c.sample.tests {
            tests.entry(t.key()).or_insert_with(Vec::new).push(t.micros);
            owners
                .entry((&t.binary, &t.name))
                .or_default()
                .insert(&t.lane);
        }
    }
    lines.push(
        "Lane walls can overlap. Matching program and test names can exercise different builds."
            .into(),
    );
    for lane in &checks[0].plan.lanes {
        let key = label(&lane.label);
        let times = checks
            .iter()
            .filter_map(|c| {
                c.events("lane")
                    .find(|s| s.detail["label"] == key)
                    .map(wall)
            })
            .collect::<Vec<_>>();
        if times.len() != checks.len() {
            continue;
        }
        let repeated = owners
            .values()
            .filter(|lanes| lanes.len() > 1 && lanes.contains(&lane.label))
            .count();
        lines.push(format!(
            "  {:>8}  {}  {repeated} names also in other lanes",
            duration(median(times)),
            lane.label
        ));
    }
    let mut longest: Vec<_> = tests
        .into_iter()
        .filter(|(_, times)| times.len() == checks.len())
        .map(|(key, times)| (Reverse(median(times)), key))
        .collect();
    longest.sort_unstable();
    if !longest.is_empty() {
        lines.push("Longest timed tests".into());
    }
    for (Reverse(us), (lane, _, program, test)) in longest.into_iter().take(5) {
        lines.push(format!(
            "  {:>8}  {lane}  {program}  {test:?}",
            duration(us)
        ));
    }
}
