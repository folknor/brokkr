//! How a run's host state reads: each iteration's trace, the gap from the
//! cell before it, and what differs between two result iterations.

use crate::bench::host_trace::{self, Gap, Window};
use crate::bench::run_ids::RunIds;
use brokkr_bench_store::{Conditions, HostTrace, Iteration, Reading};

fn mb(kb: i64) -> String {
    #[allow(clippy::cast_precision_loss)] // a display figure
    let mb = kb as f64 / 1024.0;
    format!("{mb:.1} MB")
}

fn opt_mb(kb: Option<i64>) -> String {
    kb.map_or_else(|| "?".to_owned(), mb)
}

fn seconds(us: i64) -> String {
    #[allow(clippy::cast_precision_loss)] // a display figure
    let s = us as f64 / 1_000_000.0;
    format!("{s:.1} s")
}

fn gauges(r: &Reading) -> String {
    format!(
        "Dirty {}, Writeback {}",
        opt_mb(r.dirty_kb),
        opt_mb(r.writeback_kb)
    )
}

fn device_part(w: &Window, exact: bool) -> Option<String> {
    let size = |kb| if exact { format!("{kb} KiB") } else { mb(kb) };
    let written = w.written_kb?;
    let mut text = format!("device wrote {}", size(written));
    if let Some(discarded) = w.discarded_kb {
        text.push_str(&format!(", discarded {}", size(discarded)));
    }
    if let Some(wait) = w.write_wait_ms {
        let shown = if exact {
            wait.to_string()
        } else {
            format!("{wait:.2}")
        };
        text.push_str(&format!(", mean write wait {shown} ms per request"));
    }
    Some(text)
}

/// The cell a host cursor recorded. It may be another project's, or one that
/// was never stored, and only a stored run of this project gets a short id.
fn cell_name(cell: &brokkr_bench_store::Cell, ids: &RunIds) -> String {
    format!(
        "{} {} iteration {} ({})",
        cell.project,
        cell.bench,
        cell.iteration,
        ids.short_in(&cell.project, &cell.run)
    )
}

/// The gap from the last recorded cell end, as a line.
pub(crate) fn gap_line(trace: &HostTrace, ids: &RunIds) -> String {
    render_gap(gap_details(trace), ids, false)
}

#[derive(PartialEq)]
enum MissingDelta {
    Identity,
    Unread,
    Decreased,
}

type GapDetails = (Gap, Option<MissingDelta>);

fn render_gap((gap, reason): GapDetails, ids: &RunIds, exact: bool) -> String {
    match gap {
        Gap::None => "no earlier cell recorded on this host".to_owned(),
        Gap::Unended { cell } => format!(
            "after {}, which never recorded its end: the gap and what it did are unknown",
            cell_name(&cell, ids)
        ),
        Gap::OtherBoot { cell } => format!(
            "after {}, in another boot or not shown to precede this one: no gap applies",
            cell_name(&cell, ids)
        ),
        Gap::NoStart { cell } => format!(
            "after the end of {}; this iteration's start reading is missing, so the gap is unknown",
            cell_name(&cell, ids)
        ),
        Gap::Ended {
            cell,
            elapsed_us,
            release_completed,
            device,
        } => {
            let mut text = format!(
                "{} after the end of {}",
                if exact {
                    format!("{elapsed_us} us")
                } else {
                    seconds(elapsed_us)
                },
                cell_name(&cell, ids)
            );
            if !release_completed {
                text.push_str(" (its release was deferred, cleanup may have followed)");
            }
            match device.as_ref().and_then(|w| device_part(w, exact)) {
                Some(part) => text.push_str(&format!("; in the gap the {part}")),
                None => text.push_str(match reason {
                    Some(MissingDelta::Decreased) => "; counter readings decreased, no delta",
                    Some(MissingDelta::Unread) => "; missing device counters, no delta",
                    _ => "; device not shown to be the same instance, no delta",
                }),
            }
            text
        }
    }
}

