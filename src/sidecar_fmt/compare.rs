//! `brokkr sidecar --compare A B`: two runs' process-stream segments, paired
//! by ordinal within each name.
//!
//! The k-th segment named N on A pairs with the k-th segment named N on B,
//! counted in the timeline's chronological order over every segment
//! `build_phases` yields, zero-length and sampleless ones included. A name
//! that repeats (one segment per partition, input or pass) therefore compares
//! its repeats in order rather than every A repeat against B's first one.
//! This is a correspondence convention, not identity recovery: a missing
//! emission shifts the later ordinals of its name, and same-name operations
//! that reorder pair different work. Every segment of either run lands in
//! exactly one row; the one a side lacks prints `(no match)` / `null`.
//!
//! The table is A-ordered. A segment only B has is placed after the row
//! holding B's latest paired segment before it (before every row if there is
//! none), in B order within that slot. When pairs cross, slots and B order can
//! disagree; `index` in the JSONL gives each side's own position.

use crate::output::table::Align;
use std::collections::HashMap;
use std::num::NonZeroU32;
use unicode_width::UnicodeWidthStr as _;

use super::{
    HostProjection, HostWindow, PhaseStats, Process, avg_cores_f64, build_phases, host_human,
    host_json, phase_readings, phase_stats,
};
use crate::sidecar;

/// One side of a comparison: one child of a script-bench run's iteration.
pub(crate) struct CompareSide<'a> {
    /// The run's full uuid.
    pub(crate) uuid: &'a str,
    /// Its short form.
    pub(crate) shown: &'a str,
    /// For a script-bench side, the iteration and the child compared.
    pub(crate) child: Option<(usize, usize)>,
    pub(crate) samples: &'a [sidecar::Sample],
    pub(crate) markers: &'a [sidecar::Marker],
    pub(crate) process: Process,
    pub(crate) cpu_tick_hz: Option<NonZeroU32>,
    /// A script-bench child's iteration host trace, when it has one.
    pub(crate) host: Option<HostProjection<'a>>,
    /// The stop marker that ended the child, if one did.
    pub(crate) stop: Option<SideStop<'a>>,
}

/// A side's stop marker, and whether its stop was timed. A brokkr that didn't
/// time it looked for the marker on its sampling ticks and at the exit, so
/// the child could run on past it.
#[derive(Clone, Copy)]
pub(crate) struct SideStop<'a> {
    pub(crate) marker: &'a str,
    pub(crate) timed: bool,
}

/// Both children were stopped, and only one stop was timed. How long each
/// ran past its marker is then brokkr's doing, not the program's.
pub(crate) fn stopped_apart(a: &CompareSide<'_>, b: &CompareSide<'_>) -> bool {
    matches!((a.stop, b.stop), (Some(a), Some(b)) if a.timed != b.timed)
}

/// Whether each segment of the side's process stream ended by its stop
/// marker, in the order the FIFO delivered the records: what the child wrote
/// before it. Arrival decides, since a stamp may be off the contract clock.
/// With no stop, or a stop marker that was not kept, every marker counts.
fn within_stop(side: &CompareSide<'_>) -> Vec<bool> {
    let mut stream: Vec<&sidecar::Marker> =
        side.markers.iter().filter(|m| m.call.is_none()).collect();
    let last = side.stop.and_then(|stop| {
        stream
            .iter()
            .filter(|m| m.name == stop.marker)
            .map(|m| m.marker_idx)
            .min()
    });
    // The order of `sidecar::Timeline`, whose segments these are.
    stream.sort_by_key(|m| (m.timestamp_us, m.marker_idx));
    let before = |m: &sidecar::Marker| last.is_none_or(|last| m.marker_idx <= last);
    (0..stream.len().max(1))
        .map(|i| match (stream.get(i), stream.get(i + 1)) {
            (Some(start), Some(end)) => before(start) && before(end),
            // The process's own end closes it.
            _ => false,
        })
        .collect()
}

impl CompareSide<'_> {
    /// The side as the table heads it: the short uuid, and for a bench child
    /// its iteration and child, `uuid/ITER/CHILD` as an operand names it.
    fn label(&self) -> String {
        match self.child {
            Some((iteration, child)) => format!("{}/{iteration}/{child}", self.shown),
            None => self.shown.to_owned(),
        }
    }
}

