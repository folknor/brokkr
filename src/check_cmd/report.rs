// What a `brokkr check` run's grouped green lines are built from, and the
// per-run log they are backed by.
//
// A passing run used to print one line per sweep per phase - the sweep's
// shape before each cargo run, a count after it - and a caller that runs
// `check` twenty times a session paid for all of it every time, while the
// only line it acted on was the verdict. Phases now record facts here and
// print one grouped line each when they complete. Streamed per phase rather
// than rendered once at the end: a run the watchdog kills, or one that
// panics, still shows which phases finished.
//
// Nothing is lost, only moved. The per-sweep narration (shapes, full cargo
// argv, build and fan-out times, claims) goes to the run log through
// `output::detail`, written as it happens so an incomplete run keeps
// everything up to the point it stopped.
//
// Deep lane reporters look up the active command. The watchdog's run
// handle owns their grouped output state.

/// One convention phase's green result: its name and, where it has them,
/// the counts that make the line falsifiable (a rule whose glob stopped
/// matching shows up as a shrinking number).
struct Pass {
    name: &'static str,
    counts: Option<String>,
}

#[derive(Default)]
struct TestTally {
    passed: usize,
    ignored: usize,
    filtered_out: usize,
    pkg_skipped: usize,
    /// Execution units - one cargo resolution, not one configured sweep, since
    /// a package-mode sweep runs once per package and one of them can be
    /// empty while its siblings are not - that passed having run nothing.
    empty_units: Vec<String>,
    /// (sweep, binary, wall): the slowest binary of any parallel lane.
    slowest_parallel: Option<(String, String, std::time::Duration)>,
}

#[derive(Default)]
struct Report {
    /// `Some` while the convention phases are running and collecting their
    /// passes into one line; `None` before and after, when a pass prints its
    /// own line (a pre-test script-check stage, `--textlint` selection).
    conventions: Option<Vec<Pass>>,
    test: TestTally,
    /// Distinct warning blocks with the sweeps that produced each, in
    /// first-seen order. Keyed by the whole block, never by line: a block is
    /// a diagnostic and splitting it would corrupt it.
    warnings: Vec<(String, Vec<String>)>,
}

fn with_report<R>(console: &ConsoleSession, f: impl FnOnce(&mut Report) -> R) -> Option<R> {
    let run = active_check_run()?;
    let mut guard = match run.report.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            drop(poisoned.into_inner());
            report_poisoned(console, &run);
            return None;
        }
    };
    guard.as_mut().map(f)
}

fn report_poisoned(console: &ConsoleSession, run: &CheckRun) {
    if !run.report_poison_reported.swap(true, Ordering::Relaxed) {
        console.error("check report state is poisoned; check output may be incomplete");
    }
}

/// Record a green phase. Collected into the conventions line while that
/// group is open, else printed as `<name>: ok (<counts>)` on its own.
fn phase_ok(console: &ConsoleSession, name: &'static str, counts: Option<String>) {
    let mut pending = Some(Pass { name, counts });
    with_report(console, |r| {
        if let Some(passes) = r.conventions.as_mut() {
            passes.extend(pending.take());
        }
    });
    if let Some(p) = pending {
        match &p.counts {
            Some(c) => console.run_msg(&format!("{}: ok ({c})", p.name)),
            None => console.run_msg(&format!("{}: ok", p.name)),
        }
    }
}

/// Log that `phase` had nothing to run, pairing its `started` line: without
/// it an unconfigured phase reads in the log as one that checked something.
fn phase_inert(console: &ConsoleSession, phase: Phase) {
    console.detail(&format!("phase {}: not configured", phase.as_str()));
}

fn conventions_open(console: &ConsoleSession) {
    with_report(console, |r| r.conventions = Some(Vec::new()));
}

/// Close the conventions group and print its one line. Silent when no
/// convention phase ran (all skipped or inert), and on a failing group - the
/// failing phase already printed its own detail, and the verdict names it.
fn conventions_close(console: &ConsoleSession, passed: bool, elapsed: std::time::Duration) {
    let Some(passes) = with_report(console, |r| r.conventions.take()).flatten() else {
        return;
    };
    if !passed || passes.is_empty() {
        return;
    }
    let parts: Vec<String> = passes
        .iter()
        .map(|p| match &p.counts {
            Some(c) => format!("{} ({c})", p.name),
            None => p.name.to_owned(),
        })
        .collect();
    console.run_msg(&format!(
        "{}: ok in {}",
        parts.join(", "),
        fmt_wall(elapsed)
    ));
}

fn note_tests(console: &ConsoleSession, passed: usize, ignored: usize, filtered_out: usize) {
    with_report(console, |r| {
        r.test.passed += passed;
        r.test.ignored += ignored;
        r.test.filtered_out += filtered_out;
    });
}

fn note_pkg_skipped(console: &ConsoleSession, n: usize) {
    with_report(console, |r| r.test.pkg_skipped += n);
}

fn note_empty_unit(console: &ConsoleSession, label: String) {
    with_report(console, |r| r.test.empty_units.push(label));
}

fn note_parallel_slowest(
    console: &ConsoleSession,
    sweep: &str,
    binary: &str,
    wall: std::time::Duration,
) {
    with_report(console, |r| {
        if r.test
            .slowest_parallel
            .as_ref()
            .is_none_or(|(_, _, w)| wall > *w)
        {
            r.test.slowest_parallel = Some((sweep.to_owned(), binary.to_owned(), wall));
        }
    });
}

