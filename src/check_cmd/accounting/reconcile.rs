//! Two-pass journal reconciliation and the stream and execution identities it uses.

mod audit;
mod reduce;
mod replay;
mod report;

pub(crate) use reduce::reduce_record;
use replay::reconcile_records;
pub(crate) use report::*;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::super::Resolution;
use super::super::lanes::LaneIdx;
use super::journal::{
    ExecutionEnd, JournalReader, JournalRecord, StreamOrigin, Termination, TerminationCause,
    TerminationScope,
};
use super::plan::{AccountingPlan, BinaryUnit, ExecutionId, Inventory, PairId};
use crate::test_runner::{
    ExecutionOutcome, ObsEvent, StderrCaptureLoss, StreamEnd, StreamOutcome, TestResult,
    lane_verdict,
};

#[derive(Default)]
struct StreamState {
    stream_id: u64,
    lane: usize,
    origin: Option<StreamOrigin>,
    stderr_loss: Option<StderrCaptureLoss>,
    kills: Vec<Termination>,
    /// Number of stops already recorded at the first end or process exit.
    /// A stream kill is direct evidence even if its record arrives later.
    stop_limit: Option<usize>,
    reported_unattributed: bool,
    /// A decline record rather than a rustdoc stream: nothing ran on it.
    declined: bool,
}

impl StreamState {
    fn allows_stop(&self, position: usize) -> bool {
        self.stop_limit.is_none_or(|limit| position < limit)
    }

    fn explained(&self, first_run: Option<usize>, first_lane: Option<usize>) -> bool {
        !self.kills.is_empty()
            || first_run.is_some_and(|pos| self.allows_stop(pos))
            || first_lane.is_some_and(|pos| self.allows_stop(pos))
    }
}

type StreamKey<'a> = (usize, Option<&'a str>, &'a BinaryUnit, Option<&'a str>);

/// Shared harnesses and engine streams cover a binary. An isolated stream
/// covers only its named test. Preserve stream id order across both buckets.
#[derive(Default)]
struct StreamIndex<'a> {
    groups: BTreeMap<StreamKey<'a>, Vec<&'a StreamState>>,
}

impl<'a> StreamIndex<'a> {
    fn new(streams: impl Iterator<Item = &'a StreamState>) -> Self {
        let mut index = Self::default();
        for stream in streams {
            let (resolution, unit, test) = match &stream.origin {
                Some(StreamOrigin::Binary {
                    resolution,
                    unit,
                    one_test,
                }) => (resolution, unit, one_test.as_deref()),
                Some(StreamOrigin::Engine { resolution, unit }) => (resolution, unit, None),
                _ => continue,
            };
            index
                .groups
                .entry((stream.lane, resolution.as_deref(), unit, test))
                .or_default()
                .push(stream);
        }
        index
    }

    fn matching(&self, key: &ExecKey) -> Vec<&'a StreamState> {
        let mut matches: Vec<_> = [None, Some(key.test.as_str())]
            .into_iter()
            .filter_map(|test| {
                self.groups
                    .get(&(key.lane.get(), key.resolution.as_option(), &key.unit, test))
            })
            .flatten()
            .copied()
            .collect();
        matches.sort_unstable_by_key(|stream| stream.stream_id);
        matches
    }
}

fn reduced<'a>(
    stream: &StreamState,
    lanes: &'a BTreeMap<usize, ExecutionOutcome>,
) -> Option<&'a StreamOutcome> {
    lanes.get(&stream.lane)?.stream(stream.stream_id)
}

#[derive(Default)]
struct ExecState {
    started_on: Option<u64>,
    /// Keep how it ended with the first terminal from the owning stream,
    /// which is the same terminal the reducer uses.
    finished: bool,
    end: Option<ExecutionEnd>,
    /// The stream that first reported this execution - its harness
    /// invocation. Every later record must come from it.
    owner: Option<u64>,
    /// Streams already reported as a duplicate execution, so one second
    /// harness is one anomaly rather than one per record.
    duplicated_on: BTreeSet<u64>,
}

impl ExecState {
    /// Claim this execution for `stream`: `Ok` when `stream` is (now) its
    /// owner, `Err(first)` when another stream already owns it, `first` being
    /// whether this is the first time `stream` trespassed.
    fn claim(&mut self, stream: u64) -> Result<(), bool> {
        match self.owner {
            None => {
                self.owner = Some(stream);
                Ok(())
            }
            Some(s) if s == stream => Ok(()),
            // `Err(true)` the first time this stream trespasses.
            Some(_) => Err(self.duplicated_on.insert(stream)),
        }
    }
}

