//! One iteration's host: what the script's builtins do, on the resource
//! protocol, with each child's sidecar evidence kept for the document.
//!
//! The iteration's owner lease covers the bound inputs, its first handles.
//! Every call is first judged by `crate::bench::policy` and then admitted
//! with the access it declared; `read()`, `write()` and `filesize()` go
//! through the same resource layer. A launch runs on a borrow, with a fresh
//! marker FIFO per child drained while the borrow's release waits for every
//! holder. A call's `stop_at` reaches the sidecar supervisor as an exact
//! marker, with a SIGTERM grace on a hotpath call so the child can write its
//! report, and its `deadline` as the wall limit, worded by [`overdue`].
//! Sidecar evidence, stderr snapshots, hotpath reports and host-trace
//! readings each draw on a run-wide [`Budget`]. The host trace
//! (`crate::bench::host_trace`) is read around each sample.

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::PREVIEW_BYTES;
use crate::bench::evidence;
use crate::bench::external::{self, ResolvedProgram};
use crate::bench::host_trace;
use crate::bench::lua::{self, Abort, CallOptions, CallOutcome, HandleRef, Word};
use crate::bench::policy::{Calls, Declared};
use crate::bench::resources::{self, Handle, Resources};
use crate::bench::store;
use crate::child_env::{
    HOTPATH_METRICS_SERVER_OFF_ENV, HOTPATH_OUTPUT_FORMAT_ENV, HOTPATH_OUTPUT_PATH_ENV,
    MARKER_FIFO_ENV,
};
use crate::error::DevError;
use crate::launch::probed::Program;
use crate::output::child::Ending;
use crate::process::spawn::{ChildPolicy, ExactSpawnError, ReservedChild};

/// `since()`'s answers for one run: the commit under test, the live repo
/// that knows every commit, and each sha's answer once asked.
pub(super) struct Since {
    repo: PathBuf,
    under_test: crate::git::Commit,
    answers: BTreeMap<String, bool>,
}

impl Since {
    pub(super) fn new(repo: &Path, under_test: crate::git::Commit) -> Self {
        Self {
            repo: repo.to_path_buf(),
            under_test,
            answers: BTreeMap::new(),
        }
    }

    /// The same commit and repo with no answers yet: what stands in while
    /// this one is lent to a hook.
    pub(super) fn blank(&self) -> Self {
        Self::new(&self.repo, self.under_test.clone())
    }

    /// Whether the commit under test descends from `sha` (or is it). The sha
    /// is resolved first, so one git cannot name is an error, never a no.
    pub(super) fn ask(&mut self, console: &ConsoleSession, sha: &str) -> Result<bool, Abort> {
        if let Some(answer) = self.answers.get(sha) {
            return Ok(*answer);
        }
        // A git the stop ended or refused is the stop's, not a failure;
        // every other error keeps its meaning, a stop racing it or not.
        let failed = |e: DevError| match e {
            DevError::Spawn { error, .. } if error.kind() == std::io::ErrorKind::Interrupted => {
                Abort::Interrupted
            }
            DevError::Interrupted => Abort::Interrupted,
            e => Abort::Failed(format!("since({sha:?}): {e}")),
        };
        let ancestor = crate::git::resolve_commit(console, &self.repo, sha).map_err(failed)?;
        stopping()?;
        let answer = crate::git::is_ancestor(console, &self.repo, &ancestor, &self.under_test)
            .map_err(failed)?;
        self.answers.insert(sha.to_owned(), answer);
        Ok(answer)
    }
}

/// What an iteration runs with.
pub(super) struct IterationSetup<'a> {
    pub(super) script: &'a lua::Script,
    /// `bench()`'s arguments; their handles index `inputs` in order.
    pub(super) args: &'a lua::Args,
    /// The bound file params' paths, the iteration's inputs.
    pub(super) inputs: &'a [PathBuf],
    pub(super) inputs_held: Option<&'a crate::reservations::ReadHold>,
    /// `config()`'s table.
    pub(super) config: Arc<lua::Value>,
    /// The snapshot used by calls without `program`.
    pub(super) program: &'a Program,
    /// The live project root, every child's working directory.
    pub(super) cwd: &'a Path,
    /// Where the children's marker FIFOs are made.
    pub(super) state_root: &'a Path,
    /// Where the iteration's directory goes.
    pub(super) container: &'a Path,
    pub(super) index: usize,
    pub(super) since: Since,
    pub(super) measurement: store::Measurement,
    /// What the run may still keep.
    pub(super) budget: Budget,
    /// The run so far: its uuid, project and bench name the cell cursor.
    pub(super) run: &'a store::RunDocument,
    /// The pinned trim helper when this arm's `fstrim()` answered true: each
    /// iteration then syncs and trims its scratch filesystem after its
    /// cursor is written and before its trace starts and `bench()` runs.
    pub(super) fstrim: Option<&'a crate::fstrim::Helper>,
}

/// What a reset needs of the iteration: where it trims through, and what
/// admission recorded of it.
pub(super) struct ResetTarget<'a> {
    container: &'a Path,
    dir: &'a Path,
    /// `(st_dev, st_ino)` of `dir` as the lease recorded it.
    identity: (u64, u64),
    /// Why this iteration's in-progress cursor, which is what names a reset
    /// that is killed, was not written; `None` when it was.
    cursor_error: Option<&'a host_trace::CursorStartError>,
}

