// Journal schema, durable journal I/O, and the live lane observation sink.

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read as _, Seek as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use super::super::failures::FailedHow;
use super::super::report::{FailedTest, report_failed_test};
use super::super::{CheckRun, Resolution, active_check_run};
use super::plan::{AccountingPlan, BinaryUnit};
use crate::error::DevError;
use crate::output;
use crate::test_runner::{
    KillCause, ObsEvent, Observation, ObservationSink, StreamSource, TestResult, printable,
};
use brokkr_lock::RunToken;

// ----- the journal -----

/// What a stream's records are about, resolved by the lane against its plan
/// when the observation arrives.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum StreamOrigin {
    /// A libtest stream of one planned binary. `one_test` is set when the
    /// process was launched for exactly that test, which is what makes a kill
    /// or a crash attributable to it.
    Binary {
        resolution: Option<String>,
        unit: BinaryUnit,
        one_test: Option<String>,
    },
    /// The engine lane: every record names its own binary.
    Engine {
        resolution: Option<String>,
        unit: BinaryUnit,
    },
    /// rustdoc's stream: doctests, outside binary accounting. `resolution` is
    /// the cargo resolution of the lane that ran it, which is what a carrier's
    /// per-resolution obligation is held against.
    Doctest {
        #[serde(default)]
        resolution: Option<String>,
    },
    /// Nothing in the plan accounts for this stream.
    Unattributed { detail: String },
}

impl StreamOrigin {
    /// The cargo resolution of test `name` of this stream, and its name with
    /// where it ran.
    fn identify(&self, name: &str) -> (Option<&str>, String) {
        match self {
            Self::Binary {
                resolution, unit, ..
            }
            | Self::Engine { resolution, unit } => (resolution.as_deref(), unit.test_name(name)),
            Self::Doctest { resolution } => (resolution.as_deref(), format!("doctest {name}")),
            Self::Unattributed { detail } => (None, format!("{name} (on {detail})")),
        }
    }
}

/// Why something stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TerminationCause {
    /// A test crossed its own per-test deadline.
    PerTestDeadline,
    /// A run-level clock (idle, no completion, wall) with no defensible test
    /// to charge.
    RunDeadline,
    /// The phase watchdog.
    PhaseDeadline,
    /// Another execution's timeout stopped this one.
    SiblingTimeout,
    /// A failure elsewhere stopped the run before this was reached.
    FailFast,
    /// A cooperative interrupt (`brokkr kill`, Ctrl-C).
    Interrupt,
    /// The engine could not go on (its reporter failed).
    EngineError,
}

impl TerminationCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::PerTestDeadline => "per_test_timeout",
            Self::RunDeadline => "run_deadline",
            Self::PhaseDeadline => "phase_deadline",
            Self::SiblingTimeout => "sibling_timeout",
            Self::FailFast => "fail_fast",
            Self::Interrupt => "interrupt",
            Self::EngineError => "engine_error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TerminationScope {
    Run,
    Lane,
    Stream,
}

/// A termination as a recorded event: what it stopped, and why. Terminations
/// are recorded in the order the stops began, and the first one that covers a
/// lane is what kept its remaining tests from starting. Never inferred from a
/// signal status - a SIGKILLed process says nothing about who killed it, and
/// the parallel lane's sibling cancellation looks exactly like a crash from
/// the outside.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Termination {
    pub(crate) scope: TerminationScope,
    pub(crate) lane: Option<usize>,
    pub(crate) stream: Option<u64>,
    pub(crate) cause: TerminationCause,
    /// The test this termination is charged to, when one is known.
    pub(crate) test: Option<String>,
    /// The binary that test ran in, when the recorder knows it. A per-test
    /// deadline with a binary is charged to that one execution and no other;
    /// one without (a shared stream's suspect) is charged by name, which is
    /// only ever unambiguous on a stream that is already one binary's.
    #[serde(default)]
    pub(crate) charged: Option<ChargedTo>,
}

/// The execution a termination names.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ChargedTo {
    pub(crate) resolution: Option<String>,
    pub(crate) unit: BinaryUnit,
}

/// What the engine said about how one execution ended, beyond its result.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "how", rename_all = "snake_case")]
pub(crate) enum ExecutionEnd {
    /// The test's process died by a signal nothing in the run sent.
    Signal { signal: i32 },
    /// The test's process never started.
    SpawnError { detail: String },
    /// The process ran, but waiting for it or capturing its output failed.
    ObservationError { detail: String },
    /// A stop ended this execution. `cause` is the stop that killed it, which
    /// is not always the stop that kept the lane's remaining tests from
    /// starting. `signal` is the wait status the judgement was made from.
    Stopped {
        cause: TerminationCause,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
    },
}

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub(crate) enum JournalRecord {
    Opened {
        run_id: String,
    },
    LaneStarted {
        lane: usize,
    },
    Observed {
        lane: usize,
        stream: u64,
        origin: StreamOrigin,
        event: ObsEvent,
    },
    /// An engine test's terminal event with how that one execution ended. The
    /// stream belongs to a binary, so a process exit or a kill recorded on it
    /// would reach the binary's other tests. Every interrupted engine finish
    /// is one of these, with [`ExecutionEnd::Stopped`].
    ObservedEnd {
        lane: usize,
        stream: u64,
        origin: StreamOrigin,
        event: ObsEvent,
        end: ExecutionEnd,
    },
    /// A directly executed process's exit.
    ProcessExited {
        lane: usize,
        stream: u64,
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// A process that could not be started.
    SpawnFailed {
        lane: usize,
        origin: StreamOrigin,
        detail: String,
    },
    Terminated(Termination),
    LaneFinished {
        lane: usize,
        passed: bool,
    },
    /// The lane's build failed before it could run some or all of its tests.
    LaneBuildFailed {
        lane: usize,
        /// Serial lanes can attempt several independent builds. A focused
        /// rebuild failure or a legacy record applies to the whole lane.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolutions: Option<BTreeSet<Resolution>>,
    },
    /// The lane's plan stopped describing what it ran: an earlier lane's build
    /// replaced its artifacts between the plan and the lane (only a run that
    /// is not certifying survives this - a certifying one refuses the lane).
    /// The lane was prepared again and ran that; its observations answer to
    /// a selection the plan does not hold, so reconciliation drops them and
    /// the lane's inventory is reported unavailable, with this reason.
    LaneSuperseded {
        lane: usize,
        reason: String,
    },
    /// The observation frame is complete and can be replayed.
    Closed,
}

/// Every lane of a run appends through its writer, one JSON line per record.
/// The marker has its own lock, held only while transferring a file handle
/// or publishing a write result. A wedged journal cannot block the marker.
#[derive(Default)]
pub(crate) struct RunJournal {
    writer: Mutex<Option<JournalFile>>,
    marker: Mutex<MarkerSlot>,
}

const WATCHDOG_FILE: &str = "watchdog.stop";
const WATCHDOG_MARKER: &[u8] = b"1";

#[derive(Default)]
enum MarkerSlot {
    #[default]
    Unopened,
    Pending,
    Armed(File),
    Claimed,
    Written,
    Failed,
}

impl MarkerSlot {
    fn claimed(&self) -> bool {
        matches!(self, Self::Claimed | Self::Written | Self::Failed)
    }
}

fn watchdog_record() -> JournalRecord {
    JournalRecord::Terminated(Termination {
        scope: TerminationScope::Run,
        lane: None,
        stream: None,
        cause: TerminationCause::PhaseDeadline,
        test: None,
        charged: None,
    })
}

fn is_watchdog_record(record: &JournalRecord) -> bool {
    matches!(
        record,
        JournalRecord::Terminated(Termination {
            scope: TerminationScope::Run,
            lane: None,
            stream: None,
            cause: TerminationCause::PhaseDeadline,
            test: None,
            charged: None,
        })
    )
}

/// Write all of `buf` to `fd`: retried on `EINTR`, continued after a short
/// write, an error on anything else (a zero-length write included). A
/// failure part-way leaves a partial line at the end of the file, which the
/// reader reports rather than parses.
pub(super) fn write_whole(fd: i32, mut buf: &[u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: the caller hands an open descriptor; the buffer is valid
        // for its length.
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        let n = usize::try_from(n).unwrap_or(0);
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "write returned 0",
            ));
        }
        buf = &buf[n.min(buf.len())..];
    }
    Ok(())
}

