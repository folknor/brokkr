//! The bench store against its contract: a document reads back as published,
//! a replay is answered and a conflicting one refused, every refusal the
//! evidence model owes, and the schema's own guards. How brokkr maps its
//! own types into the store is tested beside that adapter, in
//! `src/bench/evidence_tests.rs`.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::{
    BoundParam, Build, CacheFile, CacheMode, CachePreparation, CaptureOutcome, Child, ChildEnding,
    Clock, Conditions, DOCUMENT_FORMAT, Evidence, Executable, ExecutableIdentity, HotpathCapture,
    Iteration, IterationOutcome, Loss, Measurement, ParamValue, Published, Record, ResolvedBuild,
    RunDocument, RunOutcome, STDERR_RUN_BYTES, STDERR_TAIL_BYTES, STOP_MARKER_V1, Sample, SinkEnd,
    StderrCapture, StderrTail, StopWall, Store, StoreError,
};

/// The whole stored document under `uuid`, as published.
trait LoadDocument {
    fn load(&self, uuid: &str) -> Result<Option<RunDocument>, StoreError>;
}

impl LoadDocument for Store {
    fn load(&self, uuid: &str) -> Result<Option<RunDocument>, StoreError> {
        Ok(self.run(uuid)?.map(|run| run.doc))
    }
}

/// A second read-write connection to the store file at `path`, for a test
/// that inspects or edits the schema itself, opened with the store's own
/// connection policy. Drop it before the next store call.
fn sql(path: &Path) -> rusqlite::Connection {
    brokkr_sqlite::Writable::existing(path)
        .unwrap()
        .unwrap()
        .into_connection()
}

/// A scratch store with the path of its file.
struct Scratch {
    store: Store,
    path: PathBuf,
}

impl Scratch {
    fn conn(&self) -> rusqlite::Connection {
        sql(&self.path)
    }
}

impl std::ops::Deref for Scratch {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.store
    }
}

impl std::ops::DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut Store {
        &mut self.store
    }
}

fn store(name: &str) -> Scratch {
    let dir = crate::SCRATCH.dir("bench_store", name);
    let path = dir.join("bench.db");
    Scratch {
        store: Store::open(&path).unwrap(),
        path,
    }
}

fn sample(timestamp_us: i64) -> Sample {
    Sample {
        timestamp_us,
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

/// A child with every record kind, an off-contract stamp and a census.
fn child(offset: i64, ending: ChildEnding) -> Child {
    Child {
        program: "pbfhogg".into(),
        argv: vec!["cat".into(), "--jobs".into(), "4".into()],
        env: BTreeMap::from([("RUST_LOG".into(), "info".into())]),
        pid: Some(4242),
        origin_offset_us: offset,
        wall_us: 1_500,
        ending,
        evidence: Evidence {
            cpu_tick_hz: std::num::NonZeroU32::new(250),
            samples: vec![sample(100), sample(200)],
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
                    end: SinkEnd::Failed,
                    drops: u64::MAX,
                },
                Record::Marker {
                    timestamp_us: 150,
                    call: Some("c1".into()),
                    name: "end".into(),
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
            calls_seen: BTreeSet::from(["c1".to_owned(), "c2".to_owned()]),
            calls_overflowed: true,
            delivery: None,
        },
        hotpath: None,
        executable: None,
        stderr: Some(StderrCapture {
            released: true,
            bytes: Some(70_000),
            tail: StderrTail::Kept {
                text: "partial\nerror: out of space\n".into(),
                raw: 28,
                cut: true,
            },
        }),
        measured: false,
        cache: None,
        boot: Some(crate::ChildBootInterval {
            launch_us: 9_000_000,
            interval_us: Some(1_200),
        }),
    }
}

/// `child` marked with stage `decode`, its `occurrence`, and `outcome`.
fn marked(offset: i64, occurrence: u32, outcome: CaptureOutcome) -> Child {
    let mut child = child(offset, ChildEnding::Exited { code: 0 });
    child.hotpath = Some(HotpathCapture {
        stage: "decode".into(),
        occurrence,
        outcome,
    });
    child
}

fn captured() -> CaptureOutcome {
    CaptureOutcome::Captured {
        report: serde_json::json!({"functions_timing": {"data": [{"name": "f", "calls": 2}]}}),
    }
}

fn completed(wall_us: i64, verdict: Option<&str>) -> Iteration {
    let mut record = serde_json::Map::new();
    record.insert("rate".into(), serde_json::json!(0.1));
    record.insert("nested".into(), serde_json::json!({"a": [1, "x", null]}));
    Iteration {
        outcome: IterationOutcome::Completed {
            verdict: verdict.map(str::to_owned),
        },
        wall_us: Some(wall_us),
        record: Some(record),
        children: vec![
            child(10, ChildEnding::Exited { code: 1 }),
            child(
                900,
                ChildEnding::Deadline {
                    secs: u64::MAX,
                    nanos: 999_999_999,
                },
            ),
        ],
        host: Some(host_trace()),
        reset: None,
    }
}

/// A host trace with every shape: a device, an ended predecessor, readings
/// with and without each part.
fn host_trace() -> crate::HostTrace {
    use crate::{Cell, Cursor, Device, DeviceCounters, DeviceLayer, Reading};
    let counters = |written: i64| DeviceCounters {
        sectors_written: written,
        writes_completed: written / 8,
        write_ticks_ms: written / 4,
        in_flight: 3,
        sectors_discarded: Some(written / 2),
    };
    let reading = |at_us: i64, device: Option<DeviceCounters>| Reading {
        at_us,
        dirty_kb: Some(12_288),
        writeback_kb: (at_us % 2 == 0).then_some(64),
        device,
    };
    let device = Device {
        name: "nvme0n1".into(),
        major: 259,
        minor: 0,
        layer: DeviceLayer::Disk,
        diskseq: Some(1),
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
                boot_id: Some("5e1f".into()),
            },
            device: Some(device),
            reading: reading(1_000, Some(counters(800))),
            release_completed: false,
        }),
        cursor_written: true,
        block_start_us: Some(2_100),
        start: Some(reading(2_000, Some(counters(1_600)))),
        end: Some(reading(9_000, Some(counters(8_000)))),
        released: Some(reading(9_500, Some(counters(8_000)))),
        release_completed: true,
        readings: vec![
            reading(3_000, Some(counters(2_400))),
            reading(4_001, None),
            Reading {
                at_us: 5_000,
                dirty_kb: None,
                writeback_kb: None,
                device: Some(DeviceCounters {
                    sectors_discarded: None,
                    ..counters(4_000)
                }),
            },
        ],
        capped: true,
    }
}

fn param(many: bool, from: Option<&str>, values: &[(&str, Option<&str>)]) -> BoundParam {
    BoundParam {
        many,
        from: from.map(str::to_owned),
        values: values
            .iter()
            .map(|(key, digest)| ParamValue {
                key: (*key).to_owned(),
                digest: digest.map(str::to_owned),
            })
            .collect(),
    }
}

/// A completed run of three iterations, every shape the model holds.
pub(super) fn document(uuid: &str) -> RunDocument {
    RunDocument {
        format: DOCUMENT_FORMAT,
        uuid: uuid.into(),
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
                command: "[\"brokkr\",\"bench\",\"altw\"]".into(),
                ended_unix_s: 1_761_999_990,
                elapsed_ms: Some(51_000),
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
            rustflags: Some(crate::Rustflags {
                additions: vec!["-Cllvm-args=-align-all-functions=6".into()],
                placement: Some(crate::Placement::Env {
                    key: "RUSTFLAGS".into(),
                    value: "-Ctarget-cpu=native -Cllvm-args=-align-all-functions=6".into(),
                }),
            }),
        },
        measurement: Measurement::Timing,
        params: BTreeMap::from([
            (
                "dataset".into(),
                param(false, Some("datasets"), &[("denmark", None)]),
            ),
            (
                "osc".into(),
                param(
                    true,
                    Some("datasets.denmark.osc"),
                    &[("12", Some("aa")), ("10", Some("bb"))],
                ),
            ),
            ("none".into(), param(true, Some("data.empty"), &[])),
            ("label".into(), param(false, None, &[("", None)])),
        ]),
        config: "[datasets.denmark]\npbf = \"x\"\n".into(),
        iterations_requested: 3,
        outcome: RunOutcome::Completed,
        iterations: vec![
            completed(300, Some("")),
            completed(200, Some("")),
            completed(200, Some("")),
        ],
        schedule: None,
    }
}