/// The first other `.brokkr-iteration-` entry in the container, read
/// through the pinned descriptor `container`, names compared as bytes;
/// `None` once the listing is exhausted. A listing that fails, or an entry
/// that does not read, is an error, never a pass.
fn retained_iterations(
    container: &OwnedFd,
    own: &std::ffi::OsStr,
) -> Result<Option<std::ffi::OsString>, String> {
    use std::os::unix::ffi::OsStrExt as _;
    let at = format!("/proc/self/fd/{}", container.as_raw_fd());
    let entries = std::fs::read_dir(&at).map_err(|e| format!("cannot list the container: {e}"))?;
    for entry in entries {
        let name = entry
            .map_err(|e| format!("cannot list the container: {e}"))?
            .file_name();
        if name != own
            && name
                .as_bytes()
                .starts_with(crate::reservations::ITERATION_DIR_PREFIX.as_bytes())
        {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Sync and trim the filesystem holding the iteration directory, which
/// must be the admitted inode on the container's filesystem: what the reset
/// record holds, completed or not. A refusal of brokkr's own (no cursor to
/// name it, another iteration's directory still in the container, a
/// directory replaced since admission, another filesystem, no hold) is a
/// record with `refused` set and no stage run. The flag says whether the
/// reset was interrupted, read from the helper's ending rather than from
/// the stored text.
fn reset_iteration(
    console: &ConsoleSession,
    helper: &crate::fstrim::Helper,
    at: &ResetTarget<'_>,
) -> (store::Reset, bool) {
    let boot = |boundary: &str| match crate::boot_clock::BootInstant::now() {
        Ok(now) => Some(now.as_us()),
        Err(error) => {
            console.detail(&format!(
                "reset {boundary} not stamped: the boot clock could not be read: {error}"
            ));
            None
        }
    };
    let started = boot("start");
    let refused = |why: String| store::Reset {
        procedure: store::RESET_TRIM_V1.to_owned(),
        path: at.dir.display().to_string(), // display-contract: stored reset path
        target: None,
        fsid: None,
        lock_seen: false,
        sync: store::ResetStage::Unreported,
        trim: store::ResetStage::Unreported,
        reported_bytes: None,
        refused: Some(why),
        malformed: None,
        output_cut: false,
        reap_unconfirmed: false,
        ending: "not started".to_owned(),
        completed: false,
        started_us: started,
        ended_us: boot("end"),
    };
    let refuse = |why: String| (refused(why), false);
    if let Some(error) = at.cursor_error {
        // Stored text: absolute paths, whatever the console's mode.
        let cause = crate::output::with_absolute_paths(|| error.to_string());
        return refuse(format!(
            "the cell cursor could not be written, so a trim killed now would go unnamed \
             ({cause})"
        ));
    }
    let container_path =
        crate::output::with_absolute_paths(|| crate::output::path(at.container).to_string());
    let open_container = || {
        crate::output::with_absolute_paths(|| crate::fstrim::open_target(at.container))
    };
    let container = match open_container() {
        Ok(container) => container,
        Err(why) => return refuse(why),
    };
    // Blocks another iteration's directory still holds are not free to
    // trim: a reset over them would not be the reset it records.
    let own = at.dir.file_name().unwrap_or_default();
    match retained_iterations(&container.dir, own) {
        Err(why) => return refuse(why),
        Ok(Some(retained)) => {
            return refuse(format!(
                "an earlier iteration's directory is still in {container_path}: {}; its blocks \
                 are not free to trim (brokkr clean reclaims it once nothing holds it)",
                crate::output::path(Path::new(&retained))
            ));
        }
        Ok(None) => {}
    }
    // The iteration as the scanned container holds it, so the directory
    // trimmed through sits in the container whose entries were checked.
    let target = match crate::output::with_absolute_paths(|| {
        crate::fstrim::open_target_at(&container.dir, own, at.dir)
    }) {
        Ok(target) => target,
        Err(why) => return refuse(why),
    };
    match open_container() {
        Ok(now) if (now.dev, now.ino) == (container.dev, container.ino) => {}
        Ok(_) => {
            return refuse(format!(
                "{container_path} was replaced while the trim was being prepared"
            ));
        }
        Err(why) => return refuse(why),
    }
    if (target.dev, target.ino) != at.identity {
        return refuse("the iteration directory was replaced since it was admitted".to_owned());
    }
    if container.dev != target.dev {
        return refuse(format!(
            "the iteration directory is not on the scratch filesystem of {container_path}"
        ));
    }
    let hold = match crate::lockfile::live_hold() {
        Some(hold) => hold,
        None => return refuse("no brokkr lock is held to trim under".to_owned()),
    };
    match crate::fstrim::trim(console, helper, &target.dir, &hold) {
        Ok(trim) => (
            trim.to_reset(at.dir, started, boot("end")),
            trim.interrupted(),
        ),
        Err(DevError::Interrupted) => (
            store::Reset {
                ending: "interrupted".to_owned(),
                ..refused("stopped before the helper started".to_owned())
            },
            true,
        ),
        Err(error) => refuse(error.to_string()),
    }
}

/// An iteration that could not be admitted: no trace, reset or sample.
fn unadmitted(container: &Path, error: &DevError) -> store::Iteration {
    store::Iteration {
        outcome: store::IterationOutcome::Failed {
            reason: crate::output::with_absolute_paths(|| {
                format!(
                    "the iteration could not be admitted at {}: {error}",
                    crate::output::path(container)
                )
            }),
        },
        wall_us: None,
        record: None,
        children: Vec::new(),
        host: None,
        reset: None,
    }
}

/// The console line for a completed reset.
fn announce_reset(console: &ConsoleSession, index: usize, container: &Path, reset: &store::Reset) {
    console.bench_msg(&format!(
        "iteration {}: trimmed {}{}",
        index + 1,
        crate::output::path(container),
        reset
            .reported_bytes
            .map(|b| format!(", FITRIM reported {}", crate::output::format_bytes(b)))
            .unwrap_or_default()
    ));
}

/// The sample, or none when the reset failed: a reset that did not
/// complete ends the iteration before its chunk or `bench()` runs, and its
/// directory is released and its cursor ended all the same.
fn sample_unless_reset_failed(
    script: &lua::Script,
    args: &lua::Args,
    host: IterationHost,
    reset_failed: bool,
) -> (lua::Sample, IterationHost) {
    if !reset_failed {
        let console = host.console.clone();
        return lua::run_sample(&console, script, args, host);
    }
    (
        lua::Sample {
            outcome: lua::SampleOutcome::Failed(String::new()),
            wall: None,
            record: None,
            modules: BTreeSet::new(),
        },
        host,
    )
}

/// How an iteration whose reset did not complete ends, before `bench()`.
fn reset_outcome(reset: &store::Reset, interrupted: bool) -> Option<store::IterationOutcome> {
    if reset.completed {
        return None;
    }
    if interrupted || crate::shutdown::should_unwind() {
        return Some(store::IterationOutcome::Interrupted);
    }
    let why = match (&reset.refused, &reset.malformed) {
        (Some(why), _) => why.clone(),
        (None, Some(line)) => format!("unreadable helper output at {line:?}"),
        (None, None) => {
            let stage = |name: &str, s: &store::ResetStage| match s {
                store::ResetStage::Ok { .. } => format!("{name} ok"),
                store::ResetStage::Failed { errno } => format!(
                    "{name} failed: {}",
                    std::io::Error::from_raw_os_error(*errno)
                ),
                store::ResetStage::Unreported => format!("{name} unreported"),
            };
            format!(
                "{}, {} ({})",
                stage("sync", &reset.sync),
                stage("trim", &reset.trim),
                reset.ending
            )
        }
    };
    Some(store::IterationOutcome::Failed {
        reason: format!("fstrim: {why}"),
    })
}

/// What a run may still keep of its evidence, spent across its
/// iterations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Budget {
    /// Hotpath report bytes, as the store serializes them.
    pub(super) reports: usize,
    /// Raw stderr tail bytes.
    pub(super) stderr: usize,
    /// Periodic host readings.
    pub(super) host_readings: usize,
    /// Samples, FIFO records and call-id entries kept across children.
    sidecar: store::SidecarCounts,
}

impl Budget {
    /// A whole run's.
    pub(super) const RUN: Self = Self {
        reports: RUN_REPORT_BYTES,
        stderr: store::STDERR_RUN_BYTES,
        host_readings: crate::bench::host_trace::RUN_READINGS,
        sidecar: store::SidecarCounts::RUN,
    };
}

crate::policy::declare! {
    BENCH_HOST_POLICIES in "src/bench/runner/host.rs" {
        /// How long a call marked `hotpath` and stopped at its `stop_at` marker has,
        /// from the one SIGTERM, to exit and write its report before its process
        /// group is SIGKILLed.
        const STOP_REPORT_GRACE: Seconds = 30;
        "Bench child report stop grace";
        /// The most one hotpath report may hold.
        pub(super) const REPORT_BYTES: Bytes(usize) = 16 * 1024 * 1024;
        "Bench per-child report cap";
        /// The most every report of a run may hold together as the store
        /// serializes them: half the 256 MiB a results server takes in one
        /// publication, which bounds the reports, not the whole run.
        pub(super) const RUN_REPORT_BYTES: Bytes(usize) = 128 * 1024 * 1024;
        "Bench run-wide report cap";
    }
}

const _: () = {
    assert!(REPORT_BYTES <= RUN_REPORT_BYTES);
    assert!(RUN_REPORT_BYTES as u64 <= store::wire::MAX_REQUEST_BYTES / 2);
};

/// Observe an existing obstacle without creating or reserving anything.
pub(super) fn container_obstacle(container: &Path) -> Option<String> {
    use std::io::ErrorKind::NotFound;

    let mut path = container;
    let why = loop {
        match path.metadata() {
            Ok(metadata) if metadata.is_dir() => return None,
            Ok(_) => break "the path names a non-directory".to_owned(),
            Err(error) if error.kind() == NotFound => {
                // A missing component can be created. A dangling link at
                // that component blocks creation, even above the container.
                match path.symlink_metadata() {
                    Ok(meta) if meta.is_symlink() => {
                        break format!("{} is a dangling symlink", crate::output::path(path));
                    }
                    Ok(_) => return None,
                    Err(error) if error.kind() == NotFound => path = path.parent()?,
                    Err(error) => break error.to_string(),
                }
            }
            Err(error) => break error.to_string(),
        }
    };
    Some(format!(
        "bench iteration container {} is blocked in the current filesystem: {why}",
        crate::output::path(container)
    ))
}

#[test]
fn a_container_check_observes_obstacles_without_preparing_scratch() -> Result<(), DevError> {
    let root = crate::test_scratch::scratch("bench_host", "container_obstacle");
    let scratch = root.join("scratch");
    let container = scratch.join("bench-iterations");
    assert_eq!(container_obstacle(&container), None);
    assert!(!scratch.exists());

    std::fs::write(&scratch, b"parent is a file")?;
    assert!(container_obstacle(&container).is_some());
    assert!(container_obstacle(&scratch).is_some_and(|why| why.contains("non-directory")));
    assert_eq!(std::fs::read(&scratch)?, b"parent is a file");

    std::fs::remove_file(&scratch)?;
    std::fs::create_dir_all(&container)?;
    assert_eq!(container_obstacle(&container), None);
    Ok(())
}

/// Create the iteration's directory and admit its owner lease.
fn open_resources(
    console: &ConsoleSession,
    container: &Path,
    inputs: &[PathBuf],
    inputs_held: Option<&crate::reservations::ReadHold>,
) -> Result<Resources, DevError> {
    // The iteration owns the outputs, scratch and spools on this filesystem.
    // Its children can choose other paths at runtime.
    crate::output::with_absolute_paths(|| {
        crate::disk_gate::check_paths(console, &[("bench iteration storage", container)])
    })?;
    std::fs::create_dir_all(container)?;
    Resources::open(console, container, inputs, inputs_held)
}

/// The iteration's result when its directory could not be admitted.
fn unadmitted_result(
    container: &Path,
    error: &DevError,
    since: Since,
    budget: Budget,
) -> (store::Iteration, Since, Budget, BTreeSet<String>) {
    (unadmitted(container, error), since, budget, BTreeSet::new())
}

/// Run one iteration: its owner lease, a fresh Lua state, the sample, the
/// release. Returns the document's iteration, the `since` answers, the
/// budget left and the library modules the sample asked for.
#[allow(clippy::too_many_lines)] // One iteration in its order: admit, reset, sample, release.
pub(super) fn run_iteration(
    console: &ConsoleSession,
    setup: IterationSetup<'_>,
) -> (store::Iteration, Since, Budget, BTreeSet<String>) {
    let since = setup.since;
    let budget = setup.budget;
    // Builds can prepare scratch, and its lease conflicts can change.
    // The real creation and admission therefore use the path at iteration time.
    let resources = match open_resources(console, setup.container, setup.inputs, setup.inputs_held)
    {
        Ok(resources) => resources,
        Err(error) => return unadmitted_result(setup.container, &error, since, budget),
    };
    let dir = resources.dir().to_path_buf();
    let identity = resources.dir_identity();
    let (trace, reset) = TraceStart::begin(
        console,
        setup.container,
        host_trace::cell(
            &setup.run.uuid,
            &setup.run.project,
            &setup.run.bench,
            setup.index,
        ),
        budget.host_readings,
        |cursor_error| match setup.fstrim {
            // A reset's refusal carries the cursor error into its record.
            Some(helper) => Some(reset_iteration(
                console,
                helper,
                &ResetTarget {
                    container: setup.container,
                    dir: &dir,
                    identity,
                    cursor_error,
                },
            )),
            None => {
                if let Some(error) = cursor_error {
                    console.warn(&format!(
                        "{}/{} run {} iteration {}: {error}",
                        setup.run.project,
                        setup.run.bench,
                        setup.run.uuid,
                        setup.index + 1
                    ));
                }
                None
            }
        },
    );
    let (reset, reset_interrupted) = reset.map_or((None, false), |(r, i)| (Some(r), i));
    let reset_failed = reset
        .as_ref()
        .and_then(|reset| reset_outcome(reset, reset_interrupted));
    if let Some(reset) = reset.as_ref().filter(|r| r.completed) {
        announce_reset(console, setup.index, setup.container, reset);
    }
    // The inputs are the first handles, in order, as the args' handles
    // index them.
    let calls = Calls::new(resources.inputs().to_vec());
    let host = IterationHost {
        console: console.clone(),
        resources: Some(resources),
        calls,
        config: setup.config,
        program: setup.program.clone(),
        cwd: setup.cwd.to_path_buf(),
        state_root: setup.state_root.to_path_buf(),
        block_start: None,
        block_start_boot: None,
        children: Vec::new(),
        stages: BTreeMap::new(),
        budget,
        since,
    };
    let (sample, mut host) =
        sample_unless_reset_failed(setup.script, setup.args, host, reset_failed.is_some());
    let (observed, release_completed) = trace.finish(console, &mut host, setup.index);
    // A stop pending at the end of the iteration interrupts it whatever the
    // sample said: a completed block ran under it, and a failure may be the
    // stop's own doing (a git call or a child it cut short).
    let mut profile_failed = false;
    let outcome = match sample.outcome {
        _ if crate::shutdown::should_unwind() => store::IterationOutcome::Interrupted,
        _ if reset_failed.is_some() => reset_failed
            .clone()
            .unwrap_or(store::IterationOutcome::Interrupted),
        // A trimmed iteration that kept its directory leaves blocks the next
        // trim cannot free: it fails, so no trimmed run completes over it.
        lua::SampleOutcome::Completed(_) if reset.is_some() && !release_completed => {
            store::IterationOutcome::Failed {
                reason: "fstrim: the iteration directory was not released, so the next \
                         iteration's trim would not free its blocks"
                    .to_owned(),
            }
        }
        lua::SampleOutcome::Completed(verdict) => {
            match profile_failure(setup.measurement, &host.children) {
                // A completed sample under --hotpath fails here, its children
                // and their captures stored as they came.
                Some(reason) => {
                    profile_failed = true;
                    store::IterationOutcome::Failed { reason }
                }
                None => store::IterationOutcome::Completed { verdict },
            }
        }
        lua::SampleOutcome::Failed(reason) => store::IterationOutcome::Failed { reason },
        lua::SampleOutcome::Interrupted => store::IterationOutcome::Interrupted,
    };
    // A record extracted is kept when only the --hotpath requirement failed
    // the iteration: it is the script's account of what it saw.
    let keep = profile_failed || matches!(outcome, store::IterationOutcome::Completed { .. });
    let record = if keep { sample.record } else { None };
    (
        store::Iteration {
            outcome,
            wall_us: sample
                .wall
                .map(|w| i64::try_from(w.as_micros()).unwrap_or(i64::MAX)),
            record,
            children: host.children,
            host: observed,
            reset,
        },
        host.since,
        host.budget,
        sample.modules,
    )
}

/// What an admitted iteration observed of the host before `bench()`: the
/// device, the cursor it found and replaced with its own in-progress one,
/// and its start reading.
struct TraceStart {
    device: Option<store::Device>,
    cell: store::Cell,
    /// Held through release; `None` when no cursor could be opened.
    cursor: Option<host_trace::CellCursor>,
    previous: Option<store::Cursor>,
    cursor_written: bool,
    /// `None` when the boot clock could not be read.
    start: Option<store::Reading>,
    sampler: host_trace::Sampler,
}

impl TraceStart {
    /// After `bench()`: stop sampling, read the end, release the
    /// iteration's directory, read again and record this cell's end. Returns
    /// the trace, when it validates, and whether the release completed.
    fn finish(
        self,
        console: &ConsoleSession,
        host: &mut IterationHost,
        index: usize,
    ) -> (Option<store::HostTrace>, bool) {
        let (readings, capped) = self.sampler.finish(console);
        // The boot-clock end records the observation after Lua record
        // extraction and sampler shutdown. An exact Lua return timestamp
        // would need its own field in the versioned run document.
        let end = host_trace::read(self.device.as_ref());
        host.budget.host_readings = host.budget.host_readings.saturating_sub(readings.len());
        // Read on the boot clock when the block began, never converted from
        // its `Instant`, which a suspend in between would shift.
        let block_start_us = host
            .block_start_boot
            .map(crate::boot_clock::BootInstant::as_us);
        let mut release_completed = true;
        if let Some(resources) = host.resources.take()
            && let Err(error) = resources.release(console)
        {
            release_completed = false;
            // Left to a later scan, which reclaims it once nothing holds it.
            console.warn(&format!(
                "iteration {} kept for a later scan: {error}",
                index + 1
            ));
        }
        let released = host_trace::read(self.device.as_ref());
        let ended = released.clone().map(|reading| store::Cursor::Ended {
            cell: self.cell.clone(),
            device: self.device.clone(),
            reading,
            release_completed,
        });
        // No stamp to end on: the in-progress entry stays, so the next cell
        // reads this one's end as unknown, which it is.
        if let Some(cursor) = &self.cursor {
            cursor.end(console, &self.cell, ended);
        }
        let mut trace = store::HostTrace {
            boot_id: self.cell.boot_id,
            device: self.device,
            previous: self.previous,
            cursor_written: self.cursor_written,
            block_start_us,
            start: self.start,
            end,
            released,
            release_completed,
            readings,
            capped,
        };
        // A cursor file publication would refuse (another writer's, or
        // damaged) is dropped rather than costing the run; a trace still
        // refused after that is not stored.
        if trace.validate().is_err() && trace.previous.take().is_some() {
            console.warn("bench cell cursor was not usable; its predecessor is not recorded");
        }
        let trace = match trace.validate() {
            Ok(()) => Some(trace),
            Err(error) => {
                console.warn(&format!("host trace not stored: {error}"));
                None
            }
        };
        (trace, release_completed)
    }

    /// Resolve the device, read the cursor and write this cell's in-progress
    /// one, run `between` (a managed reset), and only then take the start
    /// reading and start sampling: a reset is named by the cursor, so a
    /// killed one is never an unnamed gap, and its I/O is outside the trace.
    fn begin<R>(
        console: &ConsoleSession,
        container: &Path,
        cell: store::Cell,
        budget: usize,
        between: impl FnOnce(Option<&host_trace::CursorStartError>) -> R,
    ) -> (Self, R) {
        let device = host_trace::resolve_device(container);
        // A failed write clears the older entry, which must not outlive this
        // cell unseen: a later one would take it as its predecessor.
        let (cursor, previous, started) = host_trace::CellCursor::begin(console, &cell);
        let cursor_written = started.is_ok();
        let ran = between(started.as_ref().err());
        let start = host_trace::read(device.as_ref());
        let sampler = host_trace::Sampler::start(console, device.clone(), budget);
        (
            Self {
                device,
                cell,
                cursor,
                previous,
                cursor_written,
                start,
                sampler,
            },
            ran,
        )
    }
}

/// Why a completed sample of a `--hotpath` or `--alloc` run fails: no call
/// was marked, or a marked one did not capture. `None` for a timing run,
/// whose captures are evidence only.
fn profile_failure(measurement: store::Measurement, children: &[store::Child]) -> Option<String> {
    let flag = measurement.flag()?;
    let mut marked = children
        .iter()
        .filter_map(|c| c.hotpath.as_ref())
        .peekable();
    if marked.peek().is_none() {
        return Some(format!(
            "{flag}: no call of the iteration was marked hotpath"
        ));
    }
    let failed: Vec<String> = marked
        .filter_map(|capture| {
            let why = match &capture.outcome {
                store::CaptureOutcome::Captured { .. } => return None,
                store::CaptureOutcome::Missing => {
                    "no report was written (is the build instrumented?)".to_owned()
                }
                store::CaptureOutcome::Invalid { reason } => format!("invalid report: {reason}"),
                store::CaptureOutcome::Unreadable { reason } => {
                    format!("unreadable report: {reason}")
                }
                store::CaptureOutcome::OverBudget => "the report is over budget".to_owned(),
            };
            Some(format!(
                "stage {} occurrence {}: {why}",
                capture.stage, capture.occurrence
            ))
        })
        .collect();
    (!failed.is_empty()).then(|| format!("{flag}: {}", failed.join("; ")))
}

/// The builtins' side for one iteration.
struct IterationHost {
    console: ConsoleSession,
    resources: Option<Resources>,
    /// Every handle given out, and the call policy's state.
    calls: Calls,
    config: Arc<lua::Value>,
    /// The snapshot and the environment cargo computed for it, owned: the
    /// VM's host must not borrow from the arm.
    program: Program,
    cwd: PathBuf,
    state_root: PathBuf,
    block_start: Option<Instant>,
    /// The boot clock read as the block began, the host trace's block start;
    /// `None` until then, or when the clock could not be read.
    block_start_boot: Option<crate::boot_clock::BootInstant>,
    children: Vec<store::Child>,
    /// Each stage's marked calls so far, whatever became of them.
    stages: BTreeMap<String, u32>,
    /// What the run may still keep.
    budget: Budget,
    since: Since,
}

impl IterationHost {
    /// What became of a finished marked call's report at `path`, read once
    /// nothing holds the call's borrow, and its projection for the script.
    /// Never an error: a failure is the capture's outcome.
    fn capture(
        &mut self,
        console: &ConsoleSession,
        path: &Path,
    ) -> (store::CaptureOutcome, lua::Capture) {
        let limit = REPORT_BYTES.min(self.budget.reports);
        let read = match self.resources() {
            Ok(resources) => resources.read_report(console, path, limit),
            Err(Abort::Interrupted) => Err(DevError::Interrupted),
            Err(other) => Err(DevError::Internal(other.to_string())),
        };
        let outcome = match read {
            Err(error) => store::CaptureOutcome::Unreadable {
                reason: crate::output::with_absolute_paths(|| error.to_string()),
            },
            Ok(None) => store::CaptureOutcome::OverBudget,
            Ok(Some(bytes)) if bytes.is_empty() => store::CaptureOutcome::Missing,
            Ok(Some(bytes)) => match decode_report(&bytes) {
                Err(reason) => store::CaptureOutcome::Invalid { reason },
                Ok((report, projection)) => {
                    // JSON reserialization can grow the original bytes.
                    if let Some(stored) = stored_len_within(&report, limit) {
                        self.budget.reports -= stored;
                        return (
                            store::CaptureOutcome::Captured { report },
                            lua::Capture {
                                status: "captured",
                                report: Some(projection),
                                error: None,
                            },
                        );
                    }
                    store::CaptureOutcome::OverBudget
                }
            },
        };
        let (status, error) = match &outcome {
            store::CaptureOutcome::Captured { .. } => ("captured", None),
            store::CaptureOutcome::Missing => ("missing", None),
            store::CaptureOutcome::Invalid { reason } => ("invalid", Some(reason.clone())),
            store::CaptureOutcome::Unreadable { reason } => ("unreadable", Some(reason.clone())),
            store::CaptureOutcome::OverBudget => ("over_budget", None),
        };
        (
            outcome,
            lua::Capture {
                status,
                report: None,
                error,
            },
        )
    }

    fn resources(&mut self) -> Result<&mut Resources, Abort> {
        self.resources
            .as_mut()
            .ok_or_else(|| Abort::Failed("the iteration's resources are gone".into()))
    }

    fn give(&mut self, handle: Handle) -> Result<HandleRef, Abort> {
        self.calls.handles.give(handle)
    }

    /// The handle the script's table carries `index` of.
    fn handle(&self, index: usize, function: &str) -> Result<Handle, Abort> {
        self.calls.handles.get(index, function)
    }

    /// A fresh marker FIFO for one child.
    fn marker_fifo(&self, console: &ConsoleSession) -> Result<crate::sidecar::SidecarFifo, Abort> {
        // The FIFO and its namespace lock go in the state root, which must be
        // a real directory like every brokkr store's.
        crate::clean::layout::store_dir_under(&self.state_root, &self.state_root)
            .map_err(|e| Abort::Failed(format!("cannot make the marker FIFO: {e}")))?;
        crate::sidecar::SidecarFifo::create(
            console,
            &self.state_root,
            crate::sidecar::DEFAULT_MEASUREMENT_TUNABLES,
            self.budget.sidecar,
        )
        .map_err(|e| match e {
            DevError::Interrupted => Abort::Interrupted,
            e => Abort::Failed(format!("cannot make the marker FIFO: {e}")),
        })
    }

    /// Launch one child and wait for it and its borrow; its evidence is kept
    /// whatever happens after the spawn.
    #[allow(clippy::too_many_lines)] // One launch in its order: admit, prepare, spawn, keep.
    fn launch(&mut self, console: &ConsoleSession, call: &Declared) -> Result<CallOutcome, Abort> {
        let argv = call.words.as_slice();
        let failed = |what: &str, e: &dyn std::fmt::Display| Abort::Failed(format!("{what}: {e}"));
        // The hold first, before any lease, spool or cache is made for a
        // launch it would refuse.
        let hold = launch_hold()?;
        let (external, executable) = match &call.program {
            None => (None, None),
            Some(name) => {
                let (program, evidence) = external_program(name, &self.cwd, &call.env)?;
                (Some(program), Some(evidence))
            }
        };
        let program = external
            .as_ref()
            .map_or(self.program.path.as_path(), |program| {
                program.path.as_path()
            });
        let program_str = program.to_string_lossy().into_owned();
        let short = program
            .file_name()
            .map_or_else(|| program_str.clone(), |n| n.to_string_lossy().into_owned());
        let fifo = self.marker_fifo(console)?;
        let mut admitted = self
            .resources()?
            .call(
                console,
                &call.access,
                call.stdin.as_ref(),
                call.hotpath.is_some(),
            )
            .map_err(|e| failed("the call was refused", &e))?;
        let stdin = admitted.take_stdin();
        let (call_stdout, call_stderr, stderr_spool) = child_streams(&mut admitted)?;
        let report = admitted.report().map(Path::to_path_buf);
        let report_str = report.as_deref().map(utf8_report).transpose()?;
        let fifo_path = fifo.path().to_path_buf();
        let arg_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        // Prepared after admission and before the launch instant, so its
        // cost is inside the block but outside the child's wall.
        let prepared = self
            .prepare_cache(console, call, stdin.as_ref())
            .and_then(|prepared| stopping().map(|()| prepared));
        let cache = match prepared {
            Ok(cache) => cache,
            Err(abort) => {
                // Never spawned: the borrow has no holder to wait for.
                finish_unspawned(console, admitted);
                return Err(abort);
            }
        };
        let target = match external {
            Some(program) => LaunchTarget::External(program),
            None => LaunchTarget::Snapshot(&self.program),
        };
        let env = CallEnvironment::new(&call.env, &fifo_path, report_str);
        // Both clocks, just before the spawn: the wall's start and the child
        // clock's zero. An unreadable boot clock refuses the launch rather
        // than stamping the child on the wrong clock. The child supervisor
        // owns `deadline` from here; preparation and borrow release have
        // their own failure and stop rules, outside that deadline.
        let start = match crate::boot_clock::RunStart::now() {
            Ok(start) => start,
            Err(error) => {
                finish_unspawned(console, admitted);
                return Err(failed("the boot clock could not be read", &error));
            }
        };
        let guard = crate::shutdown::SigtermGuard::install(console);
        let child = spawn_child(
            console,
            Launch {
                target,
                args: &arg_refs,
                cwd: &self.cwd,
                env: &env,
                guard: &guard,
            },
            stdin.map_or_else(std::process::Stdio::null, std::process::Stdio::from),
            std::process::Stdio::from(call_stdout),
            std::process::Stdio::from(call_stderr),
            admitted,
        );
        let child = match child {
            Ok(child) => child,
            Err(refused) => {
                let (error, admitted) = *refused;
                drop(guard);
                // Never spawned: the borrow has no holder to wait for.
                finish_unspawned(console, admitted);
                // The launch gate refused it under a committed stop.
                if matches!(error, DevError::Interrupted) {
                    return Err(Abort::Interrupted);
                }
                return Err(failed(&format!("cannot start {short}"), &error));
            }
        };
        let ((pid, open), finished) = child.supervise(
            |child| {
                let pid = child.id();
                let registration = hold
                    .as_ref()
                    .and_then(|hold| hold.register_child(console, pid));
                let sampler = crate::sidecar::ProcSidecarSampler::for_child(&child);
                let open = crate::sidecar::supervise_sidecar(
                    console,
                    child,
                    fifo,
                    self.children.len(),
                    start,
                    call.stop_at
                        .as_deref()
                        .map(crate::sidecar::StopRequest::exact),
                    // A marked call stopped at a marker is asked to stop, so an
                    // instrumented build unwinds and writes its report.
                    call.hotpath.is_some().then_some(STOP_REPORT_GRACE),
                    // A ceiling on the child's lifetime from `start`, the stop's
                    // grace included.
                    call.deadline,
                    // Both streams go to spools, so the pipe cap binds nothing.
                    crate::output::child::CaptureCap {
                        stdout: PREVIEW_BYTES,
                        stderr: PREVIEW_BYTES,
                    },
                    sampler,
                );
                drop(registration);
                drop(guard);
                (pid, open)
            },
            // Drain while descendants may still write, up to the borrow's
            // release window. A failed release marks possible unread records.
            |admitted, (_, open)| admitted.finish_observed(console, &mut || open.pump(console)),
        );
        let run = open.finish(console, finished.is_ok());
        let recorded_env = env.recorded();
        let mut child = self.child_evidence(
            program_str,
            argv,
            recorded_env,
            pid,
            start.at,
            &run,
            executable,
        );
        child.cache = cache;
        child.measured = call.measured;
        let stderr = self.keep_stderr(&mut child, &stderr_spool, finished.is_ok());
        // Judged after every launch that was reaped, whatever its exit, and
        // stored on the child before anything below can end the call.
        let projection = match (&call.hotpath, &report) {
            (Some(stage), Some(path)) => {
                Some(self.keep_capture(console, &mut child, stage, path, finished.is_ok()))
            }
            _ => None,
        };
        self.children.push(child);
        let spool = finished.map_err(|e| {
            // An overdue child's kill explains the rest, so it is named first.
            let how = match &run.data.ending {
                Ending::Deadline(limit) => format!("{}, and", overdue(&short, *limit)),
                _ => format!("{short} exited but"),
            };
            failed(
                &format!("{how} something it started still holds its borrow"),
                &e,
            )
        })?;
        let mut outcome = call_outcome(short, &run, &spool, stderr)?;
        call.ended(&outcome.program, &outcome)?;
        outcome.stdout_file = Some(self.give(resources::spool_handle(&spool))?);
        outcome.stderr_file = Some(self.give(resources::spool_handle(&stderr_spool))?);
        outcome.hotpath = projection;
        Ok(outcome)
    }

    /// This child's capture under `stage`, its occurrence counted
    /// whatever becomes of it: read from `path` when the call's borrow was
    /// released (`released`), else unreadable, since something may still
    /// write it. Returns what the script sees.
    fn keep_capture(
        &mut self,
        console: &ConsoleSession,
        child: &mut store::Child,
        stage: &str,
        path: &Path,
        released: bool,
    ) -> lua::Capture {
        let seen = self.stages.entry(stage.to_owned()).or_insert(0);
        *seen += 1;
        let occurrence = *seen;
        let (outcome, shown) = if released {
            self.capture(console, path)
        } else {
            let reason = "something the child started still held its borrow".to_owned();
            (
                store::CaptureOutcome::Unreadable {
                    reason: reason.clone(),
                },
                lua::Capture {
                    status: "unreadable",
                    report: None,
                    error: Some(reason),
                },
            )
        };
        child.hotpath = Some(store::HotpathCapture {
            stage: stage.to_owned(),
            occurrence,
            outcome,
        });
        shown
    }

    /// This child's stderr, snapshotted from its spool: what the store
    /// keeps, set on the child whatever is read, and what the script sees,
    /// its first and last MiB, or why they could not be read. `released`
    /// is whether the call's borrow was released first.
    fn keep_stderr(
        &mut self,
        child: &mut store::Child,
        spool: &crate::reservations::Spool,
        released: bool,
    ) -> Result<(crate::reservations::Preview, Vec<u8>), String> {
        let tail = spool.tail(PREVIEW_BYTES);
        let capture = match &tail {
            Err(error) => store::StderrCapture {
                released,
                bytes: spool.size().ok(),
                tail: store::StderrTail::Unreadable {
                    reason: crate::output::with_absolute_paths(|| error.to_string()),
                },
            },
            Ok(tail) => {
                let keep = tail.bytes.len().min(store::STDERR_TAIL_BYTES);
                let kept = &tail.bytes[tail.bytes.len() - keep..];
                let stored = if keep > self.budget.stderr {
                    store::StderrTail::OverBudget
                } else {
                    self.budget.stderr -= keep;
                    let raw = u64::try_from(keep).unwrap_or(u64::MAX);
                    store::StderrTail::Kept {
                        text: String::from_utf8_lossy(kept).into_owned(),
                        raw,
                        cut: raw < tail.size,
                    }
                };
                store::StderrCapture {
                    released,
                    bytes: Some(tail.size),
                    tail: stored,
                }
            }
        };
        child.stderr = Some(capture);
        let tail = tail.map_err(|e| e.to_string())?;
        // Both ranges use the size the tail observed, so a head read that
        // fails after it still leaves the tail recorded above.
        let head = spool
            .preview_at(PREVIEW_BYTES, tail.size)
            .map_err(|e| e.to_string())?;
        Ok((head, tail.bytes))
    }

    /// A spawned child's evidence, for the document.
    #[allow(clippy::too_many_arguments)] // One child's whole evidence, each part its own.
    fn child_evidence(
        &mut self,
        program: String,
        argv: &[String],
        env: BTreeMap<String, String>,
        pid: u32,
        start: Instant,
        run: &crate::sidecar::SidecarRunResult,
        executable: Option<store::Executable>,
    ) -> store::Child {
        let origin = self.offset(start);
        let evidence = evidence::evidence(&run.data);
        let fits = self.budget.sidecar.spend(&evidence);
        debug_assert!(fits, "capture exceeded the budget it received");
        store::Child {
            program,
            argv: crate::history::redact_secret_argv(argv),
            env,
            pid: Some(pid),
            origin_offset_us: origin,
            wall_us: i64::try_from(run.elapsed.as_micros()).unwrap_or(i64::MAX),
            ending: evidence::child_ending(&run.data.ending),
            evidence,
            hotpath: None,
            executable,
            stderr: None,
            measured: false,
            cache: None,
            boot: Some(store::ChildBootInterval {
                launch_us: run.boot.launch.as_us(),
                interval_us: run.boot.interval.map(crate::boot_clock::BootElapsed::as_us),
            }),
        }
    }

    /// `at` from the start of the block, in microseconds.
    fn offset(&self, at: Instant) -> i64 {
        self.block_start.map_or(0, |start| {
            i64::try_from(at.saturating_duration_since(start).as_micros()).unwrap_or(i64::MAX)
        })
    }

    /// Prepare the call's `cold` and `warm` inputs, admitted and about to be
    /// launched: `None` when it lists none. Policy already judged each an
    /// input the call passes (`crate::bench::policy`); each is opened as
    /// `read()` opens one and prepared through that descriptor; listings of
    /// one inode in one mode
    /// share an account and in both modes are refused, as is a prepared
    /// inode that a file the call declares written already names, and a
    /// stdin that is not the inode prepared for it.
    fn prepare_cache(
        &mut self,
        console: &ConsoleSession,
        call: &Declared,
        stdin: Option<&std::fs::File>,
    ) -> Result<Option<store::CachePreparation>, Abort> {
        if call.cache.is_empty() {
            return Ok(None);
        }
        let mut targets: Vec<(crate::bench::cache::Target, (u64, u64))> = Vec::new();
        let mut stdin_inode = None;
        for (mode, handle) in &call.cache {
            // The stored path is compared across runs (`results --compare`),
            // so it must be the exact spelling. Every preparable handle is a
            // bound input, and binding already refuses a non-UTF-8 path; this
            // keeps the guarantee where the spelling is captured.
            let Some(shown) = handle.path().to_str().map(str::to_owned) else {
                return Err(Abort::Failed(format!(
                    "binary_with(): {} {} is not UTF-8, so its stored path could not name it",
                    mode.name(),
                    crate::output::path(handle.path())
                )));
            };
            let what = format!("binary_with(): {} {shown}", mode.name());
            let file = self
                .resources()?
                .open_input(console, handle)
                .map_err(|e| Abort::Failed(format!("{what}: {e}")))?;
            let inode = crate::bench::cache::inode(&file)
                .map_err(|e| Abort::Failed(format!("{what}: cannot inspect it: {e}")))?;
            if call.stdin.as_ref() == Some(handle) {
                stdin_inode = Some((inode, shown.clone()));
            }
            match targets.iter_mut().find(|(_, seen)| *seen == inode) {
                Some((target, _)) if target.mode != *mode => {
                    return Err(Abort::Failed(format!(
                        "{what}: the same file is also listed {} ({})",
                        target.mode.name(),
                        target.paths.join(", ")
                    )));
                }
                Some((target, _)) => {
                    if !target.paths.contains(&shown) {
                        target.paths.push(shown);
                    }
                }
                None => targets.push((
                    crate::bench::cache::Target {
                        paths: vec![shown],
                        mode: *mode,
                        file,
                    },
                    inode,
                )),
            }
        }
        if let (Some((inode, shown)), Some(stdin)) = (stdin_inode, stdin) {
            let given = crate::bench::cache::inode(stdin)
                .map_err(|e| Abort::Failed(format!("cannot inspect the call's stdin: {e}")))?;
            if given != inode {
                return Err(Abort::Failed(format!(
                    "binary_with(): {shown} is the call's stdin, but the file opened as its stdin \
                     is not the one prepared: something replaced it"
                )));
            }
        }
        no_written_alias(call, &targets)?;
        let targets: Vec<crate::bench::cache::Target> =
            targets.into_iter().map(|(target, _)| target).collect();
        match crate::bench::cache::prepare(&targets, &stop_pending) {
            Ok((files, from, to)) => Ok(Some(store::CachePreparation {
                procedure: store::CACHE_PROCEDURE.to_owned(),
                scan_from_us: self.offset(from),
                scan_to_us: self.offset(to),
                files,
            })),
            Err(crate::bench::cache::Failure::Interrupted) => Err(Abort::Interrupted),
            Err(crate::bench::cache::Failure::Failed(why)) => Err(Abort::Failed(why)),
        }
    }
}

/// Refuse a call one of whose declared writes, by its own path, already
/// names an inode it prepares. Only an existing file is inspected: a
/// directory written is not searched, and what a child links afterwards is
/// its own, which handles never confine.
fn no_written_alias(
    call: &Declared,
    targets: &[(crate::bench::cache::Target, (u64, u64))],
) -> Result<(), Abort> {
    for (path, access) in &call.access {
        if *access != crate::reservations::Access::Write {
            continue;
        }
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(Abort::Failed(format!(
                    "binary_with(): cannot inspect {}, which the call writes, against the files \
                     it prepares: {e}",
                    crate::output::path(path)
                )));
            }
        };
        let written = (
            std::os::unix::fs::MetadataExt::dev(&meta),
            std::os::unix::fs::MetadataExt::ino(&meta),
        );
        if let Some((target, _)) = targets.iter().find(|(_, inode)| *inode == written) {
            return Err(Abort::Failed(format!(
                "binary_with(): {}, which the call writes, is the same file as {}, which it \
                 prepares {}",
                crate::output::path(path),
                target.paths.join(", "),
                target.mode.name()
            )));
        }
    }
    Ok(())
}

