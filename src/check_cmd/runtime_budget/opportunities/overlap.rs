//! Replay whole groups. Never count overlapping lane walls twice, or
//! assume that keeping a binary's old grant is possible in a wider group.

use super::{Check, Finding, duration, estimate, label, median, wall};
use crate::check_cmd::{
    Inventory, LaneRecord,
    binary_timings::{AllocInput, replay, test_wall},
};
use crate::profile::{LaneExec, PlannedSweep, Threads};
use crate::recording::{Interval, identity};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Candidate<'a> {
    budget: u32,
    lanes: Vec<&'a PlannedSweep>,
    docs: Vec<&'a str>,
}

pub(super) fn opportunities(checks: &[Check], sweeps: &[PlannedSweep]) -> Vec<Finding> {
    let mut rows = Vec::new();
    let mut group = Candidate::default();
    for (i, sweep) in sweeps.iter().enumerate() {
        if matches!(sweep.lane_exec(), LaneExec::DocOnly { .. })
            && !sweep.origin.is_derived_carrier()
            && checks
                .iter()
                .all(|c| matches!(c.plan.lanes[i].inventory, Inventory::DocTests))
        {
            if !group.lanes.is_empty() {
                group.docs.push(&sweep.label);
            }
            continue;
        }
        let budget = match sweep.lane_exec() {
            LaneExec::Parallel { budget } => budget.resolve().0,
            // Limit changes of execution mode to explicitly selected, single
            // programs with a watchdog and no implicit doctest obligation.
            LaneExec::Serial {
                threads: Threads::Watchdogged,
            } if !sweep.filters.targets.is_empty()
                && checks.iter().all(|c| {
                    let lane = &c.plan.lanes[i];
                    !lane.doc_carrier && lane.inventory.artifacts().len() == 1
                }) =>
            {
                group.budget
            }
            _ => 0,
        };
        let available = budget > 1 && checks.iter().all(|c| eligible(&c.plan.lanes[i]));
        if budget != group.budget || !available {
            rows.extend(group.price(checks));
            group = Candidate::default();
        }
        if available {
            group.budget = budget;
            group.lanes.push(sweep);
        }
    }
    rows.extend(group.price(checks));
    rows
}

fn eligible(lane: &LaneRecord) -> bool {
    let Inventory::Prepared {
        executions,
        unlisted,
        outside_claim,
        artifacts,
        ..
    } = &lane.inventory
    else {
        return false;
    };
    !executions.is_empty()
        && unlisted.is_empty()
        && outside_claim.is_empty()
        && !artifacts.iter().any(|a| a.unit.kind == "bench")
}

fn entries(names: &[&str]) -> String {
    names
        .chunks(4)
        .map(|chunk| chunk.join(", "))
        .collect::<Vec<_>>()
        .join(",\n              ")
}