impl RunJournal {
    /// A completed marker survives a backstop exit even if the main writer
    /// wedges. The worker takes the file out before attempting the write.
    /// If expiry precedes marker setup, opening the run retries the write.
    pub(crate) fn write_watchdog_marker(&self, console: &ConsoleSession) {
        let file = {
            let mut slot = self
                .marker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match std::mem::replace(&mut *slot, MarkerSlot::Claimed) {
                MarkerSlot::Armed(file) => file,
                MarkerSlot::Unopened => {
                    *slot = MarkerSlot::Pending;
                    return;
                }
                other => {
                    *slot = other;
                    return;
                }
            }
        };
        let result = write_whole(file.as_raw_fd(), WATCHDOG_MARKER);
        {
            let mut slot = self
                .marker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(*slot, MarkerSlot::Claimed) {
                *slot = if result.is_ok() {
                    MarkerSlot::Written
                } else {
                    MarkerSlot::Failed
                };
            }
        }
        if let Err(e) = result {
            console.error_forced(&format!(
                "the accounting watchdog marker could not be written: {e}"
            ));
        }
    }

    /// Run `f` while holding the writer mutex, the way a wedged writer would.
    #[cfg(test)]
    pub(crate) fn with_writer_locked<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f()
    }
}

brokkr_policy::declare! {
    pub(crate) JOURNAL_POLICIES in "src/check_cmd/accounting/journal.rs" {
        pub(crate) const PLAN_BYTES: Bytes(usize) = 64 * 1024 * 1024;
        "Check plan byte cap";
        pub(crate) const JOURNAL_BYTES: Bytes(usize) = 128 * 1024 * 1024;
        "Check journal byte cap";
        const JOURNAL_LINE_BYTES: Bytes(usize) = 1024 * 1024;
        "Check journal line cap";
        pub(crate) const ACCOUNTING_BYTES_KEPT: Bytes(u64) = 512 * 1024 * 1024;
        "Check accounting retention byte cap";
        /// Runs kept, newest first.
        pub(crate) const ACCOUNTING_RUNS_KEPT: Count(usize) = 10;
        "Check accounting retained run cap";
    }
}
const ACCOUNTING_RUN_BYTES: u64 = (PLAN_BYTES + JOURNAL_BYTES + WATCHDOG_MARKER.len()) as u64;

struct JournalFile {
    file: File,
    path: PathBuf,
    bytes_left: usize,
    watchdog_recorded: bool,
    failed: Option<io::Error>,
}

impl JournalFile {
    fn append(&mut self, record: &JournalRecord) -> io::Result<()> {
        let limit = self.bytes_left.min(JOURNAL_LINE_BYTES);
        let mut line = LimitedBuffer::new(limit);
        serde_json::to_writer(&mut line, record).map_err(io::Error::other)?;
        line.write_all(b"\n")?;
        self.file.write_all(&line.bytes)?;
        self.bytes_left -= line.bytes.len();
        Ok(())
    }

    fn record(&mut self, record: &JournalRecord) {
        if self.failed.is_none() {
            self.failed = self.append(record).err();
        }
    }

    fn record_watchdog(&mut self) {
        if !self.watchdog_recorded {
            self.record(&watchdog_record());
            self.watchdog_recorded = true;
        }
    }
}

/// Limit serialization before allocating or writing bytes beyond the quota.
struct LimitedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl LimitedBuffer {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
}

impl io::Write for LimitedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other(format!(
                "accounting serialization exceeds {} bytes",
                self.limit
            )));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Where one run's plan and journal live.
#[derive(Debug, Clone)]
pub(crate) struct AccountingPaths {
    pub(crate) plan: PathBuf,
    pub(crate) journal: PathBuf,
}

// Retention. Every invocation that runs tests keeps a run - an inventory is
// kept for the runs nothing certifies too. The run in flight reads its own
// journal back to reconcile it against the plan it holds in memory; nothing
// reads an older run, and runs never overlap (they are opened under the brokkr
// lock). `plan.json` is written for inspection after the fact - the run's
// `prepare:` log line and the `--json` `source_run_id` point at it - so a
// finished run's record is kept only for that, and the newest few are enough.

/// A new run id, with a wall-clock millisecond prefix when available.
pub(crate) fn new_run_id(console: &ConsoleSession) -> String {
    let ms = crate::wall_clock::since_unix_epoch(std::time::SystemTime::now())
        .ok()
        .map(|elapsed| elapsed.as_millis());
    // Planning can continue without entropy. Opening the accounting record
    // still claims the directory exclusively, including for a fallback ID.
    let token = match RunToken::try_mint() {
        Ok(token) => Some(token),
        Err(e) => {
            console.warn(&format!(
                "could not draw an accounting run token ({e}); using time and pid"
            ));
            None
        }
    };
    run_id_at(ms, std::process::id(), token.as_ref())
}

fn run_id_at(ms: Option<u128>, pid: u32, token: Option<&RunToken>) -> String {
    // The ID is a directory name and is exposed as source_run_id. Keep
    // its unsigned decimal prefix. Zero is the existing encoding for an
    // unavailable wall stamp and sorts with the oldest run IDs.
    let ms = ms.unwrap_or(0);
    match token {
        Some(token) => format!("{ms}-{pid}-{}", token.as_str()),
        None => format!("{ms}-{pid}"),
    }
}

/// Where the runs live.
pub(crate) fn accounting_base(state_root: &Path) -> PathBuf {
    crate::clean::layout::ProjectState::new(state_root).accounting_dir()
}

/// Accept the historical and fallback `<ms>-<pid>` alongside the current
/// `<ms>-<pid>-<token>`. Both are single path components.
pub(crate) fn is_run_id(name: &str) -> bool {
    let Some((ms, rest)) = name.split_once('-') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let (pid, token) = rest
        .split_once('-')
        .map_or((rest, None), |(pid, token)| (pid, Some(token)));
    digits(ms) && digits(pid) && token.is_none_or(|s| RunToken::parse(s).is_some())
}

/// Bind the focused test entry point to its active run's journal.
pub(crate) fn accounting_open(
    console: &ConsoleSession,
    state_root: &Path,
    plan: &AccountingPlan,
) -> Result<AccountingPaths, DevError> {
    let run = active_check_run()
        .ok_or_else(|| DevError::Internal("accounting started without a run watchdog".into()))?;
    run.open_journal(console, state_root, plan)
}

