//! A script-bench run as `brokkr sidecar` reads it (`docs/commands/measure.md`,
//! Script-bench children): one child of each selected iteration, its stored
//! evidence converted to the forms the views render, with the iteration as
//! the stream's run. The whole selection is judged before anything renders.

use crate::bench::evidence::{ChildEvidence, capture_loss, child_evidence};
use crate::bench::run_ids::RunIds;
use crate::error::DevError;
use crate::output;
use crate::output::ConsoleSession;
use crate::sidecar_fmt::Process;
use brokkr_bench_store::{IterationOutcome, RunOutcome, StoredRun};

/// One selected child of each selected iteration, its evidence converted.
pub(super) struct BenchRun {
    run: StoredRun,
    /// The run's id in its short form.
    shown: String,
    /// `--run all`.
    all: bool,
    /// The child read in each selected iteration; `None` only when the one
    /// selected iteration launched none and no `--child` was given.
    child: Option<usize>,
    /// Each selected iteration with its child's evidence, ascending.
    selected: Vec<(usize, ChildEvidence)>,
    /// The selected iterations, ascending, whatever their children.
    iterations: Vec<usize>,
}

fn children(n: usize) -> String {
    match n {
        0 => "no child".to_owned(),
        1 => "1 child".to_owned(),
        n => format!("{n} children"),
    }
}

fn outcome(outcome: &IterationOutcome) -> String {
    match outcome {
        IterationOutcome::Completed { verdict } => match verdict {
            Some(v) => format!("completed, verdict {v:?}"),
            None => "completed, verdict nil".to_owned(),
        },
        IterationOutcome::Failed { reason } => format!("failed: {reason}"),
        IterationOutcome::Interrupted => "interrupted".to_owned(),
    }
}

/// `--run`'s iterations: `all`, a number, or by default the result's
/// iteration, else the last one stored (where a run without a result
/// ended).
fn iterations(
    run: &StoredRun,
    shown: &str,
    run_arg: Option<&str>,
) -> Result<(Vec<usize>, bool), DevError> {
    let count = run.doc.iterations.len();
    match run_arg {
        Some("all") => Ok(((0..count).collect(), true)),
        Some(n) => {
            let idx: usize = n.parse().map_err(|_| {
                DevError::Usage(format!("--run: expected a number or 'all', got '{n}'"))
            })?;
            if idx >= count {
                return Err(DevError::Usage(format!(
                    "--run {idx}: bench run {shown} has {}",
                    output::count(count, "iteration")
                )));
            }
            Ok((vec![idx], false))
        }
        // Both store readers check the stored result index before selection.
        None => Ok((
            run.best_iteration
                .or_else(|| count.checked_sub(1))
                .into_iter()
                .collect(),
            false,
        )),
    }
}

/// Judge the selection whole: every selected iteration must have the child
/// asked for (or, without `--child`, exactly one), every offending iteration
/// named. A single selected iteration that launched no child, with no
/// `--child`, is an answer rather than an error.
pub(super) fn select(
    run: StoredRun,
    ids: &RunIds,
    run_arg: Option<&str>,
    child_arg: Option<usize>,
) -> Result<BenchRun, DevError> {
    let shown = ids.short(&run.doc.uuid).to_owned();
    let (iterations, all) = iterations(&run, &shown, run_arg)?;
    if let Some(c) = child_arg
        && iterations.is_empty()
    {
        return Err(DevError::Config(format!(
            "bench run {shown}: --child {c} names no child: the run attempted no iteration"
        )));
    }
    let counts: Vec<(usize, usize)> = iterations
        .iter()
        .map(|&i| (i, run.doc.iterations[i].children.len()))
        .collect();
    let lone_empty = child_arg.is_none() && counts.len() == 1 && counts[0].1 == 0;
    let offending: Vec<String> = counts
        .iter()
        .filter_map(|&(i, n)| match child_arg {
            Some(c) if c >= n => Some(format!("iteration {i} launched {}", children(n))),
            None if n == 0 && !lone_empty => Some(format!("iteration {i} launched no child")),
            None if n > 1 => Some(format!(
                "iteration {i} launched {}; pass --child N",
                children(n)
            )),
            _ => None,
        })
        .collect();
    if !offending.is_empty() {
        let what = child_arg.map_or_else(
            || "each view reads one child".to_owned(),
            |c| format!("--child {c} names no child of every selected iteration"),
        );
        return Err(DevError::Config(format!(
            "bench run {shown}: {what}: {}",
            offending.join("; ")
        )));
    }
    let child = if lone_empty || counts.is_empty() {
        None
    } else {
        Some(child_arg.unwrap_or(0))
    };
    let selected = match child {
        Some(c) => iterations
            .iter()
            .map(|&i| {
                (
                    i,
                    child_evidence(&run.doc.iterations[i].children[c].evidence, i),
                )
            })
            .collect(),
        None => Vec::new(),
    };
    Ok(BenchRun {
        run,
        shown,
        all,
        child,
        selected,
        iterations,
    })
}

