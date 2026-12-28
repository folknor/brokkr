//! What a marker FIFO delivered beside what its producers say they sent, and
//! what their declared clocks mean for the child's samples.
//!
//! The producers' side comes from the report `brokkr_marker_report` shares
//! with them, never through the FIFO. brokkr's side is the count of lines it
//! framed. Both are stored as observed ([`Delivery`]); what they say of each
//! other is worked out here, for the capture and for every later query.
//!
//! The two counts are only ever compared as bounds. A line names no writer,
//! so one that doesn't report can hide a loss of one that does: equal counts
//! prove nothing, and no wording here says they do.

use std::path::Path;
use std::time::Duration;

use brokkr_bench_store::{
    ClockCalibration, ClockKind, Delivery, ProducerClock, ProducerReport, ReportUnknown,
};
use brokkr_marker_report::{Clock, Declaration, Offer};

use super::{SAMPLE_INTERVAL, SUSPEND_NOTICE};
use crate::output::{ConsoleSession, format_duration};

/// Offer the producers of the FIFO at `fifo` a report, or say in the run log
/// why there is none. The capture works without one.
pub(super) fn offer(console: &ConsoleSession, fifo: &Path) -> Option<Offer> {
    // A producer finds brokkr's descriptor by PID.
    if !crate::process::procfs_is_own_namespace() {
        console.detail(
            "no marker FIFO report offered: /proc does not show brokkr's own PID namespace",
        );
        return None;
    }
    Offer::beside(fifo)
        .inspect_err(|error| {
            console.detail(&format!("no marker FIFO report offered: {error}"));
        })
        .ok()
}

/// The capture's delivery. `released` is whether the call's borrow was
/// released, after which no producer can still count.
pub(super) fn settle(framed: u64, offer: Option<&Offer>, released: bool) -> Delivery {
    let unknown = |reason| ProducerReport::Unknown { reason };
    let report = match offer {
        None => unknown(ReportUnknown::NotOffered),
        Some(_) if !released => unknown(ReportUnknown::ReleaseFailed),
        Some(offer) => {
            let seen = offer.snapshot();
            if seen.unresolved().is_none() {
                unknown(ReportUnknown::Contradictory)
            } else if seen.declarations == 0 && seen.attempted == 0 {
                ProducerReport::Unattached
            } else {
                ProducerReport::Counted {
                    declarations: seen.declarations,
                    attempted: seen.attempted,
                    whole: seen.whole,
                    failed: seen.failed,
                    clocks: seen.clocks.into_iter().map(stored_clock).collect(),
                }
            }
        }
    };
    Delivery { framed, report }
}

fn count(n: u64, noun: &str) -> String {
    crate::output::count(usize::try_from(n).unwrap_or(usize::MAX), noun)
}

fn stored_clock(declared: Declaration) -> ProducerClock {
    ProducerClock {
        advances: match declared.clock {
            Clock::Boot => ClockKind::Boot,
            Clock::Monotonic => ClockKind::Monotonic,
        },
        calibration: declared.calibration.map(|c| ClockCalibration {
            stamp_us: c.stamp_us,
            boot_from_us: c.boot_from_us,
            boot_to_us: c.boot_to_us,
        }),
    }
}

/// Attempts whose outcome no producer stated. A stored report is held to
/// have no more outcomes than attempts.
fn unresolved(attempted: u64, whole: u64, failed: u64) -> u64 {
    attempted.saturating_sub(whole).saturating_sub(failed)
}

/// Which clocks the producers declared, or `None` without a report. A producer
/// may declare more than once, so these are declarations, not producers.
pub(crate) fn describe_clocks(delivery: &Delivery) -> Option<String> {
    let ProducerReport::Counted {
        declarations,
        clocks,
        ..
    } = &delivery.report
    else {
        return None;
    };
    let of = |kind| clocks.iter().filter(|c| c.advances == kind).count();
    let mut text = format!(
        "producer clock declarations: {} boot, {} monotonic",
        of(ClockKind::Boot),
        of(ClockKind::Monotonic)
    );
    let unplaced = clocks.iter().filter(|c| c.calibration.is_none()).count();
    if unplaced > 0 {
        text.push_str(&format!("; {unplaced} without a stamp to place"));
    }
    let unread = declarations.saturating_sub(clocks.len() as u64);
    if unread > 0 {
        text.push_str(&format!("; {unread} unfinished or past the limit"));
    }
    Some(text)
}

