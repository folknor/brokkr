//! Where a run sits in a `--rounds` invocation: the plan every run of one
//! invocation carries whole, and the run's own slot in it.
//!
//! The plan is in every run document, so one stored run is enough to name
//! every planned slot that never stored. A plan has an entry per workload
//! and an invocation has a run per cell, so the store keeps each distinct
//! plan text once and a run refers to it: a copy per run would grow with the
//! square of the workloads. No record says an invocation has one plan. Runs
//! that disagree are stored, each with its own, and the reader refuses them.
//! What a reader derives from the runs of one invocation (blocked, absent)
//! is not stored.

use serde::{Deserialize, Serialize};

brokkr_policy::declare! {
    pub SCHEDULE_POLICIES in "crates/bench-store/src/schedule.rs" {
        /// The most rounds a plan holds: far past any comparison, and small enough
        /// that a reader may walk every slot.
        pub const MAX_ROUNDS: Count(u32) = 10_000;
        "Bench round plan round cap";
        /// The most slots a plan holds, all its workloads, competitors and rounds
        /// together, for the same reason.
        pub const MAX_SLOTS: Count(u64) = 100_000;
        "Bench round plan slot cap";
    }
}

impl Plan {
    /// Its workloads, competitors and rounds multiplied; `None` past `u64`.
    pub fn slots(&self) -> Option<u64> {
        u64::try_from(self.workloads.len())
            .ok()?
            .checked_mul(u64::try_from(self.competitors.len()).ok()?)?
            .checked_mul(u64::from(self.rounds))
    }
}

/// A run's place in a `--rounds` invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    /// The invocation's id, 32 lowercase hex digits, shared by its runs.
    pub invocation: String,
    pub plan: Plan,
    pub slot: Slot,
    pub phase: Phase,
}

/// What one invocation set out to run: every competitor in every workload,
/// `rounds` times.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub axis: Axis,
    /// Each competitor's label, in plan order: at least two.
    pub competitors: Vec<String>,
    /// Each workload's label, in plan order: at least one, the lone one
    /// empty when nothing but the competitors fans.
    pub workloads: Vec<String>,
    pub rounds: u32,
    /// The build each cell runs, by workload then competitor, as an index
    /// into the invocation's builds: cells sharing one build share its index.
    /// Every round of a cell runs the same build. A workload may run another
    /// build than the next when the bench's `rustflags` splice a workload
    /// param.
    pub builds: Vec<Vec<u32>>,
}

impl Plan {
    /// The build cell (`workload`, `competitor`) runs; `None` outside the
    /// plan.
    pub fn build_of(&self, workload: u32, competitor: u32) -> Option<u32> {
        self.builds
            .get(usize::try_from(workload).ok()?)?
            .get(usize::try_from(competitor).ok()?)
            .copied()
    }

    /// The first cell, in round-0 order (workload-major, competitor order),
    /// that runs `build`: where its failure is attributed.
    pub fn first_cell_of(&self, build: u32) -> Option<(u32, u32)> {
        self.builds.iter().enumerate().find_map(|(w, row)| {
            row.iter().position(|b| *b == build).map(|c| {
                (
                    u32::try_from(w).unwrap_or(u32::MAX),
                    u32::try_from(c).unwrap_or(u32::MAX),
                )
            })
        })
    }
}

/// The slot and phase of a scheduled run as `runs.schedule` holds them, the
/// plan taken out: [`write`](super::write) stores that once per text.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Placed {
    pub(crate) invocation: String,
    pub(crate) slot: Slot,
    pub(crate) phase: Phase,
}

/// Decode a run's schedule from its own column and the plan text it refers
/// to. Without one the column is read as it stands, so a row the interning
/// step could not take a plan object out of still reads as it did.
pub(crate) fn from_stored(schedule: &str, plan: Option<&str>) -> Result<Schedule, String> {
    let mut value: serde_json::Value = serde_json::from_str(schedule).map_err(|e| e.to_string())?;
    if let (Some(plan), Some(schedule)) = (plan, value.as_object_mut()) {
        let plan = serde_json::from_str(plan).map_err(|e| e.to_string())?;
        schedule.insert("plan".into(), plan);
    }
    if let Some(plan) = value.get_mut("plan") {
        per_cell_builds(plan)?;
    }
    let schedule: Schedule = serde_json::from_value(value).map_err(|e| e.to_string())?;
    // Held to what publication held it to, rounds and the slot bound
    // included, whichever shape it was stored in.
    schedule.validate()?;
    Ok(schedule)
}

