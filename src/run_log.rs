//! Per-invocation run-log reservation and retention.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Retention policy for the human-readable run logs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunLogTunables {
    pub(crate) retained: usize,
    pub(crate) history_bytes: u64,
    pub(crate) name_attempts: usize,
}

const RUN_LOGS_KEPT: usize = 10;
pub(crate) const LIVE_RUN_LOG_BYTES: usize = 64 * 1024 * 1024;
const LIVE_LOG_HEAD_BYTES: usize = 1024 * 1024;
const LIVE_LOG_TAIL_BYTES: usize = 8 * 1024 * 1024;
const LOG_GAP: &[u8] = b"\n[run log] Output omitted to stay within the run log byte limit.\n";

/// One open log. Everything fits verbatim until the first overflow. Once
/// full, keep the opening context, the start of the first explicit error,
/// and recent output. Compact in batches to leave room for subsequent writes.
pub(crate) struct LiveRunLog {
    file: std::fs::File,
    len: usize,
    head_end: usize,
    first_error: Option<(usize, usize)>,
}

impl LiveRunLog {
    pub(crate) fn new(file: std::fs::File) -> Self {
        Self {
            file,
            len: 0,
            head_end: 0,
            first_error: None,
        }
    }

    pub(crate) fn append(&mut self, text: &[u8], error: bool) -> std::io::Result<()> {
        // A single large event can overflow even an almost empty log. Keep
        // the existing output when at least half the file is still free.
        if text.len() > LIVE_RUN_LOG_BYTES - self.len && self.len > LIVE_RUN_LOG_BYTES / 2 {
            self.compact()?;
        }
        let start = self.len;
        let room = LIVE_RUN_LOG_BYTES - start;
        let first_part = if text.len() > room {
            // At least half the file is free here. Keep both ends of an
            // oversized event to preserve its heading and final diagnosis.
            let front = log_boundary(text, LIVE_LOG_HEAD_BYTES);
            let back = log_boundary(text, text.len() - (room - front - LOG_GAP.len()));
            self.write(&text[..front])?;
            self.write(LOG_GAP)?;
            self.write(&text[back..])?;
            front
        } else {
            self.write(text)?;
            if start == self.head_end && self.len <= LIVE_LOG_HEAD_BYTES {
                self.head_end = self.len;
            }
            text.len()
        };
        if error && self.first_error.is_none() && first_part != 0 {
            self.first_error = Some((
                start,
                log_boundary(text, first_part.min(LIVE_LOG_HEAD_BYTES)),
            ));
        }
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        self.file.write_all(bytes)?;
        self.len += bytes.len();
        Ok(())
    }

    fn compact(&mut self) -> std::io::Result<()> {
        use std::io::{Seek as _, SeekFrom};
        use std::os::unix::fs::FileExt as _;

        let mut keep_from = self.len.saturating_sub(LIVE_LOG_TAIL_BYTES);
        let mut pinned = Vec::new();
        if let Some((offset, len)) = self.first_error
            && offset >= self.head_end
            && offset < keep_from
        {
            if offset + len > keep_from {
                keep_from = offset;
            } else {
                pinned = vec![0; len];
                self.file.read_exact_at(&mut pinned, offset as u64)?;
            }
        }
        let mut recent = vec![0; self.len - keep_from];
        self.file.read_exact_at(&mut recent, keep_from as u64)?;
        let skip = log_boundary(&recent, 0);
        // Copy the retained bytes before shortening the file. The old tail
        // remains readable if the process exits during this rewrite.
        self.file.seek(SeekFrom::Start(self.head_end as u64))?;
        self.len = self.head_end;
        self.write(LOG_GAP)?;
        if !pinned.is_empty() {
            self.first_error = Some((self.len, pinned.len()));
            self.write(&pinned)?;
            self.head_end = self.len;
            self.write(LOG_GAP)?;
        } else if let Some((offset, len)) = self.first_error
            && offset >= keep_from + skip
        {
            self.first_error = Some((self.len + offset - keep_from - skip, len));
        }
        self.write(&recent[skip..])?;
        self.file.set_len(self.len as u64)
    }
}