/// Finish a call that never spawned: the borrow has no holder to wait for.
/// A failed finish is warned about; the caller's abort stays the result.
fn finish_unspawned(console: &ConsoleSession, call: crate::reservations::Call) {
    if let Err(error) = call.finish(console) {
        console.warn(&error.to_string());
    }
}

/// The descriptors a call's child writes its stdout and stderr through, and
/// its stderr spool, kept apart from the call so it is read whether or not
/// the borrow's release succeeds.
fn child_streams(
    call: &mut crate::reservations::Call,
) -> Result<(std::fs::File, std::fs::File, crate::reservations::Spool), Abort> {
    let failed = |what: &str, e: &std::io::Error| Abort::Failed(format!("{what}: {e}"));
    let stdout = call
        .stdout()
        .map_err(|e| failed("cannot open the stdout spool", &e))?;
    let stderr = call
        .stderr()
        .map_err(|e| failed("cannot open the stderr spool", &e))?;
    let spool = call
        .take_stderr_spool()
        .ok_or_else(|| Abort::Failed("the call's stderr spool is gone".into()))?;
    Ok((stdout, stderr, spool))
}

/// The additions a measured call makes over either base. The FIFO stays in
/// filesystem bytes until the evidence is rendered as text.
struct CallEnvironment<'a> {
    text: Vec<(&'a str, &'a str)>,
    fifo: &'a Path,
}

