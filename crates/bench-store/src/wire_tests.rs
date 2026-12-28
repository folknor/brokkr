//! The store's wire contract (`wire`) without HTTP: the frozen encoding of
//! the current protocol, the strictness of what it decodes, `serve`'s
//! mapping of the store's answers, and the failure envelope a client reads.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};

use crate::wire::{self, Answer, Failure, Kind, PROTOCOL_VERSION, Request, SHIPPED_PROTOCOLS};
use crate::{
    BoundParam, Build, CacheFile, CacheMode, CachePreparation, CaptureOutcome, Child, ChildEnding,
    Clock, Conditions, DOCUMENT_FORMAT, Evidence, Executable, ExecutableIdentity, HotpathCapture,
    Iteration, IterationOutcome, Loss, Mark, MarkOrigin, MarkRequest, MarkView, Marked,
    Measurement, ParamValue, Published, Record, ResolvedBuild, Revision, RunDocument, RunFilter,
    RunOutcome, STOP_MARKER_V1, Sample, Selection, SinkEnd, StderrCapture, StderrTail, StopWall,
    Store, StoreError, StoredRun,
};

/// The fixture child's one sample, every field distinct.
fn frozen_sample() -> Sample {
    Sample {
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
        nonvol_cs: i64::MAX,
    }
}

/// The fixture's one child: every record kind and a deadline ending.
fn frozen_child() -> Child {
    let sample = frozen_sample();
    Child {
        program: "pbfhogg".into(),
        argv: vec!["cat".into(), "--jobs".into(), "4".into()],
        env: BTreeMap::from([("RUST_LOG".into(), "info".into())]),
        pid: Some(4242),
        origin_offset_us: 10,
        wall_us: 1_500,
        ending: ChildEnding::Deadline {
            secs: u64::MAX,
            nanos: 999_999_999,
        },
        evidence: Evidence {
            cpu_tick_hz: std::num::NonZeroU32::new(250),
            samples: vec![sample],
            records: vec![
                Record::Marker {
                    timestamp_us: -5,
                    call: None,
                    name: "start".into(),
                },
                Record::Counter {
                    timestamp_us: 120,
                    call: Some("c1".into()),
                    name: "nodes".into(),
                    value: -3,
                },
                Record::Sealing {
                    timestamp_us: 130,
                    call: "c1".into(),
                    name: "blobs".into(),
                    value: 9,
                },
                Record::Terminal {
                    timestamp_us: 140,
                    call: "c1".into(),
                    end: SinkEnd::Sealed,
                    drops: u64::MAX,
                },
            ],
            loss: Loss {
                rejected_lines: 2,
                fifo_unread: true,
                records_capped: false,
                samples_capped: true,
                output_truncated: false,
            },
            clock: Clock {
                outliers: 1,
                min_us: Some(-5),
            },
            calls_seen: BTreeSet::from(["c1".to_owned()]),
            calls_overflowed: false,
            delivery: Some(frozen_deliveries().remove(0)),
        },
        hotpath: Some(HotpathCapture {
            stage: "decode".into(),
            occurrence: 1,
            outcome: CaptureOutcome::Captured {
                report: serde_json::json!({"functions_timing": {"data": []}}),
            },
        }),
        executable: Some(Executable {
            path: "/usr/bin/lua5.4".into(),
            identity: ExecutableIdentity::Digest {
                digest: "00112233445566778899aabbccddeeff".into(),
            },
        }),
        stderr: Some(StderrCapture {
            released: true,
            bytes: Some(u64::MAX >> 1),
            tail: StderrTail::Kept {
                text: "line\nerror: \u{fffd}\n".into(),
                raw: 14,
                cut: true,
            },
        }),
        measured: true,
        cache: Some(frozen_cache()),
        boot: Some(crate::ChildBootInterval {
            launch_us: i64::MAX,
            interval_us: Some(1_700),
        }),
    }
}

/// The fixture child's page-cache preparation: both modes, an alias.
fn frozen_cache() -> CachePreparation {
    CachePreparation {
        procedure: "page-cache-v1".into(),
        scan_from_us: 2,
        scan_to_us: 9,
        files: vec![
            CacheFile {
                paths: vec!["/data/a.osm.pbf".into(), "/data/same.osm.pbf".into()],
                mode: CacheMode::Cold,
                bytes: u64::MAX >> 1,
                resident: 0,
            },
            CacheFile {
                paths: vec!["/data/b.osm.pbf".into()],
                mode: CacheMode::Warm,
                bytes: 4097,
                resident: 4097,
            },
        ],
    }
}

/// Every stderr capture but the fixture child's, frozen with the protocol.
fn frozen_stderr_captures() -> Vec<StderrCapture> {
    vec![
        StderrCapture {
            released: false,
            bytes: None,
            tail: StderrTail::Unreadable {
                reason: "gone".into(),
            },
        },
        StderrCapture {
            released: true,
            bytes: Some(0),
            tail: StderrTail::OverBudget,
        },
    ]
}