/// An iteration's managed reset as one line: what each stage did and what
/// `FITRIM` reported, which is not what the device discarded.
pub(crate) fn reset_line(reset: &brokkr_bench_store::Reset) -> String {
    use brokkr_bench_store::ResetStage;
    let stage = |name: &str, s: &ResetStage| match s {
        ResetStage::Ok { ns } => format!(
            "{name} {}",
            crate::output::format_duration(std::time::Duration::from_nanos(*ns))
        ),
        ResetStage::Failed { errno } => format!(
            "{name} failed: {}",
            std::io::Error::from_raw_os_error(*errno)
        ),
        ResetStage::Unreported => format!("{name} unreported"),
    };
    let mut text = format!(
        "reset   {} through {}",
        reset.procedure,
        reset.target.as_deref().unwrap_or("an unreported device")
    );
    if let Some(why) = &reset.refused {
        text.push_str(&format!(": refused, {why}"));
        return text;
    }
    text.push_str(&format!(
        ": {}, {}",
        stage("sync", &reset.sync),
        stage("trim", &reset.trim)
    ));
    if let Some(bytes) = reset.reported_bytes {
        text.push_str(&format!(
            ", FITRIM reported {}",
            crate::output::format_bytes(bytes)
        ));
    }
    if !reset.completed {
        text.push_str(&format!(" (did not complete: {})", reset.ending));
    }
    text
}

/// An iteration's host lines, for `brokkr results UUID`.
pub(crate) fn iteration_lines(iteration: &Iteration, ids: &RunIds) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(reset) = &iteration.reset {
        lines.push(reset_line(reset));
    }
    let Some(trace) = &iteration.host else {
        return lines;
    };
    let device = trace.device.as_ref().map_or_else(
        || "no block device resolved".to_owned(),
        |d| {
            format!(
                "{} ({}, {}:{}{})",
                d.name,
                d.layer.name(),
                d.major,
                d.minor,
                d.diskseq
                    .map_or_else(String::new, |s| format!(", diskseq {s}"))
            )
        },
    );
    lines.push(format!("host      {device}"));
    lines.push(format!("  before  {}", gap_line(trace, ids)));
    if let Some(start) = &trace.start {
        lines.push(format!("  start   {}", gauges(start)));
    }
    // Both bounds must use the boot clock. A monotonic wall duration
    // omits suspend time and can put the end before readings from the block.
    // The stored end is the post-block reading, so the window includes
    // record extraction and sampler shutdown.
    let block = trace
        .block_start_us
        .zip(trace.end.as_ref().map(|reading| reading.at_us))
        .filter(|(from, to)| from <= to && !trace.readings.is_empty());
    let (label, window) = match block {
        Some((from, to)) => ("block", host_trace::window(trace, from, to)),
        None => (
            "around",
            host_trace::summarize(trace.start.iter().chain(&trace.end)),
        ),
    };
    let mut during = format!(
        "{} readings: peak Dirty {}, peak Writeback {}",
        window.readings,
        opt_mb(window.peak_dirty_kb),
        opt_mb(window.peak_writeback_kb)
    );
    if let Some(part) = device_part(&window, false) {
        during.push_str(&format!("; {part}"));
    }
    if label == "around" {
        during.push_str(" (start and end readings only, setup and extraction included)");
    } else {
        during.push_str(" (through the post-block reading, extraction included)");
    }
    if trace.capped {
        during.push_str(" (the run's readings ran out: later ones are missing)");
    }
    lines.push(format!("  {label:<6}  {during}"));
    if !trace.cursor_written {
        lines.push(
            "  cursor  not written: a later cell may not see this one as its predecessor"
                .to_owned(),
        );
    }
    lines
}

