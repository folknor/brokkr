//! `parallel = { budget = N }` execution: the sweep's test binaries run at the
//! same time instead of one after another.
//!
//! THE FLOOR THIS DISSOLVES. cargo runs each test binary sequentially, and
//! `--test-threads` parallelizes only *within* a binary. So a sweep's wall time
//! has a hard floor at the sum, over binaries, of each binary's slowest test -
//! and no amount of `test_threads` moves it, which is why a project that has
//! already tuned threads sees 8 and 16 measure identically. The clearest waste
//! is a single-test binary contributing its whole duration because it has
//! nobody to overlap with. Running the binaries concurrently collapses that sum
//! to a maximum.
//!
//! THE BUDGET COUNTS TESTS, NOT BINARIES, and that is the whole design of the
//! key. Binaries times threads is the real in-flight count: seven binaries at
//! `test_threads = 8` is fifty-six concurrent tests, which on any ordinary box
//! is slower than the merged-binary figure the lane is chasing, not faster. A
//! key naming concurrent *binaries* would let a config ask for that while
//! looking like it asked for seven. The number a project has already tuned is
//! the total, so the total is what the key takes: each binary claims a slice of
//! the budget and runs under a matching `--test-threads`.
//!
//! Slices are proportional to serial duration (see `binary_timings::allocate`),
//! handed out largest-binary-first. Proportional rather than
//! `min(test count, budget)`
//! because that obvious rule silently defeats the whole lane: a binary holding
//! at least `budget` tests claims the entire pool and runs alone, so a
//! workspace whose binaries each hold more tests than the budget never fans
//! out at any sane setting. Measured on a 35-binary tree before it was fixed.
//!
//! WHAT THIS DOES NOT DO IS ISOLATE. Tests within one binary still share a
//! process, deliberately: a shared-process parallel lane is the only place the
//! process-global-state class (two tests contending over a global logger and a
//! shared capture buffer) is visible at all, and `isolation = "process"`
//! dissolves that contention along with the bug's visibility. This lane keeps
//! the detector.
//!
//! What it ADDS is exposure to MACHINE-global state. Several binaries at once
//! is several processes at once, so a per-machine singleton - a daemon holding
//! an instance lock, a fixed socket path, a shared state dir - becomes
//! contended where a sequential lane never showed it. That class arrives as
//! FLAKES rather than as clean failures, which is the thing most likely to get
//! this lane blamed for a defect it merely exposed.
//!
//! There is deliberately NO per-entry serial-group key for that, because the
//! sweep list already composes: `[[check]]` entries run strictly one after
//! another (see `run_test_phase`'s loop, `test_phase.rs`), so a second entry with no `parallel`
//! key IS the serial lane. Enumerate the parallel side with `tests` and leave
//! the complement unfiltered, never the reverse - a binary added later then
//! shows up serial and slow rather than parallel and flaky, and a STALE name in
//! the enumerated list is a hard cargo error (`no test target named X`, globs
//! included) rather than a silent shrink. The partition is total by
//! construction on both sides; the coverage gate is a third line of defence,
//! not the first.

// THE FAN-OUT EXECUTES THE PREBUILT BINARIES DIRECTLY. The lane's
// preparation (prepare.rs) prebuilds once with the sweep's whole selection
// and lists every binary; the lane then runs each enumerated test executable
// itself, with the libtest argv - it never re-enters cargo. The
// previous shape (`cargo test -p <pkg> --test <t>` per binary) was
// structurally unsound: cargo's feature resolution follows the ROOT UNIT SET,
// not just the package selection, so a `-p`-scoped re-entry could resolve
// shared dependencies with different features than the sweep-wide prebuild
// (measured: hyper losing its `server` feature under `-p <daemon>`, one lone
// rustc serialized on the build lock for five minutes where the warm sweep
// takes fourteen seconds). Direct execution makes graph identity a
// non-question: the executable the prebuild emitted IS what runs, for every
// selection shape - which is what makes `parallel` legal on sweeps carrying
// `test_exclude_packages`, the selection the old re-entry could not fan out.
//
// Cargo does more than exec a test binary, though: it launches it with a cwd
// and environment contract (package-root cwd, loader path, `[env]` config,
// build-script environment, CARGO_PKG_*, runtime CARGO_BIN_EXE_*). `DirectRuntime`
// (direct_runtime.rs) reconstructs that contract from cargo metadata and the
// prebuild's own artifact stream; a configured target runner - a wrapper
// direct execution would silently bypass - refuses the lane at resolution
// time.
//
// A serial lane is this lane with one binary at a time ([`Fan::OneByOne`]).

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::report::{failing_command, report_uncaptured_stderr};
use super::selection::{Attempt, ReproLine, ResolutionRun};
use super::{
    AllocInput, DirectRuntime, JournalRecord, LaneTap, Observed, PreparedBinary, PreparedLane,
    StreamOrigin, TerminationCause, TerminationScope, TestBinary, TestTiming, allocate,
    announce_sweep, describe_sweep, note_empty_unit, note_parallel_slowest, note_tests,
    runtime_budget, stop_cause, timings_load, timings_record_now,
};
use crate::error::DevError;
use crate::output::{self, CapturedOutput, ConsoleSession};
use crate::profile::PlannedSweep;
use crate::test_runner::{self, Budget, HungTest, LaneVerdict, effective_test_threads};

