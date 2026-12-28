//! The adapter between brokkr and the bench store against its contract:
//! where the store lives, and that a capture, an ending and an environment
//! reach the store's types without loss. The store's own tests are the
//! store crate's.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};

use super::evidence;
use brokkr_bench_store::{ChildEnding, Record, Sample, SinkEnd};

/// The store sits beside history.db under the data home, whatever this
/// host's data home is; the environment is read, never changed. A test
/// publishes to a scratch store instead.
#[test]
fn the_store_lives_in_the_per_user_data_home() {
    assert_ne!(
        evidence::store_path().ok(),
        evidence::user_store_path().ok(),
        "a test must never reach the user's bench.db"
    );
    match (
        evidence::user_store_path(),
        crate::user_dirs::xdg_data_home(),
    ) {
        (Ok(path), Some(home)) => assert_eq!(path, home.join("brokkr").join("bench.db")),
        (Err(_), None) => {}
        (found, home) => panic!("store path {found:?} disagrees with data home {home:?}"),
    }
}

/// The store's sample fields are the sidecar's, in order: a new `/proc`
/// field has to reach both. The store crate holds its schema to the same
/// list.
#[test]
fn the_stores_sample_fields_are_the_sidecars() {
    assert_eq!(crate::sidecar::Sample::FIELD_NAMES, Sample::COLUMNS);
}

/// A sample whose every field holds a distinct value, so a swapped field in
/// either direction of the mapping shows.
fn distinct_sample() -> crate::sidecar::Sample {
    crate::sidecar::Sample {
        sample_idx: 0,
        timestamp_us: 100,
        rss_kb: 1,
        anon_kb: 2,
        file_kb: 3,
        shmem_kb: 4,
        swap_kb: 5,
        vsize_kb: 6,
        vm_hwm_kb: 7,
        utime: 8,
        stime: 9,
        num_threads: 10,
        minflt: 11,
        majflt: 12,
        rchar: 13,
        wchar: 14,
        read_bytes: 15,
        write_bytes: 16,
        cancelled_write_bytes: 17,
        syscr: 18,
        syscw: 19,
        vol_cs: 20,
        nonvol_cs: 21,
    }
}

#[test]
fn a_capture_converts_without_loss() {
    use crate::sidecar::{Counter, Marker, Terminal};

    let mut data = crate::sidecar::SidecarData::for_test(vec![
        crate::sidecar::Record::Marker(Marker {
            marker_idx: 0,
            timestamp_us: 5,
            name: "m".into(),
            run_idx: 0,
            call: None,
        }),
        crate::sidecar::Record::Counter(Counter {
            timestamp_us: 6,
            name: "c".into(),
            value: 7,
            run_idx: 0,
            call: Some("k".into()),
        }),
        crate::sidecar::Record::Terminal(Terminal {
            timestamp_us: 8,
            call: "k".into(),
            end: brokkr_marker_fifo::SinkEnd::Sealed,
            drops: 3,
        }),
    ]);
    data.calls_seen.ids.insert("k".into());
    data.cpu_tick_hz = std::num::NonZeroU32::new(250);
    data.summary.loss.rejected_lines = 4;
    let converted = evidence::evidence(&data);
    assert_eq!(converted.cpu_tick_hz, data.cpu_tick_hz);
    assert_eq!(
        converted.records,
        vec![
            Record::Marker {
                timestamp_us: 5,
                call: None,
                name: "m".into()
            },
            Record::Counter {
                timestamp_us: 6,
                call: Some("k".into()),
                name: "c".into(),
                value: 7
            },
            Record::Terminal {
                timestamp_us: 8,
                call: "k".into(),
                end: SinkEnd::Sealed,
                drops: 3
            },
        ]
    );
    assert_eq!(converted.loss.rejected_lines, 4);
    assert_eq!(converted.delivery, Some(data.summary.delivery.clone()));
    assert_eq!(
        brokkr_marker_report::CLOCKS_MAX,
        brokkr_bench_store::PRODUCER_CLOCKS_MAX,
        "a full report is one the store takes"
    );
    assert_eq!(converted.calls_seen, BTreeSet::from(["k".to_owned()]));

    let deadline = std::time::Duration::from_nanos(1_500_000_001);
    assert_eq!(
        evidence::child_ending(&crate::output::Ending::Deadline(deadline), None),
        ChildEnding::Deadline {
            secs: 1,
            nanos: 500_000_001
        }
    );
    assert_eq!(
        evidence::child_ending(
            &crate::output::Ending::Deadline(std::time::Duration::MAX),
            None
        ),
        ChildEnding::Deadline {
            secs: u64::MAX,
            nanos: 999_999_999
        }
    );
    assert_eq!(
        evidence::child_ending(
            &crate::output::Ending::StopMarker("M".into()),
            Some(crate::sidecar::StopSpan {
                elapsed: std::time::Duration::from_nanos(1_234_567),
                boot: None,
            }),
        ),
        ChildEnding::StopMarker {
            marker: "M".into(),
            stop: Some(brokkr_bench_store::StopWall {
                procedure: brokkr_bench_store::STOP_MARKER_V1.into(),
                wall_us: 1_234,
                boot_us: None,
            }),
        }
    );
    let env = evidence::redacted_env(&BTreeMap::from([
        ("API_TOKEN".into(), "hunter2".into()),
        ("PLAIN".into(), "kept".into()),
    ]));
    assert_eq!(env["API_TOKEN"], "<redacted>");
    assert_eq!(env["PLAIN"], "kept");
}

/// Every sample field lands in its own store field and comes back to its
/// own sidecar field.
#[test]
fn a_sample_converts_field_for_field_both_ways() {
    let mut data = crate::sidecar::SidecarData::for_test(Vec::new());
    data.samples = vec![distinct_sample()];
    let converted = evidence::evidence(&data);
    assert_eq!(
        converted.samples,
        vec![Sample {
            timestamp_us: 100,
            rss_kb: 1,
            anon_kb: 2,
            file_kb: 3,
            shmem_kb: 4,
            swap_kb: 5,
            vsize_kb: 6,
            vm_hwm_kb: 7,
            utime: 8,
            stime: 9,
            num_threads: 10,
            minflt: 11,
            majflt: 12,
            rchar: 13,
            wchar: 14,
            read_bytes: 15,
            write_bytes: 16,
            cancelled_write_bytes: 17,
            syscr: 18,
            syscw: 19,
            vol_cs: 20,
            nonvol_cs: 21,
        }]
    );
    let back = evidence::child_evidence(&converted, 0).samples;
    let original = distinct_sample();
    assert_eq!(back.len(), 1);
    for field in crate::sidecar::SAMPLE_FIELDS {
        assert_eq!(
            back[0].field_value(field.name),
            original.field_value(field.name),
            "sample field {} changed on the way back",
            field.name
        );
    }
}