/// The run's host history lines, for the context block.
pub(crate) fn condition_lines(conditions: &Conditions, started_unix_ms: i64) -> Vec<String> {
    let mut lines = Vec::new();
    let started_unix_s = started_unix_ms.div_euclid(1_000);
    // Older documents could capture history after their recorded start.
    if let Some(prev) = &conditions.previous_command
        && prev.ended_unix_s <= started_unix_s
    {
        let ago = started_unix_s.saturating_sub(prev.ended_unix_s);
        lines.push(format!(
            "last brokkr command in this user's history, ended about {ago} s before: {}",
            prev.command
        ));
    }
    // The timer stamp is sampled separately and may already be newer.
    if let Some(at) = conditions.fstrim_timer_unix_ms
        && at <= started_unix_ms
    {
        lines.push(format!(
            "fstrim.timer last triggered {} before (a timer firing, not a trim of scratch)",
            seconds(started_unix_ms.saturating_sub(at).saturating_mul(1_000))
        ));
    }
    lines
}

/// The gap reports device deltas only. Peaks include the start gauges
/// and in-flight requests, which are not part of those deltas.
fn gap_details(trace: &HostTrace) -> GapDetails {
    let mut gap = host_trace::gap(trace);
    if let Gap::Ended {
        device: Some(window),
        ..
    } = &mut gap
    {
        window.peak_dirty_kb = None;
        window.peak_writeback_kb = None;
        window.peak_in_flight = None;
    }
    // Gap discards the window on any failure. Report what the readings
    // show without inferring that a decrease proves a device reset.
    let reason = match (&gap, &trace.previous, &trace.start) {
        (
            Gap::Ended { device: None, .. },
            Some(brokkr_bench_store::Cursor::Ended {
                device, reading, ..
            }),
            Some(start),
        ) => Some(
            // Another device's counters can be lower without decreasing.
            if !host_trace::same_device(device.as_ref(), trace.device.as_ref()) {
                MissingDelta::Identity
            } else if reading.device.is_none() || start.device.is_none() {
                MissingDelta::Unread
            } else {
                MissingDelta::Decreased
            },
        ),
        _ => None,
    };
    (gap, reason)
}