impl<'a> CallEnvironment<'a> {
    fn new(overrides: &'a [(String, String)], fifo: &'a Path, report: Option<&'a str>) -> Self {
        // Lua reserves BROKKR_* and also HOTPATH_* beside a hotpath stage.
        // The generated keys therefore have the same precedence over either
        // base. An unmarked call can use HOTPATH_* like any other user key.
        let text = overrides
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .chain(report.map(hotpath_env).into_iter().flatten())
            .collect();
        Self { text, fifo }
    }

    fn marker(&self) -> (&str, &OsStr) {
        (MARKER_FIFO_ENV, self.fifo.as_os_str())
    }

    fn additions(&self) -> impl Iterator<Item = (&str, &OsStr)> {
        self.text
            .iter()
            .map(|&(name, value)| (name, OsStr::new(value)))
            .chain(std::iter::once(self.marker()))
    }

    /// Record the call additions. Base variables and process-policy stamps
    /// can contain private values and do not belong in this evidence.
    fn recorded(&self) -> BTreeMap<String, String> {
        let added = self
            .additions()
            .map(|(name, value)| (name.to_owned(), value.to_string_lossy().into_owned()))
            .collect();
        evidence::redacted_env(&added)
    }
}

/// A snapshot uses Cargo's recorded environment, including its loader paths.
/// An external program uses the inherited environment captured at lookup.
enum LaunchTarget<'a> {
    Snapshot(&'a Program),
    External(ResolvedProgram),
}