/// One binary's finished run, buffered so concurrent binaries cannot
/// interleave their output into an unreadable braid.
struct BinaryRun {
    /// `<package>/<target>`, the label a failure is reported under.
    label: String,
    /// The binary's measurement key in the timing store (`binary_timing_key`).
    /// The report label intentionally stays shorter.
    timing_key: String,
    /// The copy-pasteable cargo line, reprinted on failure.
    command: String,
    captured: CapturedOutput,
    hung: Option<HungTest>,
    verdict: LaneVerdict,
    /// What the run's observed events reduce to; the counts come from here.
    outcome: test_runner::ExecutionOutcome,
    completed: Vec<(String, Duration)>,
    /// `LibtestRun::uncaptured_failure`.
    uncaptured_failure: bool,
    /// Wall time for this binary. Used for the summary's critical-path line -
    /// and NOT for the next run's allocation, because wall time is a function
    /// of the slots this run granted, so feeding it back oscillates. See
    /// `binary_timings`' header.
    elapsed: Duration,
    finished_at: Option<Instant>,
    slots: u32,
    /// Never started, because an earlier binary blew its budget and the lane is
    /// stopping. Reported as such rather than counted either way.
    skipped: bool,
}

impl BinaryRun {
    /// A binary that reached the front of the queue after the lane was aborted.
    fn skipped_after_abort(resolution: &Option<String>, binary: &TestBinary) -> Self {
        Self {
            label: format!("{}/{}", binary.package, binary.target),
            timing_key: binary_timing_key(resolution, binary),
            command: String::new(),
            captured: CapturedOutput {
                // Never spawned: an exit of 0 would read as a pass; the
                // `skipped` flag and the incomplete verdict carry the truth.
                ending: crate::output::Ending::Interrupted,
                stdout: Vec::new(),
                stderr: Vec::new(),
                elapsed: Duration::ZERO,
            },
            hung: None,
            verdict: LaneVerdict::Incomplete,
            outcome: test_runner::ExecutionOutcome::default(),
            completed: Vec::new(),
            elapsed: Duration::ZERO,
            uncaptured_failure: false,
            finished_at: None,
            slots: 0,
            skipped: true,
        }
    }
}

/// The timing store's measurement key for one binary: its resolution, the
/// full cargo package id (a package name is ambiguous across sources and
/// versions) and `kind:target` (a package can hold a bin and an integration
/// test of the same name). Deliberately not the artifact hash, which changes
/// on every source edit and would cold-start every run of a dev tree. This is
/// a lookup key only: scheduling identifies a run by its plan index, so two
/// runs sharing a key both still launch.
fn binary_timing_key(resolution: &Option<String>, binary: &TestBinary) -> String {
    format!(
        "{} {} {}",
        resolution.as_deref().unwrap_or("-"),
        binary.package_id(),
        binary.label()
    )
}

/// How a lane's binaries share the machine.
#[derive(Clone, Copy)]
pub(super) enum Fan {
    /// Several at once, under one count of tests in flight.
    Budget(crate::profile::LaneBudget),
    /// One after another in plan order: the serial lane.
    OneByOne(crate::profile::Threads),
}

/// The libtest argv of a harness in a lane without a budget: the sweep's
/// filters, what was forwarded, and one test at a time unless either says
/// otherwise.
pub(super) fn harness_args(
    sweep: &PlannedSweep,
    threads: crate::profile::Threads,
    libtest_extra: &[String],
) -> Result<Vec<String>, DevError> {
    let mut args = filter_args(sweep, libtest_extra)?;
    if effective_test_threads(&args)?.is_none() {
        match threads.configured_count() {
            None => set_threads(&mut args, 1),
            // Zero leaves the count to libtest.
            Some(0) => {}
            Some(count) => set_threads(&mut args, count),
        }
    }
    Ok(args)
}

fn filter_args(sweep: &PlannedSweep, libtest_extra: &[String]) -> Result<Vec<String>, DevError> {
    test_runner::LibtestArgs::validate_passthrough(libtest_extra)?;
    let filters = sweep.lane_filters();
    let mut args = filters.libtest_args();
    args.extend(filters.name_filters());
    args.extend(libtest_extra.iter().cloned());
    Ok(args)
}

/// Ahead of a forwarded `--`, after which libtest reads every word as a
/// positional filter.
fn set_threads(args: &mut Vec<String>, threads: u32) {
    let at = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    args.insert(at, format!("--test-threads={threads}"));
}

/// The libtest argv one binary of a lane is executed with, directly - no cargo
/// half, since the fan-out runs the prebuilt executable itself.
fn direct_libtest_args(
    sweep: &PlannedSweep,
    threads: u32,
    libtest_extra: &[String],
) -> Result<Vec<String>, DevError> {
    if let Some(threads) = sweep.lane_exec().threads() {
        return harness_args(sweep, threads, libtest_extra);
    }
    let mut libtest_args = filter_args(sweep, libtest_extra)?;
    if effective_test_threads(&libtest_args)?.is_some() {
        return Err(DevError::Config(format!(
            "sweep '{}' sets `parallel.budget` and also carries a --test-threads \
             override; the budget owns per-binary thread counts. Drop the override, \
             or drop `parallel` from the [[check]] entry.",
            sweep.label
        )));
    }
    set_threads(&mut libtest_args, threads);
    Ok(libtest_args)
}

/// One planned binary of a parallel lane, with the resolution it belongs to.
struct PlannedRun<'a> {
    runtime: &'a DirectRuntime,
    resolution: &'a Option<String>,
    planned: &'a PreparedBinary,
    request: &'a ResolutionRun,
}

/// The forwarded args every binary of a lane shares.
struct DirectExtras<'a> {
    project_root: &'a Path,
    libtest_extra: &'a [String],
    config_args: &'a [String],
    /// The forwarded cargo args the prebuild carried (target selectors
    /// already applied to the plan), for each binary's reproduction line.
    cargo_extra: &'a [String],
}