impl RunJournal {
    /// Persist the plan and open the journal, before the first test runs.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn open(
        &self,
        console: &ConsoleSession,
        state_root: &Path,
        plan: &AccountingPlan,
    ) -> Result<AccountingPaths, DevError> {
        if !is_run_id(&plan.run_id) {
            return Err(DevError::Build(format!(
                "invalid accounting run id {:?}",
                plan.run_id
            )));
        }
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("accounting journal lock is poisoned"))?;
        let unopened = matches!(
            *self
                .marker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            MarkerSlot::Unopened | MarkerSlot::Pending
        );
        if !unopened {
            return Err(DevError::Internal(
                "this run already opened an accounting journal".into(),
            ));
        }

        let base = accounting_base(state_root);
        let dir = base.join(&plan.run_id);
        let plan_path = dir.join("plan.json");
        let mut body = LimitedBuffer::new(PLAN_BYTES);
        serde_json::to_writer(&mut body, plan).map_err(|e| {
            DevError::Build(format!("could not serialize the accounting plan: {e}"))
        })?;
        crate::clean::layout::ProjectState::new(state_root).store_dir(&base)?;
        // Claim the exact ID already assigned to the plan. A collision must
        // leave both that plan's identity and the existing directory intact.
        std::fs::create_dir(&dir)
            .map_err(|e| DevError::io_at("cannot create accounting run", &dir, e))?;
        let journal_path = dir.join("journal.jsonl");
        let prepared = (|| -> Result<_, DevError> {
            let marker_path = dir.join(WATCHDOG_FILE);
            let marker = File::create_new(&marker_path)
                .map_err(|e| DevError::io_at("cannot create watchdog marker", &marker_path, e))?;
            let pending = {
                let mut slot = self
                    .marker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                matches!(
                    std::mem::replace(&mut *slot, MarkerSlot::Armed(marker)),
                    MarkerSlot::Pending
                )
            };
            if pending {
                self.write_watchdog_marker(console);
            }
            crate::atomic_write::replace_no_follow_logged(console, &plan_path, &body.bytes)
                .map_err(|e| DevError::io_at("cannot write accounting plan", &plan_path, e))?;
            let mut journal = JournalFile {
                file: File::create_new(&journal_path).map_err(|e| {
                    DevError::io_at("cannot create accounting journal", &journal_path, e)
                })?,
                path: journal_path.clone(),
                bytes_left: JOURNAL_BYTES,
                watchdog_recorded: false,
                failed: None,
            };
            journal
                .append(&JournalRecord::Opened {
                    run_id: plan.run_id.clone(),
                })
                .map_err(|e| {
                    DevError::io_at("cannot start accounting journal", &journal_path, e)
                })?;
            Ok(journal)
        })();
        let journal = match prepared {
            Ok(files) => files,
            Err(e) => {
                let mut slot = self
                    .marker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = if slot.claimed() || matches!(*slot, MarkerSlot::Pending) {
                    MarkerSlot::Pending
                } else {
                    MarkerSlot::Unopened
                };
                drop(slot);
                if let Err(cleanup) = std::fs::remove_dir_all(&dir) {
                    console.detail(&format!(
                        "could not remove incomplete accounting run {}: {cleanup}",
                        output::path(&dir)
                    ));
                }
                return Err(e);
            }
        };
        *writer = Some(journal);
        drop(writer);
        for failure in prune_accounting_runs(&base, &plan.run_id, ACCOUNTING_RUNS_KEPT) {
            console.warn(&format!("accounting retention: {failure}"));
        }
        Ok(AccountingPaths {
            plan: plan_path,
            journal: journal_path,
        })
    }
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn accounting_keeps_legacy_ids_and_refuses_to_overwrite_a_run() {
    let console = &ConsoleSession::new();
    let journal = RunJournal::default();
    let root = crate::test_scratch::SCRATCH.dir("accounting", "exclusive_run");
    let token = RunToken::parse("0123456789abcdef0123456789abcdef").unwrap();
    let current = run_id_at(Some(123), 42, Some(&token));
    let legacy = run_id_at(Some(123), 42, None);
    assert_eq!(legacy, "123-42");
    assert_eq!(current, "123-42-0123456789abcdef0123456789abcdef");
    assert!(is_run_id(&legacy) && is_run_id(&current));
    assert!(!is_run_id("123-42-0123456789abcdef0123456789abcdef/"));
    assert_eq!(run_id_millis(&legacy), run_id_millis(&current));

    for run_id in [legacy, current] {
        let dir = accounting_base(&root).join(&run_id);
        std::fs::create_dir_all(&dir).unwrap();
        let plan_path = dir.join("plan.json");
        let journal_path = dir.join("journal.jsonl");
        std::fs::write(&plan_path, b"old plan").unwrap();
        std::fs::write(&journal_path, b"old journal").unwrap();
        let plan = AccountingPlan {
            run_id,
            ..AccountingPlan::default()
        };
        assert!(matches!(
            journal.open(console, &root, &plan),
            Err(DevError::IoContext { path: Some(path), source, .. })
                if path == dir && source.raw_os_error() == Some(libc::EEXIST)
        ));
        assert_eq!(std::fs::read(&plan_path).unwrap(), b"old plan");
        assert_eq!(std::fs::read(&journal_path).unwrap(), b"old journal");
    }
}

/// The wall-clock milliseconds a run id starts with.
fn run_id_millis(name: &str) -> u128 {
    name.split_once('-')
        .and_then(|(ms, _)| ms.parse::<u128>().ok())
        .unwrap_or(0)
}

/// Which runs retention removes, with a slot reserved for the opening run.
#[cfg(test)]
pub(super) fn runs_to_prune(names: &[String], opening: &str, keep: usize) -> Vec<String> {
    select_accounting_prune(
        &names
            .iter()
            .map(|name| (name.clone(), 0))
            .collect::<Vec<_>>(),
        opening,
        keep,
        u64::MAX,
    )
}

fn select_accounting_prune(
    runs: &[(String, u64)],
    opening: &str,
    keep: usize,
    mut bytes_left: u64,
) -> Vec<String> {
    let mut ordered: Vec<_> = runs.iter().collect();
    ordered.sort_unstable_by_key(|&(name, _)| std::cmp::Reverse((run_id_millis(name), name)));
    let mut slots = keep.saturating_sub(usize::from(runs.iter().any(|(name, _)| name == opening)));
    ordered
        .into_iter()
        .filter_map(|(name, bytes)| {
            if name == opening {
                return None;
            }
            if slots == 0 || *bytes > bytes_left {
                return Some(name.clone());
            }
            slots -= 1;
            bytes_left -= *bytes;
            None
        })
        .collect()
}

/// Measure the files brokkr can write in a run directory, including a plan
/// staging file left by a killed writer. Ignore non-files and foreign names.
fn accounting_run_bytes(dir: &Path) -> io::Result<u64> {
    let mut bytes = 0_u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| {
            matches!(name, "plan.json" | "journal.jsonl" | WATCHDOG_FILE)
                || name.starts_with(".plan.json.tmp-")
        }) && entry.file_type()?.is_file()
        {
            bytes = bytes.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(bytes)
}

/// Prune older accounting runs under the brokkr lock. Leave space for the
/// current run's full allowance and report any inspection or removal failure.
pub(super) fn prune_accounting_runs(base: &Path, opening: &str, keep: usize) -> Vec<String> {
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) => return vec![format!("could not list {}: {e}", output::path(base))],
    };
    let mut failures = Vec::new();
    let mut runs = Vec::new();
    for entry in entries {
        let run = (|| -> Result<_, DevError> {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| is_run_id(name)) else {
                return Ok(None);
            };
            if !entry.file_type()?.is_dir() {
                return Ok(None);
            }
            let bytes = if name == opening {
                0
            } else {
                let path = entry.path();
                accounting_run_bytes(&path)
                    .map_err(|e| DevError::io_at("cannot size accounting run", &path, e))?
            };
            Ok(Some((name.to_owned(), bytes)))
        })();
        match run {
            Ok(Some(run)) => runs.push(run),
            Ok(None) => {}
            Err(e) => failures.push(format!(
                "could not inspect an accounting run in {}: {e}",
                output::path(base)
            )),
        }
    }
    let budget = ACCOUNTING_BYTES_KEPT - ACCOUNTING_RUN_BYTES;
    for name in select_accounting_prune(&runs, opening, keep, budget) {
        let path = base.join(name);
        if let Err(e) = std::fs::remove_dir_all(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            failures.push(format!("could not prune {}: {e}", output::path(&path)));
        }
    }
    failures
}