/// Every shape of a stop marker ending, frozen with the protocol: as stored
/// before the stop's own wall was kept, and with it, without and with its
/// boot span.
fn frozen_stops() -> Vec<ChildEnding> {
    let wall = |boot_us| StopWall {
        procedure: STOP_MARKER_V1.to_owned(),
        wall_us: 1_200,
        boot_us,
    };
    [None, Some(wall(None)), Some(wall(Some(1_300)))]
        .into_iter()
        .map(|stop| ChildEnding::StopMarker {
            marker: "DONE".into(),
            stop,
        })
        .collect()
}

/// Every shape of a delivery, frozen with the protocol; the fixture child has
/// the first.
fn frozen_deliveries() -> Vec<crate::Delivery> {
    use crate::{ClockKind, ProducerReport, ReportUnknown};
    let unknown = |reason| ProducerReport::Unknown { reason };
    [
        ProducerReport::Counted {
            declarations: 3,
            attempted: u64::MAX,
            whole: 7,
            failed: 2,
            clocks: vec![
                crate::ProducerClock {
                    advances: ClockKind::Boot,
                    calibration: Some(crate::ClockCalibration {
                        stamp_us: -4,
                        boot_from_us: 5,
                        boot_to_us: i64::MAX,
                    }),
                },
                crate::ProducerClock {
                    advances: ClockKind::Monotonic,
                    calibration: None,
                },
            ],
        },
        ProducerReport::Unattached,
        unknown(ReportUnknown::NotOffered),
        unknown(ReportUnknown::ReleaseFailed),
        unknown(ReportUnknown::Contradictory),
    ]
    .into_iter()
    .map(|report| crate::Delivery { framed: 8, report })
    .collect()
}

/// Every executable identity but the fixture child's, frozen with the
/// protocol.
fn frozen_executable_identities() -> Vec<ExecutableIdentity> {
    vec![ExecutableIdentity::Unread {
        reason: "permission denied".into(),
    }]
}

/// Every capture outcome but the fixture child's, frozen with the protocol.
fn frozen_capture_outcomes() -> Vec<CaptureOutcome> {
    vec![
        CaptureOutcome::Missing,
        CaptureOutcome::Invalid {
            reason: "not JSON".into(),
        },
        CaptureOutcome::Unreadable {
            reason: "gone".into(),
        },
        CaptureOutcome::OverBudget,
    ]
}

/// The protocol's fixture document. Frozen with the protocol: changing it
/// (or its child) changes the fingerprint, and so needs a new protocol
/// version.
fn frozen_document() -> RunDocument {
    let child = frozen_child();
    let mut record = serde_json::Map::new();
    record.insert("rate".into(), serde_json::json!(0.1));
    record.insert("nested".into(), serde_json::json!({"a": [1, "x", null]}));
    RunDocument {
        format: DOCUMENT_FORMAT,
        uuid: "0123456789abcdef0123456789abcdef".into(),
        project: "pbfhogg".into(),
        bench: "cat".into(),
        checkout: "/src/pbfhogg".into(),
        hostname: "bygg".into(),
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        dirty: false,
        subject: Some("feat: something".into()),
        started_unix_ms: 1_762_000_000_000,
        brokkr_version: "0.1.0".into(),
        argv: vec!["brokkr".into(), "bench".into(), "cat".into()],
        conditions: Conditions {
            kernel: Some("7.3.0".into()),
            cpu_governor: None,
            avail_memory_mb: Some(64_000),
            captured_env: BTreeMap::from([("MALLOC_ARENA_MAX".into(), "2".into())]),
            previous_command: Some(crate::PreviousCommand {
                command: "[\"brokkr\",\"check\"]".into(),
                ended_unix_s: 1_761_999_990,
                elapsed_ms: None,
            }),
            fstrim_timer_unix_ms: Some(1_761_000_000_000),
        },
        build: Build {
            target: None,
            profile: "release".into(),
            features: vec!["hotpath".into()],
            default_features: true,
            resolved: Some(ResolvedBuild {
                bin: "pbfhogg".into(),
                features: vec!["default".into(), "hotpath".into()],
            }),
            artifact: Some("00112233445566778899aabbccddeeff".into()),
            lfs_pointers: Some(vec![crate::LfsPointer {
                path: "data/feed.csv".into(),
                oid: format!("sha256:{}", "ab".repeat(32)),
            }]),
            lockfile: Some(crate::Lockfile {
                source: crate::LockSource::Seeded,
                digest: Some("ffeeddccbbaa99887766554433221100".into()),
            }),
            rustflags: Some(frozen_rustflags()),
        },
        measurement: Measurement::Hotpath,
        params: BTreeMap::from([(
            "osc".into(),
            BoundParam {
                many: true,
                from: Some("datasets.denmark.osc".into()),
                values: vec![
                    ParamValue {
                        key: "12".into(),
                        digest: Some("aa".into()),
                    },
                    ParamValue {
                        key: "10".into(),
                        digest: None,
                    },
                ],
            },
        )]),
        config: "project = \"pbfhogg\"\n".into(),
        iterations_requested: 1,
        outcome: RunOutcome::Completed,
        iterations: vec![Iteration {
            outcome: IterationOutcome::Completed { verdict: None },
            wall_us: Some(2_000),
            record: Some(record),
            children: vec![child],
            host: Some(frozen_host()),
            reset: Some(frozen_reset()),
        }],
        schedule: Some(crate::Schedule {
            invocation: "fe".repeat(16),
            plan: crate::Plan {
                axis: crate::Axis::Param {
                    name: "tool".into(),
                },
                competitors: vec!["pbfhogg".into(), "osmium".into()],
                workloads: vec!["row=cat".into(), "row=sort".into()],
                rounds: 4,
                builds: vec![vec![0, 0], vec![1, 1]],
            },
            slot: crate::Slot {
                workload: 1,
                competitor: 0,
                round: 3,
                position: 1,
            },
            phase: crate::Phase::Measure,
        }),
    }
}