/// A `--rounds` cell's schedule: slot `competitor` of two in round `round`.
fn schedule(invocation: &str, competitor: u32, round: u32) -> crate::Schedule {
    crate::Schedule {
        invocation: invocation.to_owned(),
        plan: crate::Plan {
            axis: crate::Axis::Param {
                name: "tool".to_owned(),
            },
            competitors: vec!["a".to_owned(), "b".to_owned()],
            workloads: vec![String::new()],
            rounds: 2,
            builds: vec![vec![0, 0]],
        },
        slot: crate::Slot {
            workload: 0,
            competitor,
            round,
            position: crate::position(competitor, 2, round),
        },
        phase: crate::Phase::Measure,
    }
}

/// A `rustflags` record is held to what it claims: an injection that does
/// not carry the additions, an empty recipe injected, or an artifact never
/// placed is refused.
#[test]
fn a_rustflags_record_must_carry_its_additions() {
    use crate::Placement;
    let base = document("0123456789abcdef0123456789abcdef");
    let with = |placement: Option<Placement>, additions: &[&str]| {
        let mut doc = base.clone();
        doc.build.rustflags = Some(crate::Rustflags {
            additions: additions.iter().map(|a| (*a).to_owned()).collect(),
            placement,
        });
        doc
    };
    refused(
        &with(Some(Placement::Config { args: Vec::new() }), &["-Cx"]),
        "does not carry",
    );
    refused(
        &with(
            Some(Placement::Env {
                key: "PATH".into(),
                value: "-Cx".into(),
            }),
            &["-Cx"],
        ),
        "does not carry",
    );
    refused(
        &with(
            Some(Placement::Config {
                args: vec!["--config".into(), "build.rustflags=[\"-Cy\"]".into()],
            }),
            &["-Cx"],
        ),
        "does not carry",
    );
    refused(
        &with(
            Some(Placement::Config {
                args: vec![
                    "--config".into(),
                    "build.rustflags=[\"-Cx\"]\nother=true".into(),
                ],
            }),
            &["-Cx"],
        ),
        "does not carry",
    );
    refused(&with(Some(Placement::None), &["-Cx"]), "nothing injected");
    refused(&with(None, &["-Cx"]), "never placed");
    refused(&with(Some(Placement::None), &[""]), "rustflags token");
    // Env values read as Cargo reads them: a tab stays inside a plain
    // token, and an encoded value keeps a trailing empty field.
    let env = |key: &str, value: &str| {
        Some(Placement::Env {
            key: key.into(),
            value: value.into(),
        })
    };
    assert!(
        with(env("RUSTFLAGS", "-Cinherited -Cx\ty"), &["-Cx\ty"])
            .validate()
            .is_ok()
    );
    refused(
        &with(env("RUSTFLAGS", "-Cx\t-Cy"), &["-Cx", "-Cy"]),
        "does not carry",
    );
    refused(
        &with(env("CARGO_ENCODED_RUSTFLAGS", "-Cx\u{1f}"), &["-Cx"]),
        "does not carry",
    );
    assert!(
        with(env("CARGO_ENCODED_RUSTFLAGS", "\u{1f}-Cx"), &["-Cx"])
            .validate()
            .is_ok()
    );
}

/// Builds that differ by workload: a failed build is attributed to the first
/// cell it serves, which may lie past workload 0.
#[test]
fn a_per_cell_plan_attributes_a_build_to_its_first_cell() {
    let mut s = schedule("fedcba9876543210fedcba9876543210", 0, 0);
    s.plan.workloads = vec!["layout=a".into(), "layout=b".into()];
    s.plan.builds = vec![vec![0, 1], vec![2, 3]];
    s.phase = crate::Phase::Build { build: 2 };
    assert!(s.validate().is_err());
    s.slot.workload = 1;
    s.validate().unwrap();
    s.plan.builds = vec![vec![0, 2], vec![1, 3]];
    assert!(s.validate().unwrap_err().contains("is named before"));
    s.plan.builds = vec![vec![0, 1]];
    assert!(s.validate().unwrap_err().contains("workloads"));
}