/// Advance over UTF-8 continuation bytes at a retention boundary. Logs
/// below the cap preserve their original bytes.
fn log_boundary(bytes: &[u8], mut offset: usize) -> usize {
    let end = offset.saturating_add(3);
    while offset < end && bytes.get(offset).is_some_and(|byte| *byte & 0xc0 == 0x80) {
        offset += 1;
    }
    offset
}

pub(crate) const DEFAULT_RUN_LOG_TUNABLES: RunLogTunables = RunLogTunables {
    retained: RUN_LOGS_KEPT,
    history_bytes: 256 * 1024 * 1024,
    name_attempts: 1_000,
};

/// The kinds of run log, one name prefix (and one retention budget) each.
pub(crate) mod run_log_kind {
    pub(crate) const CHECK: &str = "check";
    pub(crate) const TEST: &str = "test";
    /// Commands that share one log kind outside check, test, crit and bench.
    pub(crate) const MEASURE: &str = "measure";
    /// `brokkr crit`, the criterion runner. Its old `bench-<ms>.log` logs
    /// have no writer, and their writer already retained at most ten per
    /// checkout. Criterion's benchmark output was inherited, so it did not
    /// go into those logs. Preserve them as historical records.
    pub(crate) const CRIT: &str = "crit";
    /// `brokkr bench`, a script-bench run. Not `bench`: that prefix names
    /// the logs crit wrote under its old verb.
    pub(crate) const SCRIPT_BENCH: &str = "script-bench";
}

/// Reserved before the lock, activated under it, and dropped after the
/// watchdog joins. Reserving touches no files: waiting commands cannot prune
/// the current holder's log. Nested reservations borrow the outer log.
pub(crate) struct RunLog {
    owner: bool,
}

struct LogReservation {
    root: PathBuf,
    kind: String,
    activated: bool,
}

static LOG_RESERVATION: std::sync::Mutex<Option<LogReservation>> = std::sync::Mutex::new(None);

impl RunLog {
    pub(crate) fn begin(state_root: &Path, kind: &str) -> Self {
        let owner = {
            let mut reservation = LOG_RESERVATION
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reservation.is_some() {
                false
            } else {
                *reservation = Some(LogReservation {
                    root: state_root.to_owned(),
                    kind: kind.to_owned(),
                    activated: false,
                });
                true
            }
        };
        // A reservation made inside an existing hold needs no fresh
        // acquisition. A stopped hold activates it too: the log records the
        // command, its refusal and its unwind included, and starts no work.
        // The guard keeps the hold live, and the flock held, across the
        // activation's pruning.
        if let Some(_hold) = crate::lockfile::live_hold() {
            activate_run_log();
        }
        Self { owner }
    }
}

/// Called by the real lock's drain hook, after flock and before any toolchain
/// narration. Re-entrant acquisitions never reopen or prune the log.
pub(crate) fn activate_run_log() {
    let mut reservation = LOG_RESERVATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(log) = reservation.as_mut()
        && !log.activated
    {
        log.activated = true;
        open_run_log(&log.root, &log.kind);
    }
}

impl Drop for RunLog {
    fn drop(&mut self) {
        if self.owner {
            let mut reservation = LOG_RESERVATION
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::output::close_run_log();
            reservation.take();
        }
    }
}

/// Open this run's log under `<state_root>/.brokkr/check-logs/` as
/// `<kind>-<ms>.log`, pruning the oldest of that kind so that at most
/// [`RUN_LOGS_KEPT`] remain. Best-effort: a log that cannot be opened costs the
/// record, never the run.
fn open_run_log(state_root: &Path, kind: &str) {
    open_run_log_with(state_root, kind, &DEFAULT_RUN_LOG_TUNABLES, SystemTime::now);
}