/// Append a record to the open journal. Preserve the first error until close.
pub(crate) fn journal_append(rec: &JournalRecord) {
    if let Some(run) = active_check_run() {
        run.append_journal(rec);
    }
}

impl RunJournal {
    pub(crate) fn append(&self, rec: &JournalRecord) -> bool {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(journal) = writer.as_mut() else {
            return false;
        };
        let watchdog = is_watchdog_record(rec);
        let claimed = self
            .marker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .claimed();
        if watchdog || claimed {
            journal.record_watchdog();
        }
        if !watchdog {
            journal.record(rec);
        }
        journal.failed.is_none()
    }

    /// Close the journal and report whether a marker claim was unconfirmed.
    pub(crate) fn close(
        &self,
        console: &ConsoleSession,
        watchdog_fired: impl FnOnce() -> bool,
    ) -> bool {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mut journal) = writer.take() else {
            return false;
        };
        // Freeze the observation stream for replay. The separate watchdog
        // file remains armed through coverage and the rest of the run.
        let (claimed, unconfirmed) = {
            let slot = self
                .marker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                slot.claimed(),
                matches!(*slot, MarkerSlot::Claimed | MarkerSlot::Failed),
            )
        };
        // Close can get here after expiry but before its worker takes the marker.
        if claimed || watchdog_fired() {
            journal.record_watchdog();
        }
        journal.record(&JournalRecord::Closed);
        drop(writer);
        if let Some(e) = journal.failed {
            console.warn(&format!(
                "could not finish accounting journal {}: {e}",
                output::path(&journal.path)
            ));
        }
        unconfirmed
    }
}

enum WatchdogMarker {
    Legacy,
    Armed,
    Fired,
}

fn read_watchdog(journal: &Path) -> io::Result<WatchdogMarker> {
    let path = journal.with_file_name(WATCHDOG_FILE);
    // Under the checkout's `.brokkr`: type-checked before any read open, so a
    // FIFO here cannot block the reader.
    let bytes = match crate::fs_probe::read_regular(
        &path,
        crate::fs_probe::LeafSymlinks::Follow,
        WATCHDOG_MARKER.len() as u64,
    ) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Err(io::Error::other("watchdog marker is not a regular file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(WatchdogMarker::Legacy),
        Err(e) => return Err(e),
    };
    match bytes.as_slice() {
        [] => Ok(WatchdogMarker::Armed),
        marker if marker == WATCHDOG_MARKER => Ok(WatchdogMarker::Fired),
        _ => Err(io::Error::other("invalid watchdog marker")),
    }
}

/// Read one run frame. Legacy journals wrote the watchdog record in-line and
/// may omit lane markers. Modern journals enforce lane lifetime as well as
/// ownership. Keep reading after a bad line, but never cross a run boundary.
pub(super) struct JournalReader<'a> {
    file: BufReader<File>,
    path: &'a Path,
    run_id: Option<&'a str>,
    known_lanes: Option<BTreeSet<usize>>,
    marker: io::Result<WatchdogMarker>,
}

impl<'a> JournalReader<'a> {
    pub(super) fn open(path: &'a Path, plan: Option<&'a AccountingPlan>) -> io::Result<Self> {
        // Opened without waiting on a FIFO and type-checked on the descriptor.
        let file = crate::fs_probe::open_regular(path, crate::fs_probe::LeafSymlinks::Follow)?
            .map(|(file, _)| file)
            .ok_or_else(|| io::Error::other("journal is not a regular file"))?;
        Ok(Self {
            file: BufReader::new(file),
            path,
            run_id: plan.map(|p| p.run_id.as_str()),
            known_lanes: plan.map(|p| p.lanes.iter().map(|lane| lane.lane.get()).collect()),
            marker: read_watchdog(path),
        })
    }

    fn is_legacy(&self) -> bool {
        matches!(&self.marker, Ok(WatchdogMarker::Legacy))
    }

    #[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
    pub(super) fn replay(&mut self, mut visit: impl FnMut(JournalRecord)) -> (bool, Vec<String>) {
        let mut errors = Vec::new();
        let mut unreported = 0;
        let path = self.path;
        let modern = !self.is_legacy();
        let mut report = |line, e: &dyn std::fmt::Display| {
            if errors.len() < 32 {
                errors.push(format!("{} line {line}: {e}", output::path(path)));
            } else {
                unreported += 1;
            }
        };
        let file = &mut self.file;
        if let Err(e) = file.rewind() {
            report(1, &e);
            return (false, errors);
        }
        let mut lanes = BTreeMap::new();
        let mut opened = false;
        let mut closed = false;
        let mut frame_valid = true;
        let mut watchdog_seen = false;
        let mut line = Vec::new();
        // Current records have a write-side line limit. Stream legacy lines
        // as written, including ones that predate that limit.
        let line_limit = if modern {
            JOURNAL_LINE_BYTES as u64
        } else {
            u64::MAX
        };
        let mut bytes_left = if modern { JOURNAL_BYTES } else { usize::MAX };
        for line_number in 1_u64.. {
            line.clear();
            let read = (&mut *file).take(line_limit).read_until(b'\n', &mut line);
            match read {
                Ok(0) => break,
                Err(e) => {
                    report(line_number, &e);
                    frame_valid = false;
                    break;
                }
                Ok(n) => {
                    let Some(remaining) = bytes_left.checked_sub(n) else {
                        report(line_number, &"journal exceeds its byte limit");
                        frame_valid = false;
                        break;
                    };
                    bytes_left = remaining;
                }
            }
            if line.last() != Some(&b'\n') {
                report(
                    line_number,
                    &"a partial record (no line ending within the record limit)",
                );
                frame_valid = false;
                break;
            }
            if closed {
                report(line_number, &"record appears after the closing record");
                frame_valid = false;
                break;
            }
            let record = match serde_json::from_slice::<JournalRecord>(&line) {
                Ok(record) => record,
                Err(e) => {
                    report(line_number, &e);
                    continue;
                }
            };
            if !opened {
                let JournalRecord::Opened { run_id } = &record else {
                    report(line_number, &"record appears before the opening record");
                    frame_valid = false;
                    continue;
                };
                if self
                    .run_id
                    .is_some_and(|expected| expected != run_id.as_str())
                {
                    report(
                        line_number,
                        &format_args!("opening record names unexpected run {run_id:?}"),
                    );
                    frame_valid = false;
                    break;
                }
                opened = true;
            } else if let JournalRecord::Opened { .. } = record {
                report(line_number, &"second opening record");
                frame_valid = false;
                break;
            }
            if let Some(known) = &self.known_lanes
                && let Err(reason) = validate_lane(&record, known, modern.then_some(&mut lanes))
            {
                report(line_number, &reason);
                continue;
            }
            if is_watchdog_record(&record) {
                watchdog_seen = true;
            }
            if matches!(record, JournalRecord::Closed) {
                if lanes.values().any(|active| *active) {
                    report(line_number, &"closing record leaves an unfinished lane");
                    frame_valid = false;
                }
                if !watchdog_seen && matches!(&self.marker, Ok(WatchdogMarker::Fired)) {
                    visit(watchdog_record());
                    watchdog_seen = true;
                }
                closed = true;
            }
            visit(record);
        }
        if opened && !watchdog_seen && matches!(&self.marker, Ok(WatchdogMarker::Fired)) {
            visit(watchdog_record());
        }
        if unreported != 0 {
            errors.push(format!("{unreported} additional journal errors"));
        }
        if let Err(e) = &self.marker {
            let path = self.path.with_file_name(WATCHDOG_FILE);
            errors.push(format!("{} could not be read: {e}", output::path(&path)));
        }
        (closed && frame_valid, errors)
    }
}