#[test]
fn a_scheduled_run_reads_back_whole_and_its_invocation_selects_it() {
    let mut store = store("scheduled");
    let invocation = "fedcba9876543210fedcba9876543210";
    let mut doc = document("0123456789abcdef0123456789abcdef");
    doc.schedule = Some(schedule(invocation, 1, 1));
    store.publish(&doc).unwrap();
    store
        .publish(&document("1123456789abcdef0123456789abcdef"))
        .unwrap();
    assert_eq!(store.load(&doc.uuid).unwrap(), Some(doc.clone()));
    let selected = store
        .select(
            &crate::RunFilter {
                project: doc.project.clone(),
                invocation_prefix: Some("FEDCBA".to_owned()),
                ..crate::RunFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(selected.uuids, vec![doc.uuid.clone()]);
}

/// A scheduled document of its own uuid, cell by cell of one plan.
fn cell(tail: u8, invocation: &str, competitor: u32, round: u32) -> RunDocument {
    let mut doc = document(&format!("{tail:032x}"));
    doc.schedule = Some(schedule(invocation, competitor, round));
    doc
}

/// Runs of one plan share its one stored text, a run that disagrees keeps
/// its own, and each still reads back, and replays, whole.
#[test]
fn a_plan_is_stored_once_and_recovered_from_any_run() {
    let mut store = store("plans");
    let invocation = "fedcba9876543210fedcba9876543210";
    let mut docs = vec![
        cell(1, invocation, 0, 0),
        cell(2, invocation, 1, 0),
        cell(3, &"ab".repeat(16), 1, 1),
        cell(4, invocation, 0, 1),
    ];
    docs[3].schedule.as_mut().unwrap().plan.rounds = 3;
    for doc in &docs {
        assert_eq!(store.publish(doc).unwrap(), Published::Stored);
    }
    let copies: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM runs WHERE instr(schedule, 'competitors') > 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(copies, 0);
    let uuids: Vec<String> = docs.iter().map(|doc| doc.uuid.clone()).collect();
    let summaries = store.summaries(&uuids, None).unwrap();
    let mut plans = BTreeSet::new();
    for (doc, summary) in docs.iter().zip(&summaries) {
        assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(doc));
        assert_eq!(store.publish(doc).unwrap(), Published::AlreadyStored);
        let (expected, got) = (
            doc.schedule.as_ref().unwrap(),
            summary.scheduled.as_ref().unwrap(),
        );
        assert_eq!(
            (&got.invocation, got.slot, got.phase),
            (&expected.invocation, expected.slot, expected.phase)
        );
        assert_eq!(store.plan(got.plan).unwrap().as_ref(), Some(&expected.plan));
        plans.insert(got.plan);
    }
    assert_eq!(plans.len(), 2);
    assert_eq!(store.plan(99).unwrap(), None);
}

/// Runs stored with the whole plan in each, one of them from before builds
/// were per cell, move to the plans table and still read back and replay as
/// the documents they were. A row the step can take no plan from is left as
/// it was and unreadable alone.
#[test]
fn a_version_sixteen_store_moves_each_plan_out_of_its_runs() {
    let path = crate::SCRATCH
        .dir("bench_store", "plan_upgrade")
        .join("bench.db");
    let mut docs = vec![
        cell(1, &"ab".repeat(16), 0, 0),
        cell(2, &"ab".repeat(16), 1, 0),
        cell(3, &"cd".repeat(16), 1, 1),
        cell(4, &"ef".repeat(16), 0, 0),
        document(&"5".repeat(32)),
    ];
    // Text that must keep its spelling, on a plan stored before builds were
    // per cell, and builds told apart by workload.
    let plan = &mut docs[2].schedule.as_mut().unwrap().plan;
    plan.workloads = vec!["w=a \"b\" \\ \u{1} \u{e5}".into(), "w=b".into()];
    plan.builds = vec![vec![0, 1], vec![0, 1]];
    let mut apart = docs[2].clone();
    apart.uuid = format!("{:032x}", 7);
    apart.schedule.as_mut().unwrap().plan.builds = vec![vec![0, 1], vec![2, 1]];
    docs.push(apart);
    {
        let mut store = Store::open(&path).unwrap();
        for doc in &docs {
            store.publish(doc).unwrap();
        }
    }
    {
        let conn = sql(&path);
        for doc in &docs {
            let Some(schedule) = &doc.schedule else {
                continue;
            };
            // As the writer spelled it, one plan with a build per competitor.
            let text = serde_json::to_string(schedule)
                .unwrap()
                .replace("[[0,1],[0,1]]", "[0,1]");
            conn.execute(
                "UPDATE runs SET schedule = ?1 WHERE uuid = ?2",
                [&text, &doc.uuid],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE runs SET schedule = json_set(schedule, '$.plan', 7) WHERE uuid = ?1",
            [&docs[3].uuid],
        )
        .unwrap();
        conn.execute_batch(
            "ALTER TABLE runs DROP COLUMN plan;
             DROP TABLE plans;
             ALTER TABLE children DROP COLUMN delivery;
                 ALTER TABLE children DROP COLUMN stop_boot_us;
             ALTER TABLE children DROP COLUMN stop_wall_us;
             ALTER TABLE children DROP COLUMN stop_procedure;
             PRAGMA user_version = 16;",
        )
        .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    let counts: (i64, i64) = sql(&path)
        .query_row(
            "SELECT (SELECT COUNT(*) FROM plans),
                    (SELECT COUNT(*) FROM runs WHERE plan IS NOT NULL
                     AND json_type(schedule, '$.plan') IS NULL)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (3, 4), "each plan once, and none left in its runs");
    let damaged = docs.remove(3);
    assert!(store.load(&damaged.uuid).is_err());
    assert!(store.summaries(&[damaged.uuid], None).is_err());
    for doc in &docs {
        assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(doc));
        assert_eq!(store.publish(doc).unwrap(), Published::AlreadyStored);
        let summary = store
            .summaries(std::slice::from_ref(&doc.uuid), None)
            .unwrap()
            .remove(0);
        let plan = summary
            .scheduled
            .map(|s| store.plan(s.plan).unwrap().unwrap());
        assert_eq!(plan.as_ref(), doc.schedule.as_ref().map(|s| &s.plan));
    }
    // A cell of the same invocation published after the step shares the
    // plan its earlier cells were moved to.
    let late = cell(6, &"ab".repeat(16), 1, 1);
    store.publish(&late).unwrap();
    let summaries = store
        .summaries(&[docs[0].uuid.clone(), late.uuid.clone()], None)
        .unwrap();
    let plan = |at: usize| summaries[at].scheduled.as_ref().unwrap().plan;
    assert_eq!(plan(0), plan(1));
}

/// A summary says of a run what the whole document says, in every shape its
/// result, reset, metric and commit evidence take.
#[test]
fn a_summary_agrees_with_the_whole_run() {
    use crate::Metric;
    let mut store = store("summary");
    let mut doc = child_measured("00000000000000000000000000000001", [500, 900, 400]);
    doc.brokkr_version = "legacy-import (results.db)".into();
    let mut other = doc.iterations[2].record.clone().unwrap();
    other.insert(
        "kv".into(),
        serde_json::json!({
            "a.b": u64::MAX, "real": 1.25, "flag": true, "nil": null, "text": "{\"n\":1}",
        }),
    );
    doc.iterations[2].record = Some(other);
    for iteration in &mut doc.iterations {
        iteration.reset = Some(trimmed_reset());
    }
    // The first boolean speaks, whichever iteration holds it.
    for (at, said) in [
        (0, serde_json::json!("no")),
        (1, serde_json::json!(false)),
        (2, serde_json::json!(true)),
    ] {
        let record = doc.iterations[at].record.as_mut().unwrap();
        record.insert(
            "legacy".into(),
            serde_json::json!({ "commit_resolved": said }),
        );
    }
    store.publish(&doc).unwrap();
    let one = |metric| {
        let mut read = store
            .summaries(std::slice::from_ref(&doc.uuid), metric)
            .unwrap();
        assert_eq!(read.len(), 1);
        read.remove(0)
    };
    let summary = one(None);
    assert_eq!(
        (&summary.uuid, &summary.project, &summary.bench),
        (&doc.uuid, &doc.project, &doc.bench)
    );
    assert_eq!(
        (&summary.checkout, &summary.hostname, &summary.commit),
        (&doc.checkout, &doc.hostname, &doc.commit)
    );
    assert_eq!(
        (summary.dirty, summary.started_unix_ms),
        (doc.dirty, doc.started_unix_ms)
    );
    assert_eq!(summary.brokkr_version, doc.brokkr_version);
    assert_eq!(summary.captured_env, doc.conditions.captured_env);
    assert_eq!(summary.build, doc.build);
    assert_eq!(summary.params, doc.params);
    assert_eq!(summary.outcome, doc.outcome);
    assert_eq!(summary.pairing_key, doc.pairing_key());
    assert_eq!(summary.reset.as_deref(), doc.reset_procedure());
    assert_eq!(summary.commit_resolved, Some(false));
    assert_eq!(summary.scheduled, None);
    let result = summary.result.unwrap();
    assert_eq!(Some(result.wall_us), doc.result_wall_us());
    assert_eq!(result.verdict.as_deref(), Some(""));
    assert_eq!(result.metric, None);
    let number = |json: serde_json::Value| Metric::Number(json.as_number().unwrap().clone());
    for (name, expected) in [
        ("a.b", number(serde_json::json!(u64::MAX))),
        ("real", number(serde_json::json!(1.25))),
        ("flag", Metric::NonNumeric),
        ("nil", Metric::NonNumeric),
        ("text", Metric::NonNumeric),
        ("n", Metric::Missing),
        ("a", Metric::Missing),
    ] {
        let result = one(Some(name)).result.unwrap();
        assert_eq!(result.metric, Some(expected), "{name}");
    }

    // A run without a result has none, and still says what it recorded.
    let mut failed = document("00000000000000000000000000000002");
    failed.brokkr_version = "legacy-import (sidecar.db)".into();
    failed.outcome = RunOutcome::Failed { reason: "x".into() };
    failed.iterations[1].record = Some(serde_json::Map::from_iter([
        ("kv".into(), serde_json::json!("{\"n\":1}")),
        (
            "legacy".into(),
            serde_json::json!({"commit_resolved": true}),
        ),
    ]));
    store.publish(&failed).unwrap();
    let mut bare = document("00000000000000000000000000000003");
    for iteration in &mut bare.iterations {
        iteration.record = Some(serde_json::Map::from_iter([(
            "kv".into(),
            serde_json::json!("{\"n\":1}"),
        )]));
    }
    store.publish(&bare).unwrap();
    let read = store
        .summaries(&[failed.uuid, bare.uuid], Some("n"))
        .unwrap();
    assert_eq!(read[0].result, None);
    assert_eq!(read[0].commit_resolved, Some(true));
    let bare = read[1].result.as_ref().unwrap();
    assert_eq!(bare.metric, Some(Metric::Missing));
    assert_eq!(Some(bare.wall_us), Some(200));
}

/// The range the index answers drops no id a prefix names, and a prefix that
/// is not hex stays literal text that names none.
#[test]
fn an_invocation_prefix_is_literal() {
    let mut store = store("invocation_prefix");
    let ids = ["ab".repeat(16), "abf".to_owned() + &"0".repeat(29)];
    for (tail, id) in (1..).zip(&ids) {
        store.publish(&cell(tail, id, 0, 0)).unwrap();
    }
    let count = |prefix: &str| {
        let filter = crate::RunFilter {
            project: "pbfhogg".into(),
            invocation_prefix: Some(prefix.to_owned()),
            ..crate::RunFilter::default()
        };
        store.select(&filter, None).unwrap().uuids.len()
    };
    assert_eq!(count("AB"), 2);
    assert_eq!(count("abf"), 1);
    assert_eq!(count(&ids[0]), 1);
    assert_eq!(count(""), 2);
    for none in ["ab_", "ab%", "abg", "b", "a-", "abfg"] {
        assert_eq!(count(none), 0, "{none}");
    }
}

#[test]
fn a_schedule_out_of_its_plan_is_refused() {
    let mut store = store("bad_schedule");
    let mut doc = document("0123456789abcdef0123456789abcdef");
    let mut bad = schedule("fedcba9876543210fedcba9876543210", 1, 1);
    // Round 1 reverses the order, so competitor 1 runs first.
    bad.slot.position = 1;
    doc.schedule = Some(bad);
    assert!(matches!(store.publish(&doc), Err(StoreError::Refused(_))));
    let mut build = schedule("fedcba9876543210fedcba9876543210", 0, 0);
    build.phase = crate::Phase::Build { build: 0 };
    doc.schedule = Some(build);
    // A build-phase run never completed: it records a build that did not.
    assert!(matches!(store.publish(&doc), Err(StoreError::Refused(_))));
}

#[test]
fn a_published_run_reads_back_as_the_same_document() {
    let mut store = store("round_trip");
    let doc = document("0123456789abcdef0123456789abcdef");
    assert_eq!(store.publish(&doc).unwrap(), Published::Stored);
    assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(&doc));
    assert_eq!(
        store.load("ffffffffffffffffffffffffffffffff").unwrap(),
        None
    );
    // The first fastest iteration is the result.
    let best: i64 = store
        .conn()
        .query_row("SELECT best_iteration FROM runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(best, 1);
}

#[test]
fn a_replay_is_answered_and_a_different_document_under_its_uuid_refused() {
    let mut store = store("replay");
    let doc = document("00000000000000000000000000000001");
    store.publish(&doc).unwrap();
    assert_eq!(store.publish(&doc).unwrap(), Published::AlreadyStored);
    let mut changed = doc.clone();
    changed.iterations[0].children[0].evidence.samples[0].rss_kb += 1;
    let refused = store.publish(&changed).unwrap_err();
    assert_eq!(
        refused,
        StoreError::Conflict {
            uuid: doc.uuid.clone()
        }
    );
    let runs: i64 = store
        .conn()
        .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(runs, 1);
}

#[test]
fn a_config_text_is_stored_once_and_failed_attempts_keep_their_evidence() {
    let mut store = store("attempts");
    let mut build_failed = document("00000000000000000000000000000002");
    build_failed.outcome = RunOutcome::Failed {
        reason: "cargo build exited 101".into(),
    };
    build_failed.build.artifact = None;
    build_failed.iterations.clear();
    store.publish(&build_failed).unwrap();

    let mut interrupted = document("00000000000000000000000000000003");
    interrupted.outcome = RunOutcome::Interrupted;
    interrupted.iterations = vec![
        completed(10, None),
        Iteration {
            outcome: IterationOutcome::Interrupted,
            wall_us: None,
            record: None,
            children: Vec::new(),
            host: None,
            reset: None,
        },
    ];
    store.publish(&interrupted).unwrap();

    // Completed iterations that disagree fail the run, and are kept.
    let mut disagreed = document("00000000000000000000000000000004");
    disagreed.outcome = RunOutcome::Failed {
        reason: "verdicts disagree".into(),
    };
    disagreed.iterations[2] = completed(200, None);
    store.publish(&disagreed).unwrap();

    for doc in [&build_failed, &interrupted, &disagreed] {
        assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(doc));
    }
    let (configs, results): (i64, i64) = store
        .conn()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM configs),
                    (SELECT COUNT(*) FROM runs WHERE best_iteration IS NOT NULL)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((configs, results), (1, 0));
}