/// Hold the queue through reservation. Permit returns use only the pool,
/// so the head can wait without blocking releases or letting smaller claims
/// pass. Strict order strands no slot: `allocate` rounds shares down, so every
/// claim above one slot fits at once and only one-slot claims ever wait.
fn admit<'a, T>(
    queue: &Mutex<impl Iterator<Item = (u32, T)>>,
    pool: &'a Budget,
    aborted: impl Fn() -> bool,
) -> Option<(T, Result<test_runner::BudgetPermit<'a>, DevError>)> {
    let mut pending = queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (slots, item) = pending.next()?;
    let permit = pool.acquire_until(slots, || crate::shutdown::should_unwind() || aborted());
    Some((item, permit))
}

/// Run one binary to completion, having already claimed `slots` of the
/// budget. Executes the prebuilt binary directly under the cargo launch
/// envelope. Everything the binary's stream says
/// is journaled through `tap` as it arrives, attributed to this binary.
#[allow(clippy::too_many_arguments)]
fn run_one_binary(
    console: &ConsoleSession,
    state_root: &Path,
    sweep: &PlannedSweep,
    run: &PlannedRun<'_>,
    extras: &DirectExtras<'_>,
    env_refs: &[(&str, &str)],
    slots: u32,
    tap: &LaneTap,
    abort: &test_runner::ParallelAbort,
) -> Result<BinaryRun, DevError> {
    let binary = &run.planned.binary;
    let origin = StreamOrigin::Binary {
        resolution: run.resolution.clone(),
        unit: run.planned.unit.clone(),
        one_test: None,
    };
    let args = direct_libtest_args(sweep, slots, extras.libtest_extra)?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let argv: Vec<String> = run
        .runtime
        .runner_of(&binary.executable)
        .iter()
        .chain([&binary.executable])
        .cloned()
        .collect();
    let launch = test_runner::Launch::Command {
        argv: &argv,
        doctest: false,
    };
    let libtest = test_runner::LibtestArgs::from_argv(&arg_refs)?;
    let repro_args = libtest.render();
    let (cwd, env) = run.runtime.envelope(binary, env_refs)?;
    let env_pairs: Vec<_> = env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_os_str()))
        .collect();
    let sink_origin = origin.clone();
    let sink = tap.sink(move |_| sink_origin.clone(), false);
    let started = Instant::now();
    let observe = test_runner::Observe { sink: Some(sink) };
    let run_result = test_runner::run_libtest(
        console,
        launch,
        test_runner::LibtestInvocation {
            args: libtest,
            cwd: &cwd,
            state_root,
            env: &env_pairs,
            context: test_runner::RunContext::process(),
            // Shared with every concurrent binary: the first to blow its
            // budget cancels the rest mid-flight.
            abort: Some(abort),
        },
        test_runner::Ceilings::shared_harness_with(test_runner::TEST_TIMEOUT),
        &observe,
        |_| {},
        |_| {},
    );
    if let Err(DevError::Spawn { error, .. }) = &run_result {
        tap.record(JournalRecord::SpawnFailed {
            lane: tap.lane(),
            origin,
            detail: error.to_string(),
        });
    }
    if matches!(&run_result, Err(DevError::Interrupted))
        && abort.first.get().is_some()
        && !crate::shutdown::should_unwind()
    {
        return Ok(BinaryRun::skipped_after_abort(run.resolution, binary));
    }
    let finished = run_result?;
    let finished_at = Instant::now();
    let hung = finished.hung;
    // A custom harness reports in its own way, so its exit is all there is.
    let verdict = match (
        &run.planned.unlisted,
        test_runner::lane_verdict(&finished.outcome),
    ) {
        (Some(_), LaneVerdict::Incomplete | LaneVerdict::Fail) if finished.captured.success() => {
            LaneVerdict::Pass
        }
        (Some(_), LaneVerdict::Incomplete) => LaneVerdict::Fail,
        (_, verdict) => verdict,
    };
    Ok(BinaryRun {
        label: format!("{}/{}", binary.package, binary.target),
        timing_key: binary_timing_key(run.resolution, binary),
        // Keep the effective environment out of the console and run log.
        // A sweep and its build scripts can supply credentials under any
        // name, so a diagnostic cannot safely serialize the launch envelope.
        command: ReproLine::parallel_binary(
            sweep,
            binary.selector_kind(),
            &binary.target,
            run.request,
            extras.project_root,
            extras.config_args,
            extras.cargo_extra,
            &repro_args,
        )
        .as_str()
        .to_owned(),
        captured: finished.captured,
        hung,
        verdict,
        outcome: finished.outcome,
        completed: finished.completed,
        elapsed: finished_at.duration_since(started),
        uncaptured_failure: finished.uncaptured_failure,
        finished_at: Some(finished_at),
        slots,
        skipped: false,
    })
}