/// The protocol's `rustflags` fixture, frozen with it.
fn frozen_rustflags() -> crate::Rustflags {
    crate::Rustflags {
        additions: vec!["-Cllvm-args=-align-loops=64".into()],
        placement: Some(crate::Placement::Config {
            args: vec![
                "--config".into(),
                "build.rustflags=[\"-Cllvm-args=-align-loops=64\"]".into(),
            ],
        }),
    }
}

/// A completed `trim-v1` reset, every stage shape but `failed` (which the
/// stage enum's encoding covers the same way).
fn frozen_reset() -> crate::Reset {
    crate::Reset {
        procedure: crate::RESET_TRIM_V1.to_owned(),
        path: "/scratch/bench-iterations/.brokkr-iteration-x".to_owned(),
        target: Some("259:2".to_owned()),
        fsid: Some("0123456789abcdef".to_owned()),
        lock_seen: true,
        sync: crate::ResetStage::Ok { ns: 1_500 },
        trim: crate::ResetStage::Ok { ns: 90_000 },
        reported_bytes: Some(4096),
        refused: None,
        malformed: None,
        output_cut: false,
        reap_unconfirmed: false,
        ending: "exit 0".to_owned(),
        completed: true,
        started_us: Some(1_000),
        ended_us: Some(2_000),
    }
}

/// The protocol's host trace fixture: an ended predecessor, and each
/// reading part present and absent. Frozen with the protocol.
fn frozen_host() -> crate::HostTrace {
    use crate::{Cell, Cursor, Device, DeviceCounters, DeviceLayer, Reading};
    let counters = DeviceCounters {
        sectors_written: 4_096,
        writes_completed: 10,
        write_ticks_ms: 80,
        in_flight: 1,
        sectors_discarded: Some(2_048),
    };
    let reading = |at_us: i64| Reading {
        at_us,
        dirty_kb: Some(12_288),
        writeback_kb: None,
        device: Some(counters),
    };
    let device = Device {
        name: "nvme0n1".into(),
        major: 259,
        minor: 0,
        layer: DeviceLayer::Mapped,
        diskseq: Some(9),
    };
    crate::HostTrace {
        boot_id: Some("5e1f".into()),
        device: Some(device.clone()),
        previous: Some(Cursor::Ended {
            cell: Cell {
                run: "f".repeat(32),
                project: "pbfhogg".into(),
                bench: "altw".into(),
                iteration: 2,
                boot_id: None,
            },
            device: Some(device),
            reading: reading(1_000),
            release_completed: false,
        }),
        cursor_written: false,
        block_start_us: Some(2_100),
        start: Some(reading(2_000)),
        end: Some(reading(9_000)),
        released: None,
        release_completed: true,
        readings: vec![Reading {
            at_us: 3_000,
            dirty_kb: None,
            writeback_kb: Some(64),
            device: None,
        }],
        capped: true,
    }
}