fn refused(doc: &RunDocument, needle: &str) {
    match doc.validate() {
        Err(StoreError::Refused(why)) => assert!(why.contains(needle), "{why}"),
        other => panic!("expected a refusal naming {needle:?}, got {other:?}"),
    }
}

/// A stderr capture whose tail, size and cut disagree, or that keeps more
/// than a tail or a run may, is refused; one with none of that publishes and
/// reads back.
#[test]
fn a_stderr_capture_must_be_consistent_and_within_bounds() {
    let base = document("00000000000000000000000000000010");
    let mut store_ = store("stderr-capture");
    store_.publish(&base).unwrap();
    assert_eq!(store_.load(&base.uuid).unwrap(), Some(base.clone()));
    let with = |tail: StderrTail, bytes: Option<u64>| {
        let mut doc = base.clone();
        doc.iterations[0].children[0].stderr = Some(StderrCapture {
            released: true,
            bytes,
            tail,
        });
        doc
    };
    let kept = |text: &str, raw: u64, cut: bool| StderrTail::Kept {
        text: text.into(),
        raw,
        cut,
    };
    refused(&with(kept("x", 1, false), None), "no observed size");
    refused(&with(kept("x", 1, false), Some(0)), "disagrees");
    refused(&with(kept("x", 1, false), Some(5)), "disagrees");
    refused(&with(kept("xxxx", 1, true), Some(5)), "cannot hold");
    let big = STDERR_TAIL_BYTES as u64 + 1;
    refused(
        &with(
            kept(&"x".repeat(STDERR_TAIL_BYTES + 1), big, true),
            Some(big + 1),
        ),
        "past the",
    );
    refused(
        &with(
            StderrTail::Unreadable {
                reason: String::new(),
            },
            None,
        ),
        "empty reason",
    );
    with(StderrTail::OverBudget, None).validate().unwrap();
    // Past the run's budget across children.
    let mut wide = base.clone();
    let tail = "x".repeat(STDERR_TAIL_BYTES);
    let raw = STDERR_TAIL_BYTES as u64;
    let one = wide.iterations[0].children[0].clone();
    wide.iterations[0].children = (0..=STDERR_RUN_BYTES / STDERR_TAIL_BYTES)
        .map(|_| {
            let mut child = one.clone();
            child.stderr = Some(StderrCapture {
                released: true,
                bytes: Some(raw),
                tail: kept(&tail, raw, false),
            });
            child
        })
        .collect();
    refused(&wide, "a run keeps");
}

#[test]
fn a_completed_outcome_its_iterations_do_not_support_is_refused() {
    let base = document("00000000000000000000000000000005");
    base.validate().unwrap();

    let mut nil_and_empty = base.clone();
    nil_and_empty.iterations[1] = completed(200, None);
    refused(&nil_and_empty, "disagree on the verdict");

    let mut short = base.clone();
    short.iterations.pop();
    refused(&short, "holds 2 of 3");

    let mut failed_inside = base.clone();
    failed_inside.iterations[0].outcome = IterationOutcome::Failed {
        reason: "exit 2".into(),
    };
    refused(&failed_inside, "did not complete");

    let mut unbuilt = base.clone();
    unbuilt.build.artifact = None;
    refused(&unbuilt, "without a built artifact");

    let mut no_record = base.clone();
    no_record.iterations[0].record = None;
    refused(&no_record, "without an extracted record");

    let mut too_many = base.clone();
    too_many.outcome = RunOutcome::Interrupted;
    too_many.iterations.push(completed(1, Some("")));
    refused(&too_many, "4 iterations stored where 3");
}

#[test]
fn malformed_identity_params_and_evidence_are_refused() {
    let base = document("00000000000000000000000000000006");
    let mut doc = base.clone();
    doc.uuid = "ABC".into();
    refused(&doc, "run uuid");

    let mut doc = base.clone();
    doc.commit = "0123456".into();
    refused(&doc, "full lowercase hex sha");

    let mut doc = base.clone();
    doc.params
        .insert("dataset".into(), param(false, Some("datasets"), &[]));
    refused(&doc, "scalar param dataset has 0 values");

    let mut doc = base.clone();
    doc.params.insert(
        "osc".into(),
        param(true, Some("x"), &[("1", None), ("1", None)]),
    );
    refused(&doc, "binds \"1\" twice");

    let mut doc = base.clone();
    doc.params
        .insert("label".into(), param(false, None, &[("a", Some("d"))]));
    refused(&doc, "carries a digest");

    let mut doc = base.clone();
    doc.build.resolved = None;
    refused(&doc, "artifact without a resolved build");

    let mut doc = base.clone();
    doc.iterations[0].children[0].origin_offset_us = -1;
    refused(&doc, "negative origin offset");

    let mut doc = base.clone();
    doc.iterations[0].children[0].evidence.clock.min_us = None;
    refused(&doc, "clock outlier count");

    // What the store could not give back as it came is refused up front.
    let mut doc = base.clone();
    doc.iterations[0].children[0].evidence.loss.rejected_lines = u64::MAX;
    refused(&doc, "past the store's range");

    let mut doc = base.clone();
    doc.iterations[0].children[0].evidence.clock.outliers = u64::MAX;
    refused(&doc, "past the store's range");

    let mut doc = base.clone();
    let mut deep = serde_json::json!(1);
    for _ in 0..70 {
        deep = serde_json::json!([deep]);
    }
    doc.iterations[0]
        .record
        .as_mut()
        .unwrap()
        .insert("deep".into(), deep);
    refused(&doc, "nests deeper");

    let mut doc = base.clone();
    doc.iterations[0].children[0].ending = ChildEnding::Deadline {
        secs: 0,
        nanos: 1_000_000_000,
    };
    refused(&doc, "nanoseconds past a second");

    let mut doc = base;
    doc.format = DOCUMENT_FORMAT + 1;
    refused(&doc, "document format");
}