/// The figures as one line, unknowns included.
pub(crate) fn describe(delivery: &Delivery) -> String {
    let framed = count(delivery.framed, "line");
    let report = match &delivery.report {
        ProducerReport::Unattached => "no producer reports what it sent".to_owned(),
        ProducerReport::Unknown { reason } => format!(
            "what the producers sent is unknown ({})",
            match reason {
                ReportUnknown::NotOffered => "brokkr could not offer them a report",
                ReportUnknown::ReleaseFailed =>
                    "the call's borrow could not be released, so their report was not read",
                ReportUnknown::Contradictory => "their report contradicts itself",
            }
        ),
        ProducerReport::Counted {
            attempted,
            whole,
            failed,
            ..
        } => {
            let open = unresolved(*attempted, *whole, *failed);
            let mut text = format!(
                "producers report {}, {}, {}",
                count(*whole, "whole write"),
                count(*failed, "failed attempt"),
                count(open, "unresolved attempt")
            );
            // A line framed from an unresolved attempt is still a reported
            // one, so only what is past both is surely nobody's.
            let outside = delivery.framed.saturating_sub(whole.saturating_add(open));
            if outside > 0 {
                text.push_str(&format!(
                    "; at least {} outside the reported attempts",
                    count(outside, "framed line")
                ));
            }
            text
        }
    };
    format!("marker FIFO: {framed} framed; {report}")
}

/// What the report proves lost, as short phrases. Attempts without an
/// outcome are left to [`describe`]: a child killed while it sends has one.
pub(crate) fn losses(delivery: &Delivery) -> Vec<String> {
    let ProducerReport::Counted { whole, failed, .. } = &delivery.report else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if *failed > 0 {
        out.push(format!(
            "producers report {} to send a marker FIFO line",
            count(*failed, "failed attempt")
        ));
    }
    let unread = whole.saturating_sub(delivery.framed);
    if unread > 0 {
        out.push(format!(
            "brokkr framed at least {} fewer than producers report sending",
            count(unread, "line")
        ));
    }
    out
}

/// A child's interval, as its declared clocks are judged against it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Lifetime {
    /// brokkr's boot reading just before the spawn, the samples' zero.
    pub(crate) launch_us: i64,
    /// The child's own wall, never the wall to its stop marker.
    pub(crate) wall: Duration,
    /// The same span on the boot clock, when its end was read.
    pub(crate) boot: Option<Duration>,
}

/// What the declared clocks say of the stamps' place among the samples. A
/// line names no writer, so each notice speaks of a producer, not of records.
pub(crate) fn clock_notices(delivery: &Delivery, life: Lifetime) -> Vec<String> {
    let ProducerReport::Counted { clocks, .. } = &delivery.report else {
        return Vec::new();
    };
    let mut out: Vec<String> = clocks
        .iter()
        .filter_map(|clock| misplaced(clock.calibration?, life.launch_us))
        .collect();
    let gap = life
        .boot
        .map_or(Duration::ZERO, |boot| boot.saturating_sub(life.wall));
    if gap > SUSPEND_NOTICE
        && clocks
            .iter()
            .any(|clock| clock.advances == ClockKind::Monotonic)
    {
        out.push(format!(
            "the child's boot clock interval exceeded its wall by {} and a producer declared a \
             monotonic clock, so its stamps may have drifted against the samples",
            format_duration(gap)
        ));
    }
    out
}

/// How far a declared stamp lay from the samples' timeline, when that is
/// surely more than one sample interval. The stamp was made between the two
/// boot readings, so the nearer end is the distance it is known to have.
fn misplaced(calibration: ClockCalibration, launch_us: i64) -> Option<String> {
    let behind = |boot_us: i64| {
        i128::from(boot_us) - i128::from(launch_us) - i128::from(calibration.stamp_us)
    };
    let (low, high) = (
        behind(calibration.boot_from_us),
        behind(calibration.boot_to_us),
    );
    let (distance, side) = if low > 0 {
        (low, "early")
    } else if high < 0 {
        (-high, "late")
    } else {
        return None;
    };
    let distance = Duration::from_micros(u64::try_from(distance).unwrap_or(u64::MAX));
    (distance > SAMPLE_INTERVAL).then(|| {
        format!(
            "a producer's stamps were at least {}.{:03}s {side} against the samples when it \
             declared its clock; phase views and sample windows may misalign (`brokkr man \
             measure`, Producer reports)",
            distance.as_secs(),
            distance.subsec_millis()
        )
    })
}