impl Candidate<'_> {
    fn price(&self, checks: &[Check]) -> Option<Finding> {
        if self.lanes.len() < 2 {
            return None;
        }
        let keys: BTreeSet<_> = self.lanes.iter().map(|s| label(&s.label)).collect();
        let mut gains = Vec::new();
        let mut walls = Vec::new();
        for c in checks {
            let groups: Vec<_> = c
                .events("group")
                .filter(|g| {
                    g.detail["lanes"].as_array().is_some_and(|lanes| {
                        lanes
                            .iter()
                            .any(|l| l.as_str().is_some_and(|k| keys.contains(k)))
                    })
                })
                .collect();
            if groups.len() < 2 {
                return None;
            }
            let mut covered = BTreeSet::new();
            for g in &groups {
                for l in g.detail["lanes"].as_array()? {
                    if !covered.insert(l.as_str()?.to_owned()) {
                        return None;
                    }
                }
            }
            if covered != keys {
                return None;
            }
            let before = groups.iter().map(|g| wall(g)).sum::<u64>();
            let after = self.simulate(c, &groups)?;
            walls.push(before);
            gains.push(before.saturating_sub(after));
        }
        let mut change = format!(
            "Overlap {} of tests at {} slots.",
            duration(median(walls)),
            self.budget
        );
        let mut opt = Vec::new();
        let mut convert = Vec::new();
        for s in &self.lanes {
            if matches!(s.lane_exec(), LaneExec::Serial { .. }) {
                convert.push(s.entry_name.as_str());
            } else if !s.overlap {
                opt.push(s.entry_name.as_str());
            }
        }
        if !opt.is_empty() {
            change.push_str(&format!(
                "\n            Set overlap = true inside parallel on these [[check]] entries\n              {}",
                entries(&opt)
            ));
        }
        if !convert.is_empty() {
            change.push_str(&format!(
                "\n            If tests within each program can run concurrently, set\n            parallel = {{ budget = {}, overlap = true }} on\n              {}",
                self.budget,
                entries(&convert)
            ));
        }
        let last = self.lanes.last()?;
        let middle: Vec<_> = checks[0]
            .plan
            .lanes
            .iter()
            .take_while(|l| l.label != last.label)
            .filter(|l| self.docs.contains(&l.label.as_str()))
            .map(|l| l.label.as_str())
            .collect();
        if !middle.is_empty() {
            change.push_str(&format!(
                "\n            To join the groups, move the doctest {} {} after {} if failure order permits.",
                if middle.len() == 1 { "lane" } else { "lanes" },
                middle.join(", "),
                last.label
            ));
        } else if opt.is_empty() && convert.is_empty() {
            return None;
        }
        change.push_str("\n            Give concurrent copies separate writable files, ports and service state.");
        change.push_str(
            "\n            Use private paths under CARGO_TARGET_TMPDIR. Keep builds read-only.",
        );
        change.push_str(
            "\n            A failure stops new launches. A timeout can cancel the group.",
        );
        for warning in shared(&checks[0], &keys) {
            change.push_str(&format!("\n            {warning}"));
        }
        change.push_str("\n            Brokkr chooses launch order. Replay holds test times fixed. Contention can reduce the gain.");
        estimate(gains, &change)
    }

    fn simulate(&self, c: &Check, groups: &[&Interval]) -> Option<u64> {
        let times: BTreeMap<_, _> = c.sample.tests.iter().map(|t| (t.key(), t.micros)).collect();
        let mut costs = Vec::new();
        let mut overhead = Vec::new();
        let mut inputs = Vec::new();
        for sweep in &self.lanes {
            let lane = c.plan.lanes.iter().find(|l| l.label == sweep.label)?;
            let key = label(&sweep.label);
            let mut launches: Vec<_> = c
                .events("program")
                .filter(|p| p.detail["lane"] == key)
                .collect();
            for pairs in lane
                .inventory
                .executions()
                .chunk_by(|a, b| a.resolution == b.resolution && a.unit == b.unit)
            {
                let unit = &pairs[0].unit;
                let resolution = pairs[0].resolution.as_option();
                let id = unit.id();
                let digest = serde_json::json!(resolution.map(identity));
                let artifact = lane
                    .inventory
                    .artifacts()
                    .iter()
                    .find(|a| a.resolution == pairs[0].resolution && &a.unit == unit)?;
                let executable = identity(&artifact.executable.to_string());
                let index = launches.iter().position(|p| {
                    p.detail["program"] == id
                        && p.detail["resolution"] == digest
                        && p.detail["executable"] == executable
                })?;
                let p = launches.swap_remove(index);
                let slots = u32::try_from(p.detail["slots"].as_u64()?).ok()?;
                if slots == 0
                    || !groups
                        .iter()
                        .any(|g| g.start_us <= p.start_us && g.end_us >= p.end_us)
                    || (matches!(sweep.lane_exec(), LaneExec::Parallel { .. })
                        && p.detail["budget"] != self.budget)
                {
                    return None;
                }
                let names: Vec<_> = pairs.iter().map(|pair| pair.test.as_str()).collect();
                let tests: Vec<_> = names
                    .iter()
                    .map(|name| {
                        times
                            .get(&(sweep.label.as_str(), resolution, id.as_str(), *name))
                            .copied()
                            .map(u128::from)
                    })
                    .collect::<Option<_>>()?;
                overhead.push(u128::from(wall(p)).saturating_sub(test_wall(&tests, slots)));
                costs.push(tests);
                inputs.push(AllocInput {
                    entry: &sweep.entry_name,
                    key: crate::check_cmd::parallel::binary_timing_key(resolution, unit),
                    names,
                });
            }
            if !launches.is_empty() {
                return None;
            }
        }
        u64::try_from(replay(&inputs, &costs, &overhead, self.budget)).ok()
    }
}

fn shared(c: &Check, lanes: &BTreeSet<String>) -> BTreeSet<String> {
    let mut seen = BTreeMap::new();
    for s in &c.spans {
        let (kind, name) = match s.kind.as_str() {
            "program" => ("test program", "program"),
            "support" => ("support program", "target"),
            _ => continue,
        };
        if let (Some(lane), Some(path), Some(name)) = (
            s.detail["lane"].as_str(),
            s.detail["executable"].as_str(),
            s.detail[name].as_str(),
        ) && lanes.contains(lane)
        {
            let entry = seen
                .entry((kind, path))
                .or_insert_with(|| (name, BTreeSet::new()));
            entry.1.insert(lane);
        }
    }
    seen.into_iter()
        .filter(|(_, (_, owners))| owners.len() > 1)
        .map(|((kind, _), (name, owners))| {
            format!(
                "Same {kind} path for {name} in {}.",
                owners.into_iter().collect::<Vec<_>>().join(", ")
            )
        })
        .collect()
}
