//! Monitoring sidecar that runs alongside benchmark processes.
//!
//! Samples `/proc/{pid}/*` at fixed intervals, reads application phase markers
//! from a FIFO, and hands everything back to the script-bench runner after
//! the child exits. Nothing is written during the benchmark itself.
//!
//! # Capture
//!
//! A capture keeps retained FIFO records (markers, counters, `%CALL_ID`-tagged
//! call streams and their sink ends) in one arrival-ordered list, with its
//! loss split by cause ([`CaptureLoss`]) and a bounded census of the call ids
//! it saw. [`ClockOutliers`] counts records stamped outside the run interval;
//! it is stored and repeated on every query, and never rebases a stamp.
//! [`Timeline`] is the per-stream chronological projection every marker view
//! reads; a stored library call's stream closes at its return when its
//! [`CallSpan`] is known.
//!
//! Each FIFO drain is bounded in bytes, so a child writing without pause
//! can't starve the supervisor's deadline and shutdown checks.
//!
//! A run is supervision ([`supervise_sidecar`], ending in an [`OpenCapture`])
//! and a finish that closes the capture. A script-bench call pumps the open
//! capture while its borrow's release waits. A failed release closes the
//! capture with possible unread records.
//!
//! # Delivery
//!
//! Beside each FIFO brokkr offers its producers a report in shared memory
//! (`brokkr_marker_report`): what they sent, and the clock they stamp
//! with. [`delivery`] reads it when the capture closes, next to the number
//! of lines framed here.
//!
//! # Last marker
//!
//! Each drain that saw a phase marker records the latest name, with the time
//! it was seen, through its FIFO's activity on the live hold. `brokkr lock`
//! reads the latest observation among open captures. Closing a capture
//! removes its own observation. FIFO draining can lag the child.
//!
//! # Deadlines
//!
//! [`supervise_sidecar`] kills the child's process group once it has run
//! longer than the given limit, and the run records `Ending::Deadline`.
//!
//! # Child output
//!
//! The child writes stdout and stderr directly to spool files brokkr opened
//! before launch, so neither stream can block the child on a full pipe.
//!
//! # Timing
//!
//! The shared child supervisor schedules the ticks. It waits on the child's
//! pidfd between them, so an exit is stamped when the pidfd reports it, not
//! on the next tick, and the wall is not quantized to the sample interval.
//! The exit wake drains the FIFO for a stop marker but takes no sample, so
//! every sample precedes the wall. Without a pidfd the exit is found on a
//! tick.
//!
//! A child stopped at a marker has two spans. Its lifetime ends at its
//! observed exit, after the kill or the grace. Its measurement
//! ([`StopSpan`]) ends as brokkr recognizes the marker, which wakes the
//! supervisor as it is written ([`StopWatch`]), or at the exit when that was
//! observed first. Both ends are brokkr's own clock readings. The marker's
//! stamp is the child's word on a clock of its own choosing, some producers'
//! coarser than the wake is late, so no wall is taken from it.

use crate::output::{ConsoleSession, format_duration};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

pub(crate) mod delivery;
pub(crate) mod namespace;
mod switches;

use switches::{Switches, ThreadSwitches};

use crate::boot_clock::{BootElapsed, BootInstant, ChildUs, RunStart};
use crate::error::DevError;
use crate::lockfile::activity::MarkerActivity;
use crate::output::child::{self, ChildLimit, Ending};
#[cfg(test)]
use crate::process::ProcStat;
use crate::process::{Pid, ProcDirectory};
use brokkr_bench_store::SidecarCounts;
use brokkr_marker_fifo as wire;
use brokkr_marker_fifo::SinkEnd;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Sampling and per-child FIFO limits. A child can keep only what remains
/// of the run's separate evidence budget.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MeasurementTunables {
    pub sample_interval: Duration,
    /// Maximum profile samples retained per child.
    pub max_samples: usize,
    /// Maximum phase markers and terminal records retained per child.
    pub max_markers: usize,
    /// Maximum application counters and sealing emissions retained per child.
    pub max_counters: usize,
    /// Maximum bytes retained from one FIFO protocol line.
    pub max_fifo_line_bytes: usize,
}

pub(crate) const DEFAULT_MEASUREMENT_TUNABLES: MeasurementTunables = MeasurementTunables {
    sample_interval: SAMPLE_INTERVAL,
    max_samples: SidecarCounts::RUN.samples,
    max_markers: SidecarCounts::RUN.markers,
    max_counters: SidecarCounts::RUN.counters,
    max_fifo_line_bytes: MAX_FIFO_LINE_BYTES,
};

/// Compute a percentile from a sorted sample using linear interpolation.
/// Keep hundredths exact until rounding the signed value, ties away from zero.
pub(crate) fn linear_percentile(sorted: &[i64], pct: usize) -> i64 {
    if sorted.is_empty() {
        return 0;
    }
    let last = sorted.len() - 1;
    let position = last as u128 * pct.min(100) as u128;
    // The quotient is at most last and the remainder at most 99.
    #[allow(clippy::cast_possible_truncation)]
    let lo = (position / 100) as usize;
    #[allow(clippy::cast_possible_wrap)]
    let weight = (position % 100) as i128;
    let sum =
        i128::from(sorted[lo]) * (100 - weight) + i128::from(sorted[(lo + 1).min(last)]) * weight;
    // A rounded convex combination stays within the two i64 endpoints.
    #[allow(clippy::cast_possible_truncation)]
    let rounded = ((sum + sum.signum() * 50) / 100) as i64;
    rounded
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// One sidecar sample field, with its public CLI/JSON name.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SampleField {
    pub name: &'static str,
}

/// Define the sample shape and its field views together. The aliases are the
/// public `--fields`/JSON names; the Rust names are the bench store's sample
/// column names, which a test holds equal.
macro_rules! define_sample {
    ($($field:ident => $name:literal;)+) => {
        /// A single point-in-time sample of process metrics from `/proc`.
        #[derive(Debug, Clone)]
        pub struct Sample {
            pub sample_idx: i32,
            pub timestamp_us: i64,
            $(pub $field: i64,)*
        }

        pub(crate) const SAMPLE_FIELDS: &[SampleField] = &[
            // t uses integer microseconds internally and decimal seconds at the CLI.
            SampleField { name: "t" },
            SampleField { name: "i" },
            $(SampleField { name: $name },)*
        ];

        impl Sample {
            /// The Rust names of the stamp and every measured field, in
            /// order: the bench store's sample columns.
            #[cfg(test)]
            pub(crate) const FIELD_NAMES: &[&str] =
                &["timestamp_us", $(stringify!($field)),*];

            pub(crate) fn field_value(&self, name: &str) -> Option<i64> {
                match name {
                    "t" => Some(self.timestamp_us),
                    "i" => Some(i64::from(self.sample_idx)),
                    $($name => Some(self.$field),)*
                    _ => None,
                }
            }

        }
    };
}

define_sample! {
    rss_kb => "rss";
    anon_kb => "anon";
    file_kb => "file";
    shmem_kb => "shmem";
    swap_kb => "swap";
    vsize_kb => "vsize";
    vm_hwm_kb => "hwm";
    utime => "utime";
    stime => "stime";
    num_threads => "threads";
    minflt => "minflt";
    majflt => "majflt";
    rchar => "rchar";
    wchar => "wchar";
    read_bytes => "rd";
    write_bytes => "wr";
    cancelled_write_bytes => "cwr";
    syscr => "syscr";
    syscw => "syscw";
    vol_cs => "vcs";
    nonvol_cs => "nvcs";
}

/// A phase marker emitted by the target process.
#[derive(Debug, Clone)]
pub struct Marker {
    /// Arrival order across every stream of one run.
    pub marker_idx: i32,
    pub timestamp_us: i64,
    pub name: String,
    /// The iteration this marker belongs to. Capture leaves it 0; the store
    /// fills it on read.
    pub run_idx: usize,
    /// The call stream (`%<call_id>` on the wire), or `None` for the
    /// process-wide stream.
    pub call: Option<String>,
}

/// The record to keep for one decoded FIFO record; a marker takes
/// `marker_idx`.
fn owned_record(record: wire::Record<'_>, marker_idx: i32) -> Record {
    match record {
        wire::Record::Marker { ts, call, name } => Record::Marker(Marker {
            marker_idx,
            timestamp_us: ts,
            name: name.to_owned(),
            run_idx: 0,
            call: call.map(str::to_owned),
        }),
        wire::Record::Counter {
            ts,
            call,
            name,
            value,
        } => Record::Counter(Counter {
            timestamp_us: ts,
            name: name.to_owned(),
            value,
            run_idx: 0,
            call: call.map(str::to_owned),
        }),
        wire::Record::Sealing {
            ts,
            call,
            name,
            value,
        } => Record::Sealing(Sealing {
            timestamp_us: ts,
            call: call.to_owned(),
            name: name.to_owned(),
            value,
        }),
        wire::Record::Terminal {
            ts,
            call,
            end,
            drops,
        } => Record::Terminal(Terminal {
            timestamp_us: ts,
            call: call.to_owned(),
            end,
            drops,
        }),
    }
}

/// A completed span derived from a matching `_START` and later `_END` marker.
#[derive(Debug, Clone)]
pub(crate) struct TimelineSpan {
    pub name: String,
    pub start_us: i64,
    pub end_us: i64,
}

/// A segment between adjacent markers, used by phase-oriented views.
#[derive(Debug, Clone)]
pub(crate) struct TimelineSegment {
    pub name: String,
    pub start_us: i64,
    /// `None` for a call stream's final segment: no call boundary is known.
    pub end_us: Option<i64>,
}

/// Where a script-bench child's interval ends on its own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildEnd {
    /// Its boot-clock interval, the clock its stamps count on.
    Boot(BootElapsed),
    /// No boot interval: a child stored before it was kept, or whose end
    /// read failed. Its monotonic wall, the same end unless the run spanned
    /// a suspend, which is the best bound left.
    Wall(i64),
}

impl ChildEnd {
    fn as_us(self) -> i64 {
        match self {
            Self::Boot(interval) => interval.as_us(),
            Self::Wall(wall_us) => wall_us,
        }
    }
}

/// A single interpretation surface for one marker stream of one run.
///
/// The FIFO protocol remains a sequence of point markers. This model exposes
/// the documented projections over that sequence: adjacent-marker segments,
/// `_START`/`_END` spans, and phase-name lookup. Every projection orders the
/// markers by `(timestamp_us, marker_idx)`: threads stamp a marker before
/// competing for the write, so arrival order is not time order.
pub(crate) struct Timeline<'a> {
    markers: Vec<&'a Marker>,
    final_us: Option<i64>,
    /// Where a markerless stream's `(all)` segment starts: the first sample,
    /// or 0 for a child whose interval is known.
    first_sample_us: Option<i64>,
}

impl<'a> Timeline<'a> {
    /// The process stream of a stored run, using its sampled end as the final
    /// boundary and retaining the whole-run fallback for markerless runs.
    ///
    /// A marker stamped after the last sample (the process emits it in the
    /// last tick before it exits) would put the sampled end before the final
    /// segment's start. The boundary is then that marker, so the final segment
    /// is zero-length, by convention rather than measurement: the run's wall
    /// is not stored with its samples, so nothing observed bounds it. Every
    /// view over this stream (summary, `--compare`, `--phase`) then shares one
    /// valid interval instead of a reversed one.
    pub(crate) fn new(markers: &'a [Marker], samples: &[Sample]) -> Self {
        let markers = chronological(markers);
        // The exclusive end cannot include a sample stamped at i64::MAX.
        let sampled_end = samples
            .last()
            .map_or(0, |s| s.timestamp_us.saturating_add(1));
        let final_us = markers
            .last()
            .map_or(sampled_end, |last| sampled_end.max(last.timestamp_us));
        Self {
            markers,
            final_us: Some(final_us),
            first_sample_us: samples.first().map(|s| s.timestamp_us),
        }
    }

    /// The process stream of a script-bench child, whose interval is known:
    /// its process ran from 0 to `end` on its own clock, so the final segment
    /// ends there and a markerless child is one `(all)` segment over the
    /// whole interval. A marker stamped past the end (off the contract clock,
    /// or written by a descendant after the exit) moves the boundary to it,
    /// the guard [`Self::new`] applies, so no interval is reversed; the wall
    /// itself is never taken from this boundary.
    pub(crate) fn walled(markers: &'a [Marker], end: ChildEnd) -> Self {
        let wall_us = end.as_us();
        let markers = chronological(markers);
        let final_us = markers
            .last()
            .map_or(wall_us, |last| wall_us.max(last.timestamp_us));
        Self {
            markers,
            final_us: Some(final_us),
            first_sample_us: Some(0),
        }
    }