/// Open with explicit policy and clock inputs so naming and retention do not
/// depend on a test machine's wall clock or the production retention budget.
fn open_run_log_with(
    state_root: &Path,
    kind: &str,
    tunables: &RunLogTunables,
    now: impl FnOnce() -> SystemTime,
) {
    let state = crate::clean::layout::ProjectState::new(state_root);
    let dir = state.check_logs_dir();
    if let Err(error) = state.store_dir(&dir) {
        crate::output::warn(&format!(
            "could not create run-log directory {}: {error}; continuing without a run log",
            crate::output::path(&dir)
        ));
        return;
    }
    let (before, list_error) = list_log_paths(&dir);
    if let Some(error) = list_error {
        crate::output::warn(&format!(
            "could not list all existing run logs in {}: {error}. \
             Using the visible logs for naming and retention",
            crate::output::path(&dir)
        ));
    }
    let first_stamp = next_log_stamp(&before, kind, now());
    let (current, file) = match create_unique_log(&dir, kind, first_stamp, tunables.name_attempts) {
        Ok(opened) => opened,
        Err(error) => {
            crate::output::warn(&format!(
                "could not open a unique {kind} run log in {}: {error}; continuing without a run log",
                crate::output::path(&dir)
            ));
            return;
        }
    };
    let mut failures = Vec::new();
    let prune = select_logs_to_prune(&before, kind, &current, tunables, |path| {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => Some(meta.len()),
            Ok(_) => None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                failures.push(format!(
                    "could not size {}: {error}",
                    crate::output::path(path)
                ));
                None
            }
        }
    });
    failures.extend(remove_logs(prune));
    crate::output::open_run_log(file);
    for failure in failures {
        crate::output::warn(&format!("{kind} run log retention: {failure}"));
    }
    let argv: Vec<String> = std::env::args().collect();
    crate::output::detail(&format!("argv: {}", argv.join(" ")));
    if let Ok(cwd) = std::env::current_dir() {
        crate::output::detail(&format!("cwd: {}", cwd.display()));
    }
}

/// Only regular files can be run logs. Other entries can still occupy a name,
/// which exclusive creation handles without counting them toward retention.
fn list_log_paths(dir: &Path) -> (Vec<PathBuf>, Option<std::io::Error>) {
    match std::fs::read_dir(dir) {
        Ok(entries) => collect_log_paths(entries.filter_map(|entry| {
            entry
                .and_then(|entry| Ok(entry.file_type()?.is_file().then(|| entry.path())))
                .transpose()
        })),
        Err(error) => (Vec::new(), Some(error)),
    }
}

/// Keep the paths yielded on either side of an entry error and report the
/// first error for the listing as a whole.
fn collect_log_paths(
    entries: impl Iterator<Item = std::io::Result<PathBuf>>,
) -> (Vec<PathBuf>, Option<std::io::Error>) {
    let mut paths = Vec::new();
    let mut first_error = None;
    for entry in entries {
        match entry {
            Ok(path) => paths.push(path),
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }
    }
    (paths, first_error)
}

/// Open exclusively and retry only when the candidate is already occupied.
/// If the next decimal name exceeds the filesystem limit, return the error.
fn create_unique_log(
    dir: &Path,
    kind: &str,
    mut stamp: String,
    name_attempts: usize,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    let mut attempts_left = name_attempts.max(1);
    loop {
        let path = dir.join(format!("{kind}-{stamp:0>15}.log"));
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path);
        match opened {
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists && attempts_left > 1 =>
            {
                stamp = increment_log_stamp(&stamp);
                attempts_left -= 1;
            }
            result => return result.map(|file| (path, file)),
        }
    }
}

