//! `brokkr results` over the bench store, against documents published
//! through the store's own write path.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::super::evidence;
use super::{BenchFilter, BenchReader, Found, format_compare, format_single, format_table};
use brokkr_bench_store::{
    BoundParam, Build, CaptureOutcome, Child, ChildEnding, Clock, Conditions, DOCUMENT_FORMAT,
    Evidence, HotpathCapture, Iteration, IterationOutcome, Loss, Measurement, ParamValue,
    ResolvedBuild, RunDocument, RunOutcome, STOP_MARKER_V1, StopWall, Store,
};

fn scratch(name: &str) -> PathBuf {
    crate::test_scratch::SCRATCH
        .dir("bench_results", name)
        .join("brokkr")
        .join("bench.db")
}

fn param(many: bool, values: &[(&str, Option<&str>)]) -> BoundParam {
    BoundParam {
        many,
        from: Some("datasets".into()),
        values: values
            .iter()
            .map(|(key, digest)| ParamValue {
                key: (*key).to_owned(),
                digest: digest.map(str::to_owned),
            })
            .collect(),
    }
}

fn iteration(wall_us: i64, verdict: Option<&str>, record: &serde_json::Value) -> Iteration {
    Iteration {
        outcome: IterationOutcome::Completed {
            verdict: verdict.map(str::to_owned),
        },
        wall_us: Some(wall_us),
        record: Some(record.as_object().unwrap().clone()),
        children: vec![Child {
            program: "pbfhogg".into(),
            argv: vec!["cat".into(), "/data/denmark.osm.pbf".into()],
            env: BTreeMap::from([("RAYON_NUM_THREADS".into(), "4".into())]),
            pid: Some(7),
            origin_offset_us: 12,
            wall_us: (wall_us - 20).max(0),
            ending: ChildEnding::Exited { code: 0 },
            evidence: Evidence {
                cpu_tick_hz: None,
                samples: Vec::new(),
                records: Vec::new(),
                loss: Loss {
                    rejected_lines: 0,
                    fifo_unread: false,
                    records_capped: false,
                    samples_capped: false,
                    output_truncated: true,
                },
                clock: Clock {
                    outliers: 0,
                    min_us: None,
                },
                calls_seen: std::collections::BTreeSet::new(),
                calls_overflowed: false,
                delivery: None,
            },
            hotpath: None,
            executable: None,
            stderr: None,
            measured: false,
            cache: None,
            boot: None,
        }],
        host: None,
        reset: None,
    }
}

/// The uuid [`run`] gives a run. Two differ only at the end, so between them
/// their short form is the whole uuid.
fn tailed(uuid_tail: u8) -> String {
    format!("{:032x}", u128::from(uuid_tail) | (0xabcd << 64))
}

/// A completed run of `bench` at `commit`, started at `started`.
pub(crate) fn run(
    uuid_tail: u8,
    bench: &str,
    commit: char,
    started: i64,
    wall_us: i64,
) -> RunDocument {
    RunDocument {
        format: DOCUMENT_FORMAT,
        uuid: tailed(uuid_tail),
        project: "pbfhogg".into(),
        bench: bench.into(),
        checkout: "/src/pbfhogg".into(),
        hostname: "bygg".into(),
        commit: commit.to_string().repeat(40),
        dirty: false,
        subject: Some("feat: x".into()),
        started_unix_ms: started,
        brokkr_version: "0.1.0".into(),
        argv: vec![
            "brokkr".into(),
            "bench".into(),
            bench.into(),
            "--dataset".into(),
            "denmark".into(),
        ],
        conditions: Conditions {
            kernel: Some("7.3.0".into()),
            cpu_governor: Some("performance".into()),
            avail_memory_mb: Some(64_000),
            captured_env: BTreeMap::new(),
            previous_command: None,
            fstrim_timer_unix_ms: None,
        },
        build: Build {
            target: None,
            profile: "release".into(),
            features: Vec::new(),
            default_features: true,
            resolved: Some(ResolvedBuild {
                bin: "pbfhogg".into(),
                features: vec!["default".into()],
            }),
            artifact: Some("00112233445566778899aabbccddeeff".into()),
            lfs_pointers: None,
            lockfile: None,
            rustflags: None,
        },
        measurement: Measurement::Timing,
        params: BTreeMap::from([("dataset".into(), param(false, &[("denmark", None)]))]),
        config: "[datasets.denmark]\nbbox = \"1,2,3,4\"\n".into(),
        iterations_requested: 1,
        outcome: RunOutcome::Completed,
        iterations: vec![iteration(wall_us, None, &serde_json::json!({"nodes": 10}))],
        schedule: None,
    }
}

fn publish(path: &std::path::Path, docs: &[RunDocument]) {
    let mut store = evidence::open_store(path).unwrap();
    for doc in docs {
        store.publish(doc).unwrap();
    }
}

pub(in crate::bench) fn filter() -> BenchFilter {
    BenchFilter {
        limit: 20,
        ..BenchFilter::default()
    }
}

fn reader(path: &std::path::Path) -> BenchReader {
    BenchReader::at(path, "pbfhogg").unwrap().unwrap()
}

/// The single view of the run `uuid` names, under its lookup's marks.
fn single(reader: &BenchReader, uuid: &str) -> String {
    let lookup = reader.lookup(uuid, &filter()).unwrap();
    let Found::One(run) = &lookup.found else {
        panic!("{uuid} names no one run");
    };
    format_single(run, &lookup.marks, &lookup.ids, 10)
}

fn compare(c: &super::Comparison, a: &str, b: &str) -> String {
    format_compare(a, b, c, 10)
}

fn benches(runs: &[super::RunSummary]) -> Vec<(String, i64)> {
    runs.iter()
        .map(|r| (r.bench.clone(), r.started_unix_ms))
        .collect()
}