/// One call's child as it is launched.
struct Launch<'a> {
    target: LaunchTarget<'a>,
    args: &'a [&'a str],
    cwd: &'a Path,
    env: &'a CallEnvironment<'a>,
    guard: &'a crate::shutdown::SigtermGuard,
}

/// Spawn a call's child in its own process group, stdout and stderr each to
/// its spool: the snapshot through the choke point, an external program
/// never through libc's `/bin/sh` fallback
/// (`crate::process::spawn::spawn_exact`).
fn spawn_child(
    console: &ConsoleSession,
    launch: Launch<'_>,
    stdin: std::process::Stdio,
    stdout: std::process::Stdio,
    stderr: std::process::Stdio,
    admitted: crate::reservations::Call,
) -> Result<ReservedChild<crate::reservations::Call>, Box<(DevError, crate::reservations::Call)>> {
    let isolation = crate::shutdown::ChildIsolation::ProcessGroup(launch.guard);
    let cwd = Some(launch.cwd);
    match launch.target {
        LaunchTarget::Snapshot(program) => {
            let env = program.env.with_additions(launch.env.additions());
            let mut command =
                ChildPolicy::full_env(&program.path, launch.args, cwd, &env, isolation);
            command.inner.stdin(stdin).stdout(stdout).stderr(stderr);
            command.spawn_reserved(console, admitted).map_err(Box::new)
        }
        LaunchTarget::External(program) => {
            // Policy runs after the textual additions. In particular, its
            // CARGO_CACHE_RUSTC_INFO stamp takes precedence over a script value.
            let command = ChildPolicy::plain().exact(
                console,
                &program.path,
                launch.args,
                cwd,
                &launch.env.text,
                program.inherited,
                isolation,
            );
            let mut command = match command {
                Ok(command) => command,
                Err(error) => return Err(Box::new((error, admitted))),
            };
            let (name, value) = launch.env.marker();
            command.env(name, value);
            command.stdin(stdin).stdout(stdout).stderr(stderr);
            command
                .spawn_reserved(console, admitted)
                .map_err(|(error, admitted)| {
                    let error = match error {
                        ExactSpawnError::Setup(error) => error,
                        ExactSpawnError::Exec(error) => DevError::Spawn {
                            program: crate::output::with_absolute_paths(|| {
                                format!("{} (execute)", crate::output::path(program.path.as_path()))
                            }),
                            error,
                        },
                    };
                    Box::new((error, admitted))
                })
        }
    }
}

