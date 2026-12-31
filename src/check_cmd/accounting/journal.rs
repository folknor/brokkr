//! Bounded writes, run lifecycle and watchdog markers.

mod reader;
mod retention;
mod schema;
mod tap;

pub(super) use reader::JournalReader;
#[cfg(test)]
pub(crate) use reader::read_journal;
pub(super) use retention::prune_accounting_runs;
#[cfg(test)]
pub(super) use retention::runs_to_prune;
pub(crate) use schema::*;
pub(crate) use tap::LaneTap;

use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::super::{CheckRun, active_check_run};
use super::plan::AccountingPlan;
use crate::error::DevError;
use crate::output;
use crate::output::ConsoleSession;
use brokkr_lock::RunToken;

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
    assert_eq!(
        retention::run_id_millis(&legacy),
        retention::run_id_millis(&current)
    );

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

#[cfg(test)]
mod journal_tests;