/// The interval a child's declared clocks are judged against, when its boot
/// launch was stored. A negative span is no interval.
fn lifetime(child: &brokkr_bench_store::Child) -> Option<crate::sidecar::delivery::Lifetime> {
    let boot = child.boot?;
    let span = |us: i64| u64::try_from(us).ok().map(std::time::Duration::from_micros);
    Some(crate::sidecar::delivery::Lifetime {
        launch_us: boot.launch_us,
        wall: span(child.wall_us)?,
        boot: boot.interval_us.and_then(span),
    })
}

impl BenchRun {
    pub(super) fn uuid(&self) -> &str {
        &self.run.doc.uuid
    }

    /// The run's id in its short form.
    pub(super) fn shown(&self) -> &str {
        &self.shown
    }

    /// Shorten the run's id among a later read's runs.
    pub(super) fn reshorten(&mut self, ids: &RunIds) {
        self.shown = ids.short(&self.run.doc.uuid).to_owned();
    }

    /// Whether there is a child to show: `false` for a run that attempted no
    /// iteration and for one selected iteration that launched none.
    pub(super) fn has_child(&self) -> bool {
        self.child.is_some()
    }

    /// The selected iteration and child, for a single-iteration selection.
    pub(super) fn one(&self) -> Option<(usize, usize)> {
        match (self.all, self.child, self.iterations.as_slice()) {
            (false, Some(child), [iteration]) => Some((*iteration, child)),
            _ => None,
        }
    }

    /// `--run`'s answer as the views take it: one iteration, or every
    /// one.
    pub(super) fn filter(&self) -> Option<usize> {
        if self.all {
            None
        } else {
            self.iterations.first().copied()
        }
    }

    fn child_of(&self, iteration: usize) -> Option<&brokkr_bench_store::Child> {
        self.run.doc.iterations[iteration].children.get(self.child?)
    }

    /// The provenance header, on stderr: the run, then the selection and,
    /// for each selected child, how it ran.
    pub(super) fn print_header(&self, console: &ConsoleSession) {
        let doc = &self.run.doc;
        // Bench results and the sidecar header word commits and times alike.
        let commit = crate::bench::results::short_commit(&self.run);
        let started = crate::bench::results::timestamp(doc.started_unix_ms);
        let result = match &doc.outcome {
            RunOutcome::Completed => "completed".to_owned(),
            RunOutcome::Failed { reason } => format!("failed: {reason}"),
            RunOutcome::Interrupted => "interrupted".to_owned(),
        };
        console.sidecar_msg(&format!(
            "bench {} (project {})  started {started}  commit: {commit}  run {result}",
            doc.bench, doc.project
        ));
        let total = doc.iterations.len();
        if let Some(c) = self.child
            && total > 1
            && self.all
        {
            console.sidecar_msg(&format!("all {total} iterations, child {c} of each"));
        }
        for &i in &self.iterations {
            self.print_iteration(console, i);
        }
    }