/// One row of the comparison: the indices into each run's segment list.
#[derive(Debug, PartialEq, Eq)]
struct PairRow {
    /// 1-based position of this segment among the segments of its name.
    occurrence: usize,
    /// Whether the name occurs more than once on either side, so the ordinal
    /// carries information.
    repeated: bool,
    a: Option<usize>,
    b: Option<usize>,
}

/// Pair two segment-name sequences by ordinal within each name, ordered as
/// the module doc describes. Pure, so the pairing is tested apart from the
/// rendering.
fn pair_by_ordinal(a: &[&str], b: &[&str]) -> Vec<PairRow> {
    let mut b_by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (j, name) in b.iter().enumerate() {
        b_by_name.entry(name).or_default().push(j);
    }
    let mut a_counts: HashMap<&str, usize> = HashMap::new();
    for name in a {
        *a_counts.entry(name).or_default() += 1;
    }
    let repeated = |name: &str| {
        let on_a = a_counts.get(name).copied().unwrap_or(0);
        let on_b = b_by_name.get(name).map_or(0, Vec::len);
        on_a.max(on_b) > 1
    };

    // Sort key: (slot, kind, B index). A row i sits in slot i + 1; a B-only
    // row sits in its anchor's slot after it (kind 1), or in slot 0 before
    // every row when no paired B segment precedes it.
    let mut keyed: Vec<((usize, u8, usize), PairRow)> = Vec::with_capacity(a.len() + b.len());
    let mut paired_row: Vec<Option<usize>> = vec![None; b.len()];
    let mut seen_a: HashMap<&str, usize> = HashMap::new();
    for (i, name) in a.iter().enumerate() {
        let k = seen_a.entry(name).or_default();
        *k += 1;
        let j = b_by_name.get(name).and_then(|js| js.get(*k - 1)).copied();
        if let Some(j) = j {
            paired_row[j] = Some(i);
        }
        keyed.push((
            (i + 1, 0, 0),
            PairRow {
                occurrence: *k,
                repeated: repeated(name),
                a: Some(i),
                b: j,
            },
        ));
    }
    let mut seen_b: HashMap<&str, usize> = HashMap::new();
    let mut slot = 0;
    for (j, name) in b.iter().enumerate() {
        let k = seen_b.entry(name).or_default();
        *k += 1;
        match paired_row[j] {
            Some(i) => slot = i + 1,
            None => keyed.push((
                (slot, 1, j),
                PairRow {
                    occurrence: *k,
                    repeated: repeated(name),
                    a: None,
                    b: Some(j),
                },
            )),
        }
    }
    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, row)| row).collect()
}

/// Percent change of B's duration against A's, from microseconds. `None`
/// unless both are positive: a zero-length side (two markers on one stamp,
/// or a final segment closed at its own marker) has no duration to compare.
#[allow(clippy::cast_precision_loss)]
fn delta_pct(a_us: i64, b_us: i64) -> Option<f64> {
    (a_us > 0 && b_us > 0).then(|| (b_us - a_us) as f64 / a_us as f64 * 100.0)
}

/// One side of a row: the segment's position in its run and its readings.
#[derive(Clone, Copy)]
struct Side<'a> {
    index: usize,
    name: &'a str,
    start_us: i64,
    end_us: i64,
    duration_us: i64,
    stats: PhaseStats,
    host: Option<HostWindow>,
}

fn sides<'a>(phases: &'a [(String, i64, i64)], from: &CompareSide<'_>) -> Vec<Side<'a>> {
    let (summaries, hosts) = phase_readings(phases, from.samples, from.host);
    summaries
        .iter()
        .zip(hosts)
        .enumerate()
        .map(|(index, (summary, host))| Side {
            index,
            name: &phases[index].0,
            start_us: summary.start_us,
            end_us: summary.end_us,
            duration_us: summary.end_us.saturating_sub(summary.start_us),
            stats: phase_stats(summary),
            host,
        })
        .collect()
}

