//! Hotpath capture after a child is reaped. A real report file and a fixture
//! supply the same read observation and spend the same serialized-byte budget.

use crate::bench::{json, lua};
use brokkr_bench_store as store;
use store::CaptureOutcome;

type Report = CaptureOutcome<(serde_json::Value, lua::Value)>;

const _: () = {
    assert!(store::REPORT_BYTES <= store::RUN_REPORT_BYTES);
    assert!(store::REPORT_BYTES <= lua::MAX_STRING_BYTES);
    assert!(store::RUN_REPORT_BYTES as u64 <= store::wire::MAX_REQUEST_BYTES / 2);
    assert!(store::STDERR_TAIL_BYTES <= super::PREVIEW_BYTES);
    assert!(super::PREVIEW_BYTES <= lua::MAX_STRING_BYTES);
};

pub(super) fn collect(
    remaining: &mut usize,
    released: bool,
    read: impl FnOnce(usize) -> Result<Option<Vec<u8>>, String>,
) -> Report {
    if !released {
        return CaptureOutcome::Unreadable {
            reason: "something the child started still held its borrow".into(),
        };
    }
    let limit = store::REPORT_BYTES.min(*remaining);
    match read(limit) {
        Err(reason) => CaptureOutcome::Unreadable { reason },
        Ok(None) => CaptureOutcome::OverBudget,
        Ok(Some(bytes)) if bytes.is_empty() => CaptureOutcome::Missing,
        Ok(Some(bytes)) if bytes.len() > limit => CaptureOutcome::OverBudget,
        Ok(Some(bytes)) => match json::decode_report(&bytes) {
            Err(reason) => CaptureOutcome::Invalid { reason },
            Ok(report) => match store::report_len(&report.0, limit) {
                Some(size) => {
                    *remaining -= size;
                    CaptureOutcome::Captured { report }
                }
                None => CaptureOutcome::OverBudget,
            },
        },
    }
}

/// Separate storage from Lua without copying the report trees.
pub(super) fn split(outcome: Report) -> (CaptureOutcome, lua::Capture) {
    match outcome {
        CaptureOutcome::Captured {
            report: (stored, lua),
        } => (
            CaptureOutcome::Captured { report: stored },
            CaptureOutcome::Captured { report: lua },
        ),
        CaptureOutcome::Missing => (CaptureOutcome::Missing, CaptureOutcome::Missing),
        CaptureOutcome::Invalid { reason } => (
            CaptureOutcome::Invalid {
                reason: reason.clone(),
            },
            CaptureOutcome::Invalid { reason },
        ),
        CaptureOutcome::Unreadable { reason } => (
            CaptureOutcome::Unreadable {
                reason: reason.clone(),
            },
            CaptureOutcome::Unreadable { reason },
        ),
        CaptureOutcome::OverBudget => (CaptureOutcome::OverBudget, CaptureOutcome::OverBudget),
    }
}

#[test]
fn stored_report_size_can_exceed_the_raw_size() {
    let raw = br#"{"count":1e9}"#;
    let mut remaining = raw.len();
    assert!(matches!(
        collect(&mut remaining, true, |_| Ok(Some(raw.to_vec()))),
        CaptureOutcome::OverBudget
    ));
    assert_eq!(remaining, raw.len());
}
