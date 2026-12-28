//! `brokkr results --invocation ID`: one `--rounds` invocation's cells laid
//! out on the plan every one of them carries (`store::Schedule`), per
//! workload each competitor's median and each competitor's per-round sign
//! against the first, every planned cell that holds no result named.
//!
//! What is derived here is not stored: a slot with no run is blocked when
//! the build it needs is stored as failed, and otherwise absent at the read,
//! which says nothing of why (a stop, a crash, a publication still in doubt).

use std::collections::BTreeMap;

use super::{Invocations, Plans, ms, summary_commit, timestamp};
use crate::bench::run_ids::RunIds;
use brokkr_bench_store::{self as store, RunSummary};

fn benches(runs: &[&RunSummary], marks: &store::MarkView) -> String {
    runs.iter()
        .map(|run| super::display_bench(marks, &run.bench))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ")
}

/// The summary of the invocation `prefix` names, or why there is none.
pub(crate) fn format_rounds(prefix: &str, listing: &Invocations) -> String {
    let mut by_invocation: BTreeMap<&str, Vec<&RunSummary>> = BTreeMap::new();
    for run in &listing.runs {
        if let Some(schedule) = &run.scheduled {
            by_invocation
                .entry(schedule.invocation.as_str())
                .or_default()
                .push(run);
        }
    }
    if by_invocation.len() > 1 {
        let mut lines = vec![format!(
            "{} --rounds invocations start with {prefix}; give more digits:",
            by_invocation.len()
        )];
        for (id, runs) in &by_invocation {
            let started = runs.iter().map(|r| r.started_unix_ms).min().unwrap_or(0);
            lines.push(format!(
                "  {id}  {}  {}",
                timestamp(started),
                benches(runs, &listing.marks)
            ));
        }
        return lines.join("\n");
    }
    match by_invocation.into_iter().next() {
        None => format!("no --rounds invocation of this project starts with {prefix}"),
        Some((id, runs)) => {
            let id = listing.shown.as_deref().unwrap_or(id);
            match Cells::of(id, listing.plans.as_ref(), &runs, &listing.ids) {
                Ok(cells) => cells
                    .render(id, &runs, &listing.marks, listing.metric.as_deref())
                    .join("\n"),
                Err(why) => format!("invocation {id}: {why}"),
            }
        }
    }
}

/// One invocation's stored runs by slot, and its failed builds.
struct Cells<'r> {
    plan: &'r store::Plan,
    ids: &'r RunIds,
    /// By (workload, round, competitor).
    measured: BTreeMap<(u32, u32, u32), &'r RunSummary>,
    failed_builds: BTreeMap<u32, &'r RunSummary>,
    /// The stored stop: the interrupted run, and the run order it stopped
    /// at, `None` for a stop during the builds, before any cell ran.
    stopped: Option<(&'r RunSummary, Option<Order>)>,
}

/// A slot's place in the order cells run: workload, round, position.
type Order = (u32, u32, u32);