/// Decode a stored plan on its own.
pub(crate) fn plan_from_stored(text: &str) -> Result<Plan, String> {
    let mut value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    per_cell_builds(&mut value)?;
    let plan: Plan = serde_json::from_value(value).map_err(|e| e.to_string())?;
    plan.validate()?;
    Ok(plan)
}

/// A plan stored before builds were per cell holds one build per competitor;
/// that list is checked against the plan's competitors and slot bound and
/// read as the same row in every workload. Only stored history takes that
/// shape: the wire and every new write carry the matrix, and nothing else
/// decodes the legacy one. A replay is compared through this path too.
fn per_cell_builds(plan: &mut serde_json::Value) -> Result<(), String> {
    let Some(plan) = plan.as_object_mut() else {
        return Ok(());
    };
    let flat: Option<Vec<u64>> = plan
        .get("builds")
        .and_then(serde_json::Value::as_array)
        .filter(|items| items.iter().all(serde_json::Value::is_u64))
        .filter(|items| !items.is_empty())
        .map(|items| items.iter().filter_map(serde_json::Value::as_u64).collect());
    let Some(flat) = flat else {
        return Ok(());
    };
    let len = |field: &str| {
        plan.get(field)
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len)
    };
    let (competitors, workloads) = (len("competitors"), len("workloads"));
    if flat.len() != competitors {
        return Err(format!(
            "{} builds named for {competitors} competitors",
            flat.len()
        ));
    }
    if (workloads as u64).saturating_mul(competitors as u64) > MAX_SLOTS {
        return Err(format!("a plan holds at most {MAX_SLOTS} slots"));
    }
    let row = serde_json::Value::from(flat);
    plan.insert(
        "builds".into(),
        serde_json::Value::Array(vec![row; workloads]),
    );
    Ok(())
}

/// What the competitors differ in. Externally tagged, as the document's
/// other enums with unit variants are, so a field a newer writer added is
/// refused rather than dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Axis {
    /// The values of one param (`--versus NAME`).
    Param { name: String },
    /// The commit built (`--commit` given more than once).
    Build,
    /// The bench (NAME a list).
    Bench,
}

impl Axis {
    pub fn name(&self) -> String {
        match self {
            Self::Param { name } => format!("param {name}"),
            Self::Build => "build".to_owned(),
            Self::Bench => "bench".to_owned(),
        }
    }
}

/// One planned cell: a competitor in a workload in a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub workload: u32,
    pub competitor: u32,
    pub round: u32,
    /// Its position within the round, from 0: the competitor's own index in
    /// an even round, reversed in an odd one.
    pub position: u32,
}

/// Which step of the invocation the run records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Phase {
    /// The up-front build of [`Plan::builds`] index `build` failed or was
    /// interrupted, attributed to the first slot that runs it. No iteration
    /// ran; every slot of that build is blocked by this run.
    Build { build: u32 },
    /// The slot's own iterations.
    Measure,
}

/// The position competitor `competitor` of `count` takes in round `round`:
/// its own index in an even round, reversed in an odd one.
pub fn position(competitor: u32, count: u32, round: u32) -> u32 {
    if round % 2 == 0 {
        competitor
    } else {
        count - 1 - competitor
    }
}

impl Schedule {
    /// Refuse a schedule no invocation can have.
    pub fn validate(&self) -> Result<(), String> {
        if !super::document::is_lower_hex(&self.invocation, &[32]) {
            return Err(format!(
                "invocation {:?} is not 32 lowercase hex digits",
                self.invocation
            ));
        }
        self.plan.validate()?;
        self.plan.admits(self.slot, self.phase)
    }
}