#[test]
fn a_document_with_a_field_this_store_does_not_know_does_not_parse() {
    let doc = document("00000000000000000000000000000007");
    let mut value = serde_json::to_value(&doc).unwrap();
    assert_eq!(
        serde_json::from_value::<RunDocument>(value.clone()).unwrap(),
        doc
    );
    let parses = |patch: &dyn Fn(&mut serde_json::Value)| {
        let mut value = value.clone();
        patch(&mut value);
        serde_json::from_value::<RunDocument>(value).is_ok()
    };
    assert!(!parses(&|v| {
        v["iterations"][0]["children"][0]["evidence"]["spans"] = serde_json::json!([]);
    }));
    // A unit variant carries no fields to drop, and a variant with fields
    // refuses one it does not know.
    assert!(!parses(&|v| {
        v["outcome"] = serde_json::json!({"interrupted": {"cause": "x"}});
    }));
    assert!(parses(&|v| v["outcome"] = serde_json::json!("interrupted")));
    assert!(!parses(&|v| {
        v["outcome"] = serde_json::json!({"failed": {"reason": "r", "stage": "build"}});
    }));
    value["iterations"][0]["outcome"] = serde_json::json!({"completed": {"verdict": null}});
    assert!(serde_json::from_value::<RunDocument>(value).is_ok());
}

#[test]
fn the_pairing_key_keeps_collection_order_and_digests_and_ignores_the_rest() {
    let base = document("00000000000000000000000000000008");
    let key = base.pairing_key();

    let mut elsewhere = base.clone();
    elsewhere.uuid = "00000000000000000000000000000009".into();
    elsewhere.commit = "f".repeat(40);
    elsewhere.config = "other".into();
    elsewhere.iterations[0].record = None;
    assert_eq!(elsewhere.pairing_key(), key);

    let mut reordered = base.clone();
    reordered.params.get_mut("osc").unwrap().values.reverse();
    assert_ne!(reordered.pairing_key(), key);

    let mut redownloaded = base.clone();
    redownloaded.params.get_mut("osc").unwrap().values[0].digest = Some("cc".into());
    assert_ne!(redownloaded.pairing_key(), key);

    let mut unbound = base;
    unbound.params.remove("none");
    assert_ne!(unbound.pairing_key(), key);
}

/// `document` as a `--hotpath` run: each iteration's first child captured
/// stage `decode` once.
fn profiled(uuid: &str) -> RunDocument {
    let mut doc = document(uuid);
    doc.measurement = Measurement::Hotpath;
    for iteration in &mut doc.iterations {
        iteration.children[0] = marked(10, 1, captured());
    }
    doc
}

#[test]
fn captures_and_the_measurement_read_back_as_published() {
    let mut store = store("captures");
    let doc = profiled("0000000000000000000000000000000a");
    store.publish(&doc).unwrap();
    assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(&doc));

    // Every outcome, in a timing run that fails, where none is required.
    let mut timing = document("0000000000000000000000000000000b");
    timing.outcome = RunOutcome::Failed {
        reason: "later".into(),
    };
    timing.iterations[0].children = vec![
        marked(1, 1, CaptureOutcome::Missing),
        marked(
            2,
            2,
            CaptureOutcome::Invalid {
                reason: "not JSON".into(),
            },
        ),
        marked(
            3,
            3,
            CaptureOutcome::Unreadable {
                reason: "gone".into(),
            },
        ),
        marked(4, 4, CaptureOutcome::OverBudget),
    ];
    store.publish(&timing).unwrap();
    assert_eq!(store.load(&timing.uuid).unwrap().as_ref(), Some(&timing));

    // An alloc run is stored as a hotpath run flagged alloc, and reads back
    // as alloc.
    let mut alloc = profiled("00000000000000000000000000000011");
    alloc.measurement = Measurement::Alloc;
    store.publish(&alloc).unwrap();
    assert_eq!(store.load(&alloc.uuid).unwrap().as_ref(), Some(&alloc));
    let columns: (String, bool) = store
        .conn()
        .query_row(
            "SELECT measurement, alloc FROM runs WHERE uuid = ?1",
            [&alloc.uuid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(columns, ("hotpath".to_owned(), true));
    let refused = store
        .conn()
        .execute(
            "UPDATE runs SET measurement = 'timing' WHERE uuid = ?1",
            [&alloc.uuid],
        )
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("CHECK constraint failed"),
        "an alloc timing run is refused by the schema: {refused}"
    );
}

/// Timing keeps `bench-pair-v1` as it was; a profiled run and a timing run
/// that captured anyway each pair in a class of their own.
#[test]
fn the_pairing_class_separates_profiled_and_incidental_runs() {
    let timing = document("0000000000000000000000000000000c");
    let key = timing.pairing_key();
    assert!(
        key.starts_with("[\"bench-pair-v1\",\"pbfhogg\",\"cat\","),
        "{key}"
    );

    let mut uncaptured = timing.clone();
    uncaptured.iterations[0].children[0] = marked(10, 1, CaptureOutcome::Missing);
    assert_eq!(uncaptured.pairing_key(), key, "nothing captured is timing");

    let hotpath = profiled("0000000000000000000000000000000d").pairing_key();
    assert!(
        hotpath.starts_with("[\"bench-pair-v2\",\"hotpath\","),
        "{hotpath}"
    );

    let mut incidental = timing.clone();
    incidental.outcome = RunOutcome::Failed { reason: "x".into() };
    incidental.iterations[2].children[0] = marked(10, 1, captured());
    let incidental = incidental.pairing_key();
    assert!(
        incidental.starts_with("[\"bench-pair-v2\",\"incidental\","),
        "{incidental}"
    );
    assert_ne!(incidental, hotpath);

    let mut alloc = profiled("0000000000000000000000000000000d");
    alloc.measurement = Measurement::Alloc;
    let alloc = alloc.pairing_key();
    assert!(
        alloc.starts_with("[\"bench-pair-v2\",\"alloc\","),
        "{alloc}"
    );
    assert_ne!(alloc, hotpath);
}

/// `document` with child 1 of each iteration marked measured, at these walls.
fn child_measured(uuid: &str, walls: [i64; 3]) -> RunDocument {
    let mut doc = document(uuid);
    for (iteration, wall) in doc.iterations.iter_mut().zip(walls) {
        iteration.children[1].measured = true;
        iteration.children[1].wall_us = wall;
    }
    doc
}

/// A run that marked a measured call ranks on that child's wall, reads back
/// with its marks, and pairs apart from one ranked on the block's wall.
#[test]
fn a_measured_child_is_the_result_and_pairs_apart() {
    let mut store = store("measured_child");
    let doc = child_measured("0000000000000000000000000000001a", [500, 900, 400]);
    assert_eq!(document(&doc.uuid).best_iteration(), Some(1));
    assert_eq!(doc.best_iteration(), Some(2), "ranked on the child's wall");
    assert_eq!(doc.result_wall_us(), Some(400));
    assert!(doc.child_measured());
    assert_eq!(store.publish(&doc).unwrap(), Published::Stored);
    assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(&doc));
    let best: i64 = store
        .conn()
        .query_row("SELECT best_iteration FROM runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(best, 2);

    let key = doc.pairing_key();
    assert!(
        key.starts_with("[\"bench-pair-v3\",\"timing\",\"measured-child\","),
        "{key}"
    );
    assert_ne!(key, document(&doc.uuid).pairing_key());
}

