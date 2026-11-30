//! Implementation of the `history` command and best-effort history recording.
//! History tables and detail records own stdout. Notices go through the
//! console on stderr.

use crate::output::ConsoleSession;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::DevError;
use crate::git;
use crate::history;
use crate::host;
use crate::project;

const HISTORY_GIT_BUDGET: Duration = Duration::from_secs(3);

pub(crate) struct HistoryQuery {
    pub id: Option<i64>,
    pub command: Option<String>,
    pub project: Option<String>,
    pub failed: bool,
    pub status: Option<i32>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub slow: Option<i64>,
    pub limit: usize,
    pub all: bool,
}

pub(crate) fn cmd_history(console: &ConsoleSession, q: HistoryQuery) -> Result<(), DevError> {
    let db = history::HistoryDb::open()?;
    if let Some(id) = q.id {
        match db.get_by_id(id)? {
            Some(entry) => console.try_data_stdout(&history::format_detail(&entry))?,
            None => console.result_msg(&format!("no history entry with id {id}")),
        }
        return Ok(());
    }
    let filter = history::HistoryFilter {
        command: q.command,
        project: q.project,
        failed: q.failed,
        status: q.status,
        since: q.since,
        until: q.until,
        slow_ms: q.slow,
        limit: q.limit,
        all: q.all,
    };
    let entries = db.query(&filter)?;
    console.try_data_stdout(&history::format_history(&entries))?;
    Ok(())
}

/// Best-effort recording of command history. Arguments are redacted before
/// durable storage and kept as a JSON argv so boundaries survive spaces.
pub(crate) fn record_history(
    console: &ConsoleSession,
    argv: &[String],
    ended_at: SystemTime,
    elapsed_ms: u64,
    exit_code: i32,
    detection: Option<&project::Detection>,
) {
    // Sandboxes (and other minimal envs) may have neither XDG_DATA_HOME nor
    // HOME set - there's nowhere to put history.db, and emitting a warning
    // on every invocation is just noise.
    if crate::user_dirs::xdg_data_home().is_none() {
        return;
    }

    let inner = || -> Result<(), history::StoreError> {
        let ended_unix_s = completion_unix_s(ended_at).map_err(history::StoreError::Other)?;
        let db = history::HistoryDb::open_typed()?;
        let command = serde_json::to_string(&history::redact_argv(argv)).map_err(|error| {
            history::StoreError::Other(DevError::Internal(format!(
                "cannot encode history argv: {error}"
            )))
        })?;

        // Detection already parsed the governing config at startup. Reuse its
        // roots and include provenance for this best-effort metadata; the
        // watchdog backstop has no Detection and leaves these fields absent.
        let project_name = detection.map(|d| d.project.name().to_owned());
        let (commit_hash, dirty) =
            detection.map_or((None, None), |detection| git_provenance(console, detection));

        let kernel = host::kernel::kernel_version();
        let avail_memory_mb = host::memory::host_available_mib();

        let elapsed = i64::try_from(elapsed_ms).unwrap_or(i64::MAX);
        let lock_wait_ms =
            i64::try_from(crate::lockfile::total_lock_wait().as_millis()).unwrap_or(i64::MAX);

        db.insert(&history::HistoryRow {
            ended_unix_s,
            project: project_name,
            command,
            elapsed_ms: elapsed,
            exit_status: exit_code,
            commit_hash,
            dirty,
            kernel,
            avail_memory_mb,
            lock_wait_ms,
        })?;
        Ok(())
    };

    // A store this environment cannot write (a sandbox whose data dir is
    // read-only) would warn on every invocation for nothing anyone can act
    // on, so it is skipped silently; anything else is a real fault and says
    // so. `brokkr history` itself still reports every open failure.
    match inner() {
        Ok(()) => {}
        Err(e) if e.is_environmental() => {}
        // Keep late bookkeeping off stdout, which may end in a JSON trailer.
        Err(e) => console.warn_forced(&format!("history: failed to write history: {e}")),
    }
}

fn completion_unix_s(ended_at: SystemTime) -> Result<i64, DevError> {
    let seconds = match ended_at.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::from(duration.as_secs()),
        Err(error) => {
            let duration = error.duration();
            -i128::from(duration.as_secs()) - i128::from(duration.subsec_nanos() != 0)
        }
    };
    i64::try_from(seconds)
        .map_err(|_| DevError::Internal("command completion time is out of range".into()))
}

fn git_provenance(
    console: &ConsoleSession,
    detection: &project::Detection,
) -> (Option<git::ShortCommit>, Option<bool>) {
    // History runs after the handler has returned. A slow repository may
    // leave optional history fields empty; it must not extend the command
    // by a fresh full read budget for every status or blob lookup.
    let deadline = git::ReadDeadline::after(HISTORY_GIT_BUDGET);
    let root = detection.build_root.as_path();
    let Ok(commit) = git::head(console, root, deadline) else {
        return (None, None);
    };
    let dirty = git::TreeState::read_measurement_with_deadline(
        console,
        root,
        detection.config_sources.included(),
        git::sluggrs_baseline_root(detection),
        deadline,
    )
    .ok()
    .filter(|_| !deadline.expired() && !crate::shutdown::should_unwind())
    .and_then(|state| {
        let dirty = state.for_measurement_with_deadline(console, deadline);
        // The command's guards have dropped. Compare full HEADs around the
        // status and blob reads before storing their dirtiness with a hash.
        // This detects checkout movement that persists to the second read.
        // A checkout that moves away and back, or edits under the same HEAD,
        // can still race this best-effort sample.
        (git::head(console, root, deadline).is_ok_and(|after| after == commit)
            && !deadline.expired()
            && !crate::shutdown::should_unwind())
        .then_some(dirty)
    });
    (Some(commit.short()), dirty)
}