/// Run one prepared sweep with its test binaries executing concurrently under
/// the entry's in-flight budget. Returns `Ok(false)` when any binary failed,
/// having already reported it.
///
/// The prebuild, the launch envelope and the listing all happened in
/// preparation (`prepare_direct`): this lane runs the binaries it was handed,
/// and the counts that drive its slot claims are the plan's.
///
/// Doctests are not reachable from this lane (they live in the `--doc`
/// pseudo-target, which has no binary to fan out over), but this is NOT where
/// that is reported: admission checks require a serial/doc-only carrier when
/// `[test] doctests = true`. A per-run warning would be printed on every green
/// run forever for a decision that only needs making once.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn run_parallel_sweep(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    sweep: &PlannedSweep,
    attempt: &Attempt,
    fan: Fan,
    prepared: &PreparedLane,
    tap: &LaneTap,
    commands: bool,
    timings: Option<&mut Vec<TestTiming>>,
) -> Result<bool, DevError> {
    // The cache domain supplies a slot count. Workers and test binaries
    // inherit affinity so a sweep keeps the CPU placement set by its caller.
    let (budget, budget_provenance) = match fan {
        Fan::Budget(budget) => {
            let (count, provenance) = budget.resolve();
            (count, provenance.clone())
        }
        // Each binary claims all of it, so they run one by one.
        Fan::OneByOne(threads) => (
            threads.configured_count().unwrap_or(1).max(1),
            String::new(),
        ),
    };
    let allocation_started = Instant::now();
    announce_sweep(
        console,
        &format!(
            "test {}: {}",
            sweep.label,
            describe_sweep(
                sweep,
                true,
                attempt.selection(),
                attempt.described_features()
            )
        ),
        None,
        commands,
    );
    let env_refs = prepared.env.refs();
    let mut binaries = Vec::new();
    for resolution in &prepared.resolutions {
        let request = attempt
            .run_for(resolution.resolution.as_deref())
            .ok_or_else(|| {
                DevError::Internal(format!(
                    "parallel sweep '{}' is missing the build request for resolution {:?}",
                    sweep.label, resolution.resolution
                ))
            })?;
        let runtime = prepared.runtime_for(&resolution.resolution)?;
        binaries.extend(resolution.binaries.iter().map(|planned| PlannedRun {
            runtime,
            resolution: &resolution.resolution,
            planned,
            request,
        }));
    }
    if prepared.resolutions.is_empty()
        && matches!(fan, Fan::OneByOne(_))
        && !test_runner::LibtestArgs::has_filter(&prepared.libtest_extra)
    {
        super::report::defer_empty_unit(
            console,
            format!("{} (no matching package targets)", sweep.label),
        );
        return Ok(true);
    }
    if binaries.is_empty() {
        return Err(DevError::Config(format!(
            "sweep '{}': its selection matched no test binaries, so nothing would run; \
             treat as a wrong-run.",
            sweep.label
        )));
    }

    // Recorded per-test costs (or test counts when there is no history) drive
    // the slot claims: a claim of one for every binary would serialize the
    // fan-out down to one test at a time per binary and give up most of the
    // win. A binary's inventory is what THIS run executes - its selection less
    // the ignored names unless the lane lifts `#[ignore]`, plus the benchmark
    // functions test mode runs once - so its cost and its count follow the
    // selection rather than whichever selection last recorded it. A binary
    // whose inventory is empty never enters the plan.
    let include_ignored = prepared.include_ignored;
    let counted: Vec<(PlannedRun<'_>, Vec<&str>)> = binaries
        .into_iter()
        .map(|b| {
            let names: Vec<&str> = b
                .planned
                .executed(include_ignored)
                .chain(&b.planned.benchmarks)
                .map(String::as_str)
                .collect();
            (b, names)
        })
        .filter(|(b, names)| !names.is_empty() || b.planned.unlisted.is_some())
        .collect();
    // The store is keyed by entry name, not the lane-qualified label, so
    // `default` and `tier1/default` share the same measurements.
    let history = timings_load(console, state_root, &sweep.label);
    let recorded = history.get(&sweep.entry_name);
    let allocation_inputs: Vec<AllocInput<'_>> = counted
        .iter()
        .map(|(run, names)| AllocInput {
            key: binary_timing_key(run.resolution, &run.planned.binary),
            names: names.clone(),
        })
        .collect();
    // By plan index, never by key: two runs sharing a measurement key are
    // still two runs to launch.
    let mut by_index: Vec<Option<PlannedRun<'_>>> =
        counted.into_iter().map(|(run, _)| Some(run)).collect();
    let claims = match fan {
        Fan::Budget(_) => allocate(&allocation_inputs, recorded, budget),
        Fan::OneByOne(_) => (0..by_index.len()).map(|index| (index, budget)).collect(),
    };
    let planned: Vec<(PlannedRun<'_>, u32)> = claims
        .into_iter()
        .filter_map(|(index, slots)| by_index.get_mut(index)?.take().map(|run| (run, slots)))
        .collect();
    if planned.is_empty() {
        // A serial lane may have binaries that hold no tests at all. Tests a
        // filter took away are another matter.
        let empty = matches!(fan, Fan::OneByOne(_))
            && sweep.lane_filters().filters.is_empty()
            && prepared.libtest_extra.is_empty();
        if empty || prepared.filtered_by_ignored {
            note_tests(console, 0, 0, 0);
            note_empty_unit(console, sweep.label.clone());
            return Ok(true);
        }
        return Err(DevError::Config(format!(
            "cargo test: zero tests ran (sweep: {}) - a profile/filter combo \
             collected no work across {} test binaries; treat as a wrong-run.",
            sweep.label, prepared.enumerated
        )));
    }

    // Preparation and any drift rebuild finished before this sweep entered
    // the allocator. History lookup and slot planning precede the fan-out.
    let allocation_elapsed = allocation_started.elapsed();
    let plan_line = format!(
        "test {}: {} {}, budget {}{} in flight (claims {}-{})",
        sweep.label,
        planned.len(),
        if planned.len() == 1 {
            "binary"
        } else {
            "binaries"
        },
        budget,
        budget_provenance,
        planned.iter().map(|(_, c)| *c).min().unwrap_or(0),
        planned.iter().map(|(_, c)| *c).max().unwrap_or(0),
    );
    console.detail(&plan_line);
    console.status(&plan_line);
    let fanout_started = Instant::now();

    let pool = Budget::new(budget);
    // A timeout cancels both running siblings and work not yet dequeued.
    let aborted = std::sync::Arc::new(std::sync::OnceLock::new());
    let extras = DirectExtras {
        project_root,
        libtest_extra: &prepared.libtest_extra,
        config_args: &prepared.env.config_args,
        cargo_extra: &prepared.cargo_extra,
    };

    // A claim is fixed for the binary's whole run, so freed slots admit only
    // queued binaries and the in-flight count decays once the queue empties.
    // Running a long binary as several processes over parts of its listing
    // was weighed and declined: it changes which tests share a process (an
    // opt-in key, a journaled per-process manifest and per-part validation),
    // and a started part still cannot widen. Smaller units are the consumer's
    // to draw - more test targets, or `harness = "nextest"`; see the sweeps
    // doc's tail section.
    // The lane owns one result slot per plan entry. Dequeuing gives a worker
    // exclusive access to that slot, and unwinding leaves earlier results in
    // place for the join to read in plan order.
    let mut runs: Vec<_> = planned.iter().map(|_| None).collect();
    let queue = Mutex::new(
        planned
            .iter()
            .zip(&mut runs)
            .enumerate()
            .map(|(index, ((run, slots), result))| (*slots, (index, run, *slots, result))),
    );
    // The lane and each binary in flight as holder activities, so `brokkr
    // lock` shows which binaries run and how many are done. Workers name the
    // lane as their parent explicitly: threads do not inherit activities.
    let lane = crate::lockfile::activity::Activity::begin(format!("parallel lane {}", sweep.label));
    let lane_handle = lane.handle();
    let finished = std::sync::atomic::AtomicU64::new(0);
    let total = planned.len() as u64;
    lane_handle.progress(0, total);
    let work = || {
        loop {
            let Some(((index, run, slots, result), claim)) =
                admit(&queue, &pool, || aborted.get().is_some())
            else {
                break;
            };
            let permit = match claim {
                Ok(permit) => Some(permit),
                Err(error) if crate::shutdown::should_unwind() => {
                    *result = Some(Err(error));
                    break;
                }
                Err(_) => None,
            };
            let out = if permit.is_none() || aborted.get().is_some() {
                Ok(BinaryRun::skipped_after_abort(
                    run.resolution,
                    &run.planned.binary,
                ))
            } else {
                let _binary = crate::lockfile::activity::Activity::begin_under(
                    &lane_handle,
                    format!(
                        "{}/{}",
                        run.planned.binary.package, run.planned.binary.target
                    ),
                );
                let abort = test_runner::ParallelAbort {
                    first: std::sync::Arc::clone(&aborted),
                    index,
                };
                let out = run_one_binary(
                    console, state_root, sweep, run, &extras, &env_refs, slots, tap, &abort,
                );
                // This binary's timeout holds back the queued ones, even when
                // its cleanup then failed. Recorded here, once, so an
                // interrupt that arrives before the join does not claim them.
                if aborted.get().is_some_and(|(first, _)| *first == index) {
                    tap.terminate(
                        TerminationScope::Lane,
                        TerminationCause::SiblingTimeout,
                        None,
                    );
                }
                out
            };
            *result = Some(out);
            let done = finished.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            lane_handle.progress(done, total);
            drop(permit);
        }
    };
    let workers = planned
        .len()
        .min(usize::try_from(budget).unwrap_or(usize::MAX));
    let worker_errors = run_parallel_workers(console, workers, &work);
    let winner = aborted.get().map(|(index, reason)| {
        let binary = &planned[*index].0.planned.binary;
        let label = format!("{}/{}", binary.package, binary.target);
        FirstTimeout {
            index: *index,
            label,
            reason,
        }
    });
    let runs: Vec<_> = runs
        .into_iter()
        .map(|result| {
            result
                .unwrap_or_else(|| Err(DevError::Internal("parallel worker left no result".into())))
        })
        .chain(worker_errors.into_iter().map(Err))
        .collect();
    record_parallel_tail(&sweep.label, budget, &runs);

    // Recorded before reporting, and for a red, aborted or interrupted sweep
    // too: every test that completed took the time it took. Per test name,
    // never `r.elapsed` (wall time moves with the grant). A test this run did
    // not complete - unselected, ignored, never started, hung, or in a binary
    // an interrupt cut off, which returns no observations - keeps its record.
    let observed: Vec<Observed> = runs
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .filter(|r| !r.skipped)
        .map(|r| Observed {
            key: r.timing_key.clone(),
            completed: r.completed.clone(),
        })
        .collect();
    timings_record_now(console, state_root, &sweep.entry_name, &observed);

    // An interrupt (or the watchdog) killed the in-flight groups and refused
    // the queued ones: the runs are not a verdict, so they are not reported.
    // What they observed is already journaled; the stop is what explains the
    // rest.
    if crate::shutdown::should_unwind() {
        tap.terminate(TerminationScope::Lane, stop_cause(), None);
        return Err(DevError::Interrupted);
    }

    report_runs(
        console,
        project_root,
        sweep,
        runs,
        winner.as_ref(),
        fanout_started,
        allocation_elapsed,
        timings,
    )
}

fn record_parallel_tail(label: &str, budget: u32, runs: &[Result<BinaryRun, DevError>]) {
    let mut finishes: Vec<_> = runs
        .iter()
        .filter_map(|result| result.as_ref().ok())
        .filter_map(|run| run.finished_at.map(|finish| (finish, run)))
        .collect();
    finishes.sort_unstable_by_key(|&(finish, _)| finish);
    let Some((finish, pole)) = finishes.pop() else {
        return;
    };
    let alone = finishes.last().map_or(pole.elapsed, |(previous, _)| {
        finish
            .saturating_duration_since(*previous)
            .min(pole.elapsed)
    });
    runtime_budget::lane_tail(
        label,
        runtime_budget::Tail {
            binary: pole.label.clone(),
            binary_us: runtime_budget::micros(pole.elapsed),
            alone_us: runtime_budget::micros(alone),
            slots: pole.slots,
            budget,
            cores: crate::cpu_topology::current().all_cores.budget,
        },
    );
}

/// Every worker drains the same queue, so a failed start leaves its work
/// available to the workers that started. The caller drains it if none start.
/// The returned errors describe panics from those workers or the caller's
/// fallback. Binary results already live in the lane's plan slots.
/// Each binary claims at least one slot, so the budget already bounds the
/// number of workers that can hold permits. Background scripts can wait for
/// a specific peer to start, so they start one worker per entry in
/// `concurrency.rs`, where grouped builds also start one worker per chain.
fn run_parallel_workers(
    console: &ConsoleSession,
    workers: usize,
    work: &(impl Fn() + Sync),
) -> Vec<DevError> {
    std::thread::scope(|scope| {
        let panicked = || DevError::Build("a parallel test binary thread panicked".into());
        let mut handles = Vec::new();
        for _ in 0..workers {
            match std::thread::Builder::new().spawn_scoped(scope, work) {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    console.warn(&format!("parallel test worker could not start: {error}"));
                    break;
                }
            }
        }
        let mut errors = Vec::new();
        if handles.is_empty()
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err()
        {
            errors.push(panicked());
        }
        for handle in handles {
            if handle.join().is_err() {
                errors.push(panicked());
            }
        }
        errors
    })
}

/// An error's message without its variant prefix, for a line that names the
/// sweep itself. `Display` leads with `build: ` / `verify: ` for those
/// variants, which inside `sweep 'x': ...` read as a second, unrelated
/// scope (`sweep 'x': build: ...`).
fn error_detail(e: &DevError) -> String {
    match e {
        DevError::Build(m)
        | DevError::Verify(m)
        | DevError::Config(m)
        | DevError::Diagnostic(m) => m.clone(),
        other => other.to_string(),
    }
}

brokkr_policy::declare! {
    pub(crate) PARALLEL_POLICIES in "src/check_cmd/parallel.rs" {
        /// How much of a signal-killed binary's stderr its failure block shows.
        const SIGNAL_STDERR_LINES: Lines(usize) = 40;
        "Signal crash stderr tail";
    }
}

/// Joining keeps plan order even when the first deadline belongs to a
/// later entry or its worker returns only a cleanup error.
struct FirstTimeout<'a> {
    index: usize,
    label: String,
    reason: &'a test_runner::TimeoutReason,
}