/// The protocol's mark fixtures: a view holding every map, and one request
/// of every mark kind. Frozen with the protocol.
fn frozen_marks() -> (MarkView, Vec<MarkRequest>) {
    let origin = MarkOrigin {
        uuid: "cd".repeat(16),
        at_unix_ms: 1_762_000_000_001,
        hostname: "bygg".into(),
        reason: "superseded".into(),
    };
    let view = MarkView {
        renames: BTreeMap::from([("cat-old".into(), "cat".into())]),
        retired: BTreeMap::from([("inspect".into(), origin.clone())]),
        invalidated: BTreeMap::from([("01".repeat(16), origin)]),
    };
    let mark = |mark: Mark| MarkRequest {
        uuid: "cd".repeat(16),
        project: "pbfhogg".into(),
        at_unix_ms: 1_762_000_000_001,
        hostname: "bygg".into(),
        mark,
    };
    let marks = vec![
        mark(Mark::Retire {
            name: "inspect".into(),
            reason: "superseded".into(),
        }),
        mark(Mark::Unretire {
            name: "inspect".into(),
        }),
        mark(Mark::Invalidate {
            run: "01".repeat(16),
            reason: "noisy host".into(),
        }),
        mark(Mark::Revalidate {
            run: "01".repeat(16),
        }),
        mark(Mark::Rename {
            from: "cat-old".into(),
            to: "cat".into(),
        }),
    ];
    (view, marks)
}

/// The protocol's filter fixture, every condition set. Frozen with it.
fn frozen_filter() -> RunFilter {
    RunFilter {
        project: "pbfhogg".into(),
        uuid_prefix: Some("01".into()),
        commit_prefix: None,
        bench: Some("cat".into()),
        env: vec![("A".into(), "1".into())],
        params: vec![
            (
                "osc".into(),
                crate::ParamMatch::Collection(vec!["12".into(), "10".into()]),
            ),
            (
                "dataset".into(),
                crate::ParamMatch::Scalar("denmark".into()),
            ),
        ],
        grep: vec!["--jobs".into()],
        grep_v: Vec::new(),
        with_result: true,
        clean: false,
        hidden: true,
        invocation_prefix: Some("fe".into()),
    }
}

fn ack<T>(uuid: &str, outcome: T) -> wire::Acknowledgement<T> {
    wire::Acknowledgement {
        uuid: uuid.to_owned(),
        outcome,
    }
}

/// The protocol's summaries: a failed run that says nothing optional, and a
/// scheduled result with each metric answer. Frozen with the protocol.
fn frozen_summaries(document: &RunDocument) -> Vec<crate::RunSummary> {
    let schedule = document.schedule.as_ref().unwrap();
    let bare = crate::RunSummary {
        uuid: "02".repeat(16),
        project: document.project.clone(),
        bench: document.bench.clone(),
        checkout: document.checkout.clone(),
        hostname: document.hostname.clone(),
        commit: document.commit.clone(),
        dirty: true,
        commit_resolved: None,
        started_unix_ms: document.started_unix_ms,
        brokkr_version: document.brokkr_version.clone(),
        captured_env: BTreeMap::new(),
        build: document.build.clone(),
        params: BTreeMap::new(),
        outcome: RunOutcome::Failed {
            reason: "exit 2".into(),
        },
        pairing_key: "[\"bench-pair-v1\"]".into(),
        reset: None,
        result: None,
        scheduled: None,
    };
    let metrics = [
        None,
        Some(crate::Metric::Missing),
        Some(crate::Metric::NonNumeric),
        Some(crate::Metric::Number(u64::MAX.into())),
    ];
    let results = metrics.into_iter().map(|metric| crate::RunSummary {
        commit_resolved: Some(false),
        captured_env: BTreeMap::from([("A".into(), "1".into())]),
        params: document.params.clone(),
        outcome: RunOutcome::Completed,
        reset: Some(crate::RESET_TRIM_V1.into()),
        result: Some(crate::RunResult {
            wall_us: 2_000,
            verdict: Some(String::new()),
            metric,
        }),
        scheduled: Some(crate::Scheduled {
            invocation: schedule.invocation.clone(),
            plan: 5,
            slot: schedule.slot,
            phase: schedule.phase,
        }),
        ..bare.clone()
    });
    std::iter::once(bare.clone()).chain(results).collect()
}

/// Every request kind.
fn frozen_requests(document: RunDocument, revision: Revision, mark: &MarkRequest) -> Vec<Request> {
    let filter = frozen_filter();
    vec![
        Request::Publish {
            document: Box::new(document),
        },
        Request::Select {
            filter: filter.clone(),
            at: Some(revision),
        },
        Request::Select { filter, at: None },
        Request::Run {
            uuid: "01".repeat(16),
        },
        Request::Summaries {
            uuids: vec!["01".repeat(16), "02".repeat(16)],
            metric: None,
        },
        Request::Summaries {
            uuids: vec!["01".repeat(16)],
            metric: Some("bytes".into()),
        },
        Request::Plan { id: 5 },
        Request::HasRuns {
            project: "pbfhogg".into(),
        },
        Request::Elsewhere {
            project: "pbfhogg".into(),
            prefix: "ab".into(),
        },
        Request::Mark {
            request: mark.clone(),
        },
        Request::Marks {
            project: "pbfhogg".into(),
        },
    ]
}