/// Warn what the report proves lost and what it says of the clocks, for the
/// capture and for each query of a stored child alike. `life` is `None` for
/// a child whose boot launch was not stored.
pub(crate) fn report(
    console: &ConsoleSession,
    label: &str,
    delivery: &Delivery,
    life: Option<Lifetime>,
) {
    let clocks = life.map_or_else(Vec::new, |life| clock_notices(delivery, life));
    for message in losses(delivery).into_iter().chain(clocks) {
        console.warn(&format!("{label}: {message}"));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    fn counted(framed: u64, attempted: u64, whole: u64, failed: u64) -> Delivery {
        Delivery {
            framed,
            report: ProducerReport::Counted {
                declarations: 1,
                attempted,
                whole,
                failed,
                clocks: Vec::new(),
            },
        }
    }

    #[test]
    fn counts_are_compared_only_as_bounds() {
        let even = counted(4, 4, 4, 0);
        assert!(losses(&even).is_empty());
        assert_eq!(
            describe(&even),
            "marker FIFO: 4 lines framed; producers report 4 whole writes, 0 failed attempts, \
             0 unresolved attempts"
        );
        let lost = losses(&counted(2, 7, 5, 1));
        assert_eq!(lost.len(), 2, "{lost:?}");
        assert!(lost[0].contains("1 failed attempt "), "{lost:?}");
        assert!(lost[1].contains("at least 3 lines"), "{lost:?}");
        // The unresolved attempt may be the line past the whole writes.
        assert!(!describe(&counted(5, 5, 4, 0)).contains("outside"));
        assert!(describe(&counted(6, 5, 4, 0)).contains("at least 1 framed line outside"));
        // Nothing reported is unknown, never a count of nothing lost.
        let none = Delivery {
            framed: 3,
            report: ProducerReport::Unattached,
        };
        assert!(losses(&none).is_empty());
        assert!(describe(&none).contains("no producer reports"));
    }

    #[test]
    fn the_declared_clocks_are_named_with_what_is_missing() {
        let mut delivery = counted(0, 0, 0, 0);
        assert_eq!(
            describe_clocks(&delivery).as_deref(),
            Some(
                "producer clock declarations: 0 boot, 0 monotonic; 1 unfinished or past the limit"
            )
        );
        let ProducerReport::Counted { clocks, .. } = &mut delivery.report else {
            panic!("{delivery:?}");
        };
        clocks.push(ProducerClock {
            advances: ClockKind::Monotonic,
            calibration: None,
        });
        assert_eq!(
            describe_clocks(&delivery).as_deref(),
            Some("producer clock declarations: 0 boot, 1 monotonic; 1 without a stamp to place")
        );
        delivery.report = ProducerReport::Unattached;
        assert_eq!(describe_clocks(&delivery), None);
    }

    fn notices(clock: ClockKind, stamp_us: i64, from: i64, to: i64, boot_s: u64) -> Vec<String> {
        let delivery = Delivery {
            framed: 0,
            report: ProducerReport::Counted {
                declarations: 1,
                attempted: 0,
                whole: 0,
                failed: 0,
                clocks: vec![ProducerClock {
                    advances: clock,
                    calibration: Some(ClockCalibration {
                        stamp_us,
                        boot_from_us: from,
                        boot_to_us: to,
                    }),
                }],
            },
        };
        clock_notices(
            &delivery,
            Lifetime {
                launch_us: 1_000_000,
                wall: Duration::from_secs(5),
                boot: Some(Duration::from_secs(boot_s)),
            },
        )
    }

    #[test]
    fn a_stamp_is_placed_no_closer_than_its_two_boot_readings_allow() {
        // Zero at the launch, to the microsecond and across a slow reading.
        assert!(notices(ClockKind::Boot, 500, 1_000_500, 1_000_500, 5).is_empty());
        assert!(notices(ClockKind::Boot, 500, 1_000_400, 9_000_000, 5).is_empty());
        // One sample interval off is still within a sample.
        assert!(notices(ClockKind::Boot, 0, 1_100_000, 1_100_000, 5).is_empty());
        let early = notices(ClockKind::Boot, 0, 3_000_000, 4_000_000, 5);
        assert!(early[0].contains("at least 2.000s early"), "{early:?}");
        let late = notices(ClockKind::Boot, 9_000_000, 3_000_000, 4_000_000, 5);
        assert!(late[0].contains("at least 6.000s late"), "{late:?}");
        // Extreme stamps don't overflow.
        assert_eq!(notices(ClockKind::Boot, i64::MIN, 0, 0, 5).len(), 1);
        assert_eq!(notices(ClockKind::Boot, i64::MAX, 0, 0, 5).len(), 1);
    }

    #[test]
    fn only_a_monotonic_clock_may_drift_across_a_suspend() {
        assert!(notices(ClockKind::Boot, 0, 1_000_000, 1_000_000, 9).is_empty());
        assert!(notices(ClockKind::Monotonic, 0, 1_000_000, 1_000_000, 6).is_empty());
        let drift = notices(ClockKind::Monotonic, 0, 1_000_000, 1_000_000, 9);
        assert!(drift[0].contains("may have drifted"), "{drift:?}");
    }

    #[test]
    fn a_report_is_unknown_unless_offered_and_the_call_released() {
        let dir = crate::test_scratch::SCRATCH.dir("sidecar", "delivery_settle");
        let fifo = dir.join("x.fifo");
        let offer = Offer::beside(&fifo).unwrap();
        let reason = |delivery: Delivery| match delivery.report {
            ProducerReport::Unknown { reason } => Some(reason),
            _ => None,
        };
        assert_eq!(
            settle(3, Some(&offer), true),
            Delivery {
                framed: 3,
                report: ProducerReport::Unattached
            }
        );
        let reporter =
            brokkr_marker_report::Reporter::open(&fifo, Clock::Boot, || Some(0)).unwrap();
        reporter.attempt().whole();
        assert_eq!(
            reason(settle(1, Some(&offer), false)),
            Some(ReportUnknown::ReleaseFailed)
        );
        assert_eq!(
            reason(settle(1, None, true)),
            Some(ReportUnknown::NotOffered)
        );
        assert!(matches!(
            settle(1, Some(&offer), true).report,
            ProducerReport::Counted {
                whole: 1,
                failed: 0,
                ..
            }
        ));
    }
}