    /// A call stream. Process samples say nothing about when a call
    /// returned, so its final segment is open rather than borrowed from them.
    pub(crate) fn open(markers: &'a [Marker]) -> Self {
        Self {
            markers: chronological(markers),
            final_us: None,
            first_sample_us: None,
        }
    }

    /// A call stream whose return is known: its final segment ends at
    /// `final_us`.
    pub(crate) fn closed(markers: &'a [Marker], final_us: i64) -> Self {
        Self {
            markers: chronological(markers),
            final_us: Some(final_us),
            first_sample_us: None,
        }
    }

    /// Inter-marker segments. Every marker opens a segment ending at the next
    /// marker; the last one ends at the final boundary. With no markers, the
    /// sampled run is one `(all)` segment.
    pub(crate) fn segments(&self) -> Vec<TimelineSegment> {
        if self.markers.is_empty() {
            return self.first_sample_us.map_or_else(Vec::new, |start_us| {
                vec![TimelineSegment {
                    name: "(all)".to_owned(),
                    start_us,
                    end_us: self.final_us,
                }]
            });
        }

        self.markers
            .iter()
            .enumerate()
            .map(|(i, marker)| TimelineSegment {
                name: marker.name.clone(),
                start_us: marker.timestamp_us,
                end_us: self.segment_end(i),
            })
            .collect()
    }

    fn segment_end(&self, index: usize) -> Option<i64> {
        self.markers
            .get(index + 1)
            .map_or(self.final_us, |next| Some(next.timestamp_us))
    }

    /// Derive completed `_START`/`_END` spans and the point markers that do
    /// not participate in one. Unmatched starts remain standalone points.
    pub(crate) fn durations(&self) -> (Vec<TimelineSpan>, Vec<&'a Marker>) {
        use std::collections::{HashMap, VecDeque};

        let mut pending: HashMap<&str, VecDeque<usize>> = HashMap::new();
        let mut consumed = vec![false; self.markers.len()];
        // Emit in start order even when different names finish out of order.
        let mut ends = vec![None; self.markers.len()];
        for (i, marker) in self.markers.iter().enumerate() {
            if let Some(base) = marker.name.strip_suffix("_START") {
                pending.entry(base).or_default().push_back(i);
            } else if let Some(base) = marker.name.strip_suffix("_END")
                && let Some(start) = pending.get_mut(base).and_then(VecDeque::pop_front)
            {
                consumed[start] = true;
                consumed[i] = true;
                ends[start] = Some((base, marker.timestamp_us));
            }
        }
        let spans = ends
            .into_iter()
            .enumerate()
            .filter_map(|(i, end)| {
                let (base, end_us) = end?;
                Some(TimelineSpan {
                    name: base.to_owned(),
                    start_us: self.markers[i].timestamp_us,
                    end_us,
                })
            })
            .collect();

        let standalone = self
            .markers
            .iter()
            .enumerate()
            .filter_map(|(i, marker)| (!consumed[i]).then_some(*marker))
            .collect();
        (spans, standalone)
    }

    /// Resolve `--phase` to one name and every occurrence of it: a marker
    /// name's segments, then a base name's completed spans, then the segments
    /// of the one marker name containing the text. Time order numbers the
    /// occurrences of a name; it never picks between names.
    pub(crate) fn resolve_phase(&self, phase: &str) -> PhaseLookup {
        if let Some(found) = self.segments_named(phase) {
            return PhaseLookup::Found(found);
        }

        let (spans, unpaired) = self.durations();
        let occurrences: Vec<_> = spans
            .into_iter()
            .filter(|span| span.name == phase)
            .map(|span| (span.start_us, Some(span.end_us)))
            .collect();
        if !occurrences.is_empty() {
            let left = |suffix: &str| {
                unpaired
                    .iter()
                    .filter(|m| m.name.strip_suffix(suffix) == Some(phase))
                    .count()
            };
            return PhaseLookup::Found(PhaseMatch {
                name: phase.to_owned(),
                kind: PhaseKind::Span,
                occurrences,
                unpaired_starts: left("_START"),
                unpaired_ends: left("_END"),
            });
        }

        let containing: Vec<&str> = self
            .marker_names()
            .into_iter()
            .filter(|name| name.contains(phase))
            .collect();
        match containing[..] {
            [] => PhaseLookup::Missing,
            // An END bounds the asked-for work from above, so the segment
            // after it is what the name does not mean. A START left open by a
            // killed child still opens that work.
            [only] if only.strip_suffix("_END") == Some(phase) => PhaseLookup::OnlyEnds,
            [only] => self
                .segments_named(only)
                .map_or(PhaseLookup::Missing, PhaseLookup::Found),
            _ => PhaseLookup::Ambiguous(containing.into_iter().map(str::to_owned).collect()),
        }
    }

    /// Every segment a marker named exactly `name` opens.
    fn segments_named(&self, name: &str) -> Option<PhaseMatch> {
        let occurrences: Vec<_> = self
            .markers
            .iter()
            .enumerate()
            .filter(|(_, marker)| marker.name == name)
            .map(|(index, marker)| (marker.timestamp_us, self.segment_end(index)))
            .collect();
        (!occurrences.is_empty()).then(|| PhaseMatch {
            name: name.to_owned(),
            kind: PhaseKind::Segment,
            occurrences,
            unpaired_starts: 0,
            unpaired_ends: 0,
        })
    }

    /// The distinct marker names, in order of first appearance.
    pub(crate) fn marker_names(&self) -> Vec<&'a str> {
        let mut seen = std::collections::HashSet::new();
        self.markers
            .iter()
            .map(|marker| marker.name.as_str())
            .filter(|name| seen.insert(*name))
            .collect()
    }

    /// The distinct names of completed spans, in order of first appearance.
    pub(crate) fn span_names(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        self.durations()
            .0
            .into_iter()
            .map(|span| span.name)
            .filter(|name| seen.insert(name.clone()))
            .collect()
    }
}

/// What a `--phase` name means in one stream ([`Timeline::resolve_phase`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PhaseLookup {
    Found(PhaseMatch),
    /// The text is part of several marker names, listed.
    Ambiguous(Vec<String>),
    /// Only the base name's `_END` marker matches.
    OnlyEnds,
    Missing,
}

/// Which projection of the stream a phase's occurrences come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PhaseKind {
    /// A marker to the next marker, as [`Timeline::segments`] has them.
    Segment,
    /// A completed pair, as [`Timeline::durations`] has them.
    Span,
}

/// One name and all its occurrences.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PhaseMatch {
    pub name: String,
    pub kind: PhaseKind,
    /// In start order. The end is `None` for a call stream's final segment.
    pub occurrences: Vec<(i64, Option<i64>)>,
    /// A span name's `_START` and `_END` markers that no pair used.
    pub unpaired_starts: usize,
    pub unpaired_ends: usize,
}

/// Markers in time order, arrival order breaking ties.
fn chronological(markers: &[Marker]) -> Vec<&Marker> {
    let mut sorted: Vec<&Marker> = markers.iter().collect();
    sorted.sort_by_key(|m| (m.timestamp_us, m.marker_idx));
    sorted
}

/// An application-level counter emitted by the target process.
#[derive(Debug, Clone)]
pub struct Counter {
    pub timestamp_us: i64,
    pub name: String,
    pub value: i64,
    /// As on [`Marker`]: 0 at capture, filled on read.
    pub run_idx: usize,
    /// As on [`Marker`]: `None` is the process-wide stream.
    pub call: Option<String>,
}

/// One final counter value a call's sink emitted while sealing,
/// `%CALL @@NAME=VALUE` on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sealing {
    pub timestamp_us: i64,
    pub call: String,
    pub name: String,
    pub value: i64,
}

/// A call sink's terminal record, `%CALL !sealed drops=N` on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Terminal {
    pub timestamp_us: i64,
    pub call: String,
    pub end: SinkEnd,
    /// Lines the sink dropped before this one.
    pub drops: u64,
}

/// One captured FIFO record. A capture keeps them in one list in arrival
/// order, so the order between a marker, a counter and a sink's last lines
/// is never lost.
#[derive(Debug, Clone)]
pub(crate) enum Record {
    Marker(Marker),
    Counter(Counter),
    Sealing(Sealing),
    Terminal(Terminal),
}
/// What a capture omitted, by cause. A record the FIFO reader may not hold
/// (`stream_lost`) is a different fact from a sample or output byte it did
/// not keep: a library verification's call-stream verdict reads the first
/// only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CaptureLoss {
    /// FIFO lines the reader refused: malformed, overlong, invalid UTF-8,
    /// or a fragment left without a newline when the writers closed.
    pub rejected_lines: usize,
    /// A FIFO read failed, or the last drain's byte budget left records
    /// possibly unread.
    pub fifo_unread: bool,
    /// The marker or counter budget dropped a parsed record.
    pub records_capped: bool,
    /// The sample budget dropped a sample.
    pub samples_capped: bool,
    /// Only imported runs can set this. Their stdout or stderr exceeded
    /// its cap or did not close in time.
    pub output_truncated: bool,
}

impl CaptureLoss {
    /// Some FIFO record may be missing from the capture.
    pub(crate) fn stream_lost(&self) -> bool {
        self.rejected_lines > 0 || self.fifo_unread || self.records_capped
    }

    pub(crate) fn any(&self) -> bool {
        self.stream_lost() || self.samples_capped || self.output_truncated
    }

    /// Each cause, as a short phrase.
    pub(crate) fn causes(&self) -> Vec<String> {
        let mut out = self.stream_causes();
        if self.samples_capped {
            out.push("the sample limit dropped samples".to_owned());
        }
        if self.output_truncated {
            out.push("child output was cut".to_owned());
        }
        out
    }

    /// Each cause that may have lost a FIFO record, as a short phrase.
    pub(crate) fn stream_causes(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.rejected_lines > 0 {
            out.push(format!(
                "the FIFO reader rejected {}",
                crate::output::count(self.rejected_lines, "line")
            ));
        }
        if self.fifo_unread {
            out.push("FIFO records may have been left unread".to_owned());
        }
        if self.records_capped {
            out.push("the marker or counter limit dropped records".to_owned());
        }
        out
    }
}

/// Every call id the tagged records of one capture named, whether or not
/// the record budgets kept the record, up to a bound. Past the bound it
/// only says that more ids arrived, so a caller that declared fewer calls
/// than the bound knows some id was not one of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CallCensus {
    pub ids: std::collections::BTreeSet<String>,
    pub overflowed: bool,
}

impl CallCensus {
    fn note(&mut self, call: &str, limit: usize) {
        if self.ids.contains(call) {
            return;
        }
        if self.ids.len() < limit {
            self.ids.insert(call.to_owned());
        } else {
            self.overflowed = true;
        }
    }
}

/// The bound on the census of call ids each capture keeps.
const CALL_CENSUS_LIMIT: usize = SidecarCounts::RUN.call_ids;

/// Summary of a sidecar run.
#[derive(Debug, Clone)]
pub struct SidecarSummary {
    /// What the capture omitted, by cause.
    pub(crate) loss: CaptureLoss,
    /// Records stamped outside the run interval, by [`clock_outliers`].
    pub(crate) clock: ClockOutliers,
    /// What the FIFO delivered and its producers report.
    pub(crate) delivery: brokkr_bench_store::Delivery,
}

brokkr_policy::declare! {
    pub(crate) SIDECAR_POLICIES in "src/sidecar.rs" {
        /// Slack past a run's wall before a record's stamp counts as outside the run.
        /// A writer on the contract clock stamps a record before it exits, and brokkr
        /// stamps the wall at or after the exit from an `Instant` taken before the
        /// spawn, so a conforming stamp exceeds the wall by at most the writer's own
        /// origin estimate error (a procfs clock tick for pbfhogg). A second is far
        /// past that and far below any wrong origin worth catching.
        const CLOCK_TOLERANCE: Seconds = 1;
        "Sidecar clock difference tolerance";
        /// The pipe capacity asked for each FIFO instance, so a producer whose
        /// reader drains once a tick drops fewer lines; a refusal keeps the
        /// kernel's default and changes nothing else.
        const FIFO_PIPE_BYTES: Bytes(libc::c_int) = 1024 * 1024;
        "Sidecar requested FIFO pipe size";
        /// Bytes one look at a live child may consume from the FIFO.
        const TICK_DRAIN_BUDGET: Bytes(usize) = 4 * 1024 * 1024;
        "Sidecar tick drain cap";
        /// Bytes the drain after the child ended may consume. A descendant still
        /// writing past it leaves records unread, which marks the capture incomplete.
        const FINAL_DRAIN_BUDGET: Bytes(usize) = 16 * 1024 * 1024;
        "Sidecar final drain cap";
        /// How much more the boot clock may advance than the wall over one capture
        /// before brokkr says so. Its own budget, not [`CLOCK_TOLERANCE`] (a
        /// writer's origin error): this one says how big a gap makes a wall worth a
        /// caveat.
        const SUSPEND_NOTICE: Seconds = 1;
        "Sidecar suspend notice threshold";
        const SAMPLE_INTERVAL: Milliseconds = 100;
        "Sidecar and bench host sampling interval";
        const MAX_FIFO_LINE_BYTES: Bytes(usize) = 1_024;
        "Sidecar marker line byte cap";
    }
}