/// Print the comparison of two sidecar timelines. Default is JSONL (a
/// `compare_summary` record, then one `compare_phase` record per row);
/// `human = true` gives the fixed-width table.
pub(crate) fn print_compare_timeline(a: &CompareSide<'_>, b: &CompareSide<'_>, human: bool) {
    let phases_a = build_phases(a.markers, a.samples, a.process);
    let phases_b = build_phases(b.markers, b.samples, b.process);
    let names_a: Vec<&str> = phases_a.iter().map(|(n, _, _)| n.as_str()).collect();
    let names_b: Vec<&str> = phases_b.iter().map(|(n, _, _)| n.as_str()).collect();
    let pairs = pair_by_ordinal(&names_a, &names_b);
    let sides_a = sides(&phases_a, a);
    let sides_b = sides(&phases_b, b);
    let apart = stopped_apart(a, b);
    let (within_a, within_b) = (within_stop(a), within_stop(b));
    let within = |segments: &[bool], i: Option<usize>| {
        !apart || i.is_some_and(|i| segments.get(i) == Some(&true))
    };
    let rows: Vec<CompareRow> = pairs
        .iter()
        .map(|pair| CompareRow {
            pair,
            a: pair.a.map(|i| sides_a[i]),
            b: pair.b.map(|i| sides_b[i]),
            comparable: within(&within_a, pair.a) && within(&within_b, pair.b),
        })
        .collect();

    if human {
        print_human(a, b, &rows);
    } else {
        print_jsonl(a, b, phases_a.len(), phases_b.len(), &rows);
    }
}

struct CompareRow<'a> {
    pair: &'a PairRow,
    a: Option<Side<'a>>,
    b: Option<Side<'a>>,
    /// Whether the two durations mean the same thing ([`stopped_apart`]).
    comparable: bool,
}

impl CompareRow<'_> {
    fn name(&self) -> &str {
        self.a.as_ref().or(self.b.as_ref()).map_or("", |s| s.name)
    }

    fn delta_pct(&self) -> Option<f64> {
        if !self.comparable {
            return None;
        }
        delta_pct(self.a.as_ref()?.duration_us, self.b.as_ref()?.duration_us)
    }
}