#[test]
fn a_read_only_open_creates_nothing_and_refuses_what_a_writer_refuses() {
    let path = scratch("open");
    assert!(BenchReader::at(&path, "pbfhogg").unwrap().is_none());
    assert!(!path.exists(), "a reader must not create the store");
    assert!(Store::open_read_only(&path).unwrap().is_none());

    publish(&path, &[run(1, "cat", 'a', 1_000, 500)]);
    let reader = reader(&path);
    assert!(reader.has_runs().unwrap());

    let newer = path.with_file_name("newer.db");
    rusqlite::Connection::open(&newer)
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    assert!(BenchReader::at(&newer, "pbfhogg").is_err());

    // A version stamp alone cannot identify a bench store.
    let current_path = path.with_file_name("current.db");
    drop(Store::open(&current_path).unwrap());
    let current: i64 = rusqlite::Connection::open(&current_path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    let stamped = path.with_file_name("stamped.db");
    rusqlite::Connection::open(&stamped)
        .unwrap()
        .pragma_update(None, "user_version", current)
        .unwrap();
    let error = BenchReader::at(&stamped, "pbfhogg").err().unwrap();
    assert!(error.to_string().contains("stamped.db"), "{error}");

    // An empty file at version 0 is migrated in place, then read.
    let empty = path.with_file_name("empty.db");
    std::fs::write(&empty, b"").unwrap();
    let store = Store::open_read_only(&empty).unwrap().unwrap();
    assert!(!store.has_runs("pbfhogg").unwrap());
    let empty_reader = BenchReader::at(&empty, "pbfhogg").unwrap().unwrap();
    let comparison = empty_reader.compare_sides("a", "b", &filter()).unwrap();
    assert_eq!(compare(&comparison, "a", "b"), "(no results)");
    assert!(empty_reader.lookup("", &filter()).is_err());
}

#[test]
fn the_table_counts_matching_runs_omitted_by_the_limit() {
    use brokkr_bench_store::ParamMatch::Scalar;

    let path = scratch("table_omitted");
    let mut docs: Vec<_> = (1..=21)
        .map(|id| run(id, "cat", 'a', i64::from(id) * 1_000, 100))
        .collect();
    let mut nonmatching = run(22, "cat", 'a', 22_000, 100);
    nonmatching.params.clear();
    docs.push(nonmatching);
    publish(&path, &docs);

    let reader = reader(&path);
    let mut filter = BenchFilter {
        params: vec![("dataset".into(), Scalar("denmark".into()))],
        ..filter()
    };
    let capped = reader.table(&filter).unwrap();
    assert_eq!((capped.runs.len(), capped.omitted), (20, 1));
    assert_eq!(capped.runs[0].uuid, docs[20].uuid);
    assert_eq!(capped.runs[19].uuid, docs[1].uuid);

    filter.limit = 100;
    let full = reader.table(&filter).unwrap();
    assert_eq!((full.runs.len(), full.omitted), (21, 0));
    assert_eq!(full.runs[20].uuid, docs[0].uuid);
}

#[test]
fn the_table_shows_the_wall_used_to_pick_the_result() {
    let path = scratch("table_result_wall");
    let mut measured = run(1, "measured", 'a', 2_000, 3_000);
    measured.iterations_requested = 2;
    measured
        .iterations
        .push(iteration(5_000, None, &serde_json::json!({})));
    for (iteration, wall) in measured.iterations.iter_mut().zip([900, 250]) {
        iteration.children[0].measured = true;
        iteration.children[0].wall_us = wall;
    }
    let plain = run(2, "plain", 'a', 1_000, 4_000);
    publish(&path, &[measured, plain]);

    let listing = reader(&path).table(&filter()).unwrap();
    let rendered = format_table(&listing.runs, &listing.marks, &listing.ids);
    assert!(rendered.contains("0.250 ms"), "{rendered}");
    assert!(rendered.contains("4.000 ms"), "{rendered}");
    assert!(!rendered.contains("5.000 ms"), "{rendered}");
}

#[test]
fn a_reset_pairing_key_gives_the_wall_kind_of_the_key_inside_it() {
    let path = scratch("reset_pairing_wall");
    let doc = run(1, "cat", 'a', 1_000, 500);
    let uuid = doc.uuid.clone();
    publish(&path, &[doc]);
    let mut stored = reader(&path).table(&filter()).unwrap().runs.remove(0);
    assert_eq!(stored.uuid, uuid);
    let wrapped = |key: &str| serde_json::json!(["bench-pair-v4", "trim-v1", key]).to_string();
    stored.pairing_key = wrapped(r#"["bench-pair-v2","hotpath","pbfhogg","cat",[]]"#);
    assert!(stored.pairing_class().is_some_and(|(_, child)| !child));
    stored.pairing_key =
        wrapped(r#"["bench-pair-v3","hotpath","measured-child","pbfhogg","cat",[]]"#);
    assert!(stored.pairing_class().is_some_and(|(_, child)| child));
    stored.pairing_key = wrapped(r#"["bench-pair-v2"]"#);
    assert!(stored.pairing_class().is_none());
}

#[test]
fn a_remote_run_answer_must_match_the_request_and_have_a_valid_result_index() {
    let path = scratch("run_answer");
    let doc = run(1, "cat", 'a', 1_000, 500);
    let uuid = doc.uuid.clone();
    publish(&path, &[doc]);
    let mut stored = reader(&path).run(&uuid).unwrap().unwrap();
    let check = |run: &super::StoredRun| super::check_run_answer(run, &uuid, "pbfhogg");
    check(&stored).unwrap();
    stored.best_iteration = Some(stored.doc.iterations.len());
    assert!(check(&stored).unwrap_err().contains("best iteration"));
    stored.best_iteration = Some(0);
    stored.doc.project = "dellingr".into();
    assert!(check(&stored).unwrap_err().contains("project"));
    stored.doc.project = "pbfhogg".into();
    stored.doc.uuid = "00000000000000000000000000000002".into();
    assert!(check(&stored).unwrap_err().contains("UUID"));
}

/// A summaries answer is a leading part of what was asked, in that order, of
/// this project, with a metric exactly when one was asked for.
#[test]
fn a_summaries_answer_must_be_a_leading_part_of_what_was_asked() {
    let path = scratch("summaries_answer");
    let docs = [
        run(1, "cat", 'a', 1_000, 500),
        run(2, "cat", 'a', 2_000, 500),
    ];
    publish(&path, &docs);
    let asked: Vec<String> = docs.iter().map(|doc| doc.uuid.clone()).collect();
    let reader = reader(&path);
    let runs = reader.summarized(&asked, None).unwrap();
    let check = |runs: &[super::RunSummary], metric| {
        super::check_summaries(runs, &asked, "pbfhogg", metric)
    };
    check(&runs, false).unwrap();
    check(&runs[..1], false).unwrap();
    check(&[], false).unwrap();
    assert!(check(&runs[1..], false).unwrap_err().contains("UUID"));
    let more = [runs.clone(), runs.clone()].concat();
    assert!(check(&more, false).unwrap_err().contains("4 summaries"));
    assert!(check(&runs, true).unwrap_err().contains("without a metric"));
    let named = reader.summarized(&asked, Some("n")).unwrap();
    assert!(check(&named, false).unwrap_err().contains("with a metric"));
    let mut other = runs.clone();
    other[1].project = "dellingr".into();
    assert!(check(&other, false).unwrap_err().contains("project"));
    let mut denied = runs.clone();
    denied[1].outcome = RunOutcome::Interrupted;
    assert!(check(&denied, false).unwrap_err().contains("denies"));
    let mut lost = runs;
    lost[1].result = None;
    assert!(check(&lost, false).unwrap_err().contains("without one"));

    let gone = [asked[0].clone(), "f".repeat(32)];
    let error = reader.summarized(&gone, None).unwrap_err().to_string();
    assert!(error.contains("ffffffff vanished"), "{error}");
}

#[test]
fn a_remote_selection_must_honor_the_literal_uuid_prefix() {
    use std::io::Write;
    use std::net::TcpListener;

    use crate::bench::remote::{Client, tests::read_request};
    use crate::config::ResultsServer;
    use brokkr_bench_store::{Selection, wire};

    let matching = "abcd0123456789abcdef0123456789ab";
    let other = "abc00123456789abcdef0123456789ab";
    for (prefix, uuids, outside) in [
        ("ABcD", vec![matching], None),
        ("ABcD", vec![matching, other], Some(other)),
        ("abc_", vec![matching], Some(matching)),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server =
            ResultsServer::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let selection = Selection {
            uuids: uuids.into_iter().map(str::to_owned).collect(),
            revision: Default::default(),
            marks: Default::default(),
        };
        let body = serde_json::to_string(&wire::Answer::Selected(selection)).unwrap();
        let responder = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let seen = read_request(&mut stream).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 {}: {}\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                wire::PROTOCOL_HEADER,
                wire::PROTOCOL_VERSION,
                body.len()
            )
            .unwrap();
            serde_json::from_slice::<wire::Request>(&seen.body).unwrap()
        });

        let filter = brokkr_bench_store::RunFilter {
            project: "pbfhogg".into(),
            uuid_prefix: Some(prefix.into()),
            ..Default::default()
        };
        let found = BenchReader::remote(Client::new(&server).unwrap(), "pbfhogg")
            .select_at(&filter, None)
            .map(|selection| selection.uuids);
        if let Some(uuid) = outside {
            let error = found.unwrap_err().to_string();
            assert!(error.contains(&server.shown), "{error}");
            assert!(
                error.contains(&format!(
                    "UUID {uuid:?} outside requested prefix {prefix:?}"
                )),
                "{error}"
            );
        } else {
            assert_eq!(found.unwrap(), [matching.to_owned()]);
        }
        let request = responder.join().unwrap();
        assert!(matches!(
            request,
            wire::Request::Select { filter, .. } if filter.uuid_prefix.as_deref() == Some(prefix)
        ));
    }
}

#[test]
fn the_listing_is_one_project_newest_first_by_start_whatever_the_publication_order() {
    let path = scratch("listing");
    let mut other = run(9, "cat", 'a', 9_000, 100);
    other.project = "dellingr".into();
    publish(
        &path,
        &[
            run(2, "cat", 'a', 2_000, 100),
            run(1, "inspect", 'a', 3_000, 100),
            run(3, "cat", 'b', 1_000, 100),
            other,
        ],
    );
    let reader = reader(&path);
    let all = reader.table(&filter()).unwrap().runs;
    assert_eq!(
        benches(&all),
        vec![
            ("inspect".into(), 3_000),
            ("cat".into(), 2_000),
            ("cat".into(), 1_000)
        ]
    );
    let capped = reader
        .table(&BenchFilter {
            limit: 1,
            ..filter()
        })
        .unwrap();
    assert_eq!(capped.runs.len(), 1);

    let by = |f: BenchFilter| benches(&reader.table(&f).unwrap().runs);
    assert_eq!(
        by(BenchFilter {
            commit: Some("BBBB".into()),
            ..filter()
        }),
        vec![("cat".into(), 1_000)]
    );
    assert_eq!(
        by(BenchFilter {
            bench: Some("INSP".into()),
            ..filter()
        }),
        vec![("inspect".into(), 3_000)]
    );
    assert!(
        reader
            .table(&BenchFilter {
                commit: Some(String::new()),
                ..filter()
            })
            .is_err()
    );
}

#[test]
fn env_param_and_grep_filters_reach_every_invocation_source() {
    let path = scratch("filters");
    let mut env = run(1, "cat", 'a', 1_000, 100);
    env.conditions
        .captured_env
        .insert("MALLOC_ARENA_MAX".into(), "2".into());
    let mut many = run(2, "merge", 'a', 2_000, 100);
    many.params.insert(
        "osc".into(),
        param(true, &[("12", Some("aa")), ("10", Some("bb"))]),
    );
    many.params.insert("none".into(), param(true, &[]));
    env.params
        .insert("osc".into(), param(true, &[("12,10", None)]));
    env.params
        .insert("none".into(), param(false, &[("", None)]));
    publish(&path, &[env, many]);
    let reader = reader(&path);
    let by = |f: BenchFilter| benches(&reader.table(&f).unwrap().runs);

    assert_eq!(
        by(BenchFilter {
            env: vec![("MALLOC_ARENA_MAX".into(), "2".into())],
            ..filter()
        }),
        vec![("cat".into(), 1_000)]
    );
    use brokkr_bench_store::ParamMatch::{Collection, Scalar};
    let param = |name: &str, value| BenchFilter {
        params: vec![(name.into(), value)],
        ..filter()
    };
    assert_eq!(
        by(param("osc", Collection(vec!["12".into(), "10".into()]))),
        vec![("merge".into(), 2_000)]
    );
    assert_eq!(
        by(param("osc", Collection(vec!["12,10".into()]))),
        vec![("cat".into(), 1_000)]
    );
    assert!(by(param("osc", Collection(vec!["10".into(), "12".into()]))).is_empty());
    assert_eq!(
        by(param("none", Collection(vec![]))),
        vec![("merge".into(), 2_000)]
    );
    assert_eq!(
        by(param("none", Scalar(String::new()))),
        vec![("cat".into(), 1_000)]
    );
    assert_eq!(by(param("dataset", Scalar("denmark".into()))).len(), 2);
    assert!(by(param("dataset", Collection(vec!["denmark".into()]))).is_empty());

    let grep = |terms: &[&str], not: &[&str]| {
        by(BenchFilter {
            grep: terms.iter().map(|t| (*t).to_owned()).collect(),
            grep_v: not.iter().map(|t| (*t).to_owned()).collect(),
            ..filter()
        })
    };
    // brokkr's argv, a child's argv, a child's env and the captured env.
    assert_eq!(grep(&["merge"], &[]).len(), 1);
    assert_eq!(grep(&["/data/denmark.osm.pbf"], &[]).len(), 2);
    assert_eq!(grep(&["RAYON_NUM_THREADS=4"], &[]).len(), 2);
    assert_eq!(
        grep(&["MALLOC_ARENA_MAX=2"], &[]),
        vec![("cat".into(), 1_000)]
    );
    assert_eq!(grep(&[], &["MALLOC_ARENA"]), vec![("merge".into(), 2_000)]);
}

#[test]
fn a_uuid_prefix_counts_its_candidates_and_names_another_projects_run() {
    let path = scratch("lookup");
    let mut other = run(7, "cat", 'a', 9_000, 100);
    other.project = "dellingr".into();
    other.uuid = "f".repeat(32);
    publish(
        &path,
        &[
            run(1, "cat", 'a', 1_000, 100),
            run(2, "cat", 'a', 2_000, 100),
            other,
        ],
    );
    let reader = reader(&path);
    let found = reader
        .lookup(
            "0000",
            &BenchFilter {
                limit: 1,
                ..filter()
            },
        )
        .unwrap();
    // One row of an ambiguous prefix is still a listing.
    let Found::Listed(runs) = &found.found else {
        panic!("one of two candidates was read whole");
    };
    assert_eq!((runs.len(), found.omitted, found.candidates), (1, 1, 2));

    let elsewhere = reader.lookup("FFFF", &filter()).unwrap();
    assert!(matches!(&elsewhere.found, Found::Listed(runs) if runs.is_empty()));
    assert_eq!(
        elsewhere.elsewhere,
        vec![("f".repeat(32), "dellingr".to_owned())]
    );
    assert!(reader.lookup("", &filter()).is_err());
}

/// Every view prints a run by the shortest prefix that names it among all the
/// project's runs, those it hides, filters out or cuts off included.
#[test]
fn views_shorten_a_run_among_every_run_of_the_project() {
    use brokkr_bench_store::{Mark, MarkRequest};
    let path = scratch("short_ids");
    let named = |head: &str, bench: &str, commit: char, started: i64| {
        let mut doc = run(1, bench, commit, started, 100);
        doc.uuid = format!("{head}{}", "0".repeat(32 - head.len()));
        doc
    };
    let mut foreign = named("eeeeeeee1", "cat", 'a', 500);
    foreign.project = "dellingr".into();
    let a = named("aaaaaaaa1", "cat", 'a', 5_000);
    publish(
        &path,
        &[
            a.clone(),
            // Retired below, then one past the limit, then one of another
            // project, which shares nothing with this one's lookups.
            named("aaaaaaaa2", "old", 'c', 1_000),
            named("bbbbbbbbbb1", "cat", 'b', 4_000),
            named("bbbbbbbbbb2", "cat", 'c', 2_000),
            named("eeeeeeee2", "cat", 'c', 3_000),
            foreign,
        ],
    );
    evidence::open_store(&path)
        .unwrap()
        .mark(&MarkRequest {
            uuid: "d".repeat(32),
            project: "pbfhogg".into(),
            at_unix_ms: 1,
            hostname: "bygg".into(),
            mark: Mark::Retire {
                name: "old".into(),
                reason: "gone".into(),
            },
        })
        .unwrap();
    let reader = reader(&path);
    let listing = reader
        .table(&BenchFilter {
            limit: 3,
            ..filter()
        })
        .unwrap();
    let table = format_table(&listing.runs, &listing.marks, &listing.ids);
    let shown: Vec<&str> = table
        .lines()
        .skip(1)
        .map(|line| line.split(' ').next().unwrap())
        .collect();
    assert_eq!(shown, ["aaaaaaaa1", "bbbbbbbbbb1", "eeeeeeee"], "{table}");
    for (id, listed) in shown.iter().zip(&listing.runs) {
        let Found::One(found) = reader
            .lookup(&id.to_ascii_uppercase(), &filter())
            .unwrap()
            .found
        else {
            panic!("{id} names no one run");
        };
        assert_eq!(found.doc.uuid, listed.uuid);
    }

    let block = single(&reader, &a.uuid);
    assert!(block.contains("uuid        aaaaaaaa1\n"), "{block}");
    assert!(block.contains("brokkr sidecar aaaaaaaa1 ["), "{block}");
    assert!(!block.contains(&a.uuid), "{block}");

    // The listing of an ambiguous prefix tells its candidates apart.
    let several = reader.lookup("bbbbbbbb", &filter()).unwrap();
    let Found::Listed(runs) = &several.found else {
        panic!("two runs share it");
    };
    let table = format_table(runs, &several.marks, &several.ids);
    assert!(
        table.contains("bbbbbbbbbb1 ") && table.contains("bbbbbbbbbb2 "),
        "{table}"
    );
}

#[test]
fn the_single_view_shows_verdicts_children_records_and_the_hotpath_report() {
    let path = scratch("single");
    let mut doc = run(1, "cat", 'a', 1_762_000_000_000, 2_000);
    doc.iterations_requested = 2;
    doc.iterations = vec![
        iteration(3_000, Some(""), &serde_json::json!({"nodes": 10})),
        iteration(
            2_000,
            Some(""),
            &serde_json::json!({"nodes": 10, "hotpath": {"functions_timing": {"data": [
                {"name": "decode", "calls": 12, "avg": "2 ms", "total": "24 ms",
                 "percent_total": "40%", "p50": "1.8 ms", "p95": "3.0 ms", "p99": "3.8 ms"}
            ]}}}),
        ),
    ];
    let mut failed = run(2, "cat", 'a', 1_000, 100);
    failed.outcome = RunOutcome::Failed {
        reason: "exit 2".into(),
    };
    failed.build.artifact = None;
    failed.iterations[0].outcome = IterationOutcome::Failed {
        reason: "exit 2".into(),
    };
    failed.iterations[0].record = Some(
        serde_json::json!({"hotpath": {"nope": 1}})
            .as_object()
            .unwrap()
            .clone(),
    );
    publish(&path, &[doc.clone(), failed.clone()]);
    let reader = reader(&path);

    let shown = single(&reader, &doc.uuid);
    assert!(shown.contains("2025-11-01 12:26:40"), "{shown}");
    assert!(shown.contains("verdict     \"\""), "{shown}");
    assert!(
        shown.contains("2.000 ms (iteration 1, best of 2: 3.000 ms / 2.000 ms)"),
        "{shown}"
    );
    assert!(shown.contains("iteration 1 (result)"), "{shown}");
    assert!(
        shown.contains("exit 0  pbfhogg cat /data/denmark.osm.pbf"),
        "{shown}"
    );
    assert!(shown.contains("output truncated"), "{shown}");
    assert!(shown.contains("record      nodes = 10"), "{shown}");
    assert!(shown.contains("decode"), "{shown}");

    let shown = single(&reader, &failed.uuid);
    assert!(shown.contains("outcome     failed: exit 2"), "{shown}");
    assert!(
        shown.contains("hotpath = {\"nope\":1} (not a hotpath report brokkr can read)"),
        "{shown}"
    );

    let listing = reader.table(&filter()).unwrap();
    let table = format_table(&listing.runs, &listing.marks, &listing.ids);
    assert!(table.contains("failed"), "{table}");
    assert!(!table.contains("hidden"), "{table}");
    assert!(table.contains("2.000 ms"), "{table}");
    assert!(table.contains("verdict"), "{table}");
}

#[test]
fn param_keys_stay_on_one_line_in_all_views() {
    let path = scratch("multiline_params");
    let mut a = profiled(1, 'a', 1_000, 12, false);
    let mut b = profiled(2, 'b', 2_000, 20, false);
    let key = "A=1\nB=2\t\r";
    for doc in [&mut a, &mut b] {
        doc.params
            .insert("env".into(), param(false, &[(key, None)]));
    }
    publish(&path, &[a, b]);
    let listing = reader(&path).table(&filter()).unwrap();
    assert_eq!(listing.runs[0].params["env"].values[0].key, key);
    let table = format_table(&listing.runs, &listing.marks, &listing.ids);
    let (out, _) = compared(&path);
    let escaped = r"env=A=1\nB=2\t\r";
    assert_eq!(table.matches(escaped).count(), 2, "{table}");
    assert_eq!(out.matches(escaped).count(), 2, "{out}");
    let shown = single(&reader(&path), &listing.runs[0].uuid);
    assert!(shown.contains(escaped), "{shown}");
}

#[test]
fn captured_env_stays_on_one_line_in_all_views() {
    let path = scratch("multiline_env");
    let mut a = run(1, "cat", 'a', 1_000, 100);
    let mut b = run(2, "cat", 'b', 2_000, 100);
    let name = "BUILD\tLABEL";
    a.conditions.captured_env.insert(name.into(), "a\nb".into());
    b.conditions
        .captured_env
        .insert(name.into(), r"a\nb".into());
    publish(&path, &[a, b]);

    let reader = reader(&path);
    let listing = reader.table(&filter()).unwrap();
    let table = format_table(&listing.runs, &listing.marks, &listing.ids);
    assert_eq!(table.lines().count(), 3, "{table}");
    for (run, raw, escaped) in [
        (&listing.runs[0], r"a\nb", r"BUILD\tLABEL=a\\nb"),
        (&listing.runs[1], "a\nb", r"BUILD\tLABEL=a\nb"),
    ] {
        assert_eq!(run.captured_env[name], raw);
        assert!(table.contains(escaped), "{table}");
        let shown = single(&reader, &run.uuid);
        assert!(shown.contains(escaped), "{shown}");
    }
    let (out, _) = compared(&path);
    assert!(out.contains(r"env: BUILD\tLABEL=a\nb vs a\\nb"), "{out}");
}

#[test]
fn compare_pairs_the_latest_result_per_key_and_names_what_the_key_leaves_out() {
    let path = scratch("compare");
    // A: an older run, then the latest, published out of order.
    let a_old = run(1, "cat", 'a', 1_000, 1_000);
    let mut a_new = run(2, "cat", 'a', 2_000, 1_000);
    a_new.iterations[0] = iteration(1_000, None, &serde_json::json!({"nodes": 10}));
    a_new.build.lockfile = Some(brokkr_bench_store::Lockfile {
        source: brokkr_bench_store::LockSource::Seeded,
        digest: Some("11111111aaaaaaaaaaaaaaaaaaaaaaaa".into()),
    });
    let mut b = run(3, "cat", 'b', 3_000, 900);
    b.build.lockfile = Some(brokkr_bench_store::Lockfile {
        source: brokkr_bench_store::LockSource::Live,
        digest: Some("22222222aaaaaaaaaaaaaaaaaaaaaaaa".into()),
    });
    b.config = "[datasets.denmark]\nbbox = \"1,2,3,5\"\n".into();
    b.hostname = "other".into();
    b.iterations[0] = iteration(900, Some(""), &serde_json::json!({"nodes": 9}));
    // Never compared: a dirty run and a failed one at B.
    let mut dirty = run(4, "cat", 'b', 9_000, 1);
    dirty.dirty = true;
    let mut failed = run(5, "cat", 'b', 9_500, 1);
    failed.outcome = RunOutcome::Failed { reason: "x".into() };
    // One-sided: the same bench under a collection param.
    let mut scalar_vs_many = run(6, "inspect", 'a', 1_500, 100);
    scalar_vs_many.params = BTreeMap::from([("dataset".into(), param(true, &[("denmark", None)]))]);
    let inspect_b = run(7, "inspect", 'b', 1_600, 100);
    publish(
        &path,
        &[a_new, a_old, b, dirty, failed, scalar_vs_many, inspect_b],
    );
    let reader = reader(&path);
    let c = reader.compare_sides("aaaa", "bbbb", &filter()).unwrap();
    assert_eq!(
        c.b.len(),
        2,
        "dirty and failed runs never stand for a commit"
    );
    let out = compare(&c, "aaaa", "bbbb");
    // Three completed runs of `cat`, two of them at A: the walls are single
    // runs, and the rows with one run a side say nothing of it.
    assert!(
        out.contains(
            "1.000 ms  0.900 ms  -10.0%\n  newest single run under this key: A 1 of 2, B 1 of 1\n"
        ),
        "{out}"
    );
    assert_eq!(out.matches("newest single run").count(), 1, "{out}");
    assert!(!out.contains("--invocation"), "{out}");
    assert!(
        out.contains("config differs: datasets.denmark.bbox \"1,2,3,4\" -> \"1,2,3,5\""),
        "{out}"
    );
    assert!(out.contains("host: host bygg vs other"), "{out}");
    assert!(
        out.contains("root Cargo.lock differs: A 11111111 (seeded) -> B 22222222 (live)"),
        "{out}"
    );
    assert!(out.contains("verdict: nil -> \"\""), "{out}");
    assert!(out.contains("record: nodes 10 -> 9"), "{out}");
    assert!(
        out.contains(&format!(
            "latest inspect run on B, {}: dataset collection vs scalar",
            tailed(7)
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "latest inspect run on A, {}: dataset scalar vs collection",
            tailed(6)
        )),
        "{out}"
    );

    let capped = reader
        .compare_sides(
            "aaaa",
            "bbbb",
            &BenchFilter {
                limit: 1,
                ..filter()
            },
        )
        .unwrap();
    assert_eq!(capped.rows.len(), 1);
    assert!(capped.a.len() + capped.b.len() <= 2);
    let capped = compare(&capped, "aaaa", "bbbb");
    assert!(
        capped.contains("(2 more pairs not shown - raise --limit)"),
        "{capped}"
    );
    assert!(reader.compare_sides("", "bbbb", &filter()).is_err());
}

/// `child` ended at the marker `M`, timed to it when `stop` is given and as
/// an older brokkr stored it when not.
fn stopped(mut child: Child, stop: Option<i64>) -> Child {
    child.ending = ChildEnding::StopMarker {
        marker: "M".into(),
        stop: stop.map(|wall_us| StopWall {
            procedure: STOP_MARKER_V1.into(),
            wall_us,
            boot_us: None,
        }),
    };
    child
}

/// Walls to a stop marker that two brokkrs ended differently never pair, so
/// no change is shown between them, and each names the other whatever else
/// ran since.
#[test]
fn compare_refuses_to_pair_two_ways_of_ending_a_stopped_wall() {
    let path = scratch("stopped_apart");
    let measured = |id, commit, started, stop| {
        let mut doc = run(id, "cat", commit, started, 1_000);
        let child = &mut doc.iterations[0].children[0];
        child.measured = true;
        *child = stopped(child.clone(), stop);
        doc
    };
    let older = measured(1, 'a', 1_000, None);
    let newer = measured(2, 'b', 2_000, Some(900));
    let mut unrelated = measured(3, 'b', 3_000, Some(900));
    unrelated.params = BTreeMap::from([("dataset".into(), param(false, &[("planet", None)]))]);
    let uuid = newer.uuid.clone();
    publish(&path, &[older, newer, unrelated]);
    let sides = reader(&path).compare_sides("a", "b", &filter()).unwrap();
    assert_eq!(sides.rows.len(), 3);
    let out = compare(&sides, "a", "b");
    assert!(!out.contains('%'), "{out}");
    for line in [
        format!(
            "latest otherwise equal cat run on B, {}: the walls do not compare: the measured \
             call was stopped an older brokkr's way, or not at all here",
            tailed(2)
        ),
        format!(
            "latest otherwise equal cat run on A, {}: the walls do not compare: the measured \
             call was stopped as brokkr recognizes the marker (stop-marker-v1) here",
            tailed(1)
        ),
        format!(
            "latest cat run on A, {}: the walls do not compare",
            tailed(1)
        ),
    ] {
        assert!(out.contains(&line), "{line}\n{out}");
    }

    let shown = single(&reader(&path), &uuid);
    assert!(shown.contains("elapsed     0.900 ms"), "{shown}");
    assert!(
        shown.contains("0.980 ms  stopped at marker M, 0.900 ms to it"),
        "{shown}"
    );
}

/// A stopped call around the measured one is not in the result, so its
/// timing only gets a line under the pair.
#[test]
fn compare_names_unmeasured_calls_stopped_differently() {
    let path = scratch("stopped_around");
    let around = |id, commit, started, stop| {
        let mut doc = run(id, "cat", commit, started, 1_000);
        let children = &mut doc.iterations[0].children;
        children.push(stopped(children[0].clone(), stop));
        children[0].measured = true;
        doc
    };
    publish(
        &path,
        &[
            around(1, 'a', 1_000, None),
            around(2, 'b', 2_000, Some(900)),
        ],
    );
    let (out, _) = compared(&path);
    assert!(out.contains("+0.0%"), "{out}");
    assert!(
        out.contains(
            "unmeasured calls stopped differently: A an older brokkr's way -> B stop-marker-v1"
        ),
        "{out}"
    );
}

/// `run` as a `--hotpath` run whose one child captured `decode` with one
/// function of `calls` calls, and a second stage on A only.
fn profiled(uuid_tail: u8, commit: char, started: i64, calls: u64, extra: bool) -> RunDocument {
    let mut doc = run(uuid_tail, "cat", commit, started, 1_000);
    doc.measurement = Measurement::Hotpath;
    let report = |calls: u64| CaptureOutcome::Captured {
        report: serde_json::json!({"functions_timing": {"data": [
            {"name": "decode", "calls": calls, "avg": "2 ms", "total": "24 ms",
             "percent_total": "40%", "p50": "1.8 ms", "p95": "3.0 ms", "p99": "3.8 ms"}
        ]}}),
    };
    let base = doc.iterations[0].children[0].clone();
    let mut children = vec![Child {
        hotpath: Some(HotpathCapture {
            stage: "decode".into(),
            occurrence: 1,
            outcome: report(calls),
        }),
        ..base.clone()
    }];
    if extra {
        children.push(Child {
            hotpath: Some(HotpathCapture {
                stage: "write".into(),
                occurrence: 1,
                outcome: report(1),
            }),
            ..base
        });
    }
    doc.iterations[0].children = children;
    doc
}

/// A capture is shown on its child and rendered under its stage; a compare
/// of two profiled runs diffs the stage both hold and names the one only
/// one side holds; profiled and timing runs never pair. Every compared run
/// is read with its children.
#[test]
fn captures_render_per_stage_and_compare_by_stage() {
    let path = scratch("captures");
    let a = profiled(1, 'a', 1_000, 12, true);
    let b = profiled(2, 'b', 2_000, 20, false);
    let timing_b = run(3, "cat", 'b', 3_000, 900);
    publish(&path, &[a.clone(), b, timing_b]);
    let reader = reader(&path);

    let shown = single(&reader, &a.uuid);
    assert!(shown.contains("measured    hotpath (--hotpath)"), "{shown}");
    assert!(shown.contains("hotpath decode #1: captured"), "{shown}");
    assert!(shown.contains("hotpath write #1 (iteration 0)"), "{shown}");

    let c = reader.compare_sides("a", "b", &filter()).unwrap();
    assert!(
        !c.a[0].doc.iterations[0].children.is_empty(),
        "a profiled run is read with its children"
    );
    assert!(
        c.b.iter().all(|r| !r.doc.iterations[0].children.is_empty()),
        "a timing run too: its children's executables and page-cache preparations are named"
    );
    let out = compare(&c, "a", "b");
    assert!(out.contains("hotpath decode #1"), "{out}");
    assert!(
        out.contains("hotpath captures unpaired: write #1 on A only"),
        "{out}"
    );
    assert!(out.contains("measured timing vs hotpath"), "{out}");
}

#[test]
fn compare_explains_missing_hotpath_diffs_under_the_pair() {
    let path = scratch("missing_diffs");
    let mut a = profiled(1, 'a', 1_000, 12, true);
    let mut b = profiled(2, 'b', 2_000, 20, true);
    let threads = serde_json::json!({"threads": {"rss_bytes": "20 MB", "data": []}});
    for doc in [&mut a, &mut b] {
        let it = &mut doc.iterations[0];
        it.children[1].hotpath.as_mut().unwrap().outcome = CaptureOutcome::Captured {
            report: threads.clone(),
        };
        it.record
            .as_mut()
            .unwrap()
            .insert("hotpath".into(), threads.clone());
    }
    b.iterations[0].children[0]
        .hotpath
        .as_mut()
        .unwrap()
        .outcome = CaptureOutcome::Captured {
        report: serde_json::json!({"unknown": true}),
    };
    publish(&path, &[a, b]);
    let (out, _) = compared(&path);
    assert!(out.contains("hotpath decode #1: unreadable on B"), "{out}");
    assert!(
        out.contains("hotpath write #1: no function rows on A or B"),
        "{out}"
    );
    assert!(
        out.contains("record.hotpath: no function rows on A or B"),
        "{out}"
    );
}

#[test]
fn compare_distinguishes_unreadable_records_from_absent_reports() {
    let path = scratch("record_diffs");
    let mut a = run(1, "cat", 'a', 1_000, 900);
    let mut b = run(2, "cat", 'b', 2_000, 800);
    for doc in [&mut a, &mut b] {
        doc.iterations[0]
            .record
            .as_mut()
            .unwrap()
            .insert("hotpath".into(), serde_json::json!({}));
    }
    publish(&path, &[a, b, run(3, "cat", 'c', 3_000, 700)]);
    let (out, _) = compared(&path);
    assert!(out.contains("record.hotpath: unreadable on A"), "{out}");
    assert!(out.contains("record.hotpath: unreadable on B"), "{out}");
    let sides = reader(&path).compare_sides("c", "b", &filter()).unwrap();
    let out = compare(&sides, "c", "b");
    assert!(out.contains("record.hotpath: on B only"), "{out}");
}

#[test]
fn flag_additions_select_the_older_arm_even_when_placement_differs() {
    use brokkr_bench_store::{Placement, Rustflags};

    let path = scratch("flag-arms");
    let arm = |id, commit, token: &str, inherited: &str| {
        let mut doc = run(id, "cat", commit, i64::from(id) * 1000, 1000);
        doc.build.rustflags = Some(Rustflags {
            additions: vec![token.to_owned()],
            placement: Some(Placement::Env {
                key: "RUSTFLAGS".to_owned(),
                value: format!("{inherited} {token}"),
            }),
        });
        doc
    };
    publish(
        &path,
        &[
            arm(1, 'a', "-Copt-level=1", "-g"),
            arm(2, 'a', "-Copt-level=2", "-g"),
            arm(3, 'b', "-Copt-level=1", "-O"),
        ],
    );
    let reader = reader(&path);
    let sides = reader.compare_sides("a", "b", &filter()).unwrap();
    assert_eq!(sides.a.len(), 1);
    assert_eq!(sides.b.len(), 1);
    assert!(sides.rows[0].pointer.is_some());
    let out = compare(&sides, "a", "b");
    assert!(out.contains("different env, build or origin: A 1"), "{out}");
    let pointer = out.lines().find(|l| l.contains("older pair")).unwrap();
    assert!(pointer.contains("rustflags differ"), "{pointer}");
    assert!(!pointer.contains("opt-level=2"), "{pointer}");
}

#[test]
fn a_collapsed_arm_is_disclosed_and_an_equal_context_pair_pointed_at() {
    let path = scratch("arms");
    let with = |mut doc: RunDocument, value: &str| {
        doc.conditions
            .captured_env
            .insert("FEATURE".into(), value.into());
        doc
    };
    publish(
        &path,
        &[
            with(run(5, "cat", 'a', 500, 1_500), "0"),
            with(run(1, "cat", 'a', 1_000, 1_000), "0"),
            with(run(2, "cat", 'a', 2_000, 1_100), "1"),
            with(run(3, "cat", 'b', 1_500, 1_200), "1"),
            with(run(4, "cat", 'b', 2_500, 900), "0"),
        ],
    );
    let reader = reader(&path);
    let sides = reader.compare_sides("a", "b", &filter()).unwrap();
    let (older_a, older_b) = sides.rows[0].pointer.as_ref().unwrap();
    assert_eq!(
        (older_a.doc.started_unix_ms, older_b.doc.started_unix_ms),
        (2_000, 1_500)
    );
    let out = compare(&sides, "a", "b");
    assert!(out.contains("env: FEATURE=1 vs 0"), "{out}");
    assert!(
        out.contains(
            "other runs under this key with a different env, build or origin: A 2 (newest"
        ),
        "{out}"
    );
    // The pair whose older run is newest among equal-context pairs: A run 1
    // (1000) with B run 4 (2500) against A run 2 (2000) with B run 3 (1500).
    assert!(
        out.contains(&format!(
            "older pair with equal captured env and requested build: {} vs {}",
            tailed(2),
            tailed(3)
        )),
        "{out}"
    );

    // Within the query: --env FEATURE=0 leaves only the off arm on both sides.
    let filtered = reader
        .compare_sides(
            "a",
            "b",
            &BenchFilter {
                env: vec![("FEATURE".into(), "0".into())],
                ..filter()
            },
        )
        .unwrap();
    let out = compare(&filtered, "a", "b");
    assert!(!out.contains("older pair"), "{out}");
    assert!(!out.contains("other runs"), "{out}");
}

fn imported(mut doc: RunDocument, resolved: bool) -> RunDocument {
    doc.brokkr_version = "legacy-import (results.db)".into();
    doc.iterations[0].record.as_mut().unwrap().insert(
        "legacy".into(),
        serde_json::json!({ "commit_resolved": resolved }),
    );
    doc
}

/// Commits a and b compared over one key: the output, and the start of each
/// run the older pair names.
fn compared(path: &std::path::Path) -> (String, Option<(i64, i64)>) {
    let sides = reader(path).compare_sides("a", "b", &filter()).unwrap();
    assert_eq!(sides.rows.len(), 1);
    let pointed = sides.rows[0]
        .pointer
        .as_ref()
        .map(|(a, b)| (a.doc.started_unix_ms, b.doc.started_unix_ms));
    (compare(&sides, "a", "b"), pointed)
}

fn pointer(out: &str) -> &str {
    out.lines()
        .find(|l| l.contains("older pair"))
        .unwrap_or_else(|| panic!("{out}"))
}

/// An imported run and a script bench's pair when a rename joins their names
/// and their params agree. The comparison says so, and points at the newest
/// pair one harness made.
#[test]
fn an_imported_run_pairs_with_a_script_run_and_the_comparison_says_so() {
    use brokkr_bench_store::{Mark, MarkRequest};
    let path = scratch("imported_pairs");
    publish(
        &path,
        &[
            imported(run(1, "legacy-cat", 'a', 1_000, 100), false),
            imported(run(2, "legacy-cat", 'b', 1_100, 100), true),
        ],
    );
    evidence::open_store(&path)
        .unwrap()
        .mark(&MarkRequest {
            uuid: "e".repeat(32),
            project: "pbfhogg".into(),
            at_unix_ms: 1_762_000_000_000,
            hostname: "plantasjen".into(),
            mark: Mark::Rename {
                from: "legacy-cat".into(),
                to: "cat".into(),
            },
        })
        .unwrap();
    let (out, pointed) = compared(&path);
    assert!(!out.contains("brokkr differs"), "{out}");
    assert_eq!(pointed, None);

    // The newest pair crosses harnesses; the imported pair is pointed at.
    publish(&path, &[run(3, "cat", 'a', 2_000, 150)]);
    let (out, pointed) = compared(&path);
    assert_eq!(pointed, Some((1_000, 1_100)));
    assert!(
        out.contains("  brokkr differs: A 0.1.0 -> B legacy-import (results.db)\n"),
        "{out}"
    );
    assert!(out.contains("build or origin: A 1 (newest"), "{out}");
    let line = pointer(&out);
    assert!(line.contains("requested build, both imported: "), "{line}");
    assert!(line.contains(", +0.0%)"), "{line}");
    assert!(line.contains("; imported commit on A"), "{line}");
    assert!(!line.contains("imported commit on B"), "{line}");
    assert!(!line.contains("brokkr differs"), "{line}");

    // A script pair of two builds: the pointer names its own harness.
    let mut other = run(4, "cat", 'b', 3_000, 140);
    other.build.features.push("extra".into());
    publish(&path, &[other]);
    let (out, pointed) = compared(&path);
    assert_eq!(pointed, Some((1_000, 1_100)));
    assert!(!out.contains("brokkr differs"), "{out}");
    assert!(pointer(&out).contains(", both imported: "), "{out}");

    // Back across harnesses, with a script pair to point at.
    let late = imported(run(5, "cat", 'b', 4_000, 100), true);
    publish(&path, &[run(6, "cat", 'b', 2_500, 145), late]);
    let (out, pointed) = compared(&path);
    assert_eq!(pointed, Some((2_000, 2_500)));
    assert!(pointer(&out).contains(", both script runs: "), "{out}");
}

/// Whole database rows in two imported records: the metric that moved is
/// shown and the ids of the old rows are only counted. The full uuids of the
/// pair follow whenever part of a difference is left out, and not otherwise.
#[test]
fn a_comparison_bounds_its_values_and_names_the_runs_it_read() {
    let path = scratch("bounded_values");
    let with = |id: u8, commit: char, nodes: i64| {
        let mut doc = imported(run(id, "cat", commit, i64::from(id) * 1_000, 100), true);
        let row = |key: String, value: i64| {
            serde_json::json!({"key": key, "run_id": id, "value_int": value,
                "value_real": null, "value_text": null})
        };
        let mut kv: Vec<_> = (0..50).map(|i| row(format!("edges_{i:02}"), 5)).collect();
        kv.push(row("nodes".into(), nodes));
        let record = doc.iterations[0].record.as_mut().unwrap();
        record.insert("legacy".into(), serde_json::json!({ "kv": kv }));
        doc
    };
    let docs = [with(1, 'a', 100), with(2, 'b', 90)];
    publish(&path, &docs);
    let (out, _) = compared(&path);
    assert!(
        out.contains(
            "\n  record: legacy.kv.nodes.value_int 100 -> 90, old row ids differ (51)\n  shown in \
             part"
        ),
        "{out}"
    );
    for doc in &docs {
        assert!(out.contains(&doc.uuid), "{out}");
    }

    // An edited script: one line, and neither version printed whole.
    let path = scratch("bounded_script");
    let script = |id: u8, commit: char, n: u32| {
        let mut doc = run(id, "cat", commit, i64::from(id) * 1_000, 100);
        doc.config = format!(
            "[script]\nsource = '''\n{}local n = {n}\n{}'''\n",
            "-- before\n".repeat(200),
            "-- after\n".repeat(200)
        );
        doc
    };
    let docs = [script(3, 'a', 1), script(4, 'b', 2)];
    publish(&path, &docs);
    let (out, _) = compared(&path);
    let line = out.lines().find(|l| l.contains("config differs")).unwrap();
    assert!(
        line.contains("local n = 1") && line.contains("local n = 2"),
        "{line}"
    );
    assert!(line.len() < 220, "{line}");
    assert!(out.contains(&docs[1].uuid), "{out}");

    // A short value is whole, and nothing more is said.
    let path = scratch("whole_values");
    let mut a = run(5, "cat", 'a', 1_000, 100);
    a.config = "[datasets.denmark]\nbbox = \"1,2,3,5\"\n".into();
    publish(&path, &[a, run(6, "cat", 'b', 2_000, 100)]);
    let (out, _) = compared(&path);
    assert!(out.contains("bbox \"1,2,3,5\" -> \"1,2,3,4\"\n"), "{out}");
    assert!(!out.contains("shown in part"), "{out}");
}

/// A version difference is named without making an arm, and an imported run
/// is an arm of its own even with a script run's env and build.
#[test]
fn an_older_pair_never_crosses_origins_but_may_cross_versions() {
    // Two brokkr versions are one arm, and the version is still named.
    let path = scratch("version_pairs");
    let mut newer = run(6, "cat", 'b', 2_000, 100);
    newer.brokkr_version = "0.2.0".into();
    let old = run(5, "cat", 'b', 1_500, 100);
    publish(&path, &[run(7, "cat", 'a', 1_000, 100), old, newer]);
    let (out, pointed) = compared(&path);
    assert_eq!(pointed, None);
    assert!(
        out.contains("  brokkr differs: A 0.1.0 -> B 0.2.0\n"),
        "{out}"
    );
    assert!(!out.contains("other runs"), "{out}");

    // The only run like B's in env and build is imported: counted, and never
    // pointed at.
    let path = scratch("cross_pairs");
    let mut other = run(9, "cat", 'a', 1_500, 100);
    other.build.features.push("extra".into());
    let old = imported(run(8, "cat", 'a', 1_000, 100), true);
    publish(&path, &[old, other, run(10, "cat", 'b', 2_000, 100)]);
    let (out, pointed) = compared(&path);
    assert!(out.contains("build or origin: A 1 (newest"), "{out}");
    assert_eq!(pointed, None);

    // A pointed pair names its own version difference.
    let mut newer = run(11, "cat", 'a', 1_600, 100);
    newer.brokkr_version = "0.2.0".into();
    newer.build.features.push("other".into());
    let mut like = run(12, "cat", 'b', 1_700, 100);
    like.build.features.push("other".into());
    let mut latest = run(13, "cat", 'a', 1_800, 100);
    latest.build.features.push("extra".into());
    publish(&path, &[newer, like, latest]);
    let (out, pointed) = compared(&path);
    assert_eq!(pointed, Some((1_600, 1_700)));
    assert!(
        pointer(&out).contains("; brokkr differs: A 0.2.0 -> B 0.1.0"),
        "{out}"
    );
}

/// Runs stored under an earlier name list, filter, pair and compare as the
/// chain's end, each view disclosing the name it was stored as.
#[test]
fn a_renamed_bench_lists_filters_and_pairs_as_its_new_name() {
    use brokkr_bench_store::{Mark, MarkRequest};
    // Renaming onto a name with runs is refused, so `concat`'s run is
    // published after the rename, joining the renamed history.
    let path = scratch("renamed");
    let old = run(1, "cat", 'a', 1_000, 100);
    publish(&path, std::slice::from_ref(&old));
    evidence::open_store(&path)
        .unwrap()
        .mark(&MarkRequest {
            uuid: "e".repeat(32),
            project: "pbfhogg".into(),
            at_unix_ms: 1_762_000_000_000,
            hostname: "bygg".into(),
            mark: Mark::Rename {
                from: "cat".into(),
                to: "concat".into(),
            },
        })
        .unwrap();
    publish(&path, &[run(2, "concat", 'b', 2_000, 90)]);
    let reader = reader(&path);

    let listing = reader
        .table(&BenchFilter {
            bench: Some("concat".into()),
            ..filter()
        })
        .unwrap();
    assert_eq!(listing.runs.len(), 2);
    let table = format_table(&listing.runs, &listing.marks, &listing.ids);
    assert!(table.contains("concat (as cat)"), "{table}");

    let shown = single(&reader, &old.uuid);
    assert!(
        shown.contains("concat (stored as cat; project pbfhogg)"),
        "{shown}"
    );

    let out = compare(
        &reader.compare_sides("a", "b", &filter()).unwrap(),
        "a",
        "b",
    );
    assert_eq!(
        out.lines().filter(|l| l.starts_with("concat")).count(),
        1,
        "{out}"
    );
    assert!(out.contains("stored as: A cat, B concat"), "{out}");
    assert!(out.contains("-10.0%"), "{out}");
}

/// A retired bench's runs leave the table and the comparison, come back
/// marked under `--hidden`, and a uuid lookup shows one marked regardless.
#[test]
fn a_retired_bench_is_hidden_until_asked_for_and_marked_when_shown() {
    use brokkr_bench_store::{Mark, MarkRequest};
    let path = scratch("retired");
    let old = run(1, "old", 'a', 1_000, 100);
    publish(
        &path,
        &[
            old.clone(),
            run(2, "old", 'b', 2_000, 90),
            run(3, "cat", 'a', 3_000, 100),
        ],
    );
    evidence::open_store(&path)
        .unwrap()
        .mark(&MarkRequest {
            uuid: "e".repeat(32),
            project: "pbfhogg".into(),
            at_unix_ms: 1_762_000_000_000,
            hostname: "bygg".into(),
            mark: Mark::Retire {
                name: "old".into(),
                reason: "replaced by cat".into(),
            },
        })
        .unwrap();
    let reader = reader(&path);
    let hidden = BenchFilter {
        hidden: true,
        ..filter()
    };

    let listing = reader.table(&filter()).unwrap();
    assert_eq!(benches(&listing.runs), vec![("cat".into(), 3_000)]);
    let listing = reader.table(&hidden).unwrap();
    assert_eq!(listing.runs.len(), 3);
    let table = format_table(&listing.runs, &listing.marks, &listing.ids);
    assert!(table.lines().next().unwrap().ends_with("hidden"), "{table}");
    assert!(table.contains("retired"), "{table}");

    let c = reader.compare_sides("a", "b", &filter()).unwrap();
    assert!(c.a.iter().chain(&c.b).all(|r| r.doc.bench == "cat"));
    let out = compare(&reader.compare_sides("a", "b", &hidden).unwrap(), "a", "b");
    assert!(
        out.contains(&format!(
            "hidden on A, {}: retired at 2025-11-01 12:26:40 on bygg: replaced by cat (mark eeeeeeee)",
            tailed(1)
        )),
        "{out}"
    );
    assert!(out.contains("hidden on B"), "{out}");

    let shown = single(&reader, &old.uuid);
    assert!(
        shown.contains("hidden      retired at 2025-11-01 12:26:40 on bygg: replaced by cat"),
        "{shown}"
    );
}

#[test]
fn pinned_answers_must_repeat_both_watermarks_and_the_mark_view() {
    let first = brokkr_bench_store::Selection {
        uuids: vec![],
        revision: Default::default(),
        marks: Default::default(),
    };
    let mut next = first.clone();
    next.revision.runs += 1;
    assert!(super::check_snapshot(&first, &next).is_err());
    next.revision = first.revision;
    next.revision.marks += 1;
    assert!(super::check_snapshot(&first, &next).is_err());
    next.revision = first.revision;
    next.marks.renames.insert("old".into(), "new".into());
    assert!(super::check_snapshot(&first, &next).is_err());
}

/// One measured cell of a three-round, two-competitor, one-build invocation.
fn rounds_cell(tail: u8, invocation: &str, competitor: u32, round: u32, wall: i64) -> RunDocument {
    use brokkr_bench_store::{Axis, Phase, Plan, Schedule, Slot, position};
    let mut doc = run(tail, "vs", 'a', 1_000 + i64::from(tail), wall);
    doc.schedule = Some(Schedule {
        invocation: invocation.into(),
        plan: Plan {
            axis: Axis::Param {
                name: "tool".into(),
            },
            competitors: vec!["pbfhogg".into(), "osmium".into()],
            workloads: vec![String::new()],
            rounds: 3,
            builds: vec![vec![0, 0]],
        },
        slot: Slot {
            workload: 0,
            competitor,
            round,
            position: position(competitor, 2, round),
        },
        phase: Phase::Measure,
    });
    doc
}

/// An invocation starting with `ab` that lacks osmium's third round.
fn rounds_runs() -> [RunDocument; 5] {
    let id = format!("{}{}", "ab", "0".repeat(30));
    let mut runs = [
        rounds_cell(1, &id, 0, 0, 1_000),
        rounds_cell(2, &id, 1, 0, 2_000),
        rounds_cell(3, &id, 1, 1, 2_200),
        rounds_cell(4, &id, 0, 1, 1_100),
        rounds_cell(5, &id, 0, 2, 3_000),
    ];
    // The first round counts only toward pbfhogg's median. Pairing
    // compacted rows would compare round two's zero with the wrong 3.
    for (run, kv) in runs.iter_mut().zip([
        serde_json::json!({"bytes": 3}),
        serde_json::json!({"bytes": "12"}),
        serde_json::json!({"bytes": 0}),
        serde_json::json!({"bytes": 1.25}),
        serde_json::json!({}),
    ]) {
        run.iterations[0].record = Some(serde_json::Map::from_iter([("kv".into(), kv)]));
    }
    runs
}

#[test]
fn metric_summary_keeps_wide_integer_signs_and_reports_float_overflow() {
    let path = scratch("metric-range");
    let mut runs = rounds_runs();
    let n = 1_u64 << 53;
    for (run, (wide, huge)) in
        runs.iter_mut()
            .zip([(n, -1e308), (n + 1, 1e308), (n + 2, -1e308), (n, 1e308)])
    {
        let kv = serde_json::json!({"wide": wide, "huge": huge});
        run.iterations[0].record = Some(serde_json::Map::from_iter([("kv".into(), kv)]));
    }
    publish(&path, &runs);
    let reader = reader(&path);
    let metric = |name| {
        let listing = reader.invocation("ab", Some(name)).unwrap();
        super::format_rounds("ab", &listing)
    };
    let wide = metric("wide");
    assert!(wide.contains("median 9007199254740993.5 of 2"), "{wide}");
    assert!(
        wide.contains("higher in 2, tied in 0 of 2 paired rounds, median paired difference +1.5"),
        "{wide}"
    );
    let huge = metric("huge");
    assert!(
        huge.contains("lower in 1, higher in 1, tied in 0 of 2 paired rounds"),
        "{huge}"
    );
    assert!(
        huge.contains("median paired difference unavailable"),
        "{huge}"
    );
    assert!(!huge.contains("NaN"), "{huge}");
}

/// A row says how many runs its newest was picked from, on one side or both,
/// and names the invocations that measured both sides' commits in the shown
/// runs' contexts, by their newest cell.
#[test]
fn compare_says_its_walls_are_single_runs_and_names_the_invocations_behind_them() {
    use brokkr_bench_store::Axis;
    // Competitor 0 is commit a, competitor 1 commit b with a feature a lacks.
    let cell = |tail: u8, invocation: char, workload: u32, competitor: u32, start, wall| {
        let id = invocation.to_string().repeat(32);
        let mut doc = rounds_cell(tail, &id, competitor, 0, wall);
        doc.started_unix_ms = start;
        let schedule = doc.schedule.as_mut().unwrap();
        schedule.slot.workload = workload;
        schedule.plan.axis = Axis::Build;
        schedule.plan.competitors = vec!["left".into(), "right".into()];
        schedule.plan.workloads = vec!["one".into(), "two".into()];
        schedule.plan.builds = vec![vec![0, 1]; 2];
        if competitor == 1 {
            doc.commit = "b".repeat(40);
            doc.build.features.push("fast".into());
        }
        doc
    };
    let env = |mut doc: RunDocument| {
        doc.conditions
            .captured_env
            .insert("FEATURE".into(), "1".into());
        doc
    };
    let path = scratch("single_runs");
    publish(
        &path,
        &[
            cell(1, 'c', 0, 0, 100, 1_000),
            cell(2, 'c', 0, 1, 500, 3_000),
            // Only the commit a cell of this one was stored.
            cell(3, 'd', 0, 0, 200, 1_000),
            // Another arm's invocation.
            env(cell(4, 'e', 0, 0, 150, 1_000)),
            env(cell(5, 'e', 0, 1, 160, 1_000)),
            // Its cells are of two workloads.
            cell(6, '9', 0, 0, 110, 1_000),
            cell(7, '9', 1, 1, 120, 1_000),
            // Named once for its two workloads, and after `c`, whose newest
            // cell is newer though its oldest is older.
            cell(8, 'f', 0, 0, 300, 1_000),
            cell(9, 'f', 0, 1, 400, 1_000),
            cell(10, 'f', 1, 0, 310, 1_500),
            cell(11, 'f', 1, 1, 320, 1_000),
        ],
    );
    let (out, _) = compared(&path);
    assert!(
        out.contains(
            "  1.500 ms  3.000 ms  +100.0%\n  newest single run under this key: A 1 of 6, B 1 \
             of 5\n  recent --rounds invocations with results on both sides (brokkr results \
             --invocation ID): cccccccc, ffffffff\n"
        ),
        "{out}"
    );
    assert!(out.contains("build or origin: A 1 (newest"), "{out}");

    // What the line names is a summary with the medians.
    let listing = reader(&path).invocation("cccccccc", None).unwrap();
    let summary = super::format_rounds("cccccccc", &listing);
    assert!(summary.starts_with("invocation cccccccc: "), "{summary}");
    for median in ["left: median 1.000 ms of 1", "right: median 3.000 ms of 1"] {
        assert!(summary.contains(median), "{summary}");
    }

    // One commit on both sides is no comparison an invocation made.
    let same = reader(&path).compare_sides("a", "aa", &filter()).unwrap();
    let out = compare(&same, "a", "aa");
    assert!(out.contains("A 1 of 6, B 1 of 6"), "{out}");
    assert!(!out.contains("--invocation"), "{out}");

    // Both disclosures hold for a side with nothing to pair with.
    for (a, b, count, others) in [
        ("a", "f", "A 1 of 6", "A 1 (newest"),
        ("f", "b", "B 1 of 5", "B 1 (newest"),
    ] {
        let alone = reader(&path).compare_sides(a, b, &filter()).unwrap();
        let out = compare(&alone, a, b);
        assert!(
            out.contains(&format!("\n  newest single run under this key: {count}\n")),
            "{out}"
        );
        assert!(
            out.contains(&format!("env, build or origin: {others}")),
            "{out}"
        );
        assert!(!out.contains("--invocation"), "{out}");
    }

    // One run a side has no others to mention. More invocations than the
    // line names are counted.
    let path = scratch("many_invocations");
    let docs: Vec<RunDocument> = "76543210"
        .chars()
        .zip(0u8..)
        .flat_map(|(id, n)| {
            let start = i64::from(n) * 10;
            [
                cell(2 * n, id, 0, 0, start, 1_000),
                cell(2 * n + 1, id, 0, 1, start + 1, 1_000),
            ]
        })
        .collect();
    publish(&path, &docs[..2]);
    let (out, _) = compared(&path);
    assert!(!out.contains("newest single run"), "{out}");
    assert!(!out.contains("--invocation"), "{out}");
    publish(&path, &docs[2..]);
    let (out, _) = compared(&path);
    let line = out.lines().find(|l| l.contains("--invocation")).unwrap();
    assert!(
        line.ends_with("ID): 00000000, 11111111, 22222222, 33333333, 44444444, 55555555, +2 more"),
        "{line}"
    );
}

/// An invocation's short form is lengthened past another invocation's id,
/// and not past its own cells.
#[test]
fn an_invocation_is_shortened_among_the_projects_invocations() {
    let path = scratch("short_invocations");
    let long = "c".repeat(32);
    let near = format!("{}{}", "c".repeat(9), "0".repeat(23));
    let mut docs = Vec::new();
    for (tail, id, competitor, round) in [
        (1, &long, 0, 0),
        (2, &long, 1, 0),
        (3, &long, 0, 1),
        (4, &near, 0, 0),
    ] {
        docs.push(rounds_cell(tail, id, competitor, round, 1_000));
    }
    docs[1].commit = "b".repeat(40);
    docs[3].commit = "e".repeat(40);
    publish(&path, &docs[..3]);
    let shown = || {
        let (out, _) = compared(&path);
        let line = out.lines().find(|l| l.contains("--invocation")).unwrap();
        let named = line.rsplit(' ').next().unwrap().to_owned();
        let listing = reader(&path).invocation(&long, None).unwrap();
        let summary = super::format_rounds(&long, &listing);
        assert!(
            summary.starts_with(&format!("invocation {named}: ")),
            "{summary}"
        );
        named
    };
    assert_eq!(shown(), "cccccccc");
    publish(&path, &docs[3..]);
    assert_eq!(shown(), "cccccccccc");
}

/// A `--rounds` invocation's summary: each competitor's median, the
/// per-round signs against the first over the rounds both hold, and the
/// slots with no run named absent; a second invocation sharing the prefix
/// asks for more digits.
#[test]
fn an_invocation_summary_pairs_rounds_and_names_what_is_missing() {
    let path = scratch("rounds");
    publish(&path, &rounds_runs());
    let reader = reader(&path);
    let summary = |metric| {
        let listing = reader.invocation("ab", metric).unwrap();
        super::format_rounds("ab", &listing)
    };
    let out = summary(None);
    assert!(
        out.contains("3 rounds of 2 competitors by param tool, 1 workload"),
        "{out}"
    );
    assert!(
        out.contains("pbfhogg: median 1.100 ms of 3, 3 planned"),
        "{out}"
    );
    assert!(
        out.contains("osmium: median 2.100 ms of 2, 3 planned"),
        "{out}"
    );
    assert!(
        out.contains("osmium against pbfhogg: faster in 0, slower in 2, tied in 0 of 2 paired rounds, median paired difference +1.050 ms"),
        "{out}"
    );
    assert!(out.contains("osmium round 3: absent"), "{out}");

    let out = summary(Some("bytes"));
    for expected in [
        "metric: record.kv.bytes",
        "pbfhogg: median 2.125 of 2, 3 planned",
        "osmium: median 0 of 1, 3 planned",
        "lower in 1, higher in 0, tied in 0 of 1 paired rounds, median paired difference -1.25",
        "pbfhogg round 3: missing kv.bytes",
        "osmium round 1: non-numeric kv.bytes",
        "osmium round 3: absent",
    ] {
        assert!(out.contains(expected), "{expected} in {out}");
    }
    assert!(!out.contains(" ms"), "{out}");

    evidence::open_store(&path)
        .unwrap()
        .mark(&brokkr_bench_store::MarkRequest {
            uuid: "e".repeat(32),
            project: "pbfhogg".into(),
            at_unix_ms: 1_762_000_000_000,
            hostname: "bygg".into(),
            mark: brokkr_bench_store::Mark::Rename {
                from: "vs".into(),
                to: "duel".into(),
            },
        })
        .unwrap();
    let renamed = summary(None);
    assert_eq!(renamed.matches("duel (as vs)").count(), 1);

    let other = format!("{}{}", "ab", "1".repeat(30));
    publish(&path, &[rounds_cell(6, &other, 0, 0, 1_000)]);
    let out = summary(None);
    assert_eq!(out.matches("duel (as vs)").count(), 2);
    assert!(
        out.starts_with("2 --rounds invocations start with ab"),
        "{out}"
    );
}

/// Every run of an answer belongs to the invocation asked for, the cells of
/// one build come from one snapshot, and a competitor names the commit of
/// each of its builds.
#[test]
fn an_invocation_holds_its_runs_to_their_invocation_and_build() {
    let path = scratch("rounds_builds");
    publish(&path, &rounds_runs());
    let mut cells = reader(&path).invocation("ab", None).unwrap();
    let one = &mut cells.runs[..1];
    super::check_invocation("AB", one).unwrap();
    assert!(super::check_invocation("cd", one).is_err());
    let scheduled = one[0].scheduled.take();
    assert!(super::check_invocation("ab", one).is_err());
    one[0].scheduled = scheduled;

    let original = cells.runs[0].clone();
    for field in ["commit", "checkout", "dirty"] {
        let run = &mut cells.runs[0];
        match field {
            "commit" => run.commit = "b".repeat(40),
            "checkout" => run.checkout.push_str("-other"),
            _ => run.dirty = true,
        }
        let out = super::format_rounds("ab", &cells);
        assert!(out.contains("record different builds"), "{out}");
        cells.runs[0] = original.clone();
    }

    // The same artifact can come from different commits on separate builds.
    cells.plans.as_mut().unwrap().shown.builds[0][1] = 1;
    for run in &mut cells.runs {
        if run.scheduled.as_ref().unwrap().slot.competitor == 1 {
            run.commit = "b".repeat(40);
        }
    }
    let out = super::format_rounds("ab", &cells);
    assert!(out.contains("osmium against pbfhogg"), "{out}");
    let short = |digit: &str| digit.repeat(brokkr_provenance::SHORT_HASH_LEN);
    assert!(
        out.contains(&format!(
            "competitor 2: osmium, build 2 at {}\n",
            short("b")
        )),
        "{out}"
    );

    // One competitor's builds from two commits: each commit names its build.
    let plan = &mut cells.plans.as_mut().unwrap().shown;
    plan.workloads = vec!["small".into(), "large".into()];
    plan.builds = vec![vec![0, 1], vec![0, 2]];
    for run in &mut cells.runs {
        let slot = &mut run.scheduled.as_mut().unwrap().slot;
        if slot.competitor == 1 && slot.round == 1 {
            slot.workload = 1;
            run.commit = "c".repeat(40);
        }
    }
    let out = super::format_rounds("ab", &cells);
    let both = format!(
        "osmium, at {} (build 2), {} (build 3)",
        short("b"),
        short("c")
    );
    assert!(out.contains(&both), "{out}");
    assert!(
        out.contains(&format!("competitor 1: pbfhogg, at {}\n", short("a"))),
        "{out}"
    );
}

/// Runs of one invocation are held to one plan by what the plans say: two
/// spellings of it are one plan, a plan of its own is refused, and a slot
/// the plan has no place for is too. The first contradiction met is the one
/// named. A cell ranks on its measured call.
#[test]
fn an_invocation_holds_its_runs_to_one_plan() {
    let path = scratch("rounds_plans");
    let mut runs = rounds_runs();
    for (run, wall) in runs.iter_mut().zip([10, 40, 60, 20, 90]) {
        run.iterations[0].children[0].measured = true;
        run.iterations[0].children[0].wall_us = wall;
    }
    publish(&path, &runs);
    let summary = || {
        let cells = reader(&path).invocation("ab", None).unwrap();
        super::format_rounds("ab", &cells)
    };
    let same = summary();
    assert!(
        same.contains("median 0.020 ms of 3") && same.contains("median 0.050 ms of 2"),
        "{same}"
    );

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "INSERT INTO plans (text) SELECT json_set(json_remove(text, '$.axis'),
             '$.axis', json_extract(text, '$.axis')) FROM plans;
         UPDATE runs SET plan = 2 WHERE id = 3;",
    )
    .unwrap();
    assert_eq!(summary(), same);

    conn.execute_batch("UPDATE plans SET text = json_set(text, '$.rounds', 4) WHERE id = 2")
        .unwrap();
    let out = summary();
    assert!(out.contains("its runs disagree on the plan"), "{out}");
    // Read newest first, so runs 5 and 4 in one slot are met before run 3.
    conn.execute_batch(
        "CREATE TEMP TABLE kept AS SELECT schedule FROM runs WHERE id = 4;
         UPDATE runs SET schedule = (SELECT schedule FROM runs WHERE id = 5) WHERE id = 4;",
    )
    .unwrap();
    let out = summary();
    assert!(out.contains("one slot is stored twice"), "{out}");
    conn.execute_batch("UPDATE runs SET schedule = (SELECT schedule FROM kept) WHERE id = 4")
        .unwrap();

    conn.execute_batch(
        "UPDATE runs SET plan = 1;
         UPDATE runs SET schedule = json_set(schedule, '$.slot.round', 3, '$.slot.position', 0)
             WHERE id = 3;",
    )
    .unwrap();
    drop(conn);
    let out = summary();
    assert!(out.contains("lies outside the plan"), "{out}");
}