/// Retained FIFO records stamped outside the run interval plus tolerance: a
/// negative stamp, or one later than the run's wall plus [`CLOCK_TOLERANCE`].
/// Such a record is off the contract clock (microseconds since the measured
/// process started), or was written after that process exited by a
/// descendant still holding the FIFO. The count is a lower bound: a record
/// the capture budget dropped is never seen, and a stamp inside the interval
/// passes whatever its clock, so a writer whose origin is late (the first
/// FIFO open rather than process start) is never caught here. `min_us` is the smallest stamp among those identified.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ClockOutliers {
    pub count: usize,
    pub min_us: Option<i64>,
}

impl ClockOutliers {
    fn note(&mut self, timestamp_us: i64) {
        self.count = self.count.saturating_add(1);
        self.min_us = Some(self.min_us.map_or(timestamp_us, |m| m.min(timestamp_us)));
    }

    /// The operator line for `label` (which run of which result), or `None`
    /// when nothing was identified. One wording serves the capture, whose
    /// count is exact, and a stored run, whose count may come from the
    /// history scan and is only a lower bound.
    pub(crate) fn message(&self, label: &str) -> Option<String> {
        let min_us = self.min_us?;
        Some(format!(
            "{label}: at least {} stamped outside the run interval (smallest identified stamp \
             {min_us} us); phase views and sample windows may misalign (`brokkr man measure`, \
             Marker & counter rules)",
            crate::output::count(self.count, "FIFO record")
        ))
    }
}

impl Record {
    pub(crate) fn timestamp_us(&self) -> i64 {
        match self {
            Self::Marker(m) => m.timestamp_us,
            Self::Counter(c) => c.timestamp_us,
            Self::Sealing(s) => s.timestamp_us,
            Self::Terminal(t) => t.timestamp_us,
        }
    }
}

/// Check every retained record, markers, counters and sink ends alike,
/// against the run interval `[0, interval + CLOCK_TOLERANCE]`. The interval
/// is on the boot clock the stamps count on, so a suspend during the run
/// moves the bound with them.
pub(crate) fn clock_outliers(records: &[Record], interval: BootElapsed) -> ClockOutliers {
    let bound = i64::try_from(
        interval
            .as_duration()
            .saturating_add(CLOCK_TOLERANCE)
            .as_micros(),
    )
    .unwrap_or(i64::MAX);
    let mut found = ClockOutliers::default();
    for ts in records.iter().map(Record::timestamp_us) {
        if ts < 0 || ts > bound {
            found.note(ts);
        }
    }
    found
}

/// Complete sidecar data for one run of a benchmark.
pub struct SidecarData {
    pub samples: Vec<Sample>,
    /// Procfs CPU ticks per second at capture time, when known.
    pub(crate) cpu_tick_hz: Option<std::num::NonZeroU32>,
    /// Every FIFO record kept, in arrival order.
    pub(crate) records: Vec<Record>,
    /// The call ids tagged records named, kept or not.
    pub(crate) calls_seen: CallCensus,
    /// The termination cause assigned by the child supervisor.
    pub ending: Ending,
    pub summary: SidecarSummary,
}

impl SidecarData {
    /// A capture holding `records` and nothing else, ended `Exited(0)`.
    #[cfg(test)]
    pub(crate) fn for_test(records: Vec<Record>) -> Self {
        Self {
            samples: Vec::new(),
            cpu_tick_hz: None,
            records,
            calls_seen: CallCensus::default(),
            ending: Ending::Exited(0),
            summary: SidecarSummary {
                loss: CaptureLoss::default(),
                clock: ClockOutliers::default(),
                delivery: delivery::settle(0, None, true),
            },
        }
    }
}

/// A stored library call's boundaries and sink outcome come from its call
/// document. The times are `MarkerFifo::now_us()` readings on the same clock
/// as the call's records. The call stream closes its last phase at
/// `return_us`. Later markers belong to the call's tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallSpan {
    pub call: String,
    pub entry_us: i64,
    pub return_us: i64,
    pub seal_us: i64,
    /// The artefact `stream.state`: `sealed`, `failed` or `open`.
    pub stream_state: String,
    /// The artefact `stream.drops`, exact.
    pub stream_drops: u64,
    /// As on [`Marker`]: 0 at capture, filled on read.
    pub run_idx: usize,
}

/// A sealing emission or terminal record as stored, with the run it came
/// from and its arrival position in that run's capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredSinkEnd {
    pub run_idx: usize,
    pub record_idx: i64,
    pub timestamp_us: i64,
    pub call: String,
    pub kind: SinkEndKind,
}

/// What a stored sink end says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SinkEndKind {
    Sealing { name: String, value: i64 },
    Terminal { end: SinkEnd, drops: u64 },
}

/// Result of a sidecar-monitored child process run.
pub struct SidecarRunResult {
    /// The child's lifetime, up to its observed exit.
    pub elapsed: Duration,
    /// The child's capture interval on its own (boot) clock.
    pub boot: ChildBoot,
    /// The span to its stop marker, for a child that ended there.
    pub stop: Option<StopSpan>,
    pub data: SidecarData,
}

/// A stopped child's measurement: from its launch to the moment brokkr
/// recognized its stop marker, or to its exit when that was observed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StopSpan {
    pub(crate) elapsed: Duration,
    /// The same end on the boot clock, `None` when it could not be read.
    pub(crate) boot: Option<BootElapsed>,
}

/// A child's capture interval on the boot clock: its zero, read just before
/// the spawn, and the span to the end observation its wall also stamps,
/// `None` when the boot clock could not be read there. The launch stands
/// either way: it was read before the child existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChildBoot {
    pub(crate) launch: BootInstant,
    pub(crate) interval: Option<BootElapsed>,
}

// ---------------------------------------------------------------------------
// /proc parsing
// ---------------------------------------------------------------------------

/// Fields extracted from `/proc/{pid}/io`.
struct ProcIo {
    rchar: i64,
    wchar: i64,
    read_bytes: i64,
    write_bytes: i64,
    cancelled_write_bytes: i64,
    syscr: i64,
    syscw: i64,
}

/// Fields extracted from `/proc/{pid}/status`.
struct ProcStatus {
    vm_rss_kb: i64,
    rss_anon_kb: i64,
    rss_file_kb: i64,
    rss_shmem_kb: i64,
    vm_swap_kb: i64,
    vm_hwm_kb: i64,
}

/// Read a fixture's process row through the shared parser.
#[cfg(test)]
fn read_proc_stat(pid: u32) -> Option<ProcStat> {
    ProcStat::read(Pid::new(pid)?).ok()
}

#[cfg(test)]
fn read_proc_io(pid: u32) -> Option<ProcIo> {
    let path = format!("/proc/{pid}/io");
    let contents = fs::read_to_string(&path).ok()?;
    parse_proc_io(&contents)
}

fn parse_proc_io(contents: &str) -> Option<ProcIo> {
    // The bench store's NOT NULL sample columns and strict results protocol
    // require integer readings. Recording absence needs a store migration,
    // a protocol rollout and views that aggregate only observed readings.
    let mut io = ProcIo {
        rchar: 0,
        wchar: 0,
        read_bytes: 0,
        write_bytes: 0,
        cancelled_write_bytes: 0,
        syscr: 0,
        syscw: 0,
    };

    for line in contents.lines() {
        let (key, val) = match line.split_once(':') {
            Some(pair) => pair,
            None => continue,
        };
        let val: i64 = match val.trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        match key {
            "rchar" => io.rchar = val,
            "wchar" => io.wchar = val,
            "read_bytes" => io.read_bytes = val,
            "write_bytes" => io.write_bytes = val,
            "cancelled_write_bytes" => io.cancelled_write_bytes = val,
            "syscr" => io.syscr = val,
            "syscw" => io.syscw = val,
            _ => {}
        }
    }

    Some(io)
}

#[cfg(test)]
fn read_proc_status(pid: u32) -> Option<ProcStatus> {
    let path = format!("/proc/{pid}/status");
    let contents = fs::read_to_string(&path).ok()?;
    parse_proc_status(&contents)
}

fn observe_hwm(peak: &mut i64, reading: i64) -> i64 {
    *peak = (*peak).max(reading);
    *peak
}

fn parse_proc_status(contents: &str) -> Option<ProcStatus> {
    // The bench store and results protocol require integers here too.
    // Historical zeroes represent both measured and substituted values.
    let mut status = ProcStatus {
        vm_rss_kb: 0,
        rss_anon_kb: 0,
        rss_file_kb: 0,
        rss_shmem_kb: 0,
        vm_swap_kb: 0,
        vm_hwm_kb: 0,
    };

    for line in contents.lines() {
        // Format: "Key:\tValue kB" or "Key:\tValue"
        let (key, rest) = match line.split_once(':') {
            Some(pair) => pair,
            None => continue,
        };
        let val_str = rest.trim().trim_end_matches(" kB");
        let val: i64 = match val_str.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        match key {
            "VmRSS" => status.vm_rss_kb = val,
            "RssAnon" => status.rss_anon_kb = val,
            "RssFile" => status.rss_file_kb = val,
            "RssShmem" => status.rss_shmem_kb = val,
            "VmSwap" => status.vm_swap_kb = val,
            "VmHWM" => status.vm_hwm_kb = val,
            _ => {}
        }
    }

    Some(status)
}

/// Read all /proc metrics for a pid and assemble into a `Sample`.
///
/// All three `/proc` reads must succeed for the sample to be emitted - if
/// any fails (usually because the process exited between reads), the
/// sample is dropped entirely. Earlier versions substituted zeros for a
/// failed io read, which corrupted phase deltas (the final sample's
/// `read_bytes = 0` made `last_io.0 - first_io.0` go deeply negative on
/// the tail phase). Dropping is safer: the preceding sample's values
/// still anchor the phase correctly.
///
/// Context switches are the process's, summed over its threads by
/// `switches`. A failed thread walk carries the previous totals.
fn read_proc_metrics(
    process: &ProcDirectory,
    switches: &mut ThreadSwitches,
    sample_idx: i32,
    timestamp_us: i64,
) -> Option<Sample> {
    let stat = process.stat()?;
    let io = process.read(c"io")?;
    let io = parse_proc_io(&String::from_utf8_lossy(&io))?;
    let status = process.read(c"status")?;
    let status = parse_proc_status(&String::from_utf8_lossy(&status))?;
    let cs = match process.task_statuses() {
        Some(tasks) => switches.observe(tasks.iter().filter_map(|(tid, bytes)| {
            Switches::parse_status(&String::from_utf8_lossy(bytes)).map(|s| (*tid, s))
        })),
        None => switches.total(),
    };

    Some(Sample {
        sample_idx,
        timestamp_us,

        rss_kb: status.vm_rss_kb,
        anon_kb: status.rss_anon_kb,
        file_kb: status.rss_file_kb,
        shmem_kb: status.rss_shmem_kb,
        swap_kb: status.vm_swap_kb,
        vm_hwm_kb: status.vm_hwm_kb,
        vsize_kb: i64::try_from(stat.virtual_bytes()).ok()? / 1024,

        utime: i64::try_from(stat.user_ticks()).ok()?,
        stime: i64::try_from(stat.system_ticks()).ok()?,
        num_threads: i64::try_from(stat.num_threads()).ok()?,

        minflt: i64::try_from(stat.minor_faults()).ok()?,
        majflt: i64::try_from(stat.major_faults()).ok()?,

        rchar: io.rchar,
        wchar: io.wchar,
        read_bytes: io.read_bytes,
        write_bytes: io.write_bytes,
        cancelled_write_bytes: io.cancelled_write_bytes,
        syscr: io.syscr,
        syscw: io.syscw,

        vol_cs: cs.vol,
        nonvol_cs: cs.nonvol,
    })
}

/// Injectable clock and metric source for sidecar sampling. The production
/// implementation reads procfs; tests can supply parsed fixtures and a
/// deterministic clock without depending on their own process row.
pub(crate) trait SidecarSampler {
    /// The sample's stamp on the child's clock, whose zero is `origin`;
    /// `None` skips the sample.
    fn stamp(&mut self, origin: BootInstant) -> Option<ChildUs>;
    fn sample(&mut self, sample_idx: i32, at: ChildUs) -> Option<Sample>;
}