/// Render every binary's buffered output and decide the sweep's verdict.
///
/// Split from the fan-out above so the concurrency and the reporting can be
/// read separately; called after the join, in the plan's stable order rather
/// than in completion order, because a gate's output is diffed between runs
/// and ordering it by which binary happened to finish first makes two
/// identical red runs look different.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn report_runs(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    runs: Vec<Result<BinaryRun, DevError>>,
    winner: Option<&FirstTimeout<'_>>,
    started: Instant,
    allocation_elapsed: Duration,
    mut timings: Option<&mut Vec<TestTiming>>,
) -> Result<bool, DevError> {
    let binaries = runs.len();
    let mut passed = 0usize;
    let mut ignored = 0usize;
    let mut slowest = (String::new(), Duration::ZERO);
    let mut ok = true;
    // Set when any binary blew its budget: the lane stops rather than reporting
    // an ordinary failed sweep, and the remaining reports are still rendered
    // first so the operator sees what did run.
    let mut budget_blown = None;
    let mut skipped = 0usize;
    // Binaries whose run errored rather than reported (a spawn failure, a
    // panicked thread, a poisoned budget). Collected, not returned at once:
    // `run?` here used to abandon every later binary's report - including the
    // one that blew its budget - on the first such error, so the operator saw
    // one spawn error and none of the failures that had already run.
    let mut errors: Vec<DevError> = Vec::new();
    for (index, run) in runs.into_iter().enumerate() {
        let deciding = winner.filter(|first| first.index == index);
        let run = match run {
            Ok(run) => run,
            Err(e) => {
                ok = false;
                if let Some(FirstTimeout { label, reason, .. }) = deciding {
                    let report = console.report_errors([format!(
                        "sweep '{}' binary {label} exceeded its budget ({reason:?})",
                        sweep.label
                    )]);
                    budget_blown = Some((label.clone(), report));
                }
                errors.push(e);
                continue;
            }
        };
        if run.skipped {
            skipped += 1;
            continue;
        }
        let (observed_passed, _, observed_ignored) = run.outcome.counts();
        let completed_count = run.outcome.terminal_count();
        passed += usize::try_from(observed_passed)
            .map_err(|_| DevError::Build("observed pass count exceeds usize".into()))?;
        ignored += usize::try_from(observed_ignored)
            .map_err(|_| DevError::Build("observed ignored count exceeds usize".into()))?;
        if let Some(out) = timings.as_deref_mut() {
            for (name, elapsed) in &run.completed {
                out.push(TestTiming {
                    sweep: sweep.label.clone(),
                    name: name.clone(),
                    elapsed: *elapsed,
                });
            }
        }

        let stdout = String::from_utf8_lossy(&run.captured.stdout);
        let stderr = String::from_utf8_lossy(&run.captured.stderr);

        if run.uncaptured_failure {
            report_uncaptured_stderr(console, &sweep.label, &run.label, &stderr);
        }

        let verdict = if deciding.is_some() {
            LaneVerdict::BudgetBlown
        } else {
            run.verdict
        };
        match verdict {
            LaneVerdict::Pass => {}
            LaneVerdict::BudgetBlown => {
                let detail = run.hung.as_ref().map_or_else(
                    || "the test runner observed a timed-out execution".to_owned(),
                    |hung| test_runner::format_hung_test(hung, project_root),
                );
                let report = console.report_errors([
                    format!("sweep '{}' binary {}:", sweep.label, run.label),
                    detail,
                    failing_command(console, &run.command, ""),
                ]);
                ok = false;
                if deciding.is_some() || winner.is_none() {
                    budget_blown = Some((run.label, report));
                }
                continue;
            }
            LaneVerdict::Stopped => return Err(DevError::Interrupted),
            LaneVerdict::Fail => {
                console.error(&format!(
                    "sweep '{}' binary {} failed:",
                    sweep.label, run.label
                ));
                console.error(&failing_command(console, &run.command, ""));
                let report = test_runner::filter_test(&stdout, &stderr);
                console.error(&report.text);
                for reason in run.outcome.structural_reasons() {
                    console.error(&format!("test record: {reason}"));
                }
                // A direct launch has no cargo to print a crash line, so the
                // filter above drops stderr beside a named roster; a binary
                // ended by a signal (an abort guard, a destructor panic) said
                // why at its end. A report that replayed all of stderr has
                // the tail already, as does the one above for a failure with
                // no captured output.
                if run.outcome.signalled()
                    && !report.replays_stderr
                    && !run.uncaptured_failure
                    && let Some(tail) =
                        test_runner::signal_stderr_tail(&stderr, SIGNAL_STDERR_LINES)
                {
                    console.error(&tail);
                }
                ok = false;
                continue;
            }
            LaneVerdict::Incomplete => {
                console.error(&format!(
                    "sweep '{}' binary {} exited without a complete test observation stream; \
                     observed {completed_count} completed test(s). A binary that stops talking \
                     has not shown its tests passed - treat as a wrong-run.",
                    sweep.label, run.label
                ));
                console.error(&failing_command(console, &run.command, ""));
                ok = false;
                continue;
            }
        }
        // A passing binary prints NOTHING. Thirty-five green lines say only
        // what one summary line says, and a reader who has learned to scroll
        // past the normal case will scroll past the abnormal one too. To watch
        // one run, run it: `brokkr test <NAME>` streams its output live.
        if run.elapsed > slowest.1 {
            slowest = (run.label.clone(), run.elapsed);
        }
    }

    // Every binary that did run has spoken; now the errors. The first is
    // returned (the caller voices an `Err`'s message), so any others are
    // printed here or they would be lost. A blown budget still outranks them
    // below, since it is the verdict that stops the run.
    let mut errors = errors.into_iter();
    let first_error = errors.next();
    for extra in errors {
        console.error(&format!(
            "sweep '{}': {}",
            sweep.label,
            error_detail(&extra)
        ));
    }

    // A blown budget ends the run rather than failing a sweep. Reported after the
    // loop so every binary that did run has already spoken.
    if let Some((label, report)) = budget_blown {
        if let Some(e) = &first_error {
            console.error(&format!("sweep '{}': {}", sweep.label, error_detail(e)));
        }
        if skipped > 0 {
            console.error(&format!(
                "{skipped} binary/binaries in sweep '{}' were not started, because the lane \
                 stopped when {label} exceeded its budget",
                sweep.label
            ));
        }
        return Err(DevError::ReportedDiagnostic(report));
    }
    if let Some(e) = first_error {
        return Err(e);
    }

    // The summary carries what no other line can: the fan-out wall time,
    // allocation time, and WHICH binary was the critical path. A
    // parallel sweep finishes when its slowest binary finishes, so that name
    // is the answer to "what do I do next" - split it, or move it to the
    // serial lane, or leave it alone because it is already the floor. The
    // per-sweep line goes to the run log; the grouped test line names the
    // slowest parallel binary across every sweep.
    if ok {
        // Omitted for a single binary, where it would only restate the line's
        // own duration.
        let critical = if binaries > 1 {
            format!(
                ", slowest {} {}",
                slowest.0,
                output::format_duration(slowest.1)
            )
        } else {
            String::new()
        };
        console.detail(&parallel_summary(
            &sweep.label,
            passed,
            started.elapsed(),
            binaries,
            allocation_elapsed,
            &critical,
        ));
        note_tests(console, passed, ignored, 0);
        if binaries > 1 && sweep.lane_exec().threads().is_none() {
            note_parallel_slowest(console, &sweep.label, &slowest.0, slowest.1);
        }
        // The execution unit here is the sweep, as a cargo resolution is in
        // the serial lane: a binary listing nothing never enters the plan, and
        // an empty plan is refused as a wrong-run. What remains is a plan
        // whose binaries completed nothing between them - every listed test
        // `#[ignore]`d - which passes green and must be named, not summed.
        if passed == 0 {
            note_empty_unit(console, sweep.label.clone());
        }
    }

    Ok(ok)
}

