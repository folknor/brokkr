//! Read the watchdog marker and validate journal frames and lane lifetimes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read as _, Seek as _};
use std::path::Path;

use super::{
    AccountingPlan, JOURNAL_BYTES, JOURNAL_LINE_BYTES, JournalRecord, TerminationScope,
    WATCHDOG_FILE, WATCHDOG_MARKER, is_watchdog_record, watchdog_record,
};
use crate::output;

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
pub(in crate::check_cmd::accounting) struct JournalReader<'a> {
    file: BufReader<File>,
    path: &'a Path,
    run_id: Option<&'a str>,
    known_lanes: Option<BTreeSet<usize>>,
    marker: io::Result<WatchdogMarker>,
}

impl<'a> JournalReader<'a> {
    pub(in crate::check_cmd::accounting) fn open(
        path: &'a Path,
        plan: Option<&'a AccountingPlan>,
    ) -> io::Result<Self> {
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
    pub(in crate::check_cmd::accounting) fn replay(
        &mut self,
        mut visit: impl FnMut(JournalRecord),
    ) -> (bool, Vec<String>) {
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
        | JournalRecord::BinaryRefused { lane, .. }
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
        // The queue can refuse every binary before a lane opens.
        JournalRecord::BinaryRefused { .. } if previous != Some(false) => {}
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