pub(crate) struct ProcSidecarSampler {
    process: Option<ProcDirectory>,
    switches: ThreadSwitches,
}

impl ProcSidecarSampler {
    pub(crate) fn for_child(child: &Child) -> Self {
        // This is our own unreaped child. Its PID cannot be recycled before
        // the directory is pinned. Each read then stays on that generation.
        Self {
            process: Pid::new(child.id()).and_then(ProcDirectory::open_local),
            switches: ThreadSwitches::default(),
        }
    }
}

impl SidecarSampler for ProcSidecarSampler {
    fn stamp(&mut self, origin: BootInstant) -> Option<ChildUs> {
        BootInstant::now()
            .ok()
            .map(|now| now.on_child_clock(origin))
    }

    fn sample(&mut self, sample_idx: i32, at: ChildUs) -> Option<Sample> {
        read_proc_metrics(
            self.process.as_ref()?,
            &mut self.switches,
            sample_idx,
            at.as_us(),
        )
    }
}

// ---------------------------------------------------------------------------
// FIFO management
// ---------------------------------------------------------------------------

/// FIFO handle: path + read end for the sidecar.
///
/// A measured call's iteration lease removes its FIFO with the work directory.
pub(crate) struct SidecarFifo {
    #[cfg(test)]
    console: ConsoleSession,
    #[cfg(test)]
    unlink_on_drop: bool,
    path: PathBuf,
    reader: BufReader<File>,
    activity: MarkerActivity,
    tunables: MeasurementTunables,
    pending_line: Vec<u8>,
    pending_line_too_long: bool,
    samples_remaining: usize,
    markers_remaining: usize,
    counters_remaining: usize,
    census_limit: usize,
    /// Lines read whole, newline included, whatever became of each.
    framed: u64,
    /// The producers' report; `None` when it could not be offered.
    offer: Option<brokkr_marker_report::Offer>,
}

/// What the drains of one child's run have gathered.
#[derive(Default)]
struct FifoCapture {
    records: Vec<Record>,
    next_marker_idx: i32,
    loss: CaptureLoss,
    // Keep one diagnostic even if every tick fails. Console output here
    // could delay a stop marker or deadline and extend the child's wall.
    first_read_error: Option<std::io::Error>,
    calls_seen: CallCensus,
    /// When the stop marker was recognized, read before anything else is
    /// done with it.
    matched: Option<StopSeen>,
}

/// The stop marker's end on brokkr's own two clocks. The boot read's error is
/// kept, so that losing it never loses the wall.
struct StopSeen {
    at: Instant,
    boot: Result<BootInstant, DevError>,
}

impl StopSeen {
    fn now() -> Self {
        let at = Instant::now();
        Self {
            at,
            boot: BootInstant::now(),
        }
    }
}

impl FifoCapture {
    /// The markers and the ordinary counters kept.
    fn kept_counts(&self) -> (usize, usize) {
        self.records.iter().fold((0, 0), |(m, c), r| match r {
            Record::Marker(_) => (m + 1, c),
            Record::Counter(_) => (m, c + 1),
            Record::Sealing(_) | Record::Terminal(_) => (m, c),
        })
    }
}

impl SidecarFifo {
    /// Create a standalone FIFO for a fixture.
    ///
    /// Must be called BEFORE spawning the child so the reader exists when
    /// the child tries to open the write end with `O_NONBLOCK`.
    #[cfg(test)]
    pub(crate) fn create(
        console: &ConsoleSession,
        dir: &Path,
        tunables: MeasurementTunables,
        remaining: SidecarCounts,
    ) -> Result<Self, DevError> {
        let mut fifo = Self::create_at(console, dir, dir, tunables, remaining)?;
        fifo.unlink_on_drop = true;
        Ok(fifo)
    }

    /// Create the FIFO through the admitted call's pinned working directory.
    /// The child gets the advertised path and the lease reclaims the entry.
    pub(crate) fn for_call(
        console: &ConsoleSession,
        call: &crate::reservations::Call,
        tunables: MeasurementTunables,
        remaining: SidecarCounts,
    ) -> Result<Self, DevError> {
        Self::create_at(
            console,
            call.work_path(),
            &call.pinned_work_path(),
            tunables,
            remaining,
        )
    }

    fn create_at(
        console: &ConsoleSession,
        dir: &Path,
        pinned: &Path,
        tunables: MeasurementTunables,
        remaining: SidecarCounts,
    ) -> Result<Self, DevError> {
        use std::os::unix::fs::MetadataExt as _;

        let token = brokkr_lock::RunToken::try_mint()?;
        let name = namespace::fifo_name(token.as_str());
        let path = dir.join(&name);
        let entry = pinned.join(&name);
        let c_path = std::ffi::CString::new(entry.as_os_str().as_bytes())
            .map_err(|e| DevError::Config(format!("invalid FIFO path: {e}")))?;
        // A name is never removed before creation: an existing one belongs
        // to someone else.
        let ret = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        if ret != 0 {
            let e = std::io::Error::last_os_error();
            return Err(DevError::Io(std::io::Error::new(
                e.kind(),
                format!("cannot create FIFO {}: {e}", crate::output::path(&path)),
            )));
        }
        // Ours from here: a failed open removes it before the lock goes.
        let file = match Self::open_read_end(&entry) {
            Ok(file) => file,
            Err(e) => {
                unlink_fifo(console, &entry);
                return Err(e);
            }
        };
        let open = file.metadata()?;
        let named = fs::symlink_metadata(&path)?;
        if (open.dev(), open.ino()) != (named.dev(), named.ino()) {
            return Err(DevError::Refused(format!(
                "{} no longer names the call's marker FIFO",
                crate::output::path(&path)
            )));
        }
        let offer = delivery::offer(console, &entry);

        Ok(Self {
            #[cfg(test)]
            console: console.clone(),
            #[cfg(test)]
            unlink_on_drop: false,
            path,
            reader: BufReader::new(file),
            activity: MarkerActivity::new(token),
            tunables,
            pending_line: Vec::with_capacity(tunables.max_fifo_line_bytes.min(256)),
            pending_line_too_long: false,
            samples_remaining: tunables.max_samples.min(remaining.samples),
            markers_remaining: tunables.max_markers.min(remaining.markers),
            counters_remaining: tunables.max_counters.min(remaining.counters),
            census_limit: CALL_CENSUS_LIMIT.min(remaining.call_ids),
            framed: 0,
            offer,
        })
    }

    /// Open the FIFO read end with `O_RDONLY|O_NONBLOCK`, asking for a
    /// larger pipe (each open of a FIFO with no other end open is a fresh
    /// pipe, so `reopen` asks again).
    fn open_read_end(path: &Path) -> Result<File, DevError> {
        use std::os::fd::AsRawFd as _;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
            .map_err(DevError::Io)?;
        if !file.metadata()?.file_type().is_fifo() {
            return Err(DevError::Refused(format!(
                "{} is not a FIFO",
                crate::output::path(path)
            )));
        }
        // A refusal (a per-user pipe limit) leaves the default capacity.
        let _: libc::c_int =
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETPIPE_SZ, FIFO_PIPE_BYTES) };
        Ok(file)
    }

    /// Reopen the read end in fixtures that exercise FIFO continuity.
    ///
    /// This drops any partial line the last writer left. A later writer
    /// could still write to the old end after EOF. The new end opens before
    /// the old one closes, so the FIFO always has a reader (`namespace`).
    #[cfg(test)]
    pub(crate) fn reopen(&mut self) -> Result<(), DevError> {
        let file = Self::open_read_end(&self.path)?;
        self.reader = BufReader::new(file);
        self.pending_line.clear();
        self.pending_line_too_long = false;
        Ok(())
    }

    /// Drain pending lines from the FIFO, parsing markers and counters, until
    /// it is empty, closed, or `budget` bytes were consumed (discarded bytes
    /// of an overlong line included), so a child writing without pause cannot
    /// keep the supervisor from its shutdown and deadline checks. A line cut
    /// by the budget resumes on the next drain. A process marker named
    /// exactly `stop_at` ends the drain at once, kept like any other and its
    /// time in `capture.matched`; what follows it is for a later drain.
    /// Returns why draining stopped.
    ///
    /// Non-blocking: returns immediately if no data is available.
    ///
    /// Protocol (see [`wire::decode`]):
    /// - `<timestamp_us> <name>\n` - phase marker
    /// - `<timestamp_us> @<name>=<value>\n` - counter
    /// - either body after `%<call_id> ` - the same record in that call's stream
    /// - `@@<name>=<value>` and `!sealed drops=N`/`!failed drops=N` after a
    ///   tag - a call sink's sealing emission and terminal record
    fn drain(
        &mut self,
        capture: &mut FifoCapture,
        stop_at: Option<&str>,
        budget: usize,
    ) -> DrainStop {
        let mut rejected_lines = 0usize;
        let mut last_name: Option<String> = None;
        let mut budget = budget;
        let stop = loop {
            match self.read_bounded_line(self.tunables.max_fifo_line_bytes, &mut budget) {
                Ok(BoundedLine::Pending) => break DrainStop::Closed,
                Ok(BoundedLine::Budget) => break DrainStop::Budget,
                // An overlong record, or one cut off by the writers closing:
                // damage, not data.
                Ok(BoundedLine::TooLong | BoundedLine::Fragment) => rejected_lines += 1,
                Ok(BoundedLine::Line(line)) => {
                    let record = match wire::decode(&line) {
                        wire::Decoded::Blank => continue,
                        wire::Decoded::Rejected => {
                            rejected_lines += 1;
                            continue;
                        }
                        wire::Decoded::Record(record) => record,
                    };
                    // A stop is scoped to the process stream: a library
                    // call's marker never ends the child. The clocks come
                    // first, so nothing done with the record is in the wall.
                    let matched = matches!(
                        &record,
                        wire::Record::Marker { call: None, name, .. } if stop_at == Some(*name)
                    );
                    if matched {
                        capture.matched = Some(StopSeen::now());
                    }
                    // Every call id a tagged record names is counted before
                    // any budget can drop the record.
                    if let Some(call) = record.call() {
                        capture.calls_seen.note(call, self.census_limit);
                    }
                    if let wire::Record::Marker { name, .. } = &record {
                        last_name = Some((*name).to_owned());
                    }
                    let marker_idx = capture.next_marker_idx;
                    let owned = owned_record(record, marker_idx);
                    if matches!(owned, Record::Marker(_)) {
                        capture.next_marker_idx = marker_idx.saturating_add(1);
                    }
                    self.keep(capture, owned);
                    if matched {
                        break DrainStop::Matched;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    break DrainStop::Drained;
                }
                Err(e) => {
                    // Records may be lost with the read: damage, not data.
                    capture.loss.fifo_unread = true;
                    capture.first_read_error.get_or_insert(e);
                    break DrainStop::Failed;
                }
            }
        };
        capture.loss.rejected_lines = capture.loss.rejected_lines.saturating_add(rejected_lines);
        if let Some(name) = last_name {
            self.activity.note(&name);
        }
        stop
    }

    /// How many bytes this FIFO holds unread, in the pipe and in the reader's
    /// own buffer. Bytes written later come after them, so this count marks a
    /// prefix, as long as brokkr is the FIFO's only reader.
    fn held(&self) -> std::io::Result<usize> {
        use std::os::fd::AsRawFd as _;
        let mut queued: libc::c_int = 0;
        // SAFETY: FIONREAD stores one int through a pointer valid for the call.
        let ret = unsafe {
            libc::ioctl(
                self.reader.get_ref().as_raw_fd(),
                libc::FIONREAD,
                &raw mut queued,
            )
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let queued = usize::try_from(queued).unwrap_or(0);
        Ok(self.reader.buffer().len().saturating_add(queued))
    }

    /// The last look for a stop marker, on the first observation of the
    /// child's exit. Whatever the child wrote is in the FIFO by then, and a
    /// descendant can go on writing. So only a line complete within the
    /// `held` bytes, taken as brokkr turned to the exit, can stop the child.
    /// They are read whole: no more than a full pipe, and nothing waits for
    /// the next tick any more. If they can't be counted, nothing is matched
    /// and the answer is `None`: a line nobody can place must not end a run.
    fn drain_at_exit(
        &mut self,
        console: &ConsoleSession,
        capture: &mut FifoCapture,
        stop_at: Option<&str>,
        held: std::io::Result<usize>,
    ) -> Option<DrainStop> {
        match held {
            Ok(held) => Some(self.drain(capture, stop_at, held)),
            Err(error) => {
                capture.loss.fifo_unread = true;
                console.warn(&format!(
                    "cannot tell what the sidecar FIFO held at the child's exit: {error}; no stop \
                     marker was looked for"
                ));
                None
            }
        }
    }

    /// The last drain, once the child ended, under the final budget. An
    /// exhausted budget may leave records unread (possible, not proven
    /// drops: nothing is read past it to find out), which marks the capture
    /// incomplete.
    fn drain_after_exit(&mut self, capture: &mut FifoCapture) {
        self.drain_final(capture, FINAL_DRAIN_BUDGET);
    }

    /// [`drain_after_exit`](Self::drain_after_exit) under `budget`.
    fn drain_final(&mut self, capture: &mut FifoCapture, budget: usize) {
        let stop = self.drain(capture, None, budget);
        // A line still pending (a writer holds the FIFO open mid-line) is
        // never read: the reader is dropped or reopened next.
        let pending = !self.pending_line.is_empty() || self.pending_line_too_long;
        if stop == DrainStop::Budget || pending {
            capture.loss.fifo_unread = true;
        }
    }

    /// Keep `record` if its budget allows (sealing emissions count as
    /// counters, terminal records as markers), else mark the loss.
    fn keep(&mut self, capture: &mut FifoCapture, record: Record) {
        let remaining = match record {
            Record::Marker(_) | Record::Terminal(_) => &mut self.markers_remaining,
            Record::Counter(_) | Record::Sealing(_) => &mut self.counters_remaining,
        };
        if *remaining > 0 {
            *remaining -= 1;
            capture.records.push(record);
        } else {
            capture.loss.records_capped = true;
        }
    }

    /// Read one FIFO line without allowing a child to make the sidecar's
    /// temporary line buffer grow beyond `max_bytes`. An overlong record is
    /// consumed through its newline and reported as `TooLong`. At most
    /// `budget` bytes are consumed, and it is decreased by what was: a line
    /// the budget cuts is kept pending and `Budget` returned, and a newline
    /// counts only when it lies within the budget.
    fn read_bounded_line(
        &mut self,
        max_bytes: usize,
        budget: &mut usize,
    ) -> std::io::Result<BoundedLine> {
        loop {
            if *budget == 0 {
                return Ok(BoundedLine::Budget);
            }
            let next = {
                let available = self.reader.fill_buf()?;
                if available.is_empty() {
                    None
                } else {
                    let window = available
                        .get(..(*budget).min(available.len()))
                        .unwrap_or_default();
                    let line_end = window.iter().position(|byte| *byte == b'\n');
                    let consume = line_end.map_or(window.len(), |index| index + 1);
                    let body_len = line_end.unwrap_or(consume);
                    let copy_len = if self.pending_line_too_long {
                        0
                    } else {
                        body_len.min(max_bytes.saturating_sub(self.pending_line.len()))
                    };
                    Some((consume, line_end.is_some(), body_len, copy_len))
                }
            };
            let Some((consume, line_end, body_len, copy_len)) = next else {
                return Ok(self.finish_pending_line(false));
            };
            if copy_len > 0 {
                // The buffer borrow from `fill_buf` ends before `consume`.
                let available = self.reader.fill_buf()?;
                self.pending_line.extend_from_slice(&available[..copy_len]);
            }
            let line_bytes_before = self.pending_line.len().saturating_sub(copy_len);
            if !self.pending_line_too_long && body_len > max_bytes.saturating_sub(line_bytes_before)
            {
                self.pending_line_too_long = true;
                self.pending_line.clear();
            }
            self.reader.consume(consume);
            *budget = budget.saturating_sub(consume);
            if line_end {
                self.framed = self.framed.saturating_add(1);
                return Ok(self.finish_pending_line(true));
            }
        }
    }

    fn finish_pending_line(&mut self, complete: bool) -> BoundedLine {
        if self.pending_line_too_long {
            self.pending_line_too_long = false;
            self.pending_line.clear();
            BoundedLine::TooLong
        } else if self.pending_line.is_empty() {
            if complete {
                BoundedLine::Line(Vec::new())
            } else {
                BoundedLine::Pending
            }
        } else if complete {
            BoundedLine::Line(std::mem::take(&mut self.pending_line))
        } else {
            // An empty read on this O_NONBLOCK FIFO means every writer has
            // closed, so a record still missing its newline never completes.
            self.pending_line.clear();
            BoundedLine::Fragment
        }
    }

    /// Watch for the process marker `marker`, before the child is spawned. A
    /// host that can't is refused: a marker looked for on ticks alone is
    /// found up to a sample interval late.
    pub(crate) fn watch_for<'a>(
        &self,
        marker: &'a str,
        grace: Option<Duration>,
    ) -> std::io::Result<StopWatch<'a>> {
        use std::os::fd::AsFd as _;

        Ok(StopWatch {
            marker,
            grace,
            input: child::InputWake::watch(self.reader.get_ref().as_fd())?,
        })
    }

    const fn samples_full(&self) -> bool {
        self.samples_remaining == 0
    }

    fn keep_sample(&mut self) {
        self.samples_remaining = self.samples_remaining.saturating_sub(1);
    }

    /// The child environment takes an OS path, including non-UTF-8 bytes.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