fn parallel_summary(
    label: &str,
    passed: usize,
    fanout: Duration,
    binaries: usize,
    allocation: Duration,
    critical: &str,
) -> String {
    let unit = if binaries == 1 { "binary" } else { "binaries" };
    format!(
        "test {label}: {passed} passed in {} ({binaries} {unit}, allocation {}{critical})",
        output::format_duration(fanout),
        output::format_duration(allocation),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn summary_labels_planning_separately_from_execution() {
        assert_eq!(
            parallel_summary(
                "suite",
                2,
                Duration::from_secs(3),
                1,
                Duration::from_millis(8),
                ""
            ),
            "test suite: 2 passed in 3.0s (1 binary, allocation 8ms)"
        );
    }

    #[test]
    fn reservation_precedes_execution() {
        use std::sync::Barrier;

        let pool = Budget::new(4);
        let queue = Mutex::new([3, 1, 1, 1].into_iter().map(|slots| (slots, slots)));
        let reserved = Barrier::new(2);
        let release = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let locked = std::cell::Cell::new(false);
                let (slots, permit) = admit(&queue, &pool, || {
                    // The admission check runs under the pool lock. A second
                    // worker must still be unable to dequeue here.
                    locked.set(queue.try_lock().is_err());
                    false
                })
                .unwrap();
                let _held = permit.unwrap();
                reserved.wait();
                release.wait();
                assert!(locked.get());
                assert_eq!(slots, 3);
            });
            reserved.wait();
            let (slots, permit) = admit(&queue, &pool, || false).unwrap();
            let _small = permit.unwrap();
            let checked = std::cell::Cell::new(false);
            let blocked = pool.acquire_until(1, || checked.replace(true));
            release.wait();
            assert_eq!(slots, 1);
            assert!(matches!(blocked, Err(DevError::Interrupted)));
        });
    }

    #[test]
    fn cancellation_outlives_cleanup_failure() {
        use std::sync::{Arc, Barrier, OnceLock};

        let reserved = Barrier::new(2);
        let release = Barrier::new(2);
        let pool = Budget::new(2);
        let queue = Mutex::new([(1, ()); 3].into_iter());
        let first = Arc::new(OnceLock::new());
        let abort = test_runner::ParallelAbort {
            first: Arc::clone(&first),
            index: 0,
        };
        let claim = || admit(&queue, &pool, || first.get().is_some()).unwrap().1;
        let owner = claim().unwrap();
        let sibling = claim().unwrap();
        std::thread::scope(|scope| {
            let cleanup = scope.spawn(|| {
                let _permit = owner;
                abort.publish(&test_runner::TimeoutReason::Idle);
                reserved.wait();
                release.wait();
                Err::<(), _>(DevError::Internal("cleanup failed".into()))
            });
            reserved.wait();
            drop(sibling);
            let third = claim();
            release.wait();
            assert!(matches!(third, Err(DevError::Interrupted)));
            assert!(cleanup.join().unwrap().is_err());
        });
        assert_eq!(first.get(), Some(&(0, test_runner::TimeoutReason::Idle)));
    }

    #[test]
    fn cleanup_error_still_reports_the_deciding_timeout() {
        let console = ConsoleSession::new();
        let winner = FirstTimeout {
            index: 1,
            label: "pkg/slow".into(),
            reason: &test_runner::TimeoutReason::Idle,
        };
        let runs = vec![
            Err(DevError::Build("other binary failed".into())),
            Err(DevError::Internal("cleanup failed".into())),
        ];
        let result = report_runs(
            &console,
            Path::new("."),
            &bare_sweep(),
            runs,
            Some(&winner),
            Instant::now(),
            Duration::ZERO,
            None,
        );
        assert!(matches!(result, Err(DevError::ReportedDiagnostic(_))));
    }

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn error_detail_drops_the_variant_prefix() {
        assert_eq!(
            error_detail(&DevError::Build("spawn failed".into())),
            "spawn failed"
        );
        assert_eq!(
            error_detail(&DevError::Diagnostic("stopping".into())),
            "stopping"
        );
        assert!(error_detail(&DevError::Lock("held".into())).contains("held"));
    }

    fn bare_decl() -> crate::profile::SweepDecl {
        crate::profile::sweep_from_check_entry(&crate::config::CheckEntry {
            name: "default".into(),
            ..Default::default()
        })
        .expect("sweep resolves")
    }

    fn bare_sweep() -> PlannedSweep {
        crate::profile::PlannedSweep::from(bare_decl())
    }

    // The direct-exec argv is libtest-only: filters, the budget's thread
    // count, and the JSON format the watchdog reads - never a cargo flag.
    #[test]
    fn direct_argv_is_libtest_only_with_threads_and_json() {
        let mut sweep = bare_decl();
        sweep.lane_exec = crate::profile::LaneExec::Parallel {
            budget: crate::profile::LaneBudget::fixed(4),
        };
        sweep.filters = crate::profile::LaneFilters {
            filters: vec![
                crate::profile::Filter {
                    kind: crate::profile::FilterKind::Skip,
                    pattern: "slow_io".into(),
                    package: None,
                    origin: crate::profile::FilterOrigin::Entry("default".into()),
                },
                crate::profile::Filter {
                    kind: crate::profile::FilterKind::Only,
                    pattern: "fast_".into(),
                    package: None,
                    origin: crate::profile::FilterOrigin::Entry("default".into()),
                },
            ],
            ..Default::default()
        };
        let args = direct_libtest_args(&crate::profile::PlannedSweep::from(sweep), 3, &[]).unwrap();
        assert_eq!(args, v(&["--skip", "slow_io", "fast_", "--test-threads=3"]));
    }

    // A `--test-threads` from anywhere else is a second in-flight count; the
    // budget owns it, so it is refused, exactly as before the rewrite.
    #[test]
    fn a_foreign_test_threads_override_is_still_refused() {
        let mut parallel = bare_decl();
        parallel.lane_exec = crate::profile::LaneExec::Parallel {
            budget: crate::profile::LaneBudget::fixed(4),
        };
        let parallel = crate::profile::PlannedSweep::from(parallel);
        assert!(direct_libtest_args(&parallel, 3, &v(&["--test-threads", "2"])).is_err());
    }
}