fn validate_lane(
    record: &JournalRecord,
    known: &BTreeSet<usize>,
    active: Option<&mut BTreeMap<usize, bool>>,
) -> Result<(), String> {
    if active.is_some()
        && let JournalRecord::Terminated(t) = record
    {
        let valid = match t.scope {
            TerminationScope::Run => t.lane.is_none() && t.stream.is_none(),
            TerminationScope::Lane => t.lane.is_some(),
            TerminationScope::Stream => t.lane.is_some() && t.stream.is_some(),
        };
        if !valid {
            return Err("termination scope disagrees with its lane or stream".into());
        }
    }
    let lane = match record {
        JournalRecord::LaneStarted { lane }
        | JournalRecord::LaneFinished { lane, .. }
        | JournalRecord::LaneBuildFailed { lane, .. }
        | JournalRecord::LaneSuperseded { lane, .. }
        | JournalRecord::Observed { lane, .. }
        | JournalRecord::ObservedEnd { lane, .. }
        | JournalRecord::ProcessExited { lane, .. }
        | JournalRecord::SpawnFailed { lane, .. } => *lane,
        JournalRecord::Terminated(t) => match t.lane {
            Some(lane) => lane,
            None => return Ok(()),
        },
        JournalRecord::Opened { .. } | JournalRecord::Closed => return Ok(()),
    };
    if !known.contains(&lane) {
        return Err(format!("record names unknown lane {lane}"));
    }

    let Some(active) = active else { return Ok(()) };
    let previous = active.get(&lane).copied();
    match record {
        JournalRecord::LaneStarted { .. } if previous.is_none() => {
            active.insert(lane, true);
        }
        JournalRecord::LaneFinished { .. } if previous == Some(true) => {
            active.insert(lane, false);
        }
        // Focused tests can fail a sweep rebuild before starting iterations.
        JournalRecord::LaneBuildFailed { .. } if previous != Some(false) => {
            active.insert(lane, false);
        }
        // A rebuild can supersede an inventory before the lane starts.
        JournalRecord::LaneSuperseded { .. } if previous != Some(false) => {}
        // A lane-wide stop can describe work held back by fail-fast.
        JournalRecord::Terminated(t)
            if t.scope == TerminationScope::Lane && previous != Some(false) => {}
        JournalRecord::Observed { .. }
        | JournalRecord::ObservedEnd { .. }
        | JournalRecord::ProcessExited { .. }
        | JournalRecord::SpawnFailed { .. }
        | JournalRecord::Terminated(_)
            if previous == Some(true) => {}
        _ => return Err(format!("record is out of order for lane {lane}")),
    }
    Ok(())
}

/// Collect a journal for tests that inspect record order.
#[cfg(test)]
pub(crate) fn read_journal(path: &Path) -> (Vec<JournalRecord>, bool, Vec<String>) {
    let mut reader = match JournalReader::open(path, None) {
        Ok(reader) => reader,
        Err(e) => {
            return (
                Vec::new(),
                false,
                vec![format!("{} could not be read: {e}", output::path(path))],
            );
        }
    };
    let mut records = Vec::new();
    let (closed, errors) = reader.replay(|record| records.push(record));
    (records, closed, errors)
}

/// The cause a cooperative stop is: the phase watchdog when it fired, an
/// interrupt otherwise. Decided here, where the watchdog is known, so the
/// runner never has to.
pub(crate) fn stop_cause() -> TerminationCause {
    run_stop_cause(active_check_run().as_deref())
}

fn run_stop_cause(run: Option<&CheckRun>) -> TerminationCause {
    if run.and_then(CheckRun::fired).is_some() {
        TerminationCause::PhaseDeadline
    } else {
        TerminationCause::Interrupt
    }
}

/// Record why a run ended early with `error`, and return the termination that
/// decided it: a stop (interrupt, phase watchdog) is the run's, and anything
/// else that ends it - a blown budget, a refusal - is the run's too, carrying
/// the lane's own `decisive` termination when it recorded one (a per-test
/// timeout ends the test phase, so the tests not yet started stay unobserved
/// because of it, while tests already in flight can still finish). Journaled
/// run-wide, so every execution the run never reached reads as unobserved for
/// a stated reason. An earlier termination on the record keeps its own
/// executions.
pub(crate) fn record_run_stop(
    error: &DevError,
    decisive: Option<Termination>,
) -> Option<Termination> {
    let run = active_check_run();
    let record = |cause| {
        let t = Termination {
            scope: TerminationScope::Run,
            lane: None,
            stream: None,
            cause,
            test: None,
            charged: None,
        };
        if let Some(run) = &run {
            run.append_journal(&JournalRecord::Terminated(t.clone()));
        }
        t
    };
    let stop = match error {
        DevError::Interrupted => record(run_stop_cause(run.as_deref())),
        _ if crate::shutdown::should_unwind() => record(run_stop_cause(run.as_deref())),
        _ => record(
            decisive
                .as_ref()
                .map_or(TerminationCause::FailFast, |t| t.cause),
        ),
    };
    decisive.or(Some(stop))
}

/// One lane's handle on its run's journal. The tap keeps the first
/// termination, failed builds, and the planned binaries that presented a
/// stream so its memory use stays bounded as records arrive.
#[derive(Clone)]
pub(crate) struct LaneTap {
    lane: usize,
    run: Weak<CheckRun>,
    state: Arc<Mutex<TapState>>,
    runtime: Option<Arc<super::super::runtime_budget::LaneTiming>>,
    /// The sweep a check lane reports its failed tests under. `None` collects
    /// none: `brokkr test` shows its output as it streams.
    sweep: Option<Arc<str>>,
}

#[derive(Default)]
struct TapState {
    first_termination: Option<Termination>,
    failed_builds: BTreeSet<Resolution>,
    /// Bounded by the lane's planned binaries: only attributed streams add.
    seen_units: BTreeSet<BinaryUnit>,
    /// Failed tests since the last [`LaneTap::report_failures`].
    failures: Vec<ObservedFailure>,
    /// Every test that failed or overran, by name alone.
    failed: Vec<FailedName>,
}

/// One failed test as the run's closing list names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FailedName {
    pub(crate) resolution: Option<String>,
    /// With its binary, when the stream says which.
    pub(crate) test: String,
    pub(crate) how: FailedHow,
    /// The test's own name, all that a deadline on a shared stream knows.
    bare: String,
    placed: bool,
}

impl FailedName {
    /// What `rec` says failed. A test stopped by something else than its own
    /// deadline did not.
    fn of(rec: &JournalRecord) -> Option<Self> {
        match rec {
            JournalRecord::Observed { origin, event, .. }
            | JournalRecord::ObservedEnd { origin, event, .. } => {
                let ObsEvent::Finished { name, result } = event else {
                    return None;
                };
                let how = match result {
                    TestResult::Failed => FailedHow::Failed,
                    TestResult::TimedOut => FailedHow::TimedOut,
                    TestResult::Ok | TestResult::Ignored | TestResult::Interrupted => return None,
                };
                let (resolution, test) = origin.identify(name);
                Some(Self {
                    resolution: resolution.map(str::to_owned),
                    test,
                    how,
                    bare: name.clone(),
                    placed: true,
                })
            }
            JournalRecord::Terminated(t) if t.cause == TerminationCause::PerTestDeadline => {
                let bare = t.test.clone()?;
                let (resolution, test) = match &t.charged {
                    Some(charged) => (charged.resolution.clone(), charged.unit.test_name(&bare)),
                    None => (None, bare.clone()),
                };
                Some(Self {
                    resolution,
                    test,
                    how: FailedHow::TimedOut,
                    bare,
                    placed: t.charged.is_some(),
                })
            }
            _ => None,
        }
    }