/// The external program `name` names for a child in `cwd` whose call adds
/// `env`: resolved on the child's own `PATH` (`crate::bench::external`), and
/// its file observed. A program that cannot be resolved fails the call, so
/// the iteration: a measured block whose program is missing is a failed
/// measurement, and presence is the preflight's to decide.
fn external_program(
    name: &str,
    cwd: &Path,
    env: &[(String, String)],
) -> Result<(ResolvedProgram, store::Executable), Abort> {
    let resolved = ResolvedProgram::resolve(name, cwd, env)
        .map_err(|e| Abort::Failed(format!("cannot start {name}: {e}")))?;
    let path = resolved.path.as_path();
    let shown = path.to_str().ok_or_else(|| {
        Abort::Failed(format!(
            "cannot start {name}: {} is not UTF-8",
            crate::output::path(path)
        ))
    })?;
    let executable = store::Executable {
        path: shown.to_owned(),
        // Observe before RunStart so hashing stays outside the child's wall.
        identity: external::observe(path),
    };
    Ok((resolved, executable))
}

/// A report's serialized length, if it fits the capture limit.
fn stored_len_within(report: &serde_json::Value, limit: usize) -> Option<usize> {
    let len = serde_json::to_vec(report).ok()?.len();
    (len <= limit).then_some(len)
}