/// Trimmed cells compare with each other and never with untrimmed ones.
#[test]
fn an_invocation_compares_no_trimmed_cell_with_an_untrimmed_one() {
    let mut runs = rounds_runs();
    let trimmed = scratch("rounds_trim");
    for (index, doc) in runs.iter_mut().enumerate() {
        if index != 3 {
            doc.iterations[0].reset = Some(trimmed_reset());
        }
    }
    publish(&trimmed, &runs);
    runs[3].iterations[0].reset = Some(trimmed_reset());
    let all = scratch("rounds_all_trim");
    publish(&all, &runs);
    for metric in [None, Some("bytes")] {
        let summary =
            |path| super::format_rounds("ab", &reader(path).invocation("ab", metric).unwrap());
        let out = summary(&trimmed);
        assert!(out.contains("none are compared"), "{out}");
        let out = summary(&all);
        assert!(out.contains("osmium against pbfhogg"), "{out}");
    }
}

#[test]
fn the_json_view_names_the_result_iteration_and_each_childs_peaks() {
    let path = scratch("json");
    let mut doc = run(1, "cat", 'a', 1_000, 300);
    doc.iterations_requested = 2;
    let mut fast = iteration(200, None, &serde_json::json!({"nodes": 10}));
    let sample = |rss_kb, vm_hwm_kb| {
        let zeros: serde_json::Map<String, serde_json::Value> = brokkr_bench_store::Sample::COLUMNS
            .iter()
            .map(|c| ((*c).to_owned(), serde_json::json!(0)))
            .collect();
        let mut s: brokkr_bench_store::Sample = serde_json::from_value(zeros.into()).unwrap();
        s.rss_kb = rss_kb;
        s.vm_hwm_kb = vm_hwm_kb;
        s
    };
    fast.children[0].evidence.samples = vec![sample(500, 600), sample(900, 950)];
    fast.children[0].ending = ChildEnding::Exited { code: 3 };
    doc.iterations.push(fast);
    publish(&path, &[doc, run(2, "cat", 'a', 2_000, 100)]);
    let reader = reader(&path);

    let out: serde_json::Value = serde_json::from_str(
        &super::run_json(&reader, "000000000000abcd0000000000000001").unwrap(),
    )
    .unwrap();
    assert_eq!(out["schema"], "brokkr-results-run");
    assert_eq!(out["version"], 1);
    assert_eq!(out["bench"], "cat");
    assert_eq!(out["result"]["iteration"], 1);
    assert_eq!(out["result"]["wall_us"], 200);
    assert_eq!(out["result"]["wall_of"], "block");
    assert_eq!(out["iterations"][0]["result"], false);
    assert_eq!(out["iterations"][1]["result"], true);
    assert_eq!(out["iterations"][1]["record"]["nodes"], 10);
    let child = &out["iterations"][1]["children"][0];
    assert_eq!(child["exit_code"], 3);
    assert_eq!(child["peak_rss_kb"], 900);
    assert_eq!(child["peak_vm_hwm_kb"], 950);
    assert!(out["iterations"][0]["children"][0]["peak_rss_kb"].is_null());
    assert_eq!(out["document"]["format"], DOCUMENT_FORMAT);

    assert!(super::run_json(&reader, "0000").is_err());
    assert!(super::run_json(&reader, "ffff").is_err());
}