    /// Add to `known`, once per execution: a deadline and a result can both
    /// describe one, and the deadline may not know its binary.
    fn note(self, known: &mut Vec<Self>) {
        let same = known.iter_mut().find(|other| {
            if self.placed && other.placed {
                (&self.resolution, &self.test) == (&other.resolution, &other.test)
            } else {
                self.bare == other.bare
            }
        });
        let Some(other) = same else {
            known.push(self);
            return;
        };
        let how = if self.how == FailedHow::TimedOut {
            self.how
        } else {
            other.how
        };
        if self.placed {
            *other = self;
        }
        other.how = how;
    }
}

/// One failed test as a libtest stream reported it.
struct ObservedFailure {
    origin: StreamOrigin,
    name: String,
    text: Arc<str>,
}

impl ObservedFailure {
    fn describe(&self, sweep: &str) -> FailedTest {
        let (resolution, what) = self.origin.identify(&self.name);
        let resolution = resolution.map_or_else(String::new, |r| format!(" ({r})"));
        let text = printable(&self.text);
        let text = text.trim_end();
        FailedTest {
            heading: printable(&format!("FAIL {sweep}{resolution}: {what}")),
            output: if text.is_empty() {
                "(its record carried no output)".into()
            } else {
                text.to_owned()
            },
        }
    }
}

impl LaneTap {
    pub(crate) fn new(lane: usize) -> Self {
        // Resolve the CLI's active run once. Runner workers and callbacks
        // use that captured owner even if a later command becomes active.
        Self::for_run(lane, active_check_run().as_ref())
    }

    fn for_run(lane: usize, run: Option<&Arc<CheckRun>>) -> Self {
        Self {
            lane,
            run: run.map(Arc::downgrade).unwrap_or_default(),
            state: Arc::default(),
            runtime: None,
            sweep: None,
        }
    }

    pub(crate) fn for_check(lane: usize, label: &str) -> Self {
        let mut tap = Self::new(lane);
        tap.runtime = Some(Arc::new(super::super::runtime_budget::LaneTiming::new(
            label,
        )));
        tap.sweep = Some(label.into());
        tap
    }

    /// Report every failed test observed since the last call, whole. For the
    /// check's own thread, after each run that ended, however it ended: the
    /// sink only collects, because it runs on the thread that reads the test's
    /// output, and a slow console or log there would age the tests still
    /// running. Sorted, so concurrent binaries report in one order.
    pub(crate) fn report_failures(&self, console: &ConsoleSession) {
        let Some(sweep) = &self.sweep else {
            return;
        };
        let observed = self
            .state
            .lock()
            .map(|mut state| std::mem::take(&mut state.failures))
            .unwrap_or_default();
        let mut failures: Vec<FailedTest> = observed
            .iter()
            .map(|failure| failure.describe(sweep))
            .collect();
        failures.sort_by(|a, b| a.heading.cmp(&b.heading));
        for failed in failures {
            report_failed_test(console, failed);
        }
    }

    pub(crate) fn collect_runtime(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.collect();
        }
    }

    pub(crate) fn lane(&self) -> usize {
        self.lane
    }

    pub(crate) fn record(&self, rec: JournalRecord) {
        self.record_acknowledged(rec);
    }

    /// The tests that failed or overran so far, whatever became of the journal.
    pub(crate) fn failed_tests(&self) -> Vec<FailedName> {
        self.state
            .lock()
            .map(|state| state.failed.clone())
            .unwrap_or_default()
    }

    fn record_acknowledged(&self, rec: JournalRecord) -> bool {
        // Ahead of the journal, whose write can block past the point where the
        // lane collects.
        if let Some(failed) = FailedName::of(&rec)
            && let Ok(mut state) = self.state.lock()
        {
            failed.note(&mut state.failed);
        }
        if let Some(runtime) = &self.runtime {
            runtime.observe(&rec);
        }
        let appended = self
            .run
            .upgrade()
            .is_some_and(|run| run.append_journal(&rec));
        if let Ok(mut s) = self.state.lock() {
            match rec {
                JournalRecord::Terminated(t) if s.first_termination.is_none() => {
                    s.first_termination = Some(t);
                }
                JournalRecord::Observed {
                    origin: StreamOrigin::Binary { unit, .. },
                    ..
                } => {
                    s.seen_units.insert(unit);
                }
                _ => {}
            }
        }
        appended
    }

    pub(crate) fn note_build_failure(&self, resolution: Resolution) {
        if let Ok(mut state) = self.state.lock() {
            state.failed_builds.insert(resolution);
        }
    }

    /// A build failure closes the lane in the journal. Write exactly one
    /// finish, after all its resolutions have had a chance to run.
    pub(crate) fn finish(&self, passed: bool) {
        let lane = self.lane();
        let failed_builds = self
            .state
            .lock()
            .map(|mut state| std::mem::take(&mut state.failed_builds))
            .unwrap_or_default();
        self.record(if !passed && !failed_builds.is_empty() {
            JournalRecord::LaneBuildFailed {
                lane,
                resolutions: Some(failed_builds),
            }
        } else {
            JournalRecord::LaneFinished { lane, passed }
        });
    }

    pub(crate) fn terminate(
        &self,
        scope: TerminationScope,
        cause: TerminationCause,
        test: Option<String>,
    ) {
        self.record(JournalRecord::Terminated(Termination {
            scope,
            lane: Some(self.lane),
            stream: None,
            cause,
            test,
            charged: None,
        }));
    }

    /// The planned binaries that presented an attributed stream so far.
    pub(crate) fn seen_units(&self) -> BTreeSet<BinaryUnit> {
        self.state
            .lock()
            .map(|s| s.seen_units.clone())
            .unwrap_or_default()
    }

    /// The first termination this lane recorded: the one that decided it.
    pub(crate) fn decisive_termination(&self) -> Option<Termination> {
        self.state
            .lock()
            .ok()
            .and_then(|s| s.first_termination.clone())
    }

    /// A sink for one runner call. `origin` resolves each stream's source
    /// against the lane's plan. `shared` marks a cargo-launched run, whose
    /// own (`Process`) stream is cargo's: a kill charged there took the whole
    /// cargo group down, so it is lane-wide rather than one stream's.
    pub(crate) fn sink(
        &self,
        origin: impl Fn(&StreamSource) -> StreamOrigin + Send + Sync + 'static,
        shared: bool,
    ) -> ObservationSink {
        let tap = self.clone();
        std::sync::Arc::new(move |o: Observation| {
            let origin = origin(&o.source);
            // Ahead of the journal, whose write can block past the point
            // where the lane collects.
            if let (Some(_), Some(failure), ObsEvent::Finished { name, .. }) =
                (&tap.sweep, o.failure, &o.event)
                && let Ok(mut state) = tap.state.lock()
            {
                state.failures.push(ObservedFailure {
                    origin: origin.clone(),
                    name: name.clone(),
                    text: failure.text,
                });
            }
            let rec = match o.event {
                ObsEvent::Killed { cause, test } => {
                    let one_test = match &origin {
                        StreamOrigin::Binary { one_test, .. } => one_test.clone(),
                        _ => None,
                    };
                    let (cause, test) = match (cause, one_test) {
                        // A process launched for one test: whatever clock
                        // killed it was that test's own.
                        (
                            KillCause::PerTest
                            | KillCause::NoCompletion
                            | KillCause::Idle
                            | KillCause::Wall,
                            Some(t),
                        ) => (TerminationCause::PerTestDeadline, Some(t)),
                        (KillCause::PerTest, None) => (TerminationCause::PerTestDeadline, test),
                        (KillCause::NoCompletion | KillCause::Idle | KillCause::Wall, None) => {
                            (TerminationCause::RunDeadline, None)
                        }
                        (KillCause::Cancelled, _) => (TerminationCause::SiblingTimeout, None),
                        (KillCause::Stopped, _) => {
                            (run_stop_cause(tap.run.upgrade().as_deref()), None)
                        }
                    };
                    let lane_wide =
                        shared && matches!(o.source, StreamSource::Process | StreamSource::Cargo);
                    // A kill on one binary's stream is that binary's: the
                    // test it names is charged there and nowhere else.
                    let charged = match (&origin, &test, lane_wide) {
                        (
                            StreamOrigin::Binary {
                                resolution, unit, ..
                            },
                            Some(_),
                            false,
                        ) => Some(ChargedTo {
                            resolution: resolution.clone(),
                            unit: unit.clone(),
                        }),
                        _ => None,
                    };
                    JournalRecord::Terminated(Termination {
                        scope: if lane_wide {
                            TerminationScope::Lane
                        } else {
                            TerminationScope::Stream
                        },
                        lane: Some(tap.lane),
                        stream: Some(o.stream),
                        cause,
                        test,
                        charged,
                    })
                }
                ObsEvent::Exited { code, signal } => JournalRecord::ProcessExited {
                    lane: tap.lane,
                    stream: o.stream,
                    code,
                    signal,
                },
                event => JournalRecord::Observed {
                    lane: tap.lane,
                    stream: o.stream,
                    origin,
                    event,
                },
            };
            tap.record_acknowledged(rec)
        })
    }
}