/// Hold a warning block for the end of its phase, merged with any identical
/// block another sweep produced. Printed at once when no report is active.
fn note_warning(console: &ConsoleSession, block: &str, sweep: &str) {
    let held = with_report(console, |r| {
        match r.warnings.iter_mut().find(|(b, _)| b == block) {
            Some((_, sweeps)) => {
                if !sweeps.iter().any(|s| s == sweep) {
                    sweeps.push(sweep.to_owned());
                }
            }
            None => r.warnings.push((block.to_owned(), vec![sweep.to_owned()])),
        }
    })
    .is_some();
    if !held {
        console.warn(block);
    }
}

/// Print every held warning once, with the sweeps that produced it when more
/// than one sweep ran - `every sweep` when that is all of them, so a reader
/// can tell a property of the code from a property of one build shape.
fn flush_warnings(console: &ConsoleSession, sweeps_run: usize) {
    let held = with_report(console, |r| std::mem::take(&mut r.warnings)).unwrap_or_default();
    for (block, sweeps) in held {
        let from = if sweeps_run <= 1 {
            String::new()
        } else if sweeps.len() == sweeps_run {
            "\n  (every sweep)".to_owned()
        } else {
            format!("\n  (sweeps: {})", sweeps.join(", "))
        };
        console.warn(&format!("{block}{from}"));
    }
}

/// The test phase's grouped green line.
fn print_test_line(console: &ConsoleSession, sweeps_run: usize, elapsed: std::time::Duration) {
    let Some(t) = with_report(console, |r| std::mem::take(&mut r.test)) else {
        return;
    };
    let mut extra = String::new();
    if t.ignored > 0 {
        extra.push_str(&format!(", {} ignored", t.ignored));
    }
    if t.filtered_out > 0 {
        extra.push_str(&format!(", {} filtered out", t.filtered_out));
    }
    if t.pkg_skipped > 0 {
        extra.push_str(&format!(", {} pkg-skipped", t.pkg_skipped));
    }
    let mut detail = vec![output::count(sweeps_run, "sweep")];
    if let Some((sweep, binary, wall)) = &t.slowest_parallel {
        detail.push(format!(
            "slowest parallel binary {binary} {} in {sweep}",
            output::format_duration(*wall)
        ));
    }
    // Named, never folded into the total: a lane that validated nothing is
    // invisible behind thousands of tests from its siblings.
    if !t.empty_units.is_empty() {
        detail.push(format!("no tests ran in {}", t.empty_units.join(", ")));
    }
    console.run_msg(&format!(
        "test: {} passed{extra} ({}) in {}",
        t.passed,
        detail.join("; "),
        fmt_wall(elapsed)
    ));
}

/// Log a sweep's shape and full cargo argv, and show it as the status. Under
/// `--commands` the argv also prints, before the run, exactly as it always
/// did; otherwise a green run prints nothing for it - the shape is config
/// plus invocation, identical run to run, and a failing sweep reprints it.
fn announce_sweep(
    console: &ConsoleSession,
    line_shape: &str,
    command: Option<&str>,
    commands: bool,
) {
    console.detail(line_shape);
    if let Some(cmd) = command {
        cargo_line(console, commands, cmd);
    }
    console.status(line_shape);
}

/// A cargo invocation about to run: printed under `--commands`, logged always.
fn cargo_line(console: &ConsoleSession, commands: bool, line: &str) {
    if commands {
        console.run_msg(line);
    } else {
        console.detail(line);
    }
}

/// Holds a check's report and status line open. Dispatch owns the run log.
struct RunScope {
    console: ConsoleSession,
    run: Arc<CheckRun>,
}

impl RunScope {
    fn begin(console: &ConsoleSession) -> Result<Self, DevError> {
        let run = active_check_run()
            .ok_or_else(|| DevError::Internal("check started without its watchdog".into()))?;
        {
            let mut report = run
                .report
                .lock()
                .map_err(|_| DevError::Build("check report state is poisoned".into()))?;
            if report.is_some() {
                return Err(DevError::Build(
                    "a check report is already active in this process".into(),
                ));
            }
            *report = Some(Report::default());
        }
        console.enable_status_line();
        Ok(Self {
            console: console.clone(),
            run,
        })
    }
}

impl Drop for RunScope {
    fn drop(&mut self) {
        let console = &self.console;
        console.disable_status_line();
        match self.run.report.lock() {
            Ok(mut report) => {
                report.take();
            }
            Err(poisoned) => {
                poisoned.into_inner().take();
                report_poisoned(console, &self.run);
            }
        }
    }
}

/// A placement guess is disclosed once per sweep in a watched command.
pub(crate) fn first_rustdoc_guess_notice(label: &str) -> bool {
    active_check_run().is_none_or(|run| {
        run.rustdoc_guesses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(("placement guess", label.to_owned()))
    })
}

/// An inexact cfg reading of a sweep's rustflags is disclosed once per sweep
/// in a watched command, apart from the placement guess.
pub(crate) fn first_cfg_reading_notice(label: &str) -> bool {
    active_check_run().is_none_or(|run| {
        run.rustdoc_guesses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(("cfg reading", label.to_owned()))
    })
}