/// What one slot holds.
enum Held<'r> {
    Run(&'r RunSummary),
    Blocked {
        build: u32,
    },
    /// After the stop a stored interrupted run records.
    Stopped(&'r RunSummary),
    Absent,
}

/// Where `slot` falls in the order cells run.
fn run_order(slot: store::Slot) -> Order {
    (slot.workload, slot.round, slot.position)
}

impl<'r> Cells<'r> {
    /// The runs laid out on their plan: refused when they disagree on it or
    /// two claim one slot, since they are then not one invocation's.
    fn of(
        id: &str,
        plans: Option<&'r Plans>,
        runs: &[&'r RunSummary],
        ids: &'r RunIds,
    ) -> Result<Self, String> {
        let Some(Plans { shown: plan, other }) = plans else {
            return Err(format!("no run of {id} holds a schedule"));
        };
        let mut cells = Self {
            plan,
            ids,
            measured: BTreeMap::new(),
            failed_builds: BTreeMap::new(),
            stopped: None,
        };
        for run in runs {
            let Some(schedule) = &run.scheduled else {
                continue;
            };
            if *other == Some(schedule.plan) {
                return Err(format!(
                    "its runs disagree on the plan (run {} against run {}), so no summary can \
                     trust either",
                    ids.short(&run.uuid),
                    ids.short(&runs[0].uuid)
                ));
            }
            let slot = schedule.slot;
            plan.admits(slot, schedule.phase)
                .map_err(|why| format!("run {}: {why}", ids.short(&run.uuid)))?;
            let twice = match schedule.phase {
                store::Phase::Build { build } => cells.failed_builds.insert(build, run).is_some(),
                store::Phase::Measure => cells
                    .measured
                    .insert((slot.workload, slot.round, slot.competitor), run)
                    .is_some(),
            };
            if twice {
                return Err(format!(
                    "one slot is stored twice (run {}), so the runs are not one invocation's",
                    ids.short(&run.uuid)
                ));
            }
            if run.outcome == store::RunOutcome::Interrupted {
                let at = match schedule.phase {
                    store::Phase::Build { .. } => None,
                    store::Phase::Measure => Some(run_order(slot)),
                };
                if cells.stopped.replace((run, at)).is_some() {
                    return Err(
                        "two runs record a stop, and an invocation stops once, so the runs are \
                         not one invocation's"
                            .to_owned(),
                    );
                }
            }
        }
        // Nothing runs after the stop.
        if let Some((stop, at)) = cells.stopped
            && let Some(run) = cells.measured.values().find(|run| {
                run.scheduled.as_ref().is_some_and(|s| match at {
                    None => true,
                    Some(at) => run_order(s.slot) > at,
                })
            })
        {
            return Err(format!(
                "run {} measured a slot after the stop run {} records, so the runs are not one \
                 invocation's",
                ids.short(&run.uuid),
                ids.short(&stop.uuid)
            ));
        }
        cells.check_builds()?;
        Ok(cells)
    }

    /// A build that failed ran no cell of it, and every cell of one build
    /// runs the one snapshot it made, so their build records agree.
    fn check_builds(&self) -> Result<(), String> {
        if let Some(run) = self.measured.values().find(|run| {
            self.build_of_run(run)
                .is_some_and(|build| self.failed_builds.contains_key(&build))
        }) {
            return Err(format!(
                "run {} measured a slot whose build is stored as failed, so the runs are not one \
                 invocation's",
                self.ids.short(&run.uuid)
            ));
        }
        let mut by_build: BTreeMap<u32, &RunSummary> = BTreeMap::new();
        for run in self.measured.values() {
            let Some(build) = self.build_of_run(run) else {
                return Err(format!(
                    "run {} sits outside its plan's builds, so the runs are not one \
                     invocation's",
                    self.ids.short(&run.uuid)
                ));
            };
            if let Some(first) = by_build.get(&build) {
                if first.build != run.build
                    || first.commit != run.commit
                    || first.checkout != run.checkout
                    || first.dirty != run.dirty
                {
                    return Err(format!(
                        "runs {} and {} both ran build {} but record different builds, so the \
                         runs are not one invocation's",
                        self.ids.short(&first.uuid),
                        self.ids.short(&run.uuid),
                        build + 1
                    ));
                }
            } else {
                by_build.insert(build, run);
            }
        }
        Ok(())
    }

    /// The build a stored run's slot runs.
    fn build_of_run(&self, run: &RunSummary) -> Option<u32> {
        let slot = run.scheduled.as_ref()?.slot;
        self.plan.build_of(slot.workload, slot.competitor)
    }

    /// Each build's stored record, in build order: its failed build-phase
    /// run, else its first measured cell. A build with neither is absent.
    fn build_records(&self) -> BTreeMap<u32, &'r RunSummary> {
        let mut out = self.failed_builds.clone();
        for run in self.measured.values() {
            if let Some(build) = self.build_of_run(run) {
                out.entry(build).or_insert(*run);
            }
        }
        out
    }

    /// The commits competitor `c`'s builds came from, `?` when no stored run
    /// records any of them. Its builds can differ by workload, so several
    /// commits each name theirs, the numbers the workload headings use.
    fn commits_of(&self, c: usize) -> String {
        let records = self.build_records();
        let builds: std::collections::BTreeSet<u32> = self
            .plan
            .builds
            .iter()
            .filter_map(|row| row.get(c).copied())
            .collect();
        let mut commits: Vec<(String, Vec<String>)> = Vec::new();
        for build in builds {
            let Some(run) = records.get(&build) else {
                continue;
            };
            let commit = summary_commit(run);
            let number = (build + 1).to_string();
            match commits.iter_mut().find(|(seen, _)| *seen == commit) {
                Some((_, numbers)) => numbers.push(number),
                None => commits.push((commit, vec![number])),
            }
        }
        match commits.as_slice() {
            [] => "?".to_owned(),
            [(commit, _)] => commit.clone(),
            several => several
                .iter()
                .map(|(commit, numbers)| {
                    let word = if numbers.len() == 1 {
                        "build"
                    } else {
                        "builds"
                    };
                    format!("{commit} ({word} {})", numbers.join(", "))
                })
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// Each build's `rustflags` recipe, then the lockfile lines.
    fn build_lines(&self, lines: &mut Vec<String>) {
        let records = self.build_records();
        let planned: std::collections::BTreeSet<u32> =
            self.plan.builds.iter().flatten().copied().collect();
        for build in planned {
            match records.get(&build) {
                Some(run) => {
                    if let Some(flags) = &run.build.rustflags {
                        lines.push(format!(
                            "  build {}: rustflags [{}]",
                            build + 1,
                            flags.additions.join(" ")
                        ));
                    }
                }
                None => lines.push(format!(
                    "  build {}: no stored run records it (none of its cells ran), so its \
                     rustflags and Cargo.lock are unknown",
                    build + 1
                )),
            }
        }
        self.lockfile_lines(lines);
    }

    /// Builds of one checkout whose root `Cargo.lock` digest differs from
    /// the first build of that checkout that recorded one, or that recorded
    /// none: what a layout or commit comparison needs before it credits a
    /// difference to what it varied.
    fn lockfile_lines(&self, lines: &mut Vec<String>) {
        let records = self.build_records();
        // The tree built: a `--commit` worktree is recorded under the live
        // checkout, so the commit tells the worktrees apart. The checkout
        // is a lossy display spelling, but a runner-made invocation records
        // one project root for every build (one detection), so the key
        // cannot merge two checkouts; refusing a non-UTF-8 root at capture
        // would fail benches that run today and decide nothing more.
        let mut reference: BTreeMap<(&str, &str), (u32, &str)> = BTreeMap::new();
        let mut differ = Vec::new();
        let mut unknown = Vec::new();
        for (build, run) in &records {
            let digest = run
                .build
                .lockfile
                .as_ref()
                .and_then(|l| l.digest.as_deref());
            let Some(digest) = digest else {
                unknown.push((build + 1).to_string());
                continue;
            };
            let tree = (run.checkout.as_str(), run.commit.as_str());
            match reference.get(&tree) {
                None => {
                    reference.insert(tree, (*build, digest));
                }
                Some((first, known)) if *known != digest => {
                    differ.push(format!("build {} against build {}", build + 1, first + 1));
                }
                Some(_) => {}
            }
        }
        if !differ.is_empty() {
            lines.push(format!(
                "  root Cargo.lock differs between builds: {}",
                differ.join(", ")
            ));
        }
        if !unknown.is_empty() && records.len() > 1 {
            lines.push(format!(
                "  root Cargo.lock not recorded for build {}",
                unknown.join(", ")
            ));
        }
    }

    fn held(&self, workload: u32, round: u32, competitor: usize) -> Held<'r> {
        let c = u32::try_from(competitor).unwrap_or(u32::MAX);
        if let Some(run) = self.measured.get(&(workload, round, c)) {
            return Held::Run(run);
        }
        if let Some(build) = self.plan.build_of(workload, c)
            && self.failed_builds.contains_key(&build)
        {
            return Held::Blocked { build };
        }
        let count = u32::try_from(self.plan.competitors.len()).unwrap_or(u32::MAX);
        let order = (workload, round, store::position(c, count, round));
        match self.stopped {
            Some((run, None)) => Held::Stopped(run),
            Some((run, Some(at))) if order > at => Held::Stopped(run),
            _ => Held::Absent,
        }
    }

    fn render(
        &self,
        id: &str,
        runs: &[&RunSummary],
        marks: &store::MarkView,
        metric: Option<&str>,
    ) -> Vec<String> {
        let plan = self.plan;
        let started = runs.iter().map(|r| r.started_unix_ms).min().unwrap_or(0);
        let mut lines = vec![
            format!(
                "invocation {id}: {} started {} on {}",
                benches(runs, marks),
                timestamp(started),
                runs[0].hostname
            ),
            format!(
                "  {} rounds of {} competitors by {}, {}",
                plan.rounds,
                plan.competitors.len(),
                plan.axis.name(),
                crate::output::count(plan.workloads.len(), "workload")
            ),
        ];
        let uniform = plan.builds.windows(2).all(|pair| pair[0] == pair[1]);
        for (c, competitor) in plan.competitors.iter().enumerate() {
            let commit = self.commits_of(c);
            let build = match (uniform, plan.builds.first().and_then(|row| row.get(c))) {
                (true, Some(b)) => format!("build {} ", b + 1),
                _ => String::new(),
            };
            lines.push(format!(
                "  competitor {}: {competitor}, {build}at {commit}",
                c + 1
            ));
        }
        self.build_lines(&mut lines);
        for (build, run) in &self.failed_builds {
            let why = match &run.outcome {
                store::RunOutcome::Failed { reason } => {
                    format!("failed: {reason}; every cell of it is blocked")
                }
                _ => "was interrupted: the invocation stopped before any cell ran".to_owned(),
            };
            lines.push(format!(
                "  build {} {why} (run {})",
                build + 1,
                self.ids.short(&run.uuid)
            ));
        }
        lines.push(
            "  competitors are matched by the keys their params bound; inputs that differ \
             under a key are named"
                .to_owned(),
        );
        let hidden = runs
            .iter()
            .filter(|r| marks.hidden(&r.uuid, &r.bench))
            .count();
        if hidden > 0 {
            lines.push(format!(
                "  {} hidden by a mark, counted as stored",
                crate::output::count(hidden, "run")
            ));
        }
        if runs.iter().any(|r| r.dirty) {
            lines.push("  some cells ran a dirty tree".to_owned());
        }
        if let Some(key) = metric {
            lines.push(format!("  metric: record.kv.{key}"));
        }
        for (w, workload) in plan.workloads.iter().enumerate() {
            let w = u32::try_from(w).unwrap_or(u32::MAX);
            let builds = if uniform {
                String::new()
            } else {
                let row = plan.builds.get(w as usize).map_or_else(Vec::new, |row| {
                    row.iter().map(|b| (b + 1).to_string()).collect()
                });
                format!(", builds {}", row.join(", "))
            };
            if plan.workloads.len() > 1 || !builds.is_empty() {
                lines.push(format!("workload {}: {workload}{builds}", w + 1));
            }
            match metric {
                None => self.workload(w, &mut lines, |run| {
                    run.result
                        .as_ref()
                        .map(|result| result.wall_us)
                        .ok_or_else(|| without_result(run))
                }),
                Some(key) => self.workload(w, &mut lines, |run| metric_value(run, key)),
            }
        }
        lines
    }

    /// One workload: each competitor's values by round, then the medians and
    /// signs, the inputs that differ, and every slot without a result.
    fn workload<T: Sample>(
        &self,
        w: u32,
        lines: &mut Vec<String>,
        read: impl Fn(&RunSummary) -> Result<T, String>,
    ) {
        let plan = self.plan;
        let mut values = Vec::with_capacity(plan.competitors.len());
        let mut kinds = Vec::new();
        let mut gaps: Vec<String> = Vec::new();
        for (c, competitor) in plan.competitors.iter().enumerate() {
            let mut row = Vec::new();
            for round in 0..plan.rounds {
                let value = match self.held(w, round, c) {
                    Held::Run(run) => match read(run) {
                        Ok(value) => {
                            // The encoder takes the reset from the document too.
                            kinds.push((run.pairing_class(), run.reset.as_deref()));
                            Some(value)
                        }
                        Err(why) => {
                            gaps.push(format!(
                                "{competitor} round {}: {why} (run {})",
                                round + 1,
                                self.ids.short(&run.uuid)
                            ));
                            None
                        }
                    },
                    Held::Blocked { build } => {
                        gaps.push(format!(
                            "{competitor} round {}: blocked by build {}",
                            round + 1,
                            build + 1
                        ));
                        None
                    }
                    Held::Stopped(run) => {
                        gaps.push(format!(
                            "{competitor} round {}: not run, the invocation stopped (run {})",
                            round + 1,
                            self.ids.short(&run.uuid)
                        ));
                        None
                    }
                    Held::Absent => {
                        gaps.push(format!("{competitor} round {}: absent", round + 1));
                        None
                    }
                };
                row.push(value);
            }
            values.push(row);
        }
        if kinds.iter().any(|(class, _)| class.is_none()) {
            lines.push(
                "  an opaque historical pairing key leaves a cell's measurement class unknown, \
                 so none are compared"
                    .to_owned(),
            );
        } else if kinds.iter().any(|k| Some(k) != kinds.first()) {
            lines.push(
                "  the results are not one kind of number (cells differ in reset procedure, \
                 measurement class or measured call versus block wall), so none are compared"
                    .to_owned(),
            );
        } else {
            compared(plan, &values, lines);
        }
        self.inputs(w, lines);
        lines.extend(gaps.into_iter().map(|gap| format!("  {gap}")));
    }

    /// Matched by key, not by content: a param two competitors both bound
    /// whose files or `from` path differ is named, the competing param aside.
    fn inputs(&self, w: u32, lines: &mut Vec<String>) {
        let plan = self.plan;
        let firsts: Vec<Option<&RunSummary>> = (0..plan.competitors.len())
            .map(|c| {
                (0..plan.rounds).find_map(|round| match self.held(w, round, c) {
                    Held::Run(run) => Some(run),
                    _ => None,
                })
            })
            .collect();
        // Against the first competitor that holds a run in this workload.
        let Some((b, base)) = firsts
            .iter()
            .enumerate()
            .find_map(|(c, run)| run.map(|run| (c, run)))
        else {
            return;
        };
        let identity = |bound: Option<&store::BoundParam>| {
            bound.map(|b| {
                (
                    b.from.clone(),
                    b.values
                        .iter()
                        .map(|v| v.digest.clone())
                        .collect::<Vec<_>>(),
                )
            })
        };
        for (c, other) in firsts.iter().enumerate().skip(b + 1) {
            let Some(other) = other else { continue };
            let names: std::collections::BTreeSet<&String> =
                base.params.keys().chain(other.params.keys()).collect();
            let differing: Vec<String> = names
                .into_iter()
                .filter(|name| {
                    !matches!(&plan.axis, store::Axis::Param { name: axis } if axis == *name)
                })
                .filter_map(|name| {
                    let (ours, theirs) = (base.params.get(name), other.params.get(name));
                    match (ours, theirs) {
                        (Some(_), None) | (None, Some(_)) => {
                            Some(format!("{name} (bound on one side)"))
                        }
                        _ => (identity(ours) != identity(theirs)).then(|| name.clone()),
                    }
                })
                .collect();
            if !differing.is_empty() {
                lines.push(format!(
                    "  inputs differ, {} against {}: {}",
                    plan.competitors[c],
                    plan.competitors[b],
                    differing.join(", ")
                ));
            }
        }
    }
}

/// Why a stored cell has no result.
fn without_result(run: &RunSummary) -> String {
    match &run.outcome {
        store::RunOutcome::Failed { reason } => format!("failed: {reason}"),
        store::RunOutcome::Interrupted => "interrupted".to_owned(),
        store::RunOutcome::Completed => "no result".to_owned(),
    }
}

fn metric_value(run: &RunSummary, key: &str) -> Result<Metric, String> {
    let Some(result) = &run.result else {
        return Err(without_result(run));
    };
    let number = match &result.metric {
        Some(store::Metric::Number(number)) => number,
        Some(store::Metric::NonNumeric) => return Err(format!("non-numeric kv.{key}")),
        Some(store::Metric::Missing) => return Err(format!("missing kv.{key}")),
        None => return Err(format!("kv.{key} was not read")),
    };
    if let Some(n) = number.as_i64() {
        return Ok(Metric::integer(n));
    }
    if let Some(n) = number.as_u64() {
        return Ok(Metric::integer(n));
    }
    number
        .as_f64()
        .map(Metric::number)
        .ok_or_else(|| format!("non-numeric kv.{key}"))
}

/// Keep wall arithmetic in integer microseconds. A record field can have
/// fractional values and its units say nothing about which direction wins.
trait Sample: Copy + std::ops::Sub<Output = Self> {
    const LABELS: (&'static str, &'static str);
    fn median(values: &mut [Self]) -> Option<Self>;
    fn render(self) -> String;
    fn positive(self) -> bool;
    fn order(self, other: Self) -> std::cmp::Ordering;
}

impl Sample for i64 {
    const LABELS: (&'static str, &'static str) = ("faster", "slower");

    fn median(values: &mut [Self]) -> Option<Self> {
        median(values)
    }

    fn render(self) -> String {
        ms(self)
    }

    fn order(self, other: Self) -> std::cmp::Ordering {
        self.cmp(&other)
    }

    fn positive(self) -> bool {
        self > 0
    }
}

/// Twice the value for JSON integers, their differences and their medians.
/// Even the sum of two doubled u64 minus i64 differences fits in i128.
/// A median is terminal: only whole inputs and differences get averaged.
#[derive(Clone, Copy, PartialEq)]
enum Metric {
    Twice(i128),
    Float(f64),
}

impl Metric {
    fn integer(n: impl Into<i128>) -> Self {
        Self::Twice(2 * n.into())
    }

    // Integral floats near the JSON integer range can also participate
    // in exact subtraction. Leave ample headroom for doubled differences.
    #[allow(clippy::cast_possible_truncation)]
    fn number(value: f64) -> Self {
        if value.fract() == 0.0 && value.abs() < 1e20 {
            Self::integer(value as i128)
        } else {
            Self::Float(value)
        }
    }

    #[allow(clippy::cast_precision_loss)] // Only for arithmetic with a float.
    fn approximate(self) -> f64 {
        match self {
            Self::Twice(n) => n as f64 / 2.0,
            Self::Float(x) => x,
        }
    }
}

impl Sample for Metric {
    const LABELS: (&'static str, &'static str) = ("lower", "higher");

    // In a mixed pair compare the integral part first. The saturating
    // cast is safe because every exact sample lies inside +/- 2^68.
    #[allow(clippy::cast_possible_truncation)]
    fn order(self, other: Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Twice(a), Self::Twice(b)) => a.cmp(&b),
            (Self::Twice(a), Self::Float(b)) => {
                let whole = (b as i128).clamp(-(1 << 68), 1 << 68);
                a.cmp(&(2 * whole))
                    .then_with(|| 0.0_f64.total_cmp(&(b.fract() + 0.0)))
            }
            (Self::Float(_), Self::Twice(_)) => other.order(self).reverse(),
            (Self::Float(a), Self::Float(b)) => (a + 0.0).total_cmp(&(b + 0.0)),
        }
    }

    fn median(values: &mut [Self]) -> Option<Self> {
        if values.iter().any(|v| !v.approximate().is_finite()) {
            return Some(Self::Float(f64::INFINITY));
        }
        values.sort_unstable_by(|a, b| a.order(*b));
        let mid = values.len() / 2;
        let upper = *values.get(mid)?;
        if values.len() % 2 == 1 {
            return Some(upper);
        }
        let lower = values[mid - 1];
        Some(match (lower, upper) {
            (Self::Twice(a), Self::Twice(b)) => Self::Twice((a + b) / 2),
            _ => Self::Float(lower.approximate().midpoint(upper.approximate())),
        })
    }

    fn render(self) -> String {
        if let Self::Twice(n) = self {
            let sign = if n < 0 { "-" } else { "" };
            let fraction = if n % 2 == 0 { "" } else { ".5" };
            return format!("{sign}{}{fraction}", n.abs() / 2);
        }
        let value = self.approximate();
        if !value.is_finite() {
            return "unavailable (floating-point difference out of range)".to_owned();
        }
        // Suppress floating-point noise in differences without rounding
        // small metrics to zero.
        if value == 0.0 {
            return "0".to_owned();
        }
        if !(1e-5..1e12).contains(&value.abs()) {
            return value.to_string();
        }
        format!("{value:.12}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }

    fn positive(self) -> bool {
        self.approximate().is_finite() && self.approximate() > 0.0
    }
}

impl std::ops::Sub for Metric {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::Twice(a), Self::Twice(b)) => Self::Twice(a - b),
            _ => Self::Float(self.approximate() - rhs.approximate()),
        }
    }
}