enum BoundedLine {
    /// The writers closed with nothing pending.
    Pending,
    /// The drain's byte budget ran out; any partial line stays pending.
    Budget,
    TooLong,
    /// Bytes left without a newline when the writers closed.
    Fragment,
    Line(Vec<u8>),
}

/// Why one drain stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainStop {
    /// Nothing more to read for now; writers are still open.
    Drained,
    /// Every writer closed and nothing is left.
    Closed,
    /// The byte budget ran out; records may remain unread.
    Budget,
    /// A read failed; the capture is marked incomplete.
    Failed,
    /// The stop marker was read; records may remain unread.
    Matched,
}

/// A call's `stop_at`: the marker, how its stop ends the child, and what
/// wakes the supervisor as soon as the marker is there to read.
pub(crate) struct StopWatch<'a> {
    marker: &'a str,
    /// `child::ChildOptions::stop_grace`.
    grace: Option<Duration>,
    input: child::InputWake,
}

#[cfg(test)]
impl Drop for SidecarFifo {
    fn drop(&mut self) {
        let console = &self.console;
        // Unlink while the read end is live. If removal fails, the clean
        // sweep can reclaim the FIFO after the descriptor closes.
        if self.unlink_on_drop {
            unlink_fifo(console, &self.path);
        }
    }
}

fn unlink_fifo(console: &ConsoleSession, path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        console.detail(&format!(
            "cannot unlink sidecar FIFO {}: {error}",
            crate::output::path(path)
        ));
    }
}

/// Get current CLOCK_MONOTONIC time in nanoseconds.
#[cfg(test)]
fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

// ---------------------------------------------------------------------------
// Sidecar loop
// ---------------------------------------------------------------------------

/// Say why the supervisor ended the child early, when it did.
fn announce_ending(console: &ConsoleSession, ending: &Ending) {
    if let Ending::Deadline(limit) = ending {
        console.sidecar_msg(&format!(
            "killed child after it exceeded its {} deadline",
            format_duration(*limit)
        ));
    } else if matches!(ending, Ending::Interrupted) {
        console.sidecar_msg("shutdown request interrupted the run");
    }
}

/// The console line saying which stop marker ended the child. `own_exit` is
/// set when the child had already exited by the time the marker was found.
/// The marker still counts, but a descendant may have written it after the
/// exit, so the exit it would otherwise hide is named.
fn stop_marker_message(marker: &str, own_exit: Option<std::process::ExitStatus>) -> String {
    let mut message = format!("stop marker \"{marker}\" received");
    if let Some(status) = own_exit {
        let ending = Ending::from_exit_status(&status);
        let how = match (ending.exit_code(), ending.signal()) {
            (Some(code), _) => format!("exited with code {code}"),
            (None, Some(signal)) => format!("been killed by signal {signal}"),
            (None, None) => "ended".to_owned(),
        };
        message.push_str(&format!(", the child had already {how}"));
    }
    message
}

/// The per-run summary: `counts` is samples, markers and counters in order.
fn run_summary_line(run_idx: usize, counts: [usize; 3], wall: Duration) -> String {
    let [samples, markers, counters] = counts;
    format!(
        "sidecar run {}: {samples} samples, {markers} markers, {counters} counters, {}",
        run_idx + 1,
        format_duration(wall),
    )
}

fn warn_if_truncated(console: &ConsoleSession, capture: &FifoCapture) {
    if capture.loss.any() || capture.calls_seen.overflowed {
        let mut causes = capture.loss.causes();
        if let Some(error) = &capture.first_read_error {
            causes.push(format!("sidecar FIFO read failed: {error}"));
        }
        if capture.calls_seen.overflowed {
            causes.push("the call-id census limit dropped ids".to_owned());
        }
        let budget = if capture.loss.records_capped
            || capture.loss.samples_capped
            || capture.calls_seen.overflowed
        {
            " (sidecar retention limits apply across all children and iterations)"
        } else {
            ""
        };
        console.warn(&format!(
            "sidecar capture is incomplete: {}{budget}",
            causes.join("; ")
        ));
    }
}

/// Say once when the boot clock ran ahead of the wall over the capture
/// interval, spawn to observed end. Suspend is the usual cause, which the
/// wall excludes and the child's stamps include; the two clocks are read one
/// after the other, so brokkr descheduled between the reads also widens the
/// gap. The child may have exited before the suspend and been observed
/// after it.
fn warn_if_suspended(console: &ConsoleSession, label: &str, wall: Duration, interval: BootElapsed) {
    let gap = interval.as_duration().saturating_sub(wall);
    if gap > SUSPEND_NOTICE {
        console.warn(&format!(
            "{label}: the boot clock ran {} ahead of its wall of {} over the capture interval, \
             most likely a system suspend, which the wall excludes",
            crate::output::format_duration(gap),
            crate::output::format_duration(wall),
        ));
    }
}

/// The measurement up to a stop marker, on both clocks. `lifetime` and
/// `interval` are the child's own. An exit observed before the marker was
/// recognized is the earlier end and is taken whole, so the two clocks never
/// end at different events.
fn stop_span(
    console: &ConsoleSession,
    label: &str,
    start: RunStart,
    seen: StopSeen,
    lifetime: Duration,
    interval: Option<BootElapsed>,
) -> StopSpan {
    let elapsed = seen.at.saturating_duration_since(start.at);
    if lifetime <= elapsed {
        // The lifetime's own notices speak for this span too.
        return StopSpan {
            elapsed: lifetime,
            boot: interval,
        };
    }
    let boot = match seen.boot {
        Ok(at) => {
            let span = at.since(start.boot);
            warn_if_suspended(console, &format!("{label}, to its stop"), elapsed, span);
            Some(span)
        }
        Err(error) => {
            console.warn(&format!(
                "{label}: the boot clock could not be read at the stop marker ({error})"
            ));
            None
        }
    };
    StopSpan { elapsed, boot }
}

/// A sidecar-observed child whose supervision is over but whose FIFO capture
/// is still open: the child has ended and its wall, ending and `/proc` samples
/// are fixed, while records a surviving descendant writes may
/// still arrive. [`pump`](Self::pump) drains them on the way (a script-bench
/// call keeps draining while its borrow's release waits for descendants), and
/// [`finish`](Self::finish) closes the capture.
pub(crate) struct OpenCapture {
    run: child::SupervisedChild,
    fifo: SidecarFifo,
    /// The wall's start and the child clock's zero, read just before the
    /// spawn.
    start: RunStart,
    samples: Vec<Sample>,
    cpu_tick_hz: Option<std::num::NonZeroU32>,
    capture: FifoCapture,
    run_idx: usize,
    skipped_samples: usize,
}

impl OpenCapture {
    /// Drain what the FIFO holds now, under the per-tick budget. Records
    /// only: no sample is taken and the wall does not move.
    pub(crate) fn pump(&mut self) {
        self.fifo.drain(&mut self.capture, None, TICK_DRAIN_BUDGET);
    }