    fn print_iteration(&self, console: &ConsoleSession, i: usize) {
        let doc = &self.run.doc;
        let total = doc.iterations.len();
        let iteration = &doc.iterations[i];
        let marked = if self.run.best_iteration == Some(i) {
            " (result)"
        } else {
            ""
        };
        console.sidecar_msg(&format!(
            "iteration {i} of {total}{marked}: {}",
            outcome(&iteration.outcome)
        ));
        let Some(child) = self.child_of(i) else {
            return;
        };
        let c = self.child.unwrap_or(0);
        let pid = child.pid.map_or_else(String::new, |p| format!("  PID {p}"));
        #[allow(clippy::cast_precision_loss)]
        let ms = |us: i64| format!("{:.3} ms", us as f64 / 1000.0);
        console.sidecar_msg(&format!(
            "child {c} of {}: {} {}{pid}  at +{}  wall {}",
            iteration.children.len(),
            child.program,
            child.argv.join(" "),
            ms(child.origin_offset_us),
            ms(child.wall_us),
        ));
        if let Some(message) = self.ending_message(i) {
            console.sidecar_error(&message);
        }
        if let Some(delivery) = &child.evidence.delivery {
            console.sidecar_msg(&crate::sidecar::delivery::describe(delivery));
            if let Some(clocks) = crate::sidecar::delivery::describe_clocks(delivery) {
                console.sidecar_msg(&clocks);
            }
        }
    }

    fn ending_message(&self, i: usize) -> Option<String> {
        let c = self.child?;
        let ending = &self.child_of(i)?.ending;
        if matches!(ending, brokkr_bench_store::ChildEnding::Exited { code: 0 }) {
            return None;
        }
        let reason = crate::bench::results::child_ending(ending);
        Some(format!("iteration {i}, child {c}: {reason}"))
    }

    /// What a view says when there is no child: the run attempted nothing,
    /// or its one selected iteration launched no child.
    pub(super) fn no_child_message(&self) -> String {
        match self.iterations.first() {
            None => format!("bench run {} attempted no iteration", self.shown),
            Some(i) => format!("iteration {i} launched no child"),
        }
    }

    /// The capture warnings, then which iteration is shown when the run has
    /// several.
    pub(super) fn warn_and_show(&self, console: &ConsoleSession) {
        self.warn_capture(console);
        let total = self.run.doc.iterations.len();
        if total > 1 && self.child.is_some() {
            let showing = match self.filter() {
                Some(i) => format!("iteration {i}/{total}"),
                None => format!("all {total} iterations"),
            };
            console.sidecar_msg(&format!("showing {showing} (use --run to override)"));
        }
    }

    /// Each selected child's capture warnings, one line per cause set and
    /// per clock finding, labelled with the selection that reads it.
    pub(super) fn warn_capture(&self, console: &ConsoleSession) {
        let Some(c) = self.child else {
            return;
        };
        for &(i, _) in &self.selected {
            let Some(child) = self.child_of(i) else {
                continue;
            };
            let e = &child.evidence;
            let label = format!("sidecar {} --run {i} --child {c}", self.shown);
            let mut causes = capture_loss(&e.loss).causes();
            if e.calls_overflowed {
                causes.push("more call ids arrived than the census holds".to_owned());
            }
            if !causes.is_empty() {
                console.warn(&format!(
                    "{label}: stored capture is incomplete: {}",
                    causes.join(", ")
                ));
            }
            let clock = crate::sidecar::ClockOutliers {
                count: usize::try_from(e.clock.outliers).unwrap_or(usize::MAX),
                min_us: e.clock.min_us,
            };
            if let Some(message) = clock.message(&label) {
                console.warn(&message);
            }
            if let Some(delivery) = &e.delivery {
                crate::sidecar::delivery::report(console, &label, delivery, lifetime(child));
            }
        }
    }

    fn evidence(&self, run: Option<usize>) -> impl Iterator<Item = &(usize, ChildEvidence)> {
        self.selected
            .iter()
            .filter(move |(i, _)| run.is_none_or(|r| r == *i))
    }

    /// The samples, each with its iteration.
    pub(super) fn samples(&self, run: Option<usize>) -> (Vec<crate::sidecar::Sample>, Vec<usize>) {
        let mut samples = Vec::new();
        let mut runs = Vec::new();
        for (i, e) in self.evidence(run) {
            samples.extend(e.samples.iter().cloned());
            runs.extend(std::iter::repeat_n(*i, e.samples.len()));
        }
        (samples, runs)
    }

    pub(super) fn markers(&self, run: Option<usize>) -> Vec<crate::sidecar::Marker> {
        self.evidence(run)
            .flat_map(|(_, e)| e.markers.iter().cloned())
            .collect()
    }