/// Two measured children in one iteration, or a completed run whose
/// iterations disagree on marking one, are refused; a failed run may stop
/// before its later iterations mark theirs.
#[test]
fn a_measured_child_must_be_one_and_agreed_on() {
    let mut twice = child_measured("0000000000000000000000000000001b", [1, 2, 3]);
    twice.iterations[0].children[0].measured = true;
    refused(&twice, "more than one measured child");

    let mut partial = child_measured("0000000000000000000000000000001c", [1, 2, 3]);
    partial.iterations[2].children[1].measured = false;
    refused(&partial, "disagree on a measured call");
    partial.outcome = RunOutcome::Failed { reason: "x".into() };
    partial.validate().unwrap();
}

/// A child stopped at `DONE`, its stop's walls when it recorded them.
fn stopped(wall_us: i64, stop: Option<(i64, Option<i64>)>) -> Child {
    let mut child = child(
        900,
        ChildEnding::StopMarker {
            marker: "DONE".into(),
            stop: stop.map(|(wall_us, boot_us)| StopWall {
                procedure: STOP_MARKER_V1.to_owned(),
                wall_us,
                boot_us,
            }),
        },
    );
    child.wall_us = wall_us;
    child
}

/// `document` whose second child of each iteration stopped at a marker.
fn stopped_run(uuid: &str, children: [Child; 3], measured: bool) -> RunDocument {
    let mut doc = document(uuid);
    for (iteration, mut child) in doc.iterations.iter_mut().zip(children) {
        child.measured = measured;
        iteration.children[1] = child;
    }
    doc
}

/// A measured child that stopped at its marker ranks on the wall to the
/// marker, whatever its lifetime, in the document and in the summary's SQL;
/// one stored without that wall ranks on its lifetime, as it always did.
#[test]
fn a_stopped_child_ranks_on_its_marker_and_an_older_one_on_its_lifetime() {
    let mut store = store("stop_wall");
    let current = stopped_run(
        "0000000000000000000000000000003a",
        [
            stopped(500, Some((450, None))),
            stopped(900, Some((300, Some(310)))),
            stopped(400, Some((400, Some(400)))),
        ],
        true,
    );
    let older = stopped_run(
        "0000000000000000000000000000003b",
        [stopped(500, None), stopped(900, None), stopped(400, None)],
        true,
    );
    for (doc, best, wall) in [(&current, 1, 300), (&older, 2, 400)] {
        assert_eq!(doc.best_iteration(), Some(best));
        assert_eq!(doc.result_wall_us(), Some(wall));
        assert_eq!(store.publish(doc).unwrap(), Published::Stored);
        assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(doc));
        let summary = store
            .summaries(std::slice::from_ref(&doc.uuid), None)
            .unwrap()
            .remove(0);
        assert_eq!(summary.result.as_ref().unwrap().wall_us, wall);
        assert_eq!(
            summary.stop_procedure().as_deref(),
            doc.stop_procedure(),
            "the key says what the document does"
        );
    }
    assert_eq!(current.stop_procedure(), Some(STOP_MARKER_V1));
    assert_eq!(older.stop_procedure(), None);
}

/// A stopped wall in a run's result parts the run from one timed the older
/// way, and from nothing else: the key inside is the older run's own. A stop
/// the result does not hold leaves the key alone.
#[test]
fn a_stop_procedure_wraps_the_key_only_when_the_result_holds_the_stop() {
    let stops = |wall| std::array::from_fn(|_| stopped(500, wall));
    let uuid = "0000000000000000000000000000003c";
    for measured in [true, false] {
        let older = stopped_run(uuid, stops(None), measured).pairing_key();
        let key = stopped_run(uuid, stops(Some((450, None))), measured).pairing_key();
        assert!(
            key.starts_with("[\"bench-pair-v5\",\"stop-marker-v1\","),
            "{key}"
        );
        assert_eq!(crate::without_stop_procedure(&key), older);
    }

    let mut reset = stopped_run(uuid, stops(Some((450, None))), true);
    for iteration in &mut reset.iterations {
        iteration.reset = Some(trimmed_reset());
    }
    let inner = crate::without_stop_procedure(&reset.pairing_key());
    assert!(inner.starts_with("[\"bench-pair-v4\","), "{inner}");

    // The other child is the result: the stopped one only surrounds it.
    let mut around = stopped_run(uuid, stops(Some((450, None))), false);
    for iteration in &mut around.iterations {
        iteration.children[0].measured = true;
    }
    assert!(around.pairing_key().starts_with("[\"bench-pair-v3\","));

    // Stopped in one iteration alone, and not the fastest: it took part.
    let mut once = stopped_run(uuid, stops(Some((450, None))), true);
    for at in [0, 1] {
        once.iterations[at].children[1].ending = ChildEnding::Exited { code: 0 };
        once.iterations[at].children[1].wall_us = 100;
    }
    assert_eq!(once.best_iteration(), Some(0));
    assert!(once.pairing_key().starts_with("[\"bench-pair-v5\","));
}

/// What a stop may not claim: a procedure the store does not know, an end
/// past the child's own on either clock, a boot span without a boot launch,
/// and stops of one run timed two ways.
#[test]
fn a_stop_must_be_known_end_by_the_exit_and_agree() {
    let uuid = "0000000000000000000000000000003d";
    let run = |wall_us, stop| {
        let one = stopped(wall_us, stop);
        stopped_run(uuid, [one.clone(), one.clone(), one], false)
    };
    run(500, Some((500, Some(1_200)))).validate().unwrap();
    refused(&run(500, Some((501, None))), "after the child's end");
    refused(&run(500, Some((-1, None))), "negative stop wall");
    refused(&run(500, Some((1, Some(-1)))), "negative stop wall");
    refused(
        &run(500, Some((1, Some(1_201)))),
        "after the child's end on the boot clock",
    );

    let mut unlaunched = run(500, Some((1, Some(1))));
    unlaunched.iterations[0].children[1].boot = None;
    refused(&unlaunched, "without a boot launch");

    let mut unknown = run(500, Some((1, None)));
    if let ChildEnding::StopMarker {
        stop: Some(stop), ..
    } = &mut unknown.iterations[0].children[1].ending
    {
        stop.procedure = "stop-marker-v9".into();
    }
    refused(&unknown, "unknown stop procedure");

    let mut mixed = run(500, Some((1, None)));
    mixed.iterations[2].children[1] = stopped(500, None);
    refused(&mixed, "timed differently");
    mixed.outcome = RunOutcome::Failed { reason: "x".into() };
    refused(&mixed, "timed differently");
}

/// A completed `trim-v1` reset as the runner records one.
fn trimmed_reset() -> crate::Reset {
    crate::Reset {
        procedure: crate::RESET_TRIM_V1.to_owned(),
        path: "/scratch/bench-iterations/.brokkr-iteration-x".to_owned(),
        target: Some("259:2".to_owned()),
        fsid: Some("0123456789abcdef".to_owned()),
        lock_seen: true,
        sync: crate::ResetStage::Ok { ns: 1_500 },
        trim: crate::ResetStage::Ok { ns: 90_000_000_000 },
        reported_bytes: Some(518 * 1024 * 1024 * 1024),
        refused: None,
        malformed: None,
        output_cut: false,
        reap_unconfirmed: false,
        ending: "exit 0".to_owned(),
        completed: true,
        started_us: Some(1_000),
        ended_us: Some(91_000_000),
    }
}

/// A run whose iterations reset reads back with each reset, pairs apart
/// from an unreset run under `bench-pair-v4`, and a document without one
/// keeps the key it had.
#[test]
fn a_reset_reads_back_and_pairs_apart() {
    let mut store = store("reset");
    let mut doc = document("0000000000000000000000000000002a");
    let plain = doc.pairing_key();
    for iteration in &mut doc.iterations {
        iteration.reset = Some(trimmed_reset());
    }
    assert_eq!(store.publish(&doc).unwrap(), Published::Stored);
    assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(&doc));
    let key = doc.pairing_key();
    assert!(key.starts_with("[\"bench-pair-v4\",\"trim-v1\","), "{key}");
    assert!(
        key.contains(&serde_json::to_string(&plain).unwrap()),
        "{key}"
    );
    assert_eq!(document(&doc.uuid).pairing_key(), plain);
}