    /// Close the capture. With `complete`, the last drain reads what is left;
    /// without it (a descendant may still hold the FIFO), nothing more is
    /// read and the capture is marked as possibly missing records.
    pub(crate) fn finish(mut self, console: &ConsoleSession, complete: bool) -> SidecarRunResult {
        let run_idx = self.run_idx;
        let run = self.run;
        if complete {
            self.fifo.drain_after_exit(&mut self.capture);
        } else {
            self.capture.loss.fifo_unread = true;
        }
        let delivery = delivery::settle(self.fifo.framed, self.fifo.offer.as_ref(), complete);
        drop(self.fifo);
        let capture = self.capture;
        let samples = self.samples;
        warn_if_truncated(console, &capture);
        let (marker_total, counter_total) = capture.kept_counts();
        let label = format!("sidecar run {}", run_idx + 1);
        if self.skipped_samples > 0 {
            console.detail(&format!(
                "{label}: skipped {} because the clock or process metrics could not be read",
                crate::output::count(self.skipped_samples, "sample")
            ));
        }
        let boot_origin = self.start.boot;
        let interval = run.ended_boot.map(|end| end.since(boot_origin));
        let clock = match &interval {
            Ok(span) => {
                warn_if_suspended(console, &label, run.elapsed, *span);
                clock_outliers(&capture.records, *span)
            }
            Err(error) => {
                // No bound on the stamps' clock: judging them against the
                // wall would invent one.
                console.warn(&format!(
                    "{label}: the boot clock could not be read at the child's end ({error}); \
                     its clock check was skipped"
                ));
                ClockOutliers::default()
            }
        };
        let boot = ChildBoot {
            launch: boot_origin,
            interval: interval.ok(),
        };
        // A limit or a failed wait can still take the ending from a marker
        // that was seen, and then nothing was measured up to it.
        let stop = capture
            .matched
            .filter(|_| matches!(run.ending, Ending::StopMarker(_)))
            .map(|seen| {
                stop_span(
                    console,
                    &label,
                    self.start,
                    seen,
                    run.elapsed,
                    boot.interval,
                )
            });
        if let Some(message) = clock.message(&label) {
            console.warn(&message);
        }
        let life = delivery::Lifetime {
            launch_us: boot_origin.as_us(),
            wall: run.elapsed,
            boot: boot.interval.map(BootElapsed::as_duration),
        };
        delivery::report(console, &label, &delivery, Some(life));
        console.detail(&format!("{label}: {}", delivery::describe(&delivery)));
        announce_ending(console, &run.ending);

        console.detail(&run_summary_line(
            run_idx,
            [samples.len(), marker_total, counter_total],
            run.elapsed,
        ));
        SidecarRunResult {
            elapsed: run.elapsed,
            boot,
            stop,
            data: SidecarData {
                samples,
                cpu_tick_hz: self.cpu_tick_hz,
                records: capture.records,
                calls_seen: capture.calls_seen,
                ending: run.ending,
                summary: SidecarSummary {
                    loss: capture.loss,
                    clock,
                    delivery,
                },
            },
        }
    }
}

/// What a drain that looked for `stop_at` tells the supervisor. Without a
/// marker to look for that is nothing, whatever it left: the next tick reads
/// on. With one, a cut drain is taken up at once, since the marker may be
/// among what is left and nothing else would announce it, and a failed read
/// ends the measurement.
fn looked(stop: DrainStop, capture: &FifoCapture, stop_at: Option<&str>) -> child::Observed {
    use child::Observed;

    let Some(marker) = stop_at else {
        return Observed::Nothing;
    };
    match stop {
        DrainStop::Matched => Observed::Stop(marker.to_owned()),
        DrainStop::Budget => Observed::More,
        DrainStop::Failed => Observed::Failed(capture.first_read_error.as_ref().map_or_else(
            || std::io::Error::other("the marker FIFO could not be read"),
            |error| std::io::Error::new(error.kind(), error.to_string()),
        )),
        DrainStop::Drained | DrainStop::Closed => Observed::Nothing,
    }
}