/// Remove pruned logs, returning what could not be removed: a failed prune
/// silently defeats the retention bound. A log already gone counts as removed.
fn remove_logs(paths: Vec<PathBuf>) -> Vec<String> {
    paths
        .into_iter()
        .filter_map(|path| match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Some(format!(
                "could not prune {}: {e}",
                crate::output::path(&path)
            )),
            _ => None,
        })
        .collect()
}

/// Advance past every visible stamp of this kind. Use the wall time as a
/// floor when it fits the unsigned filename grammar. With a pre-epoch
/// clock and no visible logs, start the filename sequence at 1.
fn next_log_stamp(existing: &[PathBuf], kind: &str, now: SystemTime) -> String {
    let wall_stamp = crate::wall_clock::since_unix_epoch(now)
        .ok()
        .map(|duration| duration.as_millis().to_string());
    let latest = existing
        .iter()
        .filter_map(|path| run_log_digits(path, kind).map(stamp_order))
        .max();
    if let Some(latest) = latest
        && wall_stamp
            .as_deref()
            .is_none_or(|stamp| latest >= stamp_order(stamp))
    {
        return increment_log_stamp(latest.1);
    }
    wall_stamp.unwrap_or_else(|| "1".to_owned())
}

/// Order decimal stamps by magnitude with no fixed-width integer limit.
fn stamp_order(digits: &str) -> (usize, &str) {
    let digits = digits.trim_start_matches('0');
    (digits.len(), digits)
}

/// Add one to the significant ASCII digits. An empty sequence represents zero.
fn increment_log_stamp(digits: &str) -> String {
    let prefix = digits.trim_end_matches('9');
    let mut next = String::with_capacity(digits.len() + 1);
    if let Some(last) = prefix.bytes().next_back() {
        next.push_str(&prefix[..prefix.len() - 1]);
        next.push(char::from(last + 1));
    } else {
        next.push('1');
    }
    next.extend(std::iter::repeat_n('0', digits.len() - prefix.len()));
    next
}

/// Reserve one retention slot for the current file, even after a clock
/// rollback. Other kinds never enter this kind's retention budget.
#[cfg(test)]
fn logs_to_prune(existing: &[PathBuf], kind: &str, current: &Path) -> Vec<PathBuf> {
    logs_to_prune_with(existing, kind, current, DEFAULT_RUN_LOG_TUNABLES.retained)
}

#[cfg(test)]
fn logs_to_prune_with(
    existing: &[PathBuf],
    kind: &str,
    current: &Path,
    retained: usize,
) -> Vec<PathBuf> {
    let tunables = RunLogTunables {
        retained,
        ..DEFAULT_RUN_LOG_TUNABLES
    };
    select_logs_to_prune(existing, kind, current, &tunables, |_| Some(0))
}

fn select_logs_to_prune(
    existing: &[PathBuf],
    kind: &str,
    current: &Path,
    tunables: &RunLogTunables,
    mut size: impl FnMut(&Path) -> Option<u64>,
) -> Vec<PathBuf> {
    let mut logs: Vec<_> = existing
        .iter()
        .filter(|path| path.as_path() != current)
        .filter_map(|path| {
            let digits = run_log_digits(path, kind)?;
            let bytes = size(path)?;
            Some(((stamp_order(digits), path), bytes))
        })
        .collect();
    // The path breaks ties between spellings of the same stamp.
    logs.sort_unstable_by_key(|(key, _)| *key);
    let mut slots = tunables.retained.saturating_sub(1);
    let mut bytes_left = tunables.history_bytes;
    let mut prune = Vec::new();
    for ((_, path), bytes) in logs.into_iter().rev() {
        if slots == 0 || bytes > bytes_left {
            prune.push(path.clone());
        } else {
            slots -= 1;
            bytes_left -= bytes;
        }
    }
    prune.reverse();
    prune
}