/// The 32-column cell for one side: duration, peak anon, disk read, cores.
/// A script-bench child's phase no sample landed in has its readings shown
/// as `-`: absent, not zero.
fn human_cell(side: Option<&Side>, from: &CompareSide<'_>) -> String {
    side.map_or_else(
        || "(no match)".to_owned(),
        |s| {
            if from.process.is_child() && s.stats.samples == 0 {
                return format!(
                    "{:>5}ms {:>8} {:>8} {:>6}",
                    s.duration_us / 1_000,
                    "-",
                    "-",
                    "-"
                );
            }
            let cores = avg_cores_f64(
                s.stats.cpu_delta_jiffies,
                s.stats.sample_span_us,
                from.cpu_tick_hz,
            )
            .map_or_else(|| "-".to_owned(), |cores| format!("{cores:.1}c"));
            format!(
                "{:>5}ms {:>6}kB {:>5}MiB {cores:>6}",
                s.duration_us / 1_000,
                s.stats.peak_anon,
                s.stats.disk_read_kb / 1024,
            )
        },
    )
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_human(a: &CompareSide<'_>, b: &CompareSide<'_>, rows: &[CompareRow]) {
    let name_width = rows
        .iter()
        .map(|r| r.name().width())
        .max()
        .unwrap_or(0)
        .max(20);
    // The ordinal column appears only when some name repeats; a blank cell
    // means the name occurs once on each side that has it.
    let ordinal_width = rows
        .iter()
        .filter(|r| r.pair.repeated)
        .map(|r| r.pair.occurrence.to_string().len())
        .max();
    let ordinal = |cell: &str| ordinal_width.map_or_else(String::new, |w| format!(" {cell:>w$}"));

    println!(
        "{}{} {:>32} {:>32} {:>7}",
        Align::Left.pad("Phase", name_width),
        ordinal("#"),
        format!("Run A ({})", a.label()),
        format!("Run B ({})", b.label()),
        "Delta",
    );
    for row in rows {
        let occurrence = if row.pair.repeated {
            row.pair.occurrence.to_string()
        } else {
            String::new()
        };
        let delta = row
            .delta_pct()
            .map_or_else(|| "-".to_owned(), |pct| format!("{pct:+.0}%"));
        println!(
            "{}{} {:>32} {:>32} {:>7}",
            Align::Left.pad(row.name(), name_width),
            ordinal(&occurrence),
            human_cell(row.a.as_ref(), a),
            human_cell(row.b.as_ref(), b),
            delta,
        );
        for (label, s) in [("A", &row.a), ("B", &row.b)] {
            if let Some(w) = s.as_ref().and_then(|s| s.host.as_ref()) {
                println!("{:<name_width$}  {label} {}", "", host_human(w));
            }
        }
    }
}

/// One side as JSON. A script-bench child's side also carries `end_us` and
/// `duration_us`, and its readings are `null` for a phase no sample landed
/// in.
fn side_json(side: Option<&Side>, from: &CompareSide<'_>) -> serde_json::Value {
    side.map_or(serde_json::Value::Null, |s| {
        let mut obj = serde_json::json!({
            "index": s.index,
            "start_us": s.start_us,
            "duration_ms": s.duration_us / 1_000,
            "peak_anon_kb": s.stats.peak_anon,
            "disk_read_kb": s.stats.disk_read_kb,
            "cpu_delta_jiffies": s.stats.cpu_delta_jiffies,
            "sample_span_us": s.stats.sample_span_us,
            "avg_cores": avg_cores_f64(s.stats.cpu_delta_jiffies, s.stats.sample_span_us, from.cpu_tick_hz),
        });
        if from.process.is_child()
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("end_us".to_owned(), s.end_us.into());
            map.insert("duration_us".to_owned(), s.duration_us.into());
            map.insert("samples".to_owned(), s.stats.samples.into());
            if let Some(w) = &s.host {
                map.insert("host".to_owned(), host_json(w));
            }
            if s.stats.samples == 0 {
                for field in [
                    "peak_anon_kb",
                    "disk_read_kb",
                    "cpu_delta_jiffies",
                    "sample_span_us",
                ] {
                    map.insert(field.to_owned(), serde_json::Value::Null);
                }
            }
        }
        obj
    })
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_jsonl(
    a: &CompareSide<'_>,
    b: &CompareSide<'_>,
    a_phases: usize,
    b_phases: usize,
    rows: &[CompareRow],
) {
    let mut header = serde_json::json!({
        "type": "compare_summary",
        "a_uuid": a.uuid,
        "b_uuid": b.uuid,
        "a_phases": a_phases,
        "b_phases": b_phases,
    });
    if let Some(map) = header.as_object_mut() {
        for (prefix, side) in [("a", a), ("b", b)] {
            if let Some((iteration, child)) = side.child {
                map.insert(format!("{prefix}_iteration"), iteration.into());
                map.insert(format!("{prefix}_child"), child.into());
            }
        }
    }
    println!("{header}");

    for row in rows {
        // Round to 2 decimals - same rationale as avg_cores.
        let delta = row.delta_pct().map(|pct| (pct * 100.0).round() / 100.0);
        let obj = serde_json::json!({
            "type": "compare_phase",
            "name": row.name(),
            "occurrence": row.pair.occurrence,
            "a": side_json(row.a.as_ref(), a),
            "b": side_json(row.b.as_ref(), b),
            "delta_pct": delta,
        });
        println!("{obj}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_comparison_displays_disk_read_in_mib() {
        use crate::sidecar_fmt::timeline_arg_tests::zero_sample;

        let samples = [
            zero_sample(),
            sidecar::Sample {
                timestamp_us: 100_000,
                read_bytes: 2_050_000,
                ..zero_sample()
            },
        ];
        let source = CompareSide {
            uuid: "run",
            shown: "run",
            child: None,
            samples: &samples,
            markers: &[],
            process: Process::Sampled,
            cpu_tick_hz: None,
            host: None,
            stop: None,
        };
        let phases = [("work".to_owned(), 0, 100_001)];
        let captured = sides(&phases, &source).pop();
        assert_eq!(
            human_cell(captured.as_ref(), &source)
                .split_whitespace()
                .nth(2),
            Some("1MiB"),
        );
    }

    #[test]
    fn average_cores_uses_each_compared_childs_capture_rate() {
        let captured = Side {
            index: 0,
            name: "work",
            start_us: 0,
            end_us: 1_000_000,
            duration_us: 1_000_000,
            stats: PhaseStats {
                samples: 2,
                peak_anon: 0,
                disk_read_kb: 0,
                cpu_delta_jiffies: 100,
                sample_span_us: 1_000_000,
            },
            host: None,
        };
        let source = |cpu_tick_hz| CompareSide {
            uuid: "bench",
            shown: "bench",
            child: Some((0, 0)),
            samples: &[],
            markers: &[],
            process: Process::Child {
                wall_us: 1_000_000,
                end: sidecar::ChildEnd::Wall(1_000_000),
            },
            cpu_tick_hz,
            host: None,
            stop: None,
        };
        let first = side_json(Some(&captured), &source(NonZeroU32::new(100)));
        let second = side_json(Some(&captured), &source(NonZeroU32::new(250)));
        let unknown = side_json(Some(&captured), &source(None));
        assert_eq!(first["avg_cores"], serde_json::json!(1.0));
        assert_eq!(second["avg_cores"], serde_json::json!(0.4));
        assert!(unknown["avg_cores"].is_null());
    }

    /// A segment compares across two ways of stopping only when both its
    /// markers arrived by the stop: not the stop's own segment, though a
    /// marker written in the grace closes it, and not one stamped earlier
    /// but delivered later.
    #[test]
    fn only_segments_closed_by_the_stop_marker_compare_across_two_ways_of_stopping() {
        let marker = |idx: i32, ts: i64, name: &str, call: Option<&str>| sidecar::Marker {
            marker_idx: idx,
            timestamp_us: ts,
            name: name.to_owned(),
            run_idx: 0,
            call: call.map(str::to_owned),
        };
        let markers = [
            marker(0, 10, "A", None),
            marker(1, 20, "STOP", Some("c1")),
            marker(2, 30, "B", None),
            marker(3, 40, "STOP", None),
            marker(4, 35, "LATE", None),
            marker(5, 50, "UNWIND", None),
        ];
        let side = |markers, stop: Option<(&'static str, bool)>| CompareSide {
            uuid: "bench",
            shown: "bench",
            child: Some((0, 0)),
            samples: &[],
            markers,
            process: Process::Child {
                wall_us: 100,
                end: sidecar::ChildEnd::Wall(100),
            },
            cpu_tick_hz: None,
            host: None,
            stop: stop.map(|(marker, timed)| SideStop { marker, timed }),
        };
        // In stamp order: A, B, LATE, STOP, UNWIND.
        assert_eq!(
            within_stop(&side(&markers, Some(("STOP", true)))),
            [true, false, false, false, false]
        );
        // The stop marker was not kept: only the process's end is in doubt.
        assert_eq!(
            within_stop(&side(&markers[..3], Some(("STOP", false)))),
            [true, false]
        );
        assert_eq!(within_stop(&side(&[], Some(("STOP", true)))), [false]);

        let stop = |timed| side(&markers, Some(("STOP", timed)));
        assert!(stopped_apart(&stop(true), &stop(false)));
        assert!(!stopped_apart(&stop(true), &stop(true)));
        assert!(!stopped_apart(&stop(true), &side(&markers, None)));
    }

    fn row(occurrence: usize, repeated: bool, a: Option<usize>, b: Option<usize>) -> PairRow {
        PairRow {
            occurrence,
            repeated,
            a,
            b,
        }
    }

    // The ticket's shape: six same-named partitions a side pair in order, not
    // every A partition against B's first.
    #[test]
    fn repeats_pair_by_ordinal() {
        let a = ["SCAN", "P", "P", "P", "DONE"];
        let b = ["SCAN", "P", "P", "P", "DONE"];
        let rows = pair_by_ordinal(&a, &b);
        assert_eq!(
            rows,
            [
                row(1, false, Some(0), Some(0)),
                row(1, true, Some(1), Some(1)),
                row(2, true, Some(2), Some(2)),
                row(3, true, Some(3), Some(3)),
                row(1, false, Some(4), Some(4)),
            ]
        );
    }

    // Surplus repeats on either side are one-sided rows; a surplus on B sits
    // after B's last paired repeat, not after the run's tail.
    #[test]
    fn surplus_repeats_are_one_sided_rows() {
        let a = ["P", "P", "P", "DONE"];
        let b = ["P", "P", "DONE"];
        assert_eq!(
            pair_by_ordinal(&a, &b),
            [
                row(1, true, Some(0), Some(0)),
                row(2, true, Some(1), Some(1)),
                row(3, true, Some(2), None),
                row(1, false, Some(3), Some(2)),
            ]
        );
        let rows = pair_by_ordinal(&b, &a);
        assert_eq!(
            rows,
            [
                row(1, true, Some(0), Some(0)),
                row(2, true, Some(1), Some(1)),
                row(3, true, None, Some(2)),
                row(1, false, Some(2), Some(3)),
            ]
        );
    }

    // Every segment of either side appears in exactly one row, B-only ones
    // included, and a B-only segment with no paired predecessor leads.
    #[test]
    fn every_segment_lands_once() {
        let a = ["X", "Y"];
        let b = ["W", "Y", "U", "X", "V"];
        let rows = pair_by_ordinal(&a, &b);
        assert_eq!(
            rows,
            [
                row(1, false, None, Some(0)),
                row(1, false, Some(0), Some(3)),
                row(1, false, None, Some(4)),
                row(1, false, Some(1), Some(1)),
                row(1, false, None, Some(2)),
            ]
        );
        let mut seen_b: Vec<usize> = rows.iter().filter_map(|r| r.b).collect();
        seen_b.sort_unstable();
        assert_eq!(seen_b, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn delta_needs_both_durations() {
        assert_eq!(delta_pct(1_000, 1_500), Some(50.0));
        assert_eq!(delta_pct(0, 1_500), None);
        assert_eq!(delta_pct(1_000, 0), None);
        // Sub-millisecond durations still compare.
        assert_eq!(delta_pct(400, 800), Some(100.0));
    }

    // A marker stamped after the last sample closes the final segment at its
    // own start instead of a reversed interval.
    #[test]
    fn a_final_marker_after_the_last_sample_is_zero_length() {
        let marker = |idx: i32, ts: i64, name: &str| sidecar::Marker {
            marker_idx: idx,
            timestamp_us: ts,
            name: name.to_owned(),
            run_idx: 0,
            call: None,
        };
        let sample = |ts: i64| sidecar::Sample {
            timestamp_us: ts,
            ..super::super::timeline_arg_tests::zero_sample()
        };
        let markers = [marker(0, 0, "A"), marker(1, 500_000, "B")];
        let samples = [sample(100_000), sample(200_000)];
        let phases = build_phases(&markers, &samples, Process::Sampled);
        assert_eq!(
            phases,
            [
                ("A".to_owned(), 0, 500_000),
                ("B".to_owned(), 500_000, 500_000)
            ]
        );

        // A bench child's known wall closes its last phase, samples or not;
        // a marker past the wall moves only the boundary; a markerless child
        // is its whole interval.
        // Closed on the child's boot interval, which a suspend makes longer
        // than its wall: the phases follow the stamps' clock.
        let child = Process::Child {
            wall_us: 700_000,
            end: crate::sidecar::ChildEnd::Boot(
                crate::boot_clock::BootInstant::decoded(900_000)
                    .since(crate::boot_clock::BootInstant::decoded(0)),
            ),
        };
        assert_eq!(
            build_phases(&markers, &[], child),
            [
                ("A".to_owned(), 0, 500_000),
                ("B".to_owned(), 500_000, 900_000)
            ]
        );
        // A child stored before its boot interval closes on its wall.
        let short = Process::Child {
            wall_us: 400_000,
            end: crate::sidecar::ChildEnd::Wall(400_000),
        };
        assert_eq!(
            build_phases(&markers, &samples, short),
            [
                ("A".to_owned(), 0, 500_000),
                ("B".to_owned(), 500_000, 500_000)
            ]
        );
        assert_eq!(
            build_phases(&[], &[], child),
            [("(all)".to_owned(), 0, 900_000)]
        );
    }
}