/// A completed iteration over a reset that did not complete, a completed
/// run whose iterations disagree on resetting, and an unknown procedure are
/// refused; a failed run may stop at a failed reset.
#[test]
fn a_reset_must_complete_agree_and_be_known() {
    let mut failed = document("0000000000000000000000000000002b");
    for iteration in &mut failed.iterations {
        iteration.reset = Some(trimmed_reset());
    }
    failed.iterations[0].reset.as_mut().unwrap().completed = false;
    refused(&failed, "whose reset did not complete");

    let mut partial = document("0000000000000000000000000000002c");
    partial.iterations[0].reset = Some(trimmed_reset());
    refused(&partial, "disagree on a managed reset");

    let mut unknown = document("0000000000000000000000000000002d");
    for iteration in &mut unknown.iterations {
        iteration.reset = Some(crate::Reset {
            procedure: "trim-v9".to_owned(),
            ..trimmed_reset()
        });
    }
    refused(&unknown, "unknown reset procedure");

    // A claim the evidence contradicts: a failed stage, a cut capture, an
    // unconfirmed reap, each under completed = true.
    let claims: [fn(&mut crate::Reset); 5] = [
        |r| r.trim = crate::ResetStage::Failed { errno: 5 },
        |r| r.output_cut = true,
        |r| r.reap_unconfirmed = true,
        |r| r.target = Some("bogus".to_owned()),
        |r| r.fsid = Some("nope".to_owned()),
    ];
    for (i, claim) in claims.iter().enumerate() {
        let mut doc = document(&format!("000000000000000000000000000003{i}a"));
        for iteration in &mut doc.iterations {
            let mut reset = trimmed_reset();
            claim(&mut reset);
            iteration.reset = Some(reset);
        }
        refused(&doc, "whose stages, ending or capture say otherwise");
    }

    let mut stopped = document("0000000000000000000000000000002e");
    stopped.iterations.truncate(1);
    stopped.iterations[0].outcome = IterationOutcome::Failed {
        reason: "fstrim: trim failed".into(),
    };
    stopped.iterations[0].wall_us = None;
    stopped.iterations[0].record = None;
    stopped.iterations[0].reset = Some(crate::Reset {
        completed: false,
        ..trimmed_reset()
    });
    stopped.outcome = RunOutcome::Failed { reason: "x".into() };
    stopped.validate().unwrap();
}

#[test]
fn a_profiled_run_must_capture_every_marked_call() {
    profiled("0000000000000000000000000000000e")
        .validate()
        .unwrap();

    let mut none_marked = profiled("0000000000000000000000000000000e");
    none_marked.iterations[1].children[0].hotpath = None;
    refused(&none_marked, "did not capture every marked call");

    let mut missing = profiled("0000000000000000000000000000000e");
    missing.iterations[0].children[1] = marked(900, 2, CaptureOutcome::Missing);
    refused(&missing, "did not capture every marked call");

    // A failed profiled run keeps what it got.
    missing.outcome = RunOutcome::Failed {
        reason: "--hotpath".into(),
    };
    missing.validate().unwrap();

    let mut gap = document("0000000000000000000000000000000e");
    gap.iterations[0].children[1] = marked(900, 2, captured());
    refused(&gap, "occurrence 2 where 1 follows");

    let mut blank = document("0000000000000000000000000000000e");
    blank.iterations[0].children[0] = marked(10, 1, captured());
    blank.iterations[0].children[0]
        .hotpath
        .as_mut()
        .unwrap()
        .stage = String::new();
    refused(&blank, "empty stage");

    let mut scalar = document("0000000000000000000000000000000e");
    scalar.iterations[0].children[0] = marked(
        10,
        1,
        CaptureOutcome::Captured {
            report: serde_json::json!([1]),
        },
    );
    refused(&scalar, "not a JSON object");
}

/// A store made before captures existed upgrades in place: its runs read
/// back as timing runs whose children captured nothing.
#[test]
fn a_version_one_store_upgrades_and_its_runs_read_as_timing() {
    let dir = crate::SCRATCH.dir("bench_store", "upgrade");
    let path = dir.join("bench.db");
    let mut doc = document("0000000000000000000000000000000f");
    // A version one store held no stderr, no LFS pointers and no lockfile.
    doc.build.lfs_pointers = None;
    doc.build.lockfile = None;
    doc.build.rustflags = None;
    doc.conditions.previous_command = None;
    doc.conditions.fstrim_timer_unix_ms = None;
    for iteration in &mut doc.iterations {
        iteration.host = None;
    }
    for child in doc.iterations.iter_mut().flat_map(|i| &mut i.children) {
        child.stderr = None;
        child.boot = None;
        child.evidence.cpu_tick_hz = None;
    }
    {
        let mut store = Store::open(&path).unwrap();
        store.publish(&doc).unwrap();
    }
    {
        // Back to version 1 as it shipped: none of the later tables or the
        // column.
        sql(&path)
            .execute_batch(
                "ALTER TABLE runs DROP COLUMN plan;
                 DROP TABLE plans;
                 ALTER TABLE children DROP COLUMN delivery;
                 ALTER TABLE children DROP COLUMN stop_boot_us;
                 ALTER TABLE children DROP COLUMN stop_wall_us;
                 ALTER TABLE children DROP COLUMN stop_procedure;
                 ALTER TABLE iterations DROP COLUMN reset;
                 ALTER TABLE children DROP COLUMN cpu_tick_hz;
                 ALTER TABLE children DROP COLUMN boot_interval_us;
                 ALTER TABLE children DROP COLUMN boot_launch_us;
                 ALTER TABLE runs DROP COLUMN rustflags;
                 DROP INDEX runs_invocation;
                 ALTER TABLE runs DROP COLUMN invocation;
                 ALTER TABLE runs DROP COLUMN schedule;
                 DROP TABLE host_readings;
                 ALTER TABLE iterations DROP COLUMN host;
                 ALTER TABLE runs DROP COLUMN fstrim_timer_unix_ms;
                 ALTER TABLE runs DROP COLUMN previous_command;
                 DROP TABLE child_cache_path;
                 DROP TABLE child_cache_file;
                 DROP TABLE child_cache;
                 ALTER TABLE runs DROP COLUMN lockfile;
                 ALTER TABLE runs DROP COLUMN lfs_pointers;
                 ALTER TABLE children DROP COLUMN measured;
                 DROP TABLE child_stderr;
                 DROP TABLE marks;
                 DROP TABLE child_executable;
                 DROP TABLE child_hotpath;
                 ALTER TABLE runs DROP COLUMN alloc;
                 ALTER TABLE runs DROP COLUMN measurement;
                 PRAGMA user_version = 1;",
            )
            .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let version: i64 = sql(&path)
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 19);
    assert!(store.marks(&doc.project).unwrap().is_empty());
    assert_eq!(store.load(&doc.uuid).unwrap(), Some(doc));
}

/// Every shape of a delivery reads back as published, on the full range of
/// its counts; one no reader could make sense of is refused, and a stored one
/// does not read back.
#[test]
fn a_delivery_reads_back_in_each_shape_and_a_malformed_one_is_refused() {
    use crate::{
        ClockCalibration, ClockKind, Delivery, PRODUCER_CLOCKS_MAX, ProducerClock, ProducerReport,
        ReportUnknown,
    };
    let clock = |from, to| ProducerClock {
        advances: ClockKind::Boot,
        calibration: Some(ClockCalibration {
            stamp_us: -1,
            boot_from_us: from,
            boot_to_us: to,
        }),
    };
    let counted = |attempted, whole, failed, clocks: Vec<ProducerClock>| Delivery {
        framed: u64::MAX,
        report: ProducerReport::Counted {
            declarations: 1,
            attempted,
            whole,
            failed,
            clocks,
        },
    };
    let with = |uuid: &str, delivery: &Delivery| {
        let mut doc = document(uuid);
        doc.iterations[0].children[0].evidence.delivery = Some(delivery.clone());
        doc
    };
    let mut store = store("delivery");
    let shapes = [
        counted(u64::MAX, u64::MAX - 1, 1, vec![clock(5, 5)]),
        Delivery {
            framed: 0,
            report: ProducerReport::Unattached,
        },
        Delivery {
            framed: 9,
            report: ProducerReport::Unknown {
                reason: ReportUnknown::ReleaseFailed,
            },
        },
    ];
    let mut last = String::new();
    for (at, delivery) in shapes.iter().enumerate() {
        last = format!("{:032x}", 0x60 + at);
        let doc = with(&last, delivery);
        store.publish(&doc).unwrap();
        assert_eq!(store.load(&doc.uuid).unwrap(), Some(doc));
    }

    let crowd = Delivery {
        framed: 0,
        report: ProducerReport::Counted {
            declarations: 99,
            attempted: 0,
            whole: 0,
            failed: 0,
            clocks: vec![clock(1, 1); PRODUCER_CLOCKS_MAX + 1],
        },
    };
    let malformed = [
        (counted(1, 1, 1, Vec::new()), "more outcomes"),
        (counted(1, u64::MAX, u64::MAX, Vec::new()), "more outcomes"),
        (counted(1, 1, 0, vec![clock(1, 1); 2]), "too many clocks"),
        (crowd, "too many clocks"),
        (counted(1, 1, 0, vec![clock(2, 1)]), "before it begins"),
    ];
    for (delivery, why) in &malformed {
        refused(&with(&"6f".repeat(16), delivery), why);
    }

    let text = serde_json::to_string(&malformed[0].0).unwrap();
    store
        .conn()
        .execute(
            "UPDATE children SET delivery = ?1 WHERE delivery IS NOT NULL",
            [text],
        )
        .unwrap();
    assert!(store.load(&last).is_err());
}