impl Termination {
    /// Whether this termination is a per-test deadline charged to exactly
    /// this execution.
    fn charges(&self, resolution: &Option<String>, unit: &BinaryUnit, test: &str) -> bool {
        self.cause == TerminationCause::PerTestDeadline
            && self.test.as_deref() == Some(test)
            && self
                .charged
                .as_ref()
                .is_none_or(|c| &c.resolution == resolution && &c.unit == unit)
    }

    /// What this termination means for one execution: its own cause where it
    /// charges that execution, a stop from elsewhere otherwise.
    fn detail_for(&self, resolution: &Option<String>, unit: &BinaryUnit, test: &str) -> Detail {
        if self.charges(resolution, unit, test) {
            Detail::of_cause(self.cause)
        } else {
            Detail::of_stop(self.cause)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ExecKey {
    lane: LaneIdx,
    resolution: Resolution,
    unit: BinaryUnit,
    test: String,
}

impl ExecKey {
    fn new(lane: usize, resolution: Option<&str>, unit: &BinaryUnit, test: &str) -> Self {
        Self {
            lane: LaneIdx::new(lane),
            resolution: Resolution::from_option(resolution),
            unit: unit.clone(),
            test: test.to_owned(),
        }
    }

    fn resolution_option(&self) -> Option<String> {
        self.resolution.as_option().map(str::to_owned)
    }
}

/// Reconcile a plan against an in-memory record sequence.
#[cfg(test)]
pub(crate) fn reconcile(
    plan: &AccountingPlan,
    records: &[JournalRecord],
    journal_closed: bool,
    journal_errors: Vec<String>,
) -> Reconciliation {
    reconcile_records(plan, superseded_lanes(records.iter()), |visit| {
        records.iter().for_each(visit);
        (journal_closed, journal_errors)
    })
}

/// Read the persisted journal and reconcile it against the plan: the replay
/// entry the audit and the continuation report both start from. The returned
/// records are only the named terminations continuation can use.
pub(crate) fn reconcile_run(
    plan: &AccountingPlan,
    journal: Option<&Path>,
    journal_marker_unconfirmed: bool,
) -> (Vec<JournalRecord>, Reconciliation) {
    let (suspects, mut recon) = reconcile_journal(plan, journal);
    if journal.is_some() && journal_marker_unconfirmed {
        recon
            .journal_errors
            .push("the watchdog's stop marker was not confirmed before journal close".into());
    }
    (suspects, recon)
}

/// Replay the journal through reconciliation. The second pass excludes all
/// observations from superseded lanes, even those recorded before the
/// supersession. Continuation needs only terminations that name a test.
pub(crate) fn reconcile_journal(
    plan: &AccountingPlan,
    path: Option<&Path>,
) -> (Vec<JournalRecord>, Reconciliation) {
    let reader = path
        .ok_or_else(|| "the plan was never persisted, so no journal exists".to_owned())
        .and_then(|path| {
            JournalReader::open(path, Some(plan))
                .map_err(|e| format!("{} could not be read: {e}", crate::output::path(path)))
        });
    let mut reader = match reader {
        Ok(reader) => reader,
        Err(error) => {
            return (
                Vec::new(),
                reconcile_records(plan, BTreeMap::new(), |_| (false, vec![error])),
            );
        }
    };

    let mut superseded = BTreeMap::new();
    reader.replay(|record| {
        if let JournalRecord::LaneSuperseded { lane, reason } = record {
            superseded.insert(lane, reason);
        }
    });
    let mut suspects = Vec::new();
    let reconciliation = reconcile_records(plan, superseded, |visit| {
        reader.replay(|record| {
            visit(&record);
            if is_named_termination(&record) {
                suspects.push(record);
            }
        })
    });
    (suspects, reconciliation)
}

#[cfg(test)]
fn superseded_lanes<'a>(
    records: impl Iterator<Item = &'a JournalRecord>,
) -> BTreeMap<usize, String> {
    records
        .filter_map(|record| match record {
            JournalRecord::LaneSuperseded { lane, reason } => Some((*lane, reason.clone())),
            _ => None,
        })
        .collect()
}

fn is_named_termination(record: &JournalRecord) -> bool {
    matches!(record, JournalRecord::Terminated(t) if t.lane.is_some() && t.test.is_some())
}

#[cfg(test)]
mod tests;