fn trimmed_reset() -> brokkr_bench_store::Reset {
    brokkr_bench_store::Reset {
        procedure: brokkr_bench_store::RESET_TRIM_V1.to_owned(),
        path: "/scratch/bench-iterations/.brokkr-iteration-x".to_owned(),
        target: Some("259:2".to_owned()),
        fsid: Some("0123456789abcdef".to_owned()),
        lock_seen: true,
        sync: brokkr_bench_store::ResetStage::Ok { ns: 1_500 },
        trim: brokkr_bench_store::ResetStage::Ok { ns: 90_000_000_000 },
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

#[test]
fn legacy_placeholders_are_identified_in_both_reports() {
    let path = scratch("legacy_evidence");
    let mut doc = run(1, "legacy-cat", 'a', 1_000, 100);
    doc.brokkr_version = "legacy-import (results.db)".into();
    let hash = xxhash_rust::xxh3::xxh3_128(format!("legacy:{}", doc.uuid).as_bytes());
    doc.build.artifact = Some(format!("{hash:032x}"));
    doc.iterations[0].record.as_mut().unwrap().insert(
        "legacy".into(),
        serde_json::json!({"commit_resolved": false}),
    );
    doc.commit = format!("{:0<40}", "ab12cd3");
    let mut other = run(2, "legacy-cat", 'b', 2_000, 100);
    other.brokkr_version = doc.brokkr_version.clone();
    publish(&path, &[doc.clone(), other]);
    let reader = reader(&path);
    let block = single(&reader, &doc.uuid);
    assert!(block.contains("ab12cd3 (unresolved)"), "{block}");
    assert!(block.contains("artifact unavailable"));

    // The prefix the view shows selects the run, and a comparison says what
    // that match rests on. A full import stays unmarked without a flag.
    let listed = reader
        .table(&BenchFilter {
            commit: Some("ab12cd3".into()),
            ..filter()
        })
        .unwrap();
    assert_eq!(benches(&listed.runs), [("legacy-cat".into(), 1_000)]);
    let sides = reader.compare_sides("ab12cd3", "bbbb", &filter()).unwrap();
    let shown = compare(&sides, "ab12cd3", "bbbb");
    assert!(shown.contains("imported commit on A"), "{shown}");
    assert!(!shown.contains("imported commit on B"), "{shown}");
    let out: serde_json::Value =
        serde_json::from_str(&super::run_json(&reader, &doc.uuid).unwrap()).unwrap();
    assert_eq!(out["commit"], doc.commit);
    assert_eq!(out["commit_resolved"], false);
    assert_eq!(out["build"]["artifact"], serde_json::Value::Null);
    assert_eq!(out["build"]["artifact_synthetic"], true);
}