    pub(super) fn counters(&self, run: Option<usize>) -> Vec<crate::sidecar::Counter> {
        self.evidence(run)
            .flat_map(|(_, e)| e.counters.iter().cloned())
            .collect()
    }

    pub(super) fn sink_ends(&self, run: Option<usize>) -> Vec<crate::sidecar::StoredSinkEnd> {
        self.evidence(run)
            .flat_map(|(_, e)| e.sink_ends.iter().cloned())
            .collect()
    }

    pub(super) fn cpu_tick_hz(&self, run: usize) -> Option<std::num::NonZeroU32> {
        self.child_of(run)?.evidence.cpu_tick_hz
    }

    /// The stop marker that ended iteration `run`'s selected child.
    pub(super) fn stop(&self, run: usize) -> Option<crate::sidecar_fmt::SideStop<'_>> {
        match &self.child_of(run)?.ending {
            brokkr_bench_store::ChildEnding::StopMarker { marker, stop } => {
                Some(crate::sidecar_fmt::SideStop {
                    marker,
                    timed: stop.is_some(),
                })
            }
            _ => None,
        }
    }

    /// Iteration `run`'s host trace as its selected child sees it; `None`
    /// for an iteration stored without one, or whose `bench()` never ran.
    pub(super) fn host(&self, run: usize) -> Option<crate::sidecar_fmt::HostProjection<'_>> {
        use crate::boot_clock::BootInstant;
        let trace = self.run.doc.iterations.get(run)?.host.as_ref()?;
        let child = self.child_of(run)?;
        // Its stored launch reading, kept whether or not its end was read; a
        // child stored before the field existed falls back to the block
        // start plus its monotonic offset, which a suspend between the two
        // would shift.
        let child_zero = match child.boot {
            Some(boot) => BootInstant::decoded(boot.launch_us),
            None => {
                BootInstant::decoded(trace.block_start_us?.saturating_add(child.origin_offset_us))
            }
        };
        Some(crate::sidecar_fmt::HostProjection { trace, child_zero })
    }

    /// The process of iteration `run`'s child: its interval is known, on
    /// its boot clock when stored, else from its wall.
    pub(super) fn process(&self, console: &ConsoleSession, run: usize) -> Process {
        use crate::boot_clock::BootElapsed;
        use crate::sidecar::ChildEnd;
        let Some(child) = self.child_of(run) else {
            return Process::Sampled;
        };
        let end = child.boot.and_then(|boot| boot.interval_us).and_then(|us| {
            let interval = BootElapsed::try_decoded_us(us);
            if interval.is_none() {
                console.query_warn(&format!(
                    "iteration {run}: invalid stored boot interval {us} us, using the recorded wall time"
                ));
            }
            interval
        });
        Process::Child {
            wall_us: child.wall_us,
            end: end.map_or(ChildEnd::Wall(child.wall_us), ChildEnd::Boot),
        }
    }

    /// Refuse a `--call` no selected child knows, judged on each child's
    /// retained evidence before any view filter, and say which iterations
    /// know it only through the census of call ids (their records of it
    /// were not kept).
    pub(super) fn check_call(
        &self,
        console: &ConsoleSession,
        run: Option<usize>,
        call: &str,
    ) -> Result<(), DevError> {
        let mut known = false;
        let mut census_only = Vec::new();
        let mut overflowed = false;
        for (i, e) in self.evidence(run) {
            let retained = e.markers.iter().any(|m| m.call.as_deref() == Some(call))
                || e.counters.iter().any(|c| c.call.as_deref() == Some(call))
                || e.sink_ends.iter().any(|s| s.call == call);
            let child = self.child_of(*i);
            let seen = child.is_some_and(|c| c.evidence.calls_seen.contains(call));
            overflowed |= child.is_some_and(|c| c.evidence.calls_overflowed);
            known |= retained || seen;
            if seen && !retained {
                census_only.push(*i);
            }
        }
        if !known {
            let caveat = if overflowed {
                "; the census of call ids overflowed, so it may have arrived unrecorded"
            } else {
                ""
            };
            return Err(DevError::Config(format!(
                "--call: no call '{call}' in the selected runs{caveat}"
            )));
        }
        for i in census_only {
            console.sidecar_msg(&format!(
                "iteration {i}: call '{call}' was named by records the capture did not keep"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "bench_tests.rs"]
mod tests;