/// Each competitor's median over its results, then each against the first,
/// round by round where both hold a result: the signs, ties counted, the
/// paired count, and the median paired difference.
fn compared<T: Sample>(plan: &store::Plan, values: &[Vec<Option<T>>], lines: &mut Vec<String>) {
    for (c, competitor) in plan.competitors.iter().enumerate() {
        let mut got: Vec<T> = values[c].iter().flatten().copied().collect();
        let line = match T::median(&mut got) {
            Some(m) => format!("median {} of {}", m.render(), got.len()),
            None => "no result".to_owned(),
        };
        lines.push(format!("  {competitor}: {line}, {} planned", plan.rounds));
    }
    for c in 1..plan.competitors.len() {
        let (less, more) = T::LABELS;
        let (mut lower, mut higher, mut tied) = (0usize, 0usize, 0usize);
        let mut deltas = Vec::new();
        for (base, this) in values[0].iter().zip(&values[c]) {
            if let (Some(base), Some(this)) = (base, this) {
                match this.order(*base) {
                    std::cmp::Ordering::Less => lower += 1,
                    std::cmp::Ordering::Greater => higher += 1,
                    std::cmp::Ordering::Equal => tied += 1,
                }
                deltas.push(*this - *base);
            }
        }
        let paired = deltas.len();
        let delta = T::median(&mut deltas).map_or_else(String::new, |d| {
            format!(
                ", median paired difference {}{}",
                if d.positive() { "+" } else { "" },
                d.render()
            )
        });
        lines.push(format!(
            "  {} against {}: {less} in {lower}, {more} in {higher}, tied in {tied} of \
             {paired} paired rounds{delta}",
            plan.competitors[c], plan.competitors[0]
        ));
    }
}

/// The median, for an even count the mean of the middle two rounded toward
/// the lower, computed wide so no pair of stored walls overflows it.
fn median(values: &mut [i64]) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        return Some(values[mid]);
    }
    let sum = i128::from(values[mid - 1]) + i128::from(values[mid]);
    i64::try_from(sum.div_euclid(2)).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn metric_extremes_keep_negative_half_units_and_wide_differences() {
        use super::{Metric, Sample};

        let difference = Metric::integer(i64::MIN) - Metric::integer(u64::MAX);
        assert_eq!(difference.render(), "-27670116110564327423");
        let mut pair = [difference, Metric::integer(0)];
        assert_eq!(
            Metric::median(&mut pair).map(Sample::render).as_deref(),
            Some("-13835058055282163711.5")
        );
    }

    #[test]
    fn median_of_odd_and_even_counts() {
        assert_eq!(super::median(&mut []), None);
        assert_eq!(super::median(&mut [3, 1, 2]), Some(2));
        assert_eq!(super::median(&mut [4, 1, 3, 2]), Some(2));
        assert_eq!(super::median(&mut [-3, 0]), Some(-2));
        assert_eq!(super::median(&mut [i64::MAX, i64::MAX]), Some(i64::MAX));
    }
}