/// The supervision half of a sidecar run: sample and drain until the child
/// ends, and hand back the open capture. With `stop`, the first process
/// marker of its exact name, a span end or a point marker alike, ends the
/// child, and the FIFO is read as it is written. Without one nothing waits
/// for a record, so the ticks read them and cost the child no extra wakeups.
#[allow(clippy::too_many_arguments)]
pub(crate) fn supervise_sidecar(
    console: &ConsoleSession,
    child_process: Child,
    mut fifo: SidecarFifo,
    run_idx: usize,
    start: RunStart,
    stop: Option<StopWatch<'_>>,
    deadline: Option<Duration>,
    mut sampler: impl SidecarSampler,
) -> OpenCapture {
    // The shared child supervisor owns process polling and process-group
    // signals. This guard only makes the sidecar's own shutdown path observe
    // the process-wide termination request.
    let shutdown_guard = crate::shutdown::SigtermGuard::install(console);
    let pid = child_process.id();
    let cpu_tick_hz = crate::process::clock_ticks_per_second();

    let mut samples = Vec::new();
    let mut peak_hwm = 0;
    let mut capture = FifoCapture::default();
    let mut sample_idx = 0;
    let mut skipped_samples = 0usize;

    console.detail(&format!(
        "sidecar attached to pid {pid}, run {}",
        run_idx + 1
    ));

    let limit = deadline.map_or(ChildLimit::None, ChildLimit::Wall);
    let label = format!("sidecar run {}", run_idx + 1);
    let (stop_at, stop_grace, input) = match stop {
        Some(stop) => (Some(stop.marker), stop.grace, Some(stop.input)),
        None => (None, None, None),
    };
    let options = child::ChildOptions {
        poll_interval: fifo.tunables.sample_interval,
        stop_grace,
        ..child::ChildOptions::MEASUREMENT
    };
    let run = child::supervise_measured(
        console,
        child_process,
        &label,
        start.at,
        limit,
        crate::shutdown::ChildIsolation::ProcessGroup(&shutdown_guard),
        options,
        input,
        |wake| {
            use child::{Observed, Wake};
            match wake {
                // The measurement ended at the exit. What still arrives is
                // evidence, drained while the borrow is released.
                Wake::Withheld => Observed::Nothing,
                // A sample here would read a zombie off cadence and postdate
                // the wall.
                Wake::Exit => {
                    let held = fifo.held();
                    match fifo.drain_at_exit(console, &mut capture, stop_at, held) {
                        // The whole eligible prefix was read, or none was.
                        None | Some(DrainStop::Budget) => Observed::Nothing,
                        Some(stop) => looked(stop, &capture, stop_at),
                    }
                }
                // The end is settled, so a read that fails now only marks
                // the capture.
                Wake::Grace => match fifo.drain(&mut capture, None, TICK_DRAIN_BUDGET) {
                    DrainStop::Budget => Observed::More,
                    _ => Observed::Nothing,
                },
                Wake::Input => {
                    let stop = fifo.drain(&mut capture, stop_at, TICK_DRAIN_BUDGET);
                    looked(stop, &capture, stop_at)
                }
                // The FIFO first: a marker already waiting ends the child
                // without a sample's thread walk in its wall, and a stopped
                // child gets no sample. A sample is stamped on the child's
                // boot clock, the markers' own. Once retention is spent no
                // sample is kept, so none is read: a thread walk per tick
                // would cost the child for nothing.
                Wake::Tick => {
                    let stop = fifo.drain(&mut capture, stop_at, TICK_DRAIN_BUDGET);
                    let answer = looked(stop, &capture, stop_at);
                    if matches!(answer, Observed::Stop(_) | Observed::Failed(_)) {
                        return answer;
                    }
                    if fifo.samples_full() {
                        capture.loss.samples_capped = true;
                    } else {
                        let sample = sampler
                            .stamp(start.boot)
                            .and_then(|at| sampler.sample(sample_idx, at));
                        match sample {
                            Some(mut sample) => {
                                sample.vm_hwm_kb = observe_hwm(&mut peak_hwm, sample.vm_hwm_kb);
                                fifo.keep_sample();
                                samples.push(sample);
                                sample_idx = sample_idx.saturating_add(1);
                            }
                            None => skipped_samples = skipped_samples.saturating_add(1),
                        }
                    }
                    answer
                }
            }
        },
    );

    drop(shutdown_guard);
    if let Ending::StopMarker(marker) = &run.ending {
        console.sidecar_msg(&stop_marker_message(marker, run.own_exit));
    }
    OpenCapture {
        run,
        fifo,
        start,
        samples,
        cpu_tick_hz,
        capture,
        run_idx,
        skipped_samples,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        clippy::too_many_arguments,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::float_cmp,
        clippy::approx_constant,
        clippy::needless_pass_by_value,
        clippy::let_underscore_must_use,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn high_water_survives_missing_fields_and_resets_per_child() {
        let missing = parse_proc_status("VmRSS: 42 kB").unwrap().vm_hwm_kb;
        let capture = |values: [i64; 4]| {
            let mut peak = 0;
            values.map(|value| observe_hwm(&mut peak, value))
        };
        assert_eq!(
            capture([8192, missing, 1024, 9000]),
            [8192, 8192, 8192, 9000]
        );
        assert_eq!(capture([missing, 2, 1, 3]), [0, 2, 2, 3]);
    }

    #[test]
    fn spans_pair_fifo_and_render_in_start_order() {
        let markers = [
            marker(0, 0, "a_START"),
            marker(1, 1, "b_START"),
            marker(2, 2, "a_START"),
            marker(3, 3, "b_END"),
            marker(4, 4, "a_END"),
            marker(5, 5, "a_END"),
            marker(6, 6, "a_START"),
        ];
        let (spans, points) = Timeline::new(&markers, &[]).durations();
        let times: Vec<_> = spans.iter().map(|s| (s.start_us, s.end_us)).collect();
        assert_eq!(times, [(0, 4), (1, 3), (2, 5)]);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].timestamp_us, 6);
    }

    #[test]
    fn parse_proc_stat_self() {
        let pid = std::process::id();
        let stat = read_proc_stat(pid);
        assert!(stat.is_some(), "should be able to read own /proc/stat");
        let stat = stat.unwrap();
        assert!(stat.num_threads() >= 1);
        assert!(stat.virtual_bytes() > 0);
    }

    #[test]
    fn parse_proc_status_self() {
        let pid = std::process::id();
        let status = read_proc_status(pid);
        assert!(status.is_some(), "should be able to read own /proc/status");
        let status = status.unwrap();
        assert!(status.vm_rss_kb > 0);
        assert!(status.vm_hwm_kb > 0);
    }

    #[test]
    fn parse_proc_io_self() {
        let pid = std::process::id();
        let io = read_proc_io(pid);
        assert!(io.is_some(), "should be able to read own /proc/io");
        let io = io.unwrap();
        assert!(io.rchar > 0);
    }

    #[test]
    fn full_sample_self() {
        let pid = std::process::id();
        let process = ProcDirectory::open_local(Pid::new(pid).unwrap()).unwrap();
        // A worker that blocks and wakes switches voluntarily on its own
        // thread, which the leader's status never counts.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = std::thread::spawn({
            let stop = std::sync::Arc::clone(&stop);
            move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        });
        let mut switches = ThreadSwitches::default();
        let before = read_proc_metrics(&process, &mut switches, 0, 1).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let sample = read_proc_metrics(&process, &mut switches, 1, 12345);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        worker.join().unwrap();
        let sample = sample.unwrap();
        assert!(
            sample.vol_cs - before.vol_cs >= 10,
            "worker switches missing: {} then {}",
            before.vol_cs,
            sample.vol_cs
        );
        assert_eq!(sample.sample_idx, 1);
        assert_eq!(sample.timestamp_us, 12345);
        assert!(sample.rss_kb > 0);
        assert!(sample.utime >= 0);
        assert!(sample.num_threads >= 1);
    }

    #[test]
    fn nonexistent_pid_returns_none() {
        let stat = read_proc_stat(0);
        assert!(stat.is_none());
    }

    #[test]
    fn monotonic_clock_advances() {
        let t1 = monotonic_ns();
        let t2 = monotonic_ns();
        assert!(t2 >= t1);
    }

    /// The wire lines are pbfhogg's own goldens (`line_formats_marker_exactly`
    /// and `line_formats_counter_exactly` in pbfhogg `src/debug.rs`), so a
    /// format change on either side fails a test here or there.
    #[test]
    fn fifo_parses_pbfhogg_golden_lines() {
        let console = &crate::output::ConsoleSession::new();
        use std::io::Write;
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "pbfhogg_goldens");
        let mut fifo = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        writer
            .write_all(b"42 PASS1_END\n42 @nodes=-7\nPASS1_END\n43 @nodes\n")
            .unwrap();
        drop(writer);

        let mut capture = FifoCapture::default();
        let before = Instant::now();
        let stop = fifo.drain(&mut capture, Some("PASS1_END"), TICK_DRAIN_BUDGET);
        assert_eq!(stop, DrainStop::Matched);
        assert_eq!(capture.records.len(), 1, "a stop ends the drain, kept");
        let seen = capture.matched.as_ref().unwrap().at;
        assert!(before <= seen && seen <= Instant::now());
        // What followed is read later, and matches nothing.
        let stop = fifo.drain(&mut capture, None, TICK_DRAIN_BUDGET);
        assert_eq!(stop, DrainStop::Closed);
        assert_eq!(capture.matched.as_ref().unwrap().at, seen);

        let [Record::Marker(marker), Record::Counter(counter)] = capture.records.as_slice() else {
            panic!("{:?}", capture.records);
        };
        assert_eq!(marker.marker_idx, 0);
        assert_eq!(marker.timestamp_us, 42);
        assert_eq!(marker.name, "PASS1_END");
        assert_eq!(counter.timestamp_us, 42);
        assert_eq!(counter.name, "nodes");
        assert_eq!(counter.value, -7);
        assert_eq!(capture.next_marker_idx, 1);
        assert_eq!(
            capture.loss.rejected_lines, 2,
            "the two malformed lines mark the capture damaged"
        );
        assert!(capture.loss.stream_lost());
    }

    #[test]
    fn a_capture_keeps_one_arrival_order_and_counts_every_call_it_saw() {
        let console = &crate::output::ConsoleSession::new();
        use std::io::Write;
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_arrival");
        let mut fifo = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        fifo.counters_remaining = 1;
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        writer
            .write_all(b"5 %a @n=1\n4 %a GO\n6 %a @@n=1\n7 %a !sealed drops=0\n8 %b @m=2\n9 %c X\n")
            .unwrap();
        drop(writer);
        let mut capture = FifoCapture::default();
        fifo.drain(&mut capture, None, TICK_DRAIN_BUDGET);
        let kept: Vec<(&str, i64)> = capture
            .records
            .iter()
            .map(|record| match record {
                Record::Counter(c) => ("counter", c.timestamp_us),
                Record::Marker(m) => ("marker", m.timestamp_us),
                Record::Sealing(s) => ("sealing", s.timestamp_us),
                Record::Terminal(t) => ("terminal", t.timestamp_us),
            })
            .collect();
        assert_eq!(
            kept,
            [
                ("counter", 5),
                ("marker", 4),
                ("terminal", 7),
                ("marker", 9)
            ],
            "the sealing emission and %b's counter went past the counter budget"
        );
        assert!(capture.loss.records_capped);
        assert_eq!(
            capture.calls_seen.ids.iter().collect::<Vec<_>>(),
            ["a", "b", "c"],
            "a dropped record's call is still counted"
        );
        assert!(!capture.calls_seen.overflowed);
    }

    #[test]
    fn a_call_census_past_its_bound_only_says_so() {
        let mut census = CallCensus::default();
        for call in ["a", "b", "a"] {
            census.note(call, 2);
        }
        assert!(!census.overflowed);
        census.note("c", 2);
        assert_eq!(census.ids.iter().collect::<Vec<_>>(), ["a", "b"]);
        assert!(census.overflowed, "a third id passed the bound");
    }

    /// The FIFO's own path leads a producer to the report, and the lines are
    /// counted by their newlines whatever else is wrong with them.
    #[test]
    fn a_producer_reports_beside_the_lines_the_fifo_framed() {
        use brokkr_bench_store::ProducerReport;
        use std::io::Write;

        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_delivery");
        let mut tunables = DEFAULT_MEASUREMENT_TUNABLES;
        tunables.max_markers = 1;
        let mut fifo = SidecarFifo::create(console, &dir, tunables, SidecarCounts::RUN).unwrap();
        let reporter = brokkr_marker_report::Reporter::open(
            fifo.path(),
            brokkr_marker_report::Clock::Monotonic,
            || Some(0),
        )
        .unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        for name in ["A", "PAST_THE_MARKER_LIMIT"] {
            let attempt = reporter.attempt();
            let line = wire::encode(&wire::Record::Marker {
                ts: 1,
                call: None,
                name,
            })
            .unwrap();
            attempt.record(&wire::emit(&mut writer, &line));
        }
        reporter.attempt().failed();
        // Three more lines, and an overlong one that never ends.
        let long = "x".repeat(MAX_FIFO_LINE_BYTES + 1);
        writer
            .write_all(format!("rejected\n\n{long}\n{long}").as_bytes())
            .unwrap();
        drop(writer);

        let mut capture = FifoCapture::default();
        fifo.drain_after_exit(&mut capture);
        let delivery = delivery::settle(fifo.framed, fifo.offer.as_ref(), true);
        assert_eq!(delivery.framed, 5);
        let ProducerReport::Counted {
            attempted: 3,
            whole: 2,
            failed: 1,
            clocks,
            ..
        } = &delivery.report
        else {
            panic!("{delivery:?}");
        };
        assert_eq!(clocks.len(), 1);
    }

    /// A read error ends the drain and marks records possibly unread.
    #[test]
    fn a_fifo_read_error_marks_the_capture_incomplete() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_read_error");
        let mut fifo = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        // Reading a directory fails with EISDIR.
        fifo.reader = BufReader::new(File::open(&dir).unwrap());
        let mut capture = FifoCapture::default();
        let stop = fifo.drain(&mut capture, None, TICK_DRAIN_BUDGET);
        assert_eq!(stop, DrainStop::Failed);
        // Fatal only to a call that waits for a marker, at the exit too.
        let answer = looked(stop, &capture, None);
        assert!(matches!(answer, child::Observed::Nothing));
        let last = fifo.drain_at_exit(console, &mut capture, Some("M"), Ok(8));
        assert_eq!(last, Some(DrainStop::Failed));
        let answer = looked(DrainStop::Failed, &capture, Some("M"));
        assert!(matches!(answer, child::Observed::Failed(_)));
        assert_eq!(
            capture.first_read_error.unwrap().raw_os_error(),
            Some(libc::EISDIR)
        );
        assert!(capture.loss.fifo_unread && capture.loss.stream_lost());
    }

    #[test]
    fn fifo_discards_a_fragment_left_at_writer_close() {
        let console = &crate::output::ConsoleSession::new();
        use std::io::Write;
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_fragment");
        let mut fifo = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        writer.write_all(b"1 %a START\n2 %a ST").unwrap();
        drop(writer);

        let mut capture = FifoCapture::default();
        fifo.drain(&mut capture, None, TICK_DRAIN_BUDGET);
        assert_eq!(capture.records.len(), 1);
        assert!(matches!(
            &capture.records[0],
            Record::Marker(m) if m.call.as_deref() == Some("a")
        ));
        assert_eq!(capture.loss.rejected_lines, 1);
    }

    /// The stop decision at the exit covers what the FIFO held then and
    /// nothing later, a line whose newline comes later included. The rest is
    /// still kept as evidence.
    #[test]
    fn only_what_the_fifo_held_at_the_exit_can_stop() {
        use std::io::Write;
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_exit_prefix");
        // What was written by the exit, what came after it, and whether the
        // child counts as stopped. A tick has already taken half a line.
        for (before, after, stops) in [
            ("2 M\n", "", true),
            ("2 A\n", "3 M\n", false),
            ("2 M", "\n", false),
            ("", "2 M\n", false),
            ("2 %c M\n", "", false),
            ("2 M\n3 A\n", "4 M\n", true),
        ] {
            let mut fifo = SidecarFifo::create(
                console,
                &dir,
                DEFAULT_MEASUREMENT_TUNABLES,
                SidecarCounts::RUN,
            )
            .unwrap();
            // A reader that holds four bytes, so that at the exit some are in
            // its buffer and the rest are in the pipe.
            let file = SidecarFifo::open_read_end(&fifo.path).unwrap();
            fifo.reader = BufReader::with_capacity(4, file);
            let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
            let mut capture = FifoCapture::default();
            writer.write_all(b"1 START\n").unwrap();
            writer.write_all(before.as_bytes()).unwrap();
            fifo.drain(&mut capture, Some("M"), 3);

            let held = fifo.held();
            writer.write_all(after.as_bytes()).unwrap();
            let case = format!("{before:?} then {after:?}");
            assert_eq!(
                fifo.drain_at_exit(console, &mut capture, Some("M"), held)
                    == Some(DrainStop::Matched),
                stops,
                "{case}"
            );
            drop(writer);
            fifo.drain_after_exit(&mut capture);
            let written = [before, after].concat().matches('\n').count();
            assert_eq!(marker_names(capture).len(), 1 + written, "{case}");
        }
    }

    #[test]
    fn an_uncounted_fifo_stops_nothing_and_says_so() {
        use std::io::Write;
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_uncounted");
        let mut fifo = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        writer.write_all(b"1 M\n").unwrap();
        let mut capture = FifoCapture::default();
        let held = Err(std::io::Error::from_raw_os_error(libc::ENOTTY));
        let last = fifo.drain_at_exit(console, &mut capture, Some("M"), held);
        assert_eq!(last, None);
        assert!(capture.loss.fifo_unread);
    }

    #[test]
    fn a_stop_after_the_childs_own_exit_names_it() {
        use std::os::unix::process::ExitStatusExt as _;
        let status = std::process::ExitStatus::from_raw;
        assert_eq!(stop_marker_message("M", None), "stop marker \"M\" received");
        assert_eq!(
            stop_marker_message("M", Some(status(3 << 8))),
            "stop marker \"M\" received, the child had already exited with code 3"
        );
        assert_eq!(
            stop_marker_message("M", Some(status(libc::SIGSEGV))),
            "stop marker \"M\" received, the child had already been killed by signal 11"
        );
    }

    fn no_samples() -> impl SidecarSampler {
        struct NoSamples;
        impl SidecarSampler for NoSamples {
            fn stamp(&mut self, _: BootInstant) -> Option<ChildUs> {
                None
            }
            fn sample(&mut self, _: i32, _: ChildUs) -> Option<Sample> {
                None
            }
        }
        NoSamples
    }

    /// `script`, given its FIFO's path as `$1`, stopped at `M`, sampled once
    /// a minute so that a tick can't be what found the marker.
    fn stopped_run(name: &str, script: &str, grace: Option<Duration>) -> SidecarRunResult {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", name);
        let tunables = MeasurementTunables {
            sample_interval: Duration::from_secs(60),
            ..DEFAULT_MEASUREMENT_TUNABLES
        };
        let fifo = SidecarFifo::create(console, &dir, tunables, SidecarCounts::RUN).unwrap();
        let stop = fifo.watch_for("M", grace).unwrap();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let path = fifo.path().to_str().unwrap().to_owned();
        let command = crate::process::spawn::ChildPolicy::plain()
            .command(
                console,
                "/bin/sh",
                &["-c", script, "sh", &path],
                None,
                &[],
                crate::shutdown::ChildIsolation::ProcessGroup(&guard),
            )
            .unwrap();
        let start = RunStart::now().unwrap();
        let child = crate::process::spawn::spawn(console, command, None).unwrap();
        supervise_sidecar(
            console,
            child,
            fifo,
            0,
            start,
            Some(stop),
            Some(Duration::from_secs(30)),
            no_samples(),
        )
        .finish(console, true)
    }

    /// The wall ends as the marker is recognized, between ticks, and the
    /// child's lifetime goes on through its grace.
    #[test]
    fn a_stop_is_measured_to_its_marker_and_the_lifetime_to_the_exit() {
        let run = stopped_run(
            "stop_wall",
            "trap 'sleep 0.5; exit 0' TERM; sleep 0.1; echo '1 M' > \"$1\"; \
             while :; do sleep 0.01; done",
            Some(Duration::from_secs(20)),
        );
        assert!(matches!(&run.data.ending, Ending::StopMarker(m) if m == "M"));
        let stop = run.stop.expect("a stop measurement");
        assert!(stop.elapsed >= Duration::from_millis(100), "{stop:?}");
        assert!(
            run.elapsed >= stop.elapsed + Duration::from_millis(400),
            "{stop:?} of {:?}",
            run.elapsed
        );
        assert!(run.elapsed < Duration::from_secs(20), "no tick was needed");
        let (span, interval) = (stop.boot.unwrap(), run.boot.interval.unwrap());
        assert!(span < interval, "{span:?} of {interval:?}");
        assert_eq!(run.data.records.len(), 1);
    }

    const PRODUCER_FIFO: &str = "SIDECAR_TEST_PRODUCER_FIFO";

    /// The child of the test below; does nothing in an ordinary run.
    #[test]
    fn a_reporting_producer() {
        use brokkr_marker_report::{Clock, Reporter};
        let Some(path) = std::env::var_os(PRODUCER_FIFO) else {
            return;
        };
        let reporter = Reporter::open(Path::new(&path), Clock::Boot, || Some(0)).unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&path).unwrap();
        reporter.attempt().failed();
        for name in ["A", "M"] {
            let attempt = reporter.attempt();
            let record = wire::Record::Marker {
                ts: 1,
                call: None,
                name,
            };
            attempt.record(&wire::emit(&mut writer, &wire::encode(&record).unwrap()));
        }
        // SIGKILLed here or a little before.
        std::thread::sleep(Duration::from_secs(25));
    }

    /// Another process finds the report from the FIFO's path alone, and what
    /// it counted is kept although its stop marker had it killed.
    #[test]
    fn a_stopped_producers_report_is_kept_with_its_capture() {
        use brokkr_bench_store::ProducerReport;
        let exe = std::env::current_exe().unwrap();
        let run = stopped_run(
            "stop_reported",
            &format!(
                "{PRODUCER_FIFO}=\"$1\" exec '{}' --exact sidecar::tests::a_reporting_producer",
                exe.to_str().unwrap()
            ),
            None,
        );
        assert!(matches!(run.data.ending, Ending::StopMarker(_)));
        let delivery = &run.data.summary.delivery;
        assert_eq!(delivery.framed, 2);
        let ProducerReport::Counted {
            attempted,
            whole,
            failed,
            clocks,
            ..
        } = &delivery.report
        else {
            panic!("{delivery:?}");
        };
        // The kill may come before the last line's outcome was counted.
        assert_eq!((*attempted, *failed, clocks.len()), (3, 1, 1));
        assert!((1..=2).contains(whole), "{delivery:?}");
    }

    /// The marker a cut drain leaves in the reader's own buffer, the pipe
    /// already empty: the answer asks for another look, which finds it.
    #[test]
    fn a_marker_stranded_in_the_readers_buffer_is_asked_for_again() {
        use std::io::Write;
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_stranded");
        let mut fifo = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        writer.write_all(b"1 A\n2 M\n").unwrap();
        let mut capture = FifoCapture::default();
        let stop = fifo.drain(&mut capture, Some("M"), 4);
        let answer = looked(stop, &capture, Some("M"));
        assert!(matches!(answer, child::Observed::More));
        assert_eq!(fifo.held().unwrap(), fifo.reader.buffer().len());
        let stop = fifo.drain(&mut capture, Some("M"), 4);
        let answer = looked(stop, &capture, Some("M"));
        assert!(matches!(answer, child::Observed::Stop(m) if m == "M"));
    }

    /// More than one drain's budget ahead of the marker, and then silence
    /// from a writer that stays open: what a cut drain left is read on.
    #[test]
    fn a_marker_past_a_drains_budget_is_found_without_a_tick() {
        let bytes = TICK_DRAIN_BUDGET + 4_096;
        let run = stopped_run(
            "stop_after_budget",
            &format!(
                "exec 3> \"$1\"; {{ head -c {bytes} /dev/zero | tr '\\0' x; echo; echo '2 M'; }} >&3; \
                 exec sleep 25"
            ),
            None,
        );
        assert!(matches!(run.data.ending, Ending::StopMarker(_)));
        assert!(run.elapsed < Duration::from_secs(20), "{:?}", run.elapsed);
        assert!(run.stop.is_some());
    }

    /// The earlier end wins, both clocks from the one event, and either
    /// clock's failed read costs only its own span.
    #[test]
    fn a_stop_span_ends_at_the_earlier_of_marker_and_exit() {
        let console = &crate::output::ConsoleSession::new();
        let start = RunStart {
            at: Instant::now(),
            boot: BootInstant::decoded(1_000),
        };
        let seen = |ms: u64, boot| StopSeen {
            at: start.at + Duration::from_millis(ms),
            boot,
        };
        let boot = |us| Ok(BootInstant::decoded(us));
        let unread = || Err(DevError::Config("unread".into()));
        let lifetime = Duration::from_millis(50);
        let interval = BootElapsed::try_decoded_us(50_000);
        for (seen, interval, elapsed, span) in [
            (seen(20, boot(21_000)), interval, 20, Some(20_000)),
            (seen(20, unread()), interval, 20, None),
            (seen(20, boot(21_000)), None, 20, Some(20_000)),
            (seen(60, boot(61_000)), interval, 50, Some(50_000)),
            (seen(60, boot(61_000)), None, 50, None),
        ] {
            let stop = stop_span(console, "run", start, seen, lifetime, interval);
            assert_eq!(stop.elapsed, Duration::from_millis(elapsed));
            assert_eq!(stop.boot.map(BootElapsed::as_us), span);
        }
    }

    fn marker_names(capture: FifoCapture) -> Vec<String> {
        capture
            .records
            .into_iter()
            .filter_map(|r| match r {
                Record::Marker(m) => Some(m.name),
                _ => None,
            })
            .collect()
    }

    /// One budgeted drain: the marker names it parsed, why it stopped, and
    /// whether it marked a loss.
    fn drain_names(
        fifo: &mut SidecarFifo,
        budget: usize,
        max_line: usize,
    ) -> (Vec<String>, DrainStop, bool) {
        let mut capture = FifoCapture::default();
        fifo.tunables.max_fifo_line_bytes = max_line;
        let stop = fifo.drain(&mut capture, None, budget);
        let lost = capture.loss.stream_lost();
        (marker_names(capture), stop, lost)
    }

    /// The last drain stops at its budget with records left behind it, or
    /// with a line pending while a writer stays open, and marks the capture
    /// incomplete; one that empties the FIFO does not.
    #[test]
    fn the_last_drain_is_bounded_and_marks_what_it_left_unread() {
        let console = &crate::output::ConsoleSession::new();
        use std::io::Write;
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_final_budget");
        let mut fifo = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        writer.write_all(b"1 A\n2 B\n").unwrap();
        let mut capture = FifoCapture::default();
        fifo.drain_final(&mut capture, 4);
        assert_eq!(capture.records.len(), 1);
        assert!(
            capture.loss.fifo_unread,
            "records left past the budget may be unread"
        );

        // A line left without its newline while a writer stays open is
        // never read either.
        writer.write_all(b"3 C").unwrap();
        let mut capture = FifoCapture::default();
        fifo.drain_after_exit(&mut capture);
        assert_eq!(capture.records.len(), 1, "B is read");
        assert!(capture.loss.fifo_unread, "the pending 3 C is lost");

        drop(writer);
        fifo.reopen().unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        writer.write_all(b"4 D\n").unwrap();
        drop(writer);
        let mut capture = FifoCapture::default();
        fifo.drain_after_exit(&mut capture);
        assert_eq!(capture.records.len(), 1);
        assert!(!capture.loss.any(), "an emptied FIFO is complete");
    }

    /// The budget counts every byte consumed and stops the drain at once,
    /// even right after a completed line; a line it cuts resumes intact on
    /// the next drain, and a newline past the budget does not complete it.
    #[test]
    fn a_drain_stops_at_its_byte_budget_and_resumes_the_cut_line() {
        let console = &crate::output::ConsoleSession::new();
        use std::io::Write;
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fifo_budget");
        let mut fifo = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&fifo.path).unwrap();
        // "1 A\n" is 4 bytes, "2 BB\n" 5, "3 CCC\n" 6.
        writer.write_all(b"1 A\n2 BB\n3 CCC\n").unwrap();
        let line = 1024;

        // Budget ending on the first newline: one line, then stop.
        assert_eq!(
            drain_names(&mut fifo, 4, line),
            (vec!["A".to_owned()], DrainStop::Budget, false)
        );
        // Budget ending just before the next newline: nothing completes.
        assert_eq!(
            drain_names(&mut fifo, 4, line),
            (vec![], DrainStop::Budget, false)
        );
        // The cut line resumes; a budget past its newline completes it and
        // the next, and stops inside the third.
        assert_eq!(
            drain_names(&mut fifo, 3, line),
            (vec!["BB".to_owned()], DrainStop::Budget, false)
        );
        assert_eq!(
            drain_names(&mut fifo, 100, line),
            (vec!["CCC".to_owned()], DrainStop::Drained, false)
        );

        // A partial line pending at WouldBlock is kept, not a fragment.
        writer.write_all(b"4 DD").unwrap();
        assert_eq!(
            drain_names(&mut fifo, 100, line),
            (vec![], DrainStop::Drained, false)
        );
        writer.write_all(b"DD\n").unwrap();
        assert_eq!(
            drain_names(&mut fifo, 100, line),
            (vec!["DDDD".to_owned()], DrainStop::Drained, false)
        );

        // An overlong line spanning several budgets is discarded whole.
        writer
            .write_all(format!("5 {}\n6 E\n", "x".repeat(40)).as_bytes())
            .unwrap();
        assert_eq!(
            drain_names(&mut fifo, 10, 16),
            (vec![], DrainStop::Budget, false)
        );
        assert_eq!(
            drain_names(&mut fifo, 10, 16),
            (vec![], DrainStop::Budget, false)
        );
        let (names, stop, truncated) = drain_names(&mut fifo, 100, 16);
        assert_eq!((names, stop), (vec!["E".to_owned()], DrainStop::Drained));
        assert!(truncated, "the overlong line marks the capture damaged");

        drop(writer);
        assert_eq!(
            drain_names(&mut fifo, 100, line),
            (vec![], DrainStop::Closed, false)
        );
    }

    #[test]
    fn each_fifo_gets_a_fresh_name_the_sweep_leaves_while_it_lives() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "fresh_names");
        let a = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        let b = SidecarFifo::create(
            console,
            &dir,
            DEFAULT_MEASUREMENT_TUNABLES,
            SidecarCounts::RUN,
        )
        .unwrap();
        assert_ne!(a.path, b.path, "one process, two FIFOs, two names");
        let name = a.path.file_name().unwrap().to_str().unwrap();
        let token = name
            .strip_prefix(".sidecar-")
            .and_then(|rest| rest.strip_suffix(".fifo"))
            .unwrap();
        assert_eq!(token.len(), 32);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(
            namespace::abandoned(&dir).paths.is_empty(),
            "both have readers"
        );
        let path = a.path.clone();
        drop(a);
        assert!(!path.exists(), "drop removes the name");
        assert!(namespace::abandoned(&dir).paths.is_empty());
        drop(b);
    }

    fn marker(idx: i32, ts: i64, name: &str) -> Marker {
        Marker {
            marker_idx: idx,
            timestamp_us: ts,
            name: name.to_owned(),
            run_idx: 0,
            call: None,
        }
    }

    #[test]
    fn timeline_orders_by_time_and_leaves_a_call_end_open() {
        // Arrival order 0, 1, 2 but time order B, A, C.
        let markers = [marker(0, 20, "A"), marker(1, 10, "B"), marker(2, 30, "C")];
        let open = Timeline::open(&markers);
        let segments = open.segments();
        let names: Vec<_> = segments.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["B", "A", "C"]);
        assert_eq!(segments[0].end_us, Some(20));
        assert_eq!(segments[2].end_us, None, "no call boundary is known");
        for (name, occurrence) in [("C", (30, None)), ("B", (10, Some(20)))] {
            assert_eq!(
                open.resolve_phase(name),
                PhaseLookup::Found(PhaseMatch {
                    name: name.to_owned(),
                    kind: PhaseKind::Segment,
                    occurrences: vec![occurrence],
                    unpaired_starts: 0,
                    unpaired_ends: 0,
                })
            );
        }
    }

    // The clock check counts every record kind stamped before the spawn or
    // past the wall plus a second, and passes a stamp just inside that
    // bound; a UNIX-epoch stamp is always outside.
    #[test]
    fn the_clock_check_counts_records_outside_the_run_interval() {
        let wall = BootInstant::decoded(500_000).since(BootInstant::decoded(0));
        let inside = Record::Marker(marker(0, 1_500_000, "AT_BOUND"));
        let epoch = Record::Marker(marker(1, 1_784_405_827_990_876, "SYNC_START"));
        let negative = Record::Counter(Counter {
            timestamp_us: -1,
            name: "c".to_owned(),
            value: 1,
            run_idx: 0,
            call: None,
        });
        let late = Record::Terminal(Terminal {
            timestamp_us: 1_500_001,
            call: "a".to_owned(),
            end: SinkEnd::Sealed,
            drops: 0,
        });
        let found = clock_outliers(&[inside.clone(), epoch, negative, late], wall);
        assert_eq!(found.count, 3);
        assert_eq!(found.min_us, Some(-1));
        let message = found.message("sidecar run 1").unwrap();
        assert!(message.contains("at least 3 FIFO records"), "{message}");

        let clean = clock_outliers(&[inside], wall);
        assert_eq!(clean, ClockOutliers::default());
        assert_eq!(clean.message("sidecar run 1"), None);
    }

    #[test]
    fn read_proc_io_tolerates_extra_lines() {
        let io = parse_proc_io(concat!(
            "rchar: 12\n",
            "wchar: 34\n",
            "unexpected line\n",
            "read_bytes: 56\n",
            "write_bytes: invalid\n",
            "cancelled_write_bytes: 7\n",
            "syscr: 8\n",
            "syscw: 9\n",
            "future_counter: 100\n",
        ))
        .expect("unexpected lines are ignored");
        assert_eq!(io.rchar, 12);
        assert_eq!(io.wchar, 34);
        assert_eq!(io.read_bytes, 56);
        assert_eq!(io.write_bytes, 0, "invalid values leave the default");
        assert_eq!(io.cancelled_write_bytes, 7);
        assert_eq!(io.syscr, 8);
        assert_eq!(io.syscw, 9);
    }
}