/// Every request and answer kind, encoded canonically, one per line.
fn frozen_encoding() -> String {
    let document = frozen_document();
    let (view, marks) = frozen_marks();
    let revision = Revision { marks: 3, runs: 7 };
    let stored = StoredRun {
        doc: document.clone(),
        config_digest: "ffeeddccbbaa99887766554433221100".into(),
        pairing_key: "[\"bench-pair-v1\"]".into(),
        best_iteration: Some(0),
    };
    let summaries = frozen_summaries(&document);
    let plan = document.schedule.as_ref().unwrap().plan.clone();
    let borrowed = serde_json::to_string(&wire::publication(&document)).unwrap();
    let requests = frozen_requests(document, revision, &marks[0]);
    assert_eq!(serde_json::to_string(&requests[0]).unwrap(), borrowed);
    let published = |outcome| Answer::Published(ack(&stored.doc.uuid, outcome));
    let marked = |outcome| Answer::Marked(ack(&marks[0].uuid, outcome));
    let answers = [
        published(Published::Stored),
        published(Published::AlreadyStored),
        Answer::Selected(Selection {
            uuids: vec!["01".repeat(16)],
            revision,
            marks: view,
        }),
        Answer::Run(Some(Box::new(stored))),
        Answer::Run(None),
        Answer::Summaries(summaries),
        Answer::Plan(Some(plan)),
        Answer::Plan(None),
        Answer::HasRuns(true),
        Answer::Elsewhere(vec![("ab".repeat(16), "elivagar".into())]),
        marked(Marked::Applied),
        marked(Marked::AlreadyApplied),
        Answer::Marks(marks),
    ];
    let mut lines: Vec<String> = requests
        .iter()
        .map(|r| serde_json::to_string(r).unwrap())
        .collect();
    lines.extend(answers.iter().map(|a| serde_json::to_string(a).unwrap()));
    lines.push(serde_json::to_string(&frozen_capture_outcomes()).unwrap());
    lines.push(serde_json::to_string(&frozen_executable_identities()).unwrap());
    lines.push(serde_json::to_string(&frozen_stderr_captures()).unwrap());
    lines.push(serde_json::to_string(&frozen_stops()).unwrap());
    lines.push(serde_json::to_string(&frozen_deliveries()).unwrap());
    lines.push(
        serde_json::to_string(&[
            Measurement::Timing,
            Measurement::Hotpath,
            Measurement::Alloc,
        ])
        .unwrap(),
    );
    lines.extend(
        [
            Kind::Refused,
            Kind::Conflict,
            Kind::Failed,
            Kind::CommitUncertain,
            Kind::BadRequest,
            Kind::TooLarge,
            Kind::Busy,
            Kind::ReadTimeout,
            Kind::WaitExpired { withdrawn: true },
            Kind::WaitExpired { withdrawn: false },
            Kind::Internal,
        ]
        .into_iter()
        .map(|kind| String::from_utf8(Failure::new(kind, "why").encode()).unwrap()),
    );
    lines.join("\n")
}

/// The route and the header are the protocol's too, and outlive it: a
/// client of any version finds the server there.
#[test]
fn the_route_header_and_body_cap_are_fixed() {
    assert_eq!(wire::PATH, "/bench");
    assert_eq!(wire::PROTOCOL_HEADER, "brokkr-bench-protocol");
    assert_eq!(wire::MAX_REQUEST_BYTES, 256 << 20);
}

#[test]
fn the_shipped_protocol_encodes_as_it_was_frozen() {
    let encoding = frozen_encoding();
    let digest = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(encoding.as_bytes()));
    assert_eq!(
        SHIPPED_PROTOCOLS.len(),
        usize::try_from(PROTOCOL_VERSION).unwrap(),
        "every protocol version has exactly one shipped fingerprint"
    );
    assert_eq!(
        SHIPPED_PROTOCOLS.last().copied(),
        Some(digest.as_str()),
        "the wire encoding changed: append a fingerprint and bump PROTOCOL_VERSION; \
         a shipped fingerprint never changes. Encoding:\n{encoding}"
    );
    // Every frozen line decodes back to what made it.
    for line in encoding.lines().take(11) {
        let request: Request = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&request).unwrap(), line);
    }
    for line in encoding.lines().skip(11).take(13) {
        let answer: Answer = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&answer).unwrap(), line);
    }
}

fn refuses<T: serde::de::DeserializeOwned>(json: &str) {
    assert!(
        serde_json::from_str::<T>(json).is_err(),
        "decoded what the protocol refuses: {json}"
    );
}