/// What differs between two result iterations' host state, for the
/// `host:` line of `brokkr results --compare`.
pub(crate) fn compare_parts(a: &Iteration, b: &Iteration, ids: &RunIds) -> Vec<String> {
    let (ta, tb) = (a.host.as_ref(), b.host.as_ref());
    let mut parts = Vec::new();
    let gauge = |trace: &HostTrace| trace.start.as_ref().map(|r| (r.dirty_kb, r.writeback_kb));
    if ta.map(gauge) != tb.map(gauge) {
        let show = |trace: Option<&HostTrace>| match trace.map(gauge) {
            None => "(no trace)".to_owned(),
            Some(None) => "(unread)".to_owned(),
            Some(Some((dirty, writeback))) => {
                let size = |kb: Option<i64>| kb.map_or_else(|| "?".to_owned(), |n| n.to_string());
                format!(
                    "Dirty {} KiB, Writeback {} KiB",
                    size(dirty),
                    size(writeback)
                )
            }
        };
        parts.push(format!("start {} vs {}", show(ta), show(tb)));
    }
    let (ga, gb) = (ta.map(gap_details), tb.map(gap_details));
    if ga != gb {
        let show = |gap: Option<GapDetails>| {
            gap.map_or_else(|| "(no trace)".to_owned(), |g| render_gap(g, ids, true))
        };
        parts.push(format!("before {} vs {}", show(ga), show(gb)));
    }
    parts
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use brokkr_bench_store::{Cell, Cursor, Device, DeviceCounters, DeviceLayer};

    fn gap_line(trace: &HostTrace) -> String {
        super::gap_line(trace, &RunIds::default())
    }

    fn counters(written: i64, writes: i64, ticks: i64, discarded: i64) -> DeviceCounters {
        DeviceCounters {
            sectors_written: written,
            writes_completed: writes,
            write_ticks_ms: ticks,
            in_flight: 0,
            sectors_discarded: Some(discarded),
        }
    }

    fn reading(at_us: i64, c: DeviceCounters) -> Reading {
        Reading {
            at_us,
            dirty_kb: Some(2048),
            writeback_kb: Some(0),
            device: Some(c),
        }
    }

    fn device(diskseq: Option<u64>) -> Device {
        Device {
            name: "nvme0n1".to_owned(),
            major: 259,
            minor: 0,
            layer: DeviceLayer::Disk,
            diskseq,
        }
    }

    fn cell() -> Cell {
        Cell {
            run: "a".repeat(32),
            project: "pbfhogg".to_owned(),
            bench: "altw".to_owned(),
            iteration: 2,
            boot_id: Some("boot".to_owned()),
        }
    }

    fn trace(previous: Option<Cursor>, diskseq: Option<u64>) -> HostTrace {
        HostTrace {
            boot_id: Some("boot".to_owned()),
            device: Some(device(diskseq)),
            previous,
            cursor_written: true,
            block_start_us: Some(10_000_000),
            start: Some(reading(10_000_000, counters(4096, 10, 100, 2048))),
            end: Some(reading(20_000_000, counters(8192, 20, 300, 2048))),
            released: Some(reading(20_100_000, counters(8192, 20, 300, 2048))),
            release_completed: true,
            readings: Vec::new(),
            capped: false,
        }
    }

    #[test]
    fn block_keeps_boot_readings_past_the_monotonic_wall() {
        let mut host = trace(None, Some(7));
        host.start = Some(reading(9_000_000, counters(0, 0, 0, 0)));
        host.readings = vec![
            reading(10_500_000, counters(4096, 10, 100, 2048)),
            reading(19_500_000, counters(8192, 20, 300, 2048)),
        ];
        let iteration = Iteration {
            outcome: brokkr_bench_store::IterationOutcome::Completed { verdict: None },
            wall_us: Some(1_000_000),
            record: None,
            children: Vec::new(),
            host: Some(host),
            reset: None,
        };
        let lines = iteration_lines(&iteration, &RunIds::default());
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("  block   3 readings:"))
        );
    }

    fn ended(diskseq: Option<u64>) -> Cursor {
        Cursor::Ended {
            cell: cell(),
            device: Some(device(diskseq)),
            reading: reading(5_000_000, counters(2048, 5, 50, 0)),
            release_completed: true,
        }
    }

    #[test]
    fn comparison_keeps_small_changes_and_tells_predecessors_apart() {
        let mut previous = ended(Some(7));
        let mut a = trace(Some(previous.clone()), Some(7));
        if let Cursor::Ended { cell, reading, .. } = &mut previous {
            cell.run.replace_range(31.., "b");
            reading.at_us = 9_960_000;
        }
        let mut b = trace(Some(previous), Some(7));
        if let Some(Cursor::Ended { reading, .. }) = &mut a.previous {
            reading.at_us = 9_990_000;
        }
        a.start.as_mut().unwrap().dirty_kb = Some(1024);
        b.start.as_mut().unwrap().dirty_kb = Some(1028);
        let iteration = |host| Iteration {
            outcome: brokkr_bench_store::IterationOutcome::Completed { verdict: None },
            wall_us: Some(1_000_000),
            record: None,
            children: Vec::new(),
            host,
            reset: None,
        };
        let left = iteration(Some(a));
        let mut right = iteration(Some(b));
        let right_trace = right.host.as_mut().unwrap();
        let original = right_trace.previous.take();
        right_trace.previous = left.host.as_ref().unwrap().previous.clone();
        let none = &RunIds::default();
        assert_eq!(compare_parts(&left, &right, none).len(), 1);
        right.host.as_mut().unwrap().previous = original;
        let parts = compare_parts(&left, &right, none);
        assert!(parts[0].contains("1024 KiB") && parts[0].contains("1028 KiB"));
        assert!(parts[1].contains("10000 us") && parts[1].contains("40000 us"));
        assert!(parts[1].contains(&"a".repeat(32)));
        assert!(parts[1].contains(&format!("{}b", "a".repeat(31))));
        assert!(compare_parts(&left, &iteration(None), none)[0].contains("no trace"));

        // One predecessor is stored: it alone is short, and only for its own
        // project's runs.
        let stored = ["a".repeat(32)];
        let known = compare_parts(&left, &right, &RunIds::new("pbfhogg", &stored));
        assert!(known[1].contains("(aaaaaaaa)"), "{}", known[1]);
        assert!(known[1].contains(&format!("({}b)", "a".repeat(31))));
        let other = compare_parts(&left, &right, &RunIds::new("other", &stored));
        assert_eq!(other, parts);
    }

    #[test]
    fn same_disk_counter_regression_withholds_the_delta() {
        let mut host = trace(Some(ended(Some(7))), Some(7));
        host.start = Some(reading(10_000_000, counters(1, 10, 100, 2048)));
        assert!(gap_line(&host).contains("counter readings decreased"));
        host.start.as_mut().unwrap().device = None;
        assert!(gap_line(&host).contains("missing device counters"));
        let mut other = trace(Some(ended(Some(7))), Some(8));
        other.start = Some(reading(10_000_000, counters(1, 10, 100, 2048)));
        assert!(gap_line(&other).contains("not shown to be the same instance"));
    }

    #[test]
    fn gap_reports_elapsed_and_device_deltas_for_one_instance() {
        let line = gap_line(&trace(Some(ended(Some(7))), Some(7)));
        assert!(
            line.starts_with("5.0 s after the end of pbfhogg altw iteration 2"),
            "{line}"
        );
        assert!(
            line.contains("device wrote 1.0 MB, discarded 1.0 MB"),
            "{line}"
        );
    }

    #[test]
    fn gap_withholds_deltas_without_a_matching_diskseq() {
        for (old, new) in [(None, None), (Some(7), None), (Some(7), Some(8))] {
            let line = gap_line(&trace(Some(ended(old)), new));
            assert!(line.contains("no delta"), "{line}");
        }
    }

    #[test]
    fn unended_and_other_boot_predecessors_claim_no_gap() {
        let line = gap_line(&trace(Some(Cursor::InProgress { cell: cell() }), Some(7)));
        assert!(line.contains("never recorded its end"), "{line}");
        let mut other = trace(Some(ended(Some(7))), Some(7));
        other.boot_id = Some("other".to_owned());
        assert!(gap_line(&other).contains("another boot"));
    }

    /// A start reading lost to a failed clock read still names the recorded
    /// predecessor; only the gap's size is unknown.
    #[test]
    fn a_missing_start_names_the_predecessor_with_an_unknown_gap() {
        let mut ended_before = trace(Some(ended(Some(7))), Some(7));
        ended_before.start = None;
        let line = gap_line(&ended_before);
        assert!(line.contains("start reading is missing"), "{line}");
        let mut unended = trace(Some(Cursor::InProgress { cell: cell() }), Some(7));
        unended.start = None;
        assert!(gap_line(&unended).contains("never recorded its end"));
    }

    #[test]
    fn window_derives_write_wait_and_breaks_on_a_regression() {
        let t = trace(None, None);
        let w = host_trace::window(&t, i64::MIN, i64::MAX);
        assert_eq!(w.written_kb, Some(2048));
        assert_eq!(w.write_wait_ms, Some(20.0));
        let mut reset = t.clone();
        reset.readings = vec![reading(15_000_000, counters(1, 1, 1, 0))];
        assert_eq!(
            host_trace::window(&reset, i64::MIN, i64::MAX).written_kb,
            None
        );
        // A discard reset hidden behind a reading without discards.
        let mut hidden = t;
        let mut between = counters(6000, 15, 200, 0);
        between.sectors_discarded = None;
        hidden.readings = vec![reading(15_000_000, between)];
        hidden.end = Some(reading(20_000_000, counters(8192, 20, 300, 10)));
        assert_eq!(
            host_trace::window(&hidden, i64::MIN, i64::MAX).discarded_kb,
            None
        );
    }
}