impl Plan {
    /// Refuse a plan no invocation can have.
    pub fn validate(&self) -> Result<(), String> {
        let count = u32::try_from(self.competitors.len()).map_err(|_| "too many competitors")?;
        if count < 2 {
            return Err("a plan has at least two competitors".into());
        }
        if self.workloads.is_empty() {
            return Err("a plan has at least one workload".into());
        }
        if self.rounds == 0 || self.rounds > MAX_ROUNDS {
            return Err(format!(
                "a plan has 1 to {MAX_ROUNDS} rounds, not {}",
                self.rounds
            ));
        }
        if self.slots().is_none_or(|n| n > MAX_SLOTS) {
            return Err(format!(
                "a plan holds at most {MAX_SLOTS} slots (workloads, competitors and rounds \
                 multiplied)"
            ));
        }
        if self.builds.len() != self.workloads.len() {
            return Err(format!(
                "builds named for {} workloads of {}",
                self.builds.len(),
                self.workloads.len()
            ));
        }
        if let Some(row) = self
            .builds
            .iter()
            .find(|row| row.len() != self.competitors.len())
        {
            return Err(format!(
                "{} builds named for {} competitors",
                row.len(),
                self.competitors.len()
            ));
        }
        // Numbered from 0 in the order the cells first need them, workload
        // by workload, competitors in order.
        let mut next = 0u32;
        for &build in self.builds.iter().flatten() {
            if build > next {
                return Err(format!(
                    "build {build} is named before build {next}: builds are numbered in the \
                     order cells first need them"
                ));
            }
            if build == next {
                next += 1;
            }
        }
        if let Axis::Param { name } = &self.axis
            && name.is_empty()
        {
            return Err("a param axis names no param".into());
        }
        Ok(())
    }

    /// Refuse a run this plan, itself valid, has no place for.
    pub fn admits(&self, slot: Slot, phase: Phase) -> Result<(), String> {
        let count = u32::try_from(self.competitors.len()).map_err(|_| "too many competitors")?;
        if slot.competitor >= count
            || usize::try_from(slot.workload).map_or(true, |w| w >= self.workloads.len())
            || slot.round >= self.rounds
        {
            return Err(format!("slot {slot:?} lies outside the plan"));
        }
        if slot.position != position(slot.competitor, count, slot.round) {
            return Err(format!(
                "slot {slot:?} is not where its round puts that competitor"
            ));
        }
        if let Phase::Build { build } = phase {
            let first = self.first_cell_of(build);
            if first != Some((slot.workload, slot.competitor)) || slot.round != 0 {
                return Err(format!(
                    "a build-phase run for build {build} is not attributed to the first slot \
                     it serves"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A plan stored before builds were per cell, one build per competitor,
    /// reads back as that row in every workload; a list that does not match
    /// the competitors is unreadable rather than guessed at.
    #[test]
    fn a_legacy_per_competitor_plan_reads_as_the_matrix() {
        let legacy = Schedule {
            invocation: "fedcba9876543210fedcba9876543210".to_owned(),
            plan: Plan {
                axis: Axis::Param {
                    name: "tool".to_owned(),
                },
                competitors: vec!["a".to_owned(), "b".to_owned()],
                workloads: vec!["w=a".into(), "w=b".into()],
                rounds: 2,
                builds: vec![vec![0, 1], vec![0, 1]],
            },
            slot: Slot {
                workload: 0,
                competitor: 0,
                round: 0,
                position: position(0, 2, 0),
            },
            phase: Phase::Measure,
        };
        let mut text = serde_json::to_value(&legacy).unwrap();
        text["plan"]["builds"] = serde_json::json!([0, 1]);
        // As the interning step leaves it, and a row it left alone.
        let mut placed = text.clone();
        let plan = placed.as_object_mut().unwrap().remove("plan").unwrap();
        let plan = plan.to_string();
        let read = from_stored(&placed.to_string(), Some(&plan)).unwrap();
        assert_eq!(read, legacy);
        assert_eq!(plan_from_stored(&plan).unwrap(), legacy.plan);
        assert_eq!(from_stored(&text.to_string(), None).unwrap(), legacy);
        assert!(from_stored(&placed.to_string(), None).is_err());
        text["plan"]["builds"] = serde_json::json!([0]);
        for refused in [
            from_stored(&text.to_string(), None).unwrap_err(),
            plan_from_stored(&text["plan"].to_string()).unwrap_err(),
        ] {
            assert!(
                refused.contains("1 builds named for 2 competitors"),
                "{refused}"
            );
        }
        // The wire takes only the matrix.
        text["plan"]["builds"] = serde_json::json!([0, 1]);
        assert!(serde_json::from_value::<Schedule>(text).is_err());
    }
}