#[cfg(test)]
mod journal_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn plan(run_id: &str) -> AccountingPlan {
        use super::super::super::lanes::{LaneIdx, LaneKind};
        use super::super::plan::LaneRecord;
        AccountingPlan {
            run_id: run_id.into(),
            lanes: vec![LaneRecord::empty(
                LaneIdx::new(0),
                "test".into(),
                LaneKind::Serial,
                "shape".into(),
            )],
            ..AccountingPlan::default()
        }
    }

    fn write_records(path: &Path, records: &[JournalRecord]) {
        let mut file = File::create(path).unwrap();
        for record in records {
            serde_json::to_writer(&mut file, record).unwrap();
            file.write_all(b"\n").unwrap();
        }
    }

    #[test]
    fn watchdog_uses_its_own_file_and_replays_once_even_after_close() {
        let console = &crate::output::ConsoleSession::new();
        let journal = RunJournal::default();
        let dir = crate::test_scratch::SCRATCH.dir("accounting", "separate_watchdog");
        let plan = plan("100-2");
        let paths = journal.open(console, &dir, &plan).unwrap();
        let before = std::fs::read(&paths.journal).unwrap();
        journal.write_watchdog_marker(console);
        assert_eq!(std::fs::read(&paths.journal).unwrap(), before);
        assert_eq!(
            std::fs::read(paths.journal.with_file_name(WATCHDOG_FILE)).unwrap(),
            b"1"
        );

        let (records, closed, errors) = read_journal(&paths.journal);
        assert!(!closed && errors.is_empty(), "{errors:?}");
        assert_eq!(records.last(), Some(&watchdog_record()));

        let unconfirmed = journal.close(console, || false);
        journal.write_watchdog_marker(console);
        let (records, closed, errors) = read_journal(&paths.journal);
        assert!(closed && errors.is_empty(), "{errors:?}");
        assert_eq!(records.iter().filter(|r| is_watchdog_record(r)).count(), 1);
        assert_eq!(records.last(), Some(&JournalRecord::Closed));
        assert!(!unconfirmed);
    }

    #[test]
    fn a_watchdog_stop_before_open_is_written_when_the_marker_becomes_available() {
        let console = &crate::output::ConsoleSession::new();
        let journal = RunJournal::default();
        journal.write_watchdog_marker(console);
        let dir = crate::test_scratch::SCRATCH.dir("accounting", "pending_watchdog");
        let paths = journal.open(console, &dir, &plan("100-1")).unwrap();

        assert_eq!(
            std::fs::read(paths.journal.with_file_name(WATCHDOG_FILE)).unwrap(),
            b"1"
        );
        let (records, closed, errors) = read_journal(&paths.journal);
        assert!(!closed && errors.is_empty(), "{errors:?}");
        assert_eq!(records.last(), Some(&watchdog_record()));
    }

    /// One entry per execution, whichever records describe it, and none for a
    /// test that something else stopped.
    #[test]
    fn failed_tests_are_named_once_and_collateral_kills_are_not() {
        let unit = |target: &str| BinaryUnit {
            package_id: "p".into(),
            package: "p".into(),
            kind: "test".into(),
            target: target.into(),
        };
        let finished = |target: &str, name: &str, result| JournalRecord::Observed {
            lane: 0,
            stream: 1,
            origin: StreamOrigin::Engine {
                resolution: None,
                unit: unit(target),
            },
            event: ObsEvent::Finished {
                name: name.into(),
                result,
            },
        };
        let ended = |cause, name: &str, charged: Option<&str>| {
            JournalRecord::Terminated(Termination {
                scope: TerminationScope::Stream,
                lane: Some(0),
                stream: Some(1),
                cause,
                test: Some(name.into()),
                charged: charged.map(|target| ChargedTo {
                    resolution: None,
                    unit: unit(target),
                }),
            })
        };
        let tap = LaneTap::for_run(0, None);
        for record in [
            finished("a", "passes", TestResult::Ok),
            finished("a", "same", TestResult::Failed),
            finished("b", "same", TestResult::Failed),
            finished("a", "cut", TestResult::Interrupted),
            ended(TerminationCause::PerTestDeadline, "slow", Some("a")),
            finished("a", "slow", TestResult::Failed),
            ended(TerminationCause::PerTestDeadline, "unplaced", None),
            finished("b", "unplaced", TestResult::Failed),
            ended(TerminationCause::SiblingTimeout, "sibling", Some("a")),
        ] {
            tap.record(record);
        }
        let named: Vec<(String, FailedHow)> = tap
            .failed_tests()
            .into_iter()
            .map(|failed| (failed.test, failed.how))
            .collect();
        assert_eq!(
            named,
            [
                ("p [test a]::same".to_owned(), FailedHow::Failed),
                ("p [test b]::same".to_owned(), FailedHow::Failed),
                ("p [test a]::slow".to_owned(), FailedHow::TimedOut),
                ("p [test b]::unplaced".to_owned(), FailedHow::TimedOut),
            ]
        );
    }

    /// A check lane's tap reports a failure whole, with a timeout after it,
    /// and says where it came from. `uncaptured_failure` is the runner's.
    #[test]
    fn a_failure_before_a_timeout_is_reported_whole() {
        use crate::test_runner::{
            Ceilings, LaneVerdict, Launch, LibtestArgs, LibtestEnv, LibtestInvocation, Observe,
            RunContext, StopSignal, lane_verdict, run_libtest,
        };
        let root = crate::test_scratch::SCRATCH.dir("accounting", "failure_then_timeout");
        std::fs::write(
            root.join("harness.sh"),
            r#"printf '%s\n' \
  '{"type":"suite","event":"started","test_count":3}' \
  '{"type":"test","event":"started","name":"bad"}' \
  '{"type":"test","event":"failed","name":"bad","stdout":"first line\nsecond line\nlast line\n"}' \
  '{"type":"test","event":"started","name":"quiet"}' \
  '{"type":"test","event":"failed","name":"quiet"}' \
  '{"type":"test","event":"started","name":"hangs"}'
exec sleep 30
"#,
        )
        .unwrap();
        let console = &crate::output::ConsoleSession::new();
        let log = root.join("run.log");
        console.open_run_log(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&log)
                .unwrap(),
        );
        let tap = LaneTap::for_check(0, "serial");
        let detail = "cargo's shared stream";
        let sink = tap.sink(
            move |_| StreamOrigin::Unattributed {
                detail: detail.into(),
            },
            false,
        );
        let launch = Launch::Direct { program: "/bin/sh" };
        let run = run_libtest(
            console,
            launch,
            LibtestInvocation {
                args: LibtestArgs::from_argv(launch, &["harness.sh"]).unwrap(),
                cwd: &root,
                state_root: &root,
                env: LibtestEnv::Direct(&[]),
                context: RunContext::new(StopSignal::new(|| false), |_| {}),
                abort: None,
            },
            Ceilings::shared_harness_with(std::time::Duration::from_secs(1)),
            &Observe {
                sink: Some(sink),
                ..Observe::default()
            },
            |_| {},
            |_| {},
            |_| {},
        )
        .unwrap();
        assert_eq!(lane_verdict(&run.outcome), LaneVerdict::BudgetBlown);
        assert!(run.uncaptured_failure, "quiet's record carried no output");
        tap.report_failures(console);
        tap.report_failures(console);
        let log = std::fs::read_to_string(&log).unwrap();
        let whole = "[error]   FAIL serial: bad (on cargo's shared stream)\n\
                     [error]   first line\n[error]   second line\n[error]   last line\n";
        assert_eq!(log.matches(whole).count(), 1, "{log}");
        assert!(log.contains("FAIL serial: quiet (on"), "{log}");
    }

    #[test]
    fn a_tap_and_watchdog_keep_their_own_run() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("accounting", "stale_tap");
        let first = Arc::new(CheckRun::new(None));
        let first_paths = first.journal().open(console, &dir, &plan("100-1")).unwrap();
        let old = LaneTap::for_run(0, Some(&first));
        let second = Arc::new(CheckRun::new(None));
        let second_paths = second
            .journal()
            .open(console, &dir, &plan("100-2"))
            .unwrap();
        let live = LaneTap::for_run(0, Some(&second));

        old.record(JournalRecord::LaneStarted { lane: 0 });
        live.record(JournalRecord::LaneStarted { lane: 0 });
        first.journal().write_watchdog_marker(console);
        old.finish(false);
        first.close_journal(console);
        assert!(!old.record_acknowledged(JournalRecord::LaneStarted { lane: 0 }));
        first.journal().write_watchdog_marker(console);
        live.finish(true);
        second.close_journal(console);

        for (paths, passed) in [(first_paths, false), (second_paths, true)] {
            let (records, closed, errors) = read_journal(&paths.journal);
            assert!(closed && errors.is_empty(), "{errors:?}");
            assert_eq!(
                records
                    .iter()
                    .filter(|r| matches!(r, JournalRecord::LaneStarted { lane: 0 }))
                    .count(),
                1
            );
            assert!(records.contains(&JournalRecord::LaneFinished { lane: 0, passed }));
            assert_eq!(
                records.iter().filter(|r| is_watchdog_record(r)).count(),
                usize::from(!passed)
            );
        }
    }

    #[test]
    fn replay_rejects_the_wrong_run_or_records_outside_its_frame() {
        let dir = crate::test_scratch::SCRATCH.dir("accounting", "validate_frame");
        let path = dir.join("journal.jsonl");
        let plan = plan("100-3");
        let opened = JournalRecord::Opened {
            run_id: plan.run_id.clone(),
        };
        let wrong = JournalRecord::Opened {
            run_id: "100-4".into(),
        };
        std::fs::write(dir.join(WATCHDOG_FILE), WATCHDOG_MARKER).unwrap();

        write_records(&path, &[wrong.clone(), JournalRecord::Closed]);
        let mut reader = JournalReader::open(&path, Some(&plan)).unwrap();
        let mut accepted = Vec::new();
        let (closed, errors) = reader.replay(|record| accepted.push(record));
        assert!(!closed && accepted.is_empty());
        assert!(errors[0].contains("unexpected run"), "{errors:?}");

        write_records(&path, &[opened.clone(), JournalRecord::Closed, wrong]);
        let (closed, errors) = reader.replay(|record| accepted.push(record));
        assert!(!closed);
        assert_eq!(
            accepted,
            vec![opened, watchdog_record(), JournalRecord::Closed]
        );
        assert!(errors[0].contains("after the closing record"), "{errors:?}");
    }

    #[test]
    fn replay_checks_lane_lifetime_and_accepts_the_legacy_shape() {
        let dir = crate::test_scratch::SCRATCH.dir("accounting", "validate_lanes");
        let path = dir.join("journal.jsonl");
        let marker = dir.join(WATCHDOG_FILE);
        let plan = plan("100-3");
        let opened = JournalRecord::Opened {
            run_id: plan.run_id.clone(),
        };
        let finished = JournalRecord::LaneFinished {
            lane: 0,
            passed: true,
        };
        let foreign = JournalRecord::LaneStarted { lane: 1 };
        write_records(
            &path,
            &[
                opened.clone(),
                foreign,
                finished.clone(),
                JournalRecord::Closed,
            ],
        );

        let mut accepted = Vec::new();
        std::fs::write(&marker, b"").unwrap();
        let mut reader = JournalReader::open(&path, Some(&plan)).unwrap();
        let (closed, errors) = reader.replay(|record| accepted.push(record));
        assert!(closed);
        assert!(errors[0].contains("unknown lane 1"), "{errors:?}");
        assert!(errors[1].contains("out of order for lane 0"), "{errors:?}");
        assert_eq!(accepted, vec![opened.clone(), JournalRecord::Closed]);

        std::fs::remove_file(marker).unwrap();
        write_records(
            &path,
            &[opened.clone(), finished.clone(), JournalRecord::Closed],
        );
        let mut reader = JournalReader::open(&path, Some(&plan)).unwrap();
        accepted.clear();
        let (closed, errors) = reader.replay(|record| accepted.push(record));
        assert!(closed && errors.is_empty());
        assert_eq!(accepted, vec![opened, finished, JournalRecord::Closed]);
    }

    #[test]
    fn quota_rejects_a_whole_record_and_keeps_the_first_error() {
        let dir = crate::test_scratch::SCRATCH.dir("accounting", "journal_quota");
        let path = dir.join("journal.jsonl");
        let opened = JournalRecord::Opened {
            run_id: "100-3".into(),
        };
        let encoded = serde_json::to_vec(&opened).unwrap();
        let mut journal = JournalFile {
            file: File::create_new(&path).unwrap(),
            path: path.clone(),
            bytes_left: encoded.len() + 2,
            watchdog_recorded: false,
            failed: None,
        };
        journal.record(&opened);
        journal.record(&JournalRecord::LaneStarted { lane: 0 });
        let first_failure = journal.failed.as_ref().unwrap().to_string();
        journal.record(&JournalRecord::Closed);
        assert_eq!(journal.failed.as_ref().unwrap().to_string(), first_failure);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            [encoded, vec![b'\n']].concat()
        );
        let (records, closed, errors) = read_journal(&path);
        assert!(!closed && errors.is_empty());
        assert_eq!(records, vec![opened]);

        let mut buffer = LimitedBuffer::new(3);
        assert!(serde_json::to_writer(&mut buffer, "1234").is_err());
        assert!(buffer.bytes.len() <= 3);
    }

    #[test]
    fn rollback_reserves_the_opening_slot_and_retention_uses_bytes() {
        let name = |ms| format!("{ms}-2");
        let runs: Vec<_> = (1..=11)
            .map(|ms| (name(ms), u64::from(ms == 10) * 4))
            .collect();
        assert_eq!(
            select_accounting_prune(&runs, &name(1), 10, 4),
            vec![name(2)]
        );
        assert_eq!(
            select_accounting_prune(&runs, &name(1), 10, 3),
            vec![name(10)]
        );
    }
}