/// Return the decimal stamp of a log of this kind, with any zero padding.
fn run_log_digits<'a>(path: &'a Path, kind: &str) -> Option<&'a str> {
    let digits = path
        .file_name()?
        .to_str()?
        .strip_prefix(kind)?
        .strip_prefix('-')?
        .strip_suffix(".log")?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(digits)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::time::UNIX_EPOCH;

    use super::*;

    #[test]
    fn partial_listings_use_entries_after_an_error_for_naming_and_pruning() {
        let older = PathBuf::from("/x/check-000000000000002.log");
        let newer = PathBuf::from("/x/check-9.log");
        let (seen, error) = collect_log_paths(
            [
                Ok(older.clone()),
                Err(std::io::Error::other("entry read failed")),
                Ok(newer),
            ]
            .into_iter(),
        );
        let kind = run_log_kind::CHECK;
        let current = Path::new("/x/check-000000000000010.log");
        assert_eq!(error.unwrap().to_string(), "entry read failed");
        assert_eq!(next_log_stamp(&seen, kind, UNIX_EPOCH), "10");
        assert_eq!(logs_to_prune_with(&seen, kind, current, 2), vec![older]);
        assert!(logs_to_prune_with(&seen, kind, current, 3).is_empty());
    }

    #[test]
    fn non_files_leave_the_retention_slots_to_regular_logs() {
        let dir = crate::test_scratch::scratch("run_log", "non_file_entries");
        let old = dir.join("check-1.log");
        let latest = dir.join("check-2.log");
        std::fs::write(&old, b"older").unwrap();
        std::fs::write(&latest, b"newer").unwrap();
        let occupied = dir.join("check-000000000000003.log");
        std::fs::create_dir(&occupied).unwrap();
        let link = dir.join("check-9.log");
        std::os::unix::fs::symlink(&latest, &link).unwrap();

        let (seen, error) = list_log_paths(&dir);
        assert!(error.is_none());
        let kind = run_log_kind::CHECK;
        let stamp = next_log_stamp(&seen, kind, UNIX_EPOCH);
        assert_eq!(stamp, "3");
        let (current, _) = create_unique_log(&dir, kind, stamp, 2).unwrap();
        assert_eq!(current, dir.join("check-000000000000004.log"));
        let pruned = logs_to_prune_with(&seen, kind, &current, 2);
        assert_eq!(pruned, vec![old]);
        assert!(remove_logs(pruned).is_empty());
        assert!(latest.is_file());
        assert!(occupied.is_dir());
        assert!(link.is_symlink());
    }

    #[test]
    fn naming_advances_past_an_oversized_stamp_with_decimal_carry() {
        let nines = "9".repeat(40);
        let logs = [
            PathBuf::from(format!("/x/check-000{nines}.log")),
            PathBuf::from("/x/check-000000000000012.log"),
            PathBuf::from(format!("/x/test-1{nines}.log")),
        ];
        assert_eq!(
            next_log_stamp(&logs, run_log_kind::CHECK, UNIX_EPOCH),
            format!("1{}", "0".repeat(40))
        );
    }

    #[test]
    fn naming_uses_wall_time_when_it_exceeds_visible_stamps() {
        let logs = [PathBuf::from("/x/check-000000000000012.log")];
        let now = UNIX_EPOCH + std::time::Duration::from_millis(13);
        assert_eq!(next_log_stamp(&logs, run_log_kind::CHECK, now), "13");
    }

    #[test]
    fn collision_retry_crosses_u128_max_without_overwriting() {
        let dir = crate::test_scratch::scratch("run_log", "collision_past_u128_max");
        let kind = run_log_kind::CHECK;
        let stamp = u128::MAX.to_string();
        let occupied = dir.join(format!("{kind}-{stamp}.log"));
        std::fs::write(&occupied, b"existing log").unwrap();

        let error = create_unique_log(&dir, kind, stamp.clone(), 1).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        let (path, _file) = create_unique_log(&dir, kind, stamp, 2).unwrap();
        assert_eq!(
            path,
            dir.join("check-340282366920938463463374607431768211456.log")
        );
        assert_eq!(std::fs::read(occupied).unwrap(), b"existing log");
    }

    #[test]
    fn retention_protects_current_log_and_other_kinds_during_a_burst() {
        // The current clock has rolled back behind every historical stamp.
        let current = PathBuf::from("/x/test-000000000000001.log");
        let mut logs = vec![
            current.clone(),
            PathBuf::from("/x/check-000000000000002.log"),
        ];
        logs.extend((10..40).map(|stamp| PathBuf::from(format!("/x/test-{stamp:015}.log"))));
        let pruned = logs_to_prune(&logs, run_log_kind::TEST, &current);
        assert_eq!(pruned.len(), 21);
        assert_eq!(
            pruned.first(),
            Some(&PathBuf::from("/x/test-000000000000010.log"))
        );
        assert_eq!(
            pruned.last(),
            Some(&PathBuf::from("/x/test-000000000000030.log"))
        );
        assert!(!pruned.contains(&current));
        let kept: Vec<_> = logs
            .into_iter()
            .filter(|path| !pruned.contains(path))
            .collect();
        assert_eq!(
            kept.iter()
                .filter(|path| run_log_digits(path, run_log_kind::TEST).is_some())
                .count(),
            RUN_LOGS_KEPT
        );
        assert!(kept.contains(&PathBuf::from("/x/check-000000000000002.log")));
        assert!(logs_to_prune(&kept, run_log_kind::TEST, &current).is_empty());
    }

    #[test]
    fn retention_orders_mixed_width_stamps_by_numeric_magnitude() {
        let current = PathBuf::from("/x/test-000000000000100.log");
        let older = PathBuf::from("/x/test-9.log");
        let newer = PathBuf::from("/x/test-000000000000010.log");
        let oversized = PathBuf::from("/x/test-1000000000000000000000000000000000000000.log");
        let logs = vec![current.clone(), newer.clone(), oversized, older.clone()];
        assert_eq!(
            logs_to_prune_with(&logs, run_log_kind::TEST, &current, 2),
            vec![older, newer]
        );
    }

    #[test]
    fn byte_retention_keeps_the_current_log_and_preserves_other_kinds() {
        let kind = run_log_kind::CHECK;
        let current = PathBuf::from("/x/check-1.log");
        let newest = PathBuf::from("/x/check-9.log");
        let oversized = PathBuf::from("/x/check-8.log");
        let fits = PathBuf::from("/x/check-7.log");
        let older = PathBuf::from("/x/check-6.log");
        let other = PathBuf::from("/x/test-10.log");
        let logs = [
            current.clone(),
            newest.clone(),
            oversized.clone(),
            fits,
            older.clone(),
            other,
        ];
        let tunables = RunLogTunables {
            history_bytes: 6,
            ..DEFAULT_RUN_LOG_TUNABLES
        };
        let prune =
            select_logs_to_prune(
                &logs,
                kind,
                &current,
                &tunables,
                |path| match run_log_digits(path, kind).unwrap() {
                    "9" => Some(4),
                    "8" => Some(100),
                    "7" | "6" => Some(2),
                    _ => None,
                },
            );
        assert_eq!(prune, vec![older, oversized]);
    }

    #[test]
    fn run_log_names_are_recognised_exactly() {
        let check = run_log_kind::CHECK;
        assert_eq!(
            run_log_digits(Path::new("/x/check-000001727000000.log"), check),
            Some("000001727000000")
        );
        for name in [
            "check-.log",
            "check-12a.log",
            "notes.log",
            "check-12.log.bak",
            "test-12.log",
            "checkx-12.log",
        ] {
            assert_eq!(run_log_digits(Path::new(name), check), None);
        }
        assert_eq!(
            run_log_digits(Path::new("/x/test-12.log"), run_log_kind::TEST),
            Some("12")
        );
    }
}