/// Both shapes of a stop decode, and an extended or partial one does not.
#[test]
fn a_stop_decodes_strictly() {
    for (stop, reads) in [
        (r#"{"marker": "M"}"#, true),
        (
            r#"{"marker": "M", "stop": {"procedure": "p", "wall_us": 1}}"#,
            true,
        ),
        (r#"{"marker": "M", "novel": 1}"#, false),
        (
            r#"{"marker": "M", "stop": {"procedure": "p", "wall_us": 1, "novel": 1}}"#,
            false,
        ),
        (r#"{"marker": "M", "stop": {"procedure": "p"}}"#, false),
    ] {
        let ending = format!(r#"{{"stop_marker": {stop}}}"#);
        let decoded = serde_json::from_str::<ChildEnding>(&ending);
        assert_eq!(decoded.is_ok(), reads, "{stop}");
    }
}

/// A document without a delivery decodes, and one extended anywhere inside it
/// does not.
#[test]
fn a_delivery_decodes_strictly() {
    let document = serde_json::to_value(frozen_document()).unwrap();
    let request = |document: serde_json::Value| {
        serde_json::json!({"publish": {"document": document}}).to_string()
    };
    let evidence = "/iterations/0/children/0/evidence";
    let mut before_delivery = document.clone();
    before_delivery
        .pointer_mut(evidence)
        .and_then(serde_json::Value::as_object_mut)
        .unwrap()
        .remove("delivery");
    assert!(serde_json::from_str::<Request>(&request(before_delivery)).is_ok());
    for at in [
        "/delivery",
        "/delivery/report/counted",
        "/delivery/report/counted/clocks/0",
        "/delivery/report/counted/clocks/0/calibration",
    ] {
        let mut novel = document.clone();
        novel.pointer_mut(&format!("{evidence}{at}")).unwrap()["novel"] = serde_json::json!(1);
        refuses::<Request>(&request(novel));
    }
}

/// What strictness promises, which an encoding fingerprint cannot see.
#[test]
fn the_protocol_refuses_what_it_does_not_define() {
    let document = serde_json::to_value(frozen_document()).unwrap();
    let request = |document: serde_json::Value| {
        serde_json::json!({"publish": {"document": document}}).to_string()
    };
    assert!(serde_json::from_str::<Request>(&request(document.clone())).is_ok());

    let mut stored = StoredRun {
        doc: frozen_document(),
        config_digest: "ffeeddccbbaa99887766554433221100".into(),
        pairing_key: "[\"bench-pair-v1\"]".into(),
        best_iteration: Some(0),
    };
    stored.doc.schedule.as_mut().unwrap().phase = crate::Phase::Build { build: 0 };
    let mut run = serde_json::json!({"run": stored});
    let mut build = run["run"]["doc"].clone();
    assert!(serde_json::from_str::<Request>(&request(build.clone())).is_ok());
    assert!(serde_json::from_value::<Answer>(run.clone()).is_ok());
    build["schedule"]["phase"]["build"]["extra"] = serde_json::json!(1);
    run["run"]["doc"] = build.clone();
    refuses::<Request>(&request(build));
    refuses::<Answer>(&run.to_string());
    refuses::<Answer>(r#"{"published":["u","stored"]}"#);
    refuses::<Answer>(r#"{"marked":["u","applied"]}"#);

    let mut extra = document.clone();
    extra["novel"] = serde_json::json!(1);
    refuses::<Request>(&request(extra));
    let mut nested = document.clone();
    nested["iterations"][0]["children"][0]["evidence"]["loss"]["novel"] = serde_json::json!(true);
    refuses::<Request>(&request(nested));
    let mut zero_rate = document.clone();
    zero_rate["iterations"][0]["children"][0]["evidence"]["cpu_tick_hz"] = serde_json::json!(0);
    refuses::<Request>(&request(zero_rate));
    let mut older = document.clone();
    older["iterations"][0]["children"][0]["evidence"]
        .as_object_mut()
        .unwrap()
        .remove("cpu_tick_hz");
    assert!(serde_json::from_str::<Request>(&request(older)).is_ok());
    let mut executable = document.clone();
    executable["iterations"][0]["children"][0]["executable"]["novel"] = serde_json::json!(1);
    refuses::<Request>(&request(executable));
    let mut identity = document.clone();
    identity["iterations"][0]["children"][0]["executable"]["identity"]["digest"]["novel"] =
        serde_json::json!(1);
    refuses::<Request>(&request(identity));
    let mut stderr = document.clone();
    stderr["iterations"][0]["children"][0]["stderr"]["tail"]["kept"]["novel"] =
        serde_json::json!(1);
    refuses::<Request>(&request(stderr));
    let mut missing = document.clone();
    missing.as_object_mut().unwrap().remove("project");
    refuses::<Request>(&request(missing));
    let mut wide = document.clone();
    wide["iterations_requested"] = serde_json::json!(4_294_967_296_u64);
    refuses::<Request>(&request(wide));

    refuses::<Request>(r#"{"publish": {"document": null}, "select": {}}"#);
    refuses::<Request>(r#"{"invalidate": {"uuid": "ab"}}"#);
    refuses::<Request>(r#"{"run": {}}"#);
    refuses::<Request>(r#"{"run": {"uuid": "ab", "children": true}}"#);
    refuses::<Request>(r#"{"summaries": {"metric": null}}"#);
    refuses::<Request>(r#"{"plan": {"id": "5"}}"#);
    let mut summary = serde_json::to_value(&frozen_summaries(&frozen_document())[4]).unwrap();
    let answer = |summary: &serde_json::Value| serde_json::json!({"summaries": [summary]});
    assert!(serde_json::from_value::<Answer>(answer(&summary)).is_ok());
    for bad in [
        serde_json::json!({"number": "1"}),
        serde_json::json!("gone"),
    ] {
        summary["result"]["metric"] = bad;
        refuses::<Answer>(&answer(&summary).to_string());
    }
    refuses::<Request>(r#"{"select": {"filter": {"project": "p"}}}"#);
    let mark = |mark: &str| {
        format!(
            r#"{{"mark": {{"request": {{"uuid": "{}", "project": "p", "at_unix_ms": 1, "hostname": "h", "mark": {mark}}}}}}}"#,
            "a".repeat(32)
        )
    };
    assert!(serde_json::from_str::<Request>(&mark(r#"{"unretire": {"name": "x"}}"#)).is_ok());
    refuses::<Request>(&mark(r#"{"unretire": {"name": "x", "reason": "r"}}"#));
    refuses::<Request>(&mark(r#"{"retire": {"name": "x"}}"#));
    refuses::<Request>(&mark(r#"{"unrename": {"from": "x"}}"#));
    refuses::<Answer>(r#"{"marked": "maybe"}"#);
    refuses::<Answer>(r#"{"published": "maybe"}"#);
    refuses::<Answer>(r#"{"has_runs": true, "extra": 1}"#);
}

/// A fresh store in the shared test scratch.
fn store(name: &str) -> Store {
    let dir = crate::SCRATCH.dir("bench_wire", name);
    Store::open(&dir.join("bench.db")).unwrap()
}

fn serve(store: &mut Store, request: &Request) -> wire::Reply {
    wire::serve(store, &serde_json::to_vec(request).unwrap())
}

#[test]
fn serve_answers_every_store_outcome_with_its_kind() {
    let mut store = store("serve");
    let document = frozen_document();
    let publish = Request::Publish {
        document: Box::new(document.clone()),
    };
    let stored = serve(&mut store, &publish);
    assert_eq!(stored.failure, None);
    assert_eq!(
        serde_json::from_slice::<Answer>(&stored.body).unwrap(),
        Answer::Published(wire::Acknowledgement {
            uuid: document.uuid.clone(),
            outcome: Published::Stored
        })
    );
    let replay = serve(&mut store, &publish);
    assert_eq!(
        serde_json::from_slice::<Answer>(&replay.body).unwrap(),
        Answer::Published(wire::Acknowledgement {
            uuid: document.uuid.clone(),
            outcome: Published::AlreadyStored
        })
    );

    let mut changed = document.clone();
    changed.bench = "inspect".into();
    let conflict = serve(
        &mut store,
        &Request::Publish {
            document: Box::new(changed),
        },
    );
    assert_eq!(conflict.failure, Some(Kind::Conflict));

    let mut invalid = document.clone();
    invalid.uuid = "short".into();
    let refused = serve(
        &mut store,
        &Request::Publish {
            document: Box::new(invalid),
        },
    );
    assert_eq!(refused.failure, Some(Kind::Refused));

    let garbage = wire::serve(&mut store, b"not json");
    assert_eq!(garbage.failure, Some(Kind::BadRequest));

    let run = serve(
        &mut store,
        &Request::Run {
            uuid: document.uuid.clone(),
        },
    );
    let Answer::Run(Some(run)) = serde_json::from_slice::<Answer>(&run.body).unwrap() else {
        panic!("no run");
    };
    assert_eq!(
        run.doc, document,
        "the document survives the wire both ways"
    );
    assert_eq!(run.best_iteration, Some(0));

    let asked = [document.uuid.clone(), "f".repeat(32), document.uuid.clone()];
    let ask = |store: &mut Store, uuids: &[String]| {
        let reply = serve(
            store,
            &Request::Summaries {
                uuids: uuids.to_vec(),
                metric: None,
            },
        );
        match serde_json::from_slice::<Answer>(&reply.body).unwrap() {
            Answer::Summaries(runs) => runs,
            other => panic!("not summaries: {other:?}"),
        }
    };
    let read = ask(&mut store, &asked);
    assert_eq!(read.len(), 1, "the answer ends at a run not held");
    assert!(ask(&mut store, &asked[1..]).is_empty());
    let id = read[0].scheduled.as_ref().unwrap().plan;
    let plan = serve(&mut store, &Request::Plan { id });
    assert_eq!(
        serde_json::from_slice::<Answer>(&plan.body).unwrap(),
        Answer::Plan(document.schedule.map(|s| s.plan))
    );
    assert!(!store.in_transaction());
}

fn envelope(json: &str) -> Option<Failure> {
    Failure::decode(json.as_bytes())
}

/// A client trusts the supplied status of an attempt only when the
/// envelope establishes it.
#[test]
fn the_failure_envelope_is_tolerant_but_never_claims_more_than_it_proves() {
    for malformed in [
        r#"[["refused","reason",false,false]]"#,
        r#"{"error":["refused","reason",false,false]}"#,
        r#"{"error":{"kind":"refused","message":"m","applied":false,"retry":false,"x":1,"x":2}}"#,
        r#"{"error":{"kind":"refused","message":"m","applied":false,"retry":false},"x":1,"x":2}"#,
    ] {
        assert!(envelope(malformed).is_none(), "{malformed}");
    }
    let exact = envelope(
        r#"{"error": {"kind": "failed", "message": "disk", "applied": false, "retry": true}}"#,
    )
    .unwrap()
    .classify_attempt();
    assert!(exact.unapplied && exact.retry);

    // Without `applied`, a failed kind leaves the outcome uncertain.
    let unproved = envelope(r#"{"error": {"kind": "failed", "message": "disk", "retry": true}}"#)
        .unwrap()
        .classify_attempt();
    assert!(!unproved.unapplied && unproved.retry);

    let uncertain = envelope(
        r#"{"error": {"kind": "commit_uncertain", "message": "io", "retry": true, "later": 1}}"#,
    )
    .unwrap()
    .classify_attempt();
    assert!(!uncertain.unapplied && uncertain.retry);

    // A known kind contradicting its own envelope proves nothing either:
    // commit_uncertain never carries applied false.
    let contradicted = envelope(
        r#"{"error": {"kind": "commit_uncertain", "message": "io", "applied": false, "retry": true}}"#,
    )
    .unwrap()
    .classify_attempt();
    assert!(!contradicted.unapplied && contradicted.retry);
    let final_busy = envelope(
        r#"{"error": {"kind": "busy", "message": "x", "applied": false, "retry": false}}"#,
    )
    .unwrap()
    .classify_attempt();
    assert!(!final_busy.unapplied && !final_busy.retry);
    for withdrawn in [r#""applied": false, "#, ""] {
        let expired = envelope(&format!(
            r#"{{"error": {{"kind": "wait_expired", "message": "x", {withdrawn}"retry": true}}}}"#
        ))
        .unwrap()
        .classify_attempt();
        assert_eq!(expired.unapplied, !withdrawn.is_empty());
    }

    let applied_true = envelope(
        r#"{"error": {"kind": "refused", "message": "x", "applied": true, "retry": false}}"#,
    )
    .unwrap()
    .classify_attempt();
    assert!(!applied_true.unapplied);

    let future = envelope(
        r#"{"error": {"kind": "quota", "message": "x", "applied": false, "retry": false}}"#,
    )
    .unwrap()
    .classify_attempt();
    assert!(future.unapplied && !future.retry);

    let conflict = envelope(
        r#"{"error": {"kind": "conflict", "message": "x", "applied": false, "retry": false}}"#,
    )
    .unwrap()
    .classify_attempt();
    assert!(conflict.unapplied && !conflict.retry);

    assert_eq!(
        envelope(r#"{"error": {"kind": "busy", "message": "x"}}"#),
        None
    );
    assert_eq!(
        envelope(r#"{"error": {"kind": "busy", "kind": "x", "message": "x", "retry": true}}"#),
        None
    );
    assert_eq!(envelope("<html>Bad Gateway</html>"), None);

    // Each store error's kind, and whether a client reading it may conclude
    // the write did not apply: only a commit that errored is uncertain.
    for (error, kind, unapplied) in [
        (StoreError::Refused("m".into()), Kind::Refused, true),
        (
            StoreError::Conflict { uuid: "ab".into() },
            Kind::Conflict,
            true,
        ),
        (StoreError::Failed("m".into()), Kind::Failed, true),
        (
            StoreError::CommitUncertain("m".into()),
            Kind::CommitUncertain,
            false,
        ),
    ] {
        assert_eq!(Kind::of(&error), kind, "{error}");
        let read = Failure::new(kind, "m").classify_attempt();
        assert_eq!(read.unapplied, unapplied, "{kind:?}");
    }
}