/// A child's boot interval reads back whole, with its span, with its launch
/// alone when the end read failed, and absent as a child stored before it;
/// a negative reading is refused.
#[test]
fn a_child_boot_interval_reads_back_in_each_shape_and_a_negative_one_is_refused() {
    use crate::ChildBootInterval;
    let mut store = store("boot_interval");
    let mut doc = document("00000000000000000000000000000020");
    doc.iterations[0].children[0].boot = Some(ChildBootInterval {
        launch_us: 7_000_000,
        interval_us: None,
    });
    doc.iterations[0].children[1].boot = None;
    store.publish(&doc).unwrap();
    assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(&doc));

    let mut negative = document("00000000000000000000000000000021");
    negative.iterations[0].children[0].boot = Some(ChildBootInterval {
        launch_us: 1,
        interval_us: Some(-1),
    });
    refused(&negative, "negative boot");
}

/// A `program` child's executable reads back as published, a digest and an
/// unread one alike; one that names no absolute path, a malformed digest or
/// an empty reason is refused. A document without the field encodes without
/// it, as it did before the field existed.
#[test]
fn an_external_executable_reads_back_and_a_malformed_one_is_refused() {
    let mut store = store("executables");
    let mut doc = document("00000000000000000000000000000010");
    doc.iterations[0].children[0].executable = Some(Executable {
        path: "/usr/bin/lua5.4".into(),
        identity: ExecutableIdentity::Digest {
            digest: "00112233445566778899aabbccddeeff".into(),
        },
    });
    doc.iterations[0].children[1].executable = Some(Executable {
        path: "/opt/x".into(),
        identity: ExecutableIdentity::Unread {
            reason: "permission denied".into(),
        },
    });
    store.publish(&doc).unwrap();
    assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(&doc));

    let plain = serde_json::to_string(&document("00000000000000000000000000000011")).unwrap();
    assert!(!plain.contains("executable"), "{plain}");

    let with = |executable: Executable| {
        let mut doc = document("00000000000000000000000000000012");
        doc.iterations[0].children[0].executable = Some(executable);
        doc
    };
    refused(
        &with(Executable {
            path: "lua5.4".into(),
            identity: ExecutableIdentity::Digest {
                digest: "00112233445566778899aabbccddeeff".into(),
            },
        }),
        "not absolute",
    );
    refused(
        &with(Executable {
            path: "/x".into(),
            identity: ExecutableIdentity::Digest {
                digest: "XY".into(),
            },
        }),
        "not 32 lowercase hex",
    );
    refused(
        &with(Executable {
            path: "/x".into(),
            identity: ExecutableIdentity::Unread {
                reason: String::new(),
            },
        }),
        "empty reason",
    );
}

#[test]
fn a_cache_preparation_reads_back_and_an_unestablished_one_is_refused() {
    let file = |mode, bytes, resident, paths: &[&str]| CacheFile {
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        mode,
        bytes,
        resident,
    };
    let prepared = |files: Vec<CacheFile>| CachePreparation {
        procedure: "page-cache-v1".into(),
        scan_from_us: 0,
        scan_to_us: 0,
        files,
    };
    let mut store = store("cache");
    let mut doc = document("00000000000000000000000000000020");
    doc.iterations[0].children[0].cache = Some(prepared(vec![
        file(CacheMode::Cold, 10, 0, &["/d/a", "/d/alias"]),
        file(CacheMode::Warm, 4097, 4097, &["/d/b"]),
    ]));
    store.publish(&doc).unwrap();
    assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(&doc));
    // A historical procedure name can still read and replay by UUID.
    store
        .conn()
        .execute_batch("UPDATE child_cache SET procedure = 'page-cache-v0'")
        .unwrap();
    doc.iterations[0].children[0]
        .cache
        .as_mut()
        .unwrap()
        .procedure = "page-cache-v0".into();
    assert_eq!(store.load(&doc.uuid).unwrap().as_ref(), Some(&doc));
    assert_eq!(store.publish(&doc).unwrap(), Published::AlreadyStored);
    let mut new = doc.clone();
    new.uuid = "00000000000000000000000000000023".into();
    refused(&new, "unknown cache preparation procedure");
    // A stored account its mode rules out never reads as established.
    store
        .conn()
        .execute_batch("UPDATE child_cache_file SET resident = 1 WHERE mode = 'cold'")
        .unwrap();
    assert!(store.load(&doc.uuid).is_err());

    let plain = serde_json::to_string(&document("00000000000000000000000000000021")).unwrap();
    assert!(!plain.contains("cache"), "{plain}");

    let with = |cache: CachePreparation| {
        let mut doc = document("00000000000000000000000000000022");
        doc.iterations[0].children[0].cache = Some(cache);
        doc
    };
    refused(
        &with(prepared(vec![file(CacheMode::Cold, 10, 1, &["/d/a"])])),
        "with 1 resident",
    );
    refused(
        &with(prepared(vec![file(CacheMode::Warm, 10, 9, &["/d/a"])])),
        "with 9 resident",
    );
    refused(
        &with(prepared(vec![file(CacheMode::Cold, 1, 0, &["d/a"])])),
        "absolute path",
    );
    refused(&with(prepared(Vec::new())), "no file");
    let mut late = prepared(vec![file(CacheMode::Cold, 1, 0, &["/d/a"])]);
    late.scan_to_us = i64::MAX;
    refused(&with(late), "does not end by the launch");
}

#[test]
fn a_newer_schema_and_a_foreign_file_are_refused() {
    let dir = crate::SCRATCH.dir("bench_store", "guards");
    let newer = dir.join("newer.db");
    {
        let conn = rusqlite::Connection::open(&newer).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
    }
    assert!(matches!(Store::open(&newer), Err(StoreError::Refused(why)) if why.contains("newer")));

    let negative = dir.join("negative.db");
    {
        let conn = rusqlite::Connection::open(&negative).unwrap();
        conn.pragma_update(None, "user_version", -1).unwrap();
    }
    assert!(
        matches!(Store::open(&negative), Err(StoreError::Refused(why)) if why.contains("no version"))
    );

    let foreign = dir.join("foreign.db");
    {
        let conn = rusqlite::Connection::open(&foreign).unwrap();
        conn.execute_batch("CREATE TABLE runs (id INTEGER)")
            .unwrap();
    }
    assert!(
        matches!(Store::open(&foreign), Err(StoreError::Refused(why)) if why.contains("not a bench store"))
    );

    // Opening twice is a no-op the second time.
    let fresh = dir.join("fresh.db");
    drop(Store::open(&fresh).unwrap());
    drop(Store::open(&fresh).unwrap());
    let mode: String = sql(&fresh)
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

/// The frozen sample columns are the store's sample fields, in order. That
/// those are the sidecar's is held in brokkr, beside the adapter.
#[test]
fn sample_columns_match_the_schema() {
    let store = store("columns");
    let conn = store.conn();
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info('samples') ORDER BY cid")
        .unwrap();
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut expected = vec!["child_id".to_owned(), "sample_idx".to_owned()];
    expected.extend(Sample::COLUMNS.iter().map(|c| (*c).to_owned()));
    assert_eq!(columns, expected);
}