#[test]
fn stored_report_size_can_exceed_the_raw_size() -> Result<(), String> {
    let raw = br#"{"count":1e9}"#;
    let (report, _) = decode_report(raw)?;
    let stored = serde_json::to_vec(&report)
        .map_err(|error| error.to_string())?
        .len();
    assert!(stored > raw.len());
    assert_eq!(stored_len_within(&report, raw.len()), None);
    assert_eq!(stored_len_within(&report, stored), Some(stored));
    Ok(())
}

/// Hotpath reads its destination as UTF-8 with `std::env::var`.
fn utf8_report(path: &Path) -> Result<&str, Abort> {
    path.to_str().ok_or_else(|| {
        Abort::Failed(format!(
            "the report path {} is not UTF-8",
            crate::output::path(path)
        ))
    })
}

/// The variables a marked call's child gets, whatever the build: an
/// instrumented one never starts the metrics server or prints its table,
/// and writes its report to `report`. Descendants inherit the report path
/// through the environment. Keep this launch contract for existing benches.
/// Giving each process its own report requires support in the instrumented
/// producer.
fn hotpath_env(report: &str) -> [(&'static str, &str); 3] {
    [
        (HOTPATH_METRICS_SERVER_OFF_ENV, "true"),
        (HOTPATH_OUTPUT_FORMAT_ENV, "json"),
        (HOTPATH_OUTPUT_PATH_ENV, report),
    ]
}

/// A report as the store keeps it, a JSON object as parsed, and as the
/// script sees it, through the strict decoding `json.decode` uses; refused
/// when either refuses it.
fn decode_report(bytes: &[u8]) -> Result<(serde_json::Value, lua::Value), String> {
    let projection = crate::bench::json::decode(bytes)?;
    let report: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if !report.is_object() {
        return Err("the report is not a JSON object".to_owned());
    }
    Ok((report, projection))
}

/// Why a call whose child outlived its `deadline` ends its sample or its
/// preflight: the call's declared bound passed, as a failed `r:ok()` is a
/// failure rather than a script error.
pub(super) fn overdue(short: &str, limit: std::time::Duration) -> String {
    format!(
        "{short} passed its deadline of {}: brokkr killed its process group",
        crate::output::format_duration(limit)
    )
}

/// What the script sees of a finished child, or why the sample ends.
fn call_outcome(
    short: String,
    run: &crate::sidecar::SidecarRunResult,
    spool: &crate::reservations::Spool,
    stderr: Result<(crate::reservations::Preview, Vec<u8>), String>,
) -> Result<CallOutcome, Abort> {
    // A stop marker wins over whatever the child did after it: the phase it
    // ends was complete, and the rest is what the stop cuts short.
    let (exit, signal, stopped_at) = match &run.data.ending {
        Ending::Exited(code) => (Some(*code), None, None),
        Ending::Signalled(signal) => (None, Some(*signal), None),
        Ending::StopMarker(marker) => (None, None, Some(marker.clone())),
        Ending::Interrupted => return Err(Abort::Interrupted),
        Ending::Deadline(limit) => return Err(Abort::Fail(overdue(&short, *limit))),
        Ending::WaitFailed(why) => {
            return Err(Abort::Failed(format!("waiting for {short} failed: {why}")));
        }
    };
    let preview = spool
        .preview(PREVIEW_BYTES)
        .map_err(|e| Abort::Failed(format!("cannot read {short}'s stdout spool: {e}")))?;
    let (stderr, stderr_tail) =
        stderr.map_err(|e| Abort::Failed(format!("cannot read {short}'s stderr spool: {e}")))?;
    Ok(CallOutcome {
        program: short,
        exit,
        signal,
        stdout: preview.bytes,
        stdout_truncated: preview.truncated,
        stderr: stderr.bytes,
        stderr_truncated: stderr.truncated,
        stderr_tail: Some(stderr_tail),
        stdout_file: None,
        stderr_file: None,
        hotpath: None,
        stopped_at,
        start_error: None,
    })
}

/// Whether a stop is pending: Ctrl-C, `brokkr kill`, or a committed stop
/// (every committed state unwinds).
pub(super) fn stop_pending() -> bool {
    crate::shutdown::should_unwind()
}

/// The hold a launch records its child on, taken before anything is made for
/// the launch: a guard in hand stamps the child whatever the stop state, so a
/// stop committed between the spawn and the stamp cannot hide it from the
/// lock record `brokkr kill --hard` reads. A stop committed before this lookup
/// refuses the launch, and one committed after it is refused at the spawn
/// (`crate::process::spawn`'s launch gate). A bench runs only under the
/// lock, so a missing hold is brokkr's own bug; unit tests alone launch
/// without one, their children unrecorded.
pub(super) fn launch_hold() -> Result<Option<crate::lockfile::LockGuard>, Abort> {
    match crate::lockfile::hold_for_new_work() {
        Ok(hold) => Ok(Some(hold)),
        Err(crate::lockfile::NoHold::Stopped) => Err(Abort::Interrupted),
        #[cfg(test)]
        Err(crate::lockfile::NoHold::Absent) => Ok(None),
        #[cfg(not(test))]
        Err(crate::lockfile::NoHold::Absent) => Err(Abort::Machinery(
            "a bench launch outside the brokkr lock - this is a brokkr bug: \
             `brokkr bench` takes the lock before it runs a script"
                .to_owned(),
        )),
    }
}

/// Every builtin's first step: a pending stop ends the sample here.
pub(super) fn stopping() -> Result<(), Abort> {
    if stop_pending() {
        Err(Abort::Interrupted)
    } else {
        Ok(())
    }
}

impl lua::Host for IterationHost {
    fn stop(&mut self) -> Result<(), Abort> {
        stopping()
    }

    fn stop_requested() -> bool {
        stop_pending()
    }

    fn begin_block(&mut self, at: Instant) {
        self.block_start = Some(at);
        self.block_start_boot = crate::boot_clock::BootInstant::now().ok();
    }

    fn binary(&mut self, words: Vec<Word>, options: CallOptions) -> Result<CallOutcome, Abort> {
        let console = &self.console.clone();
        stopping()?;
        let declared = self.calls.declare(words, options)?;
        self.launch(console, &declared)
    }

    fn since(&mut self, sha: &str) -> Result<bool, Abort> {
        let console = &self.console;
        stopping()?;
        self.since.ask(console, sha)
    }

    fn read(&mut self, index: usize) -> Result<Vec<u8>, Abort> {
        let console = &self.console.clone();
        stopping()?;
        let handle = self.handle(index, "read()")?;
        self.resources()?
            .read(console, &handle, lua::MAX_STRING_BYTES)
            .map_err(|e| Abort::Failed(format!("read(): {e}")))
    }

    fn write(&mut self, index: usize, contents: &[u8]) -> Result<(), Abort> {
        let console = &self.console.clone();
        stopping()?;
        let handle = self.handle(index, "write()")?;
        self.resources()?
            .write(console, &handle, contents)
            .map_err(|e| Abort::Failed(format!("write(): {e}")))
    }

    fn filesize(&mut self, index: usize) -> Result<u64, Abort> {
        let console = &self.console.clone();
        stopping()?;
        let handle = self.handle(index, "filesize()")?;
        self.resources()?
            .filesize(console, &handle)
            .map_err(|e| Abort::Failed(format!("filesize(): {e}")))
    }

    fn page_cache(&mut self, _: &str, _: lua::CacheMode) -> Result<Option<String>, Abort> {
        // The seam refuses it inside bench() first.
        Err(Abort::Failed(
            "page_cache() is only available inside preflight()".into(),
        ))
    }

    fn output(&mut self, name: &str) -> Result<HandleRef, Abort> {
        stopping()?;
        let handle = self
            .resources()?
            .output(name)
            .map_err(|e| Abort::Failed(format!("output({name:?}): {e}")))?;
        self.give(handle)
    }

    fn scratch(&mut self, name: &str) -> Result<HandleRef, Abort> {
        let console = &self.console.clone();
        stopping()?;
        let handle = self
            .resources()?
            .scratch(console, name)
            .map_err(|e| Abort::Failed(format!("scratch({name:?}): {e}")))?;
        self.give(handle)
    }

    fn config(&mut self) -> Result<Arc<lua::Value>, Abort> {
        stopping()?;
        Ok(Arc::clone(&self.config))
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
