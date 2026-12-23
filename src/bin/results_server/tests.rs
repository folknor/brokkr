//! The server against its contract: the store's wire answered over real
//! HTTP on a loopback port, the refusals made from a request's head, the
//! cancellation races between a handler and the worker, and ownership of the
//! file.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::Limits;
use crate::worker;
use brokkr_bench_store::wire::{self, Failure, Kind};
use brokkr_bench_store::{
    Build, Conditions, DOCUMENT_FORMAT, Measurement, RunDocument, RunOutcome, Store,
};
use straumr_server::blocking::{ShutdownHandle, Wait};

fn document(uuid: &str, project: &str) -> RunDocument {
    RunDocument {
        format: DOCUMENT_FORMAT,
        uuid: uuid.into(),
        project: project.into(),
        bench: "cat".into(),
        checkout: "/src/demo".into(),
        hostname: "host".into(),
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        dirty: false,
        subject: None,
        started_unix_ms: 1_762_000_000_000,
        brokkr_version: "0.1.0".into(),
        argv: vec!["brokkr".into(), "bench".into(), "cat".into()],
        conditions: Conditions {
            kernel: None,
            cpu_governor: None,
            avail_memory_mb: None,
            captured_env: BTreeMap::new(),
            previous_command: None,
            fstrim_timer_unix_ms: None,
        },
        build: Build {
            target: None,
            profile: "release".into(),
            features: Vec::new(),
            default_features: true,
            resolved: None,
            artifact: None,
            lfs_pointers: None,
            lockfile: None,
            rustflags: None,
        },
        measurement: Measurement::Timing,
        params: BTreeMap::new(),
        config: "project = \"demo\"\n".into(),
        iterations_requested: 1,
        outcome: RunOutcome::Interrupted,
        iterations: Vec::new(),
        schedule: None,
    }
}

const UUID: &str = "0123456789abcdef0123456789abcdef";

/// The executable digest a test server reports.
pub(crate) const BUILD: &str = "00112233445566778899aabbccddeeff";

/// Stop accepting and release the store before the test returns.
pub(crate) struct Server {
    pub(crate) addr: SocketAddr,
    stop: ShutdownHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.abort();
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

fn listener(limits: Limits) -> straumr_server::blocking::Server {
    straumr_server::blocking::Server::bind("127.0.0.1:0", crate::http::config(limits).unwrap())
        .unwrap()
}

pub(crate) fn server(name: &str, limits: Limits) -> Server {
    let listener = listener(limits);
    let addr = listener.local_addr().unwrap();
    let stop = listener.shutdown_handle();
    let dir = crate::SCRATCH.dir("server_tests", name);
    let owned = crate::owner::own(&dir.join("bench.db")).unwrap();
    let (queue, worker) = worker::start(owned, limits.queue, stop.clone()).unwrap();
    let shared = Arc::new(crate::http::Shared::new(
        limits,
        limits.validate().unwrap(),
        queue,
        wire::Identity::for_server("test", Some(BUILD.into()), None),
    ));
    let thread = std::thread::spawn(move || {
        crate::http::serve(listener, shared).unwrap();
        worker.join().unwrap();
    });
    Server {
        addr,
        stop,
        thread: Some(thread),
    }
}

struct Answer {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn failure(&self) -> Failure {
        Failure::decode(&self.body).unwrap()
    }

    fn has_protocol(&self) -> bool {
        self.headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&protocol_header()))
    }
}

/// The protocol header line this build sends and answers with.
fn protocol_header() -> String {
    format!("brokkr-bench-protocol: {}", wire::PROTOCOL_VERSION)
}

/// One raw HTTP/1.1 exchange; the server closes the connection after its
/// answer.
fn exchange(addr: SocketAddr, head: &str, body: &[u8]) -> Answer {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no head in {:?}", String::from_utf8_lossy(&raw)));
    let headers = String::from_utf8(raw[..split].to_vec()).unwrap();
    let status = headers.split(' ').nth(1).unwrap().parse().unwrap();
    Answer {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn post(addr: SocketAddr, request: &wire::Request) -> Answer {
    let body = serde_json::to_vec(request).unwrap();
    let head = format!(
        "POST /bench HTTP/1.1\r\nHost: test\r\n{}\r\nContent-Length: {}\r\n\r\n",
        protocol_header(),
        body.len()
    );
    exchange(addr, &head, &body)
}

fn publish(document: &RunDocument) -> wire::Request {
    wire::Request::Publish {
        document: Box::new(document.clone()),
    }
}

/// The default selection of project `demo`, as JSON.
fn select_demo(addr: SocketAddr) -> serde_json::Value {
    post(
        addr,
        &wire::Request::Select {
            filter: brokkr_bench_store::RunFilter {
                project: "demo".into(),
                ..brokkr_bench_store::RunFilter::default()
            },
            at: None,
        },
    )
    .json()
}

/// Pad a real publication with JSON whitespace to exercise the collection
/// limit without inflating the decoded document or the database.
fn publish_padded(name: &str, size: usize) {
    let server = server(name, Limits::DEFAULT);
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(60)))
        .build();
    let agent = brokkr_results_client::agent(config).unwrap();
    let mut body = serde_json::to_vec(&publish(&document(UUID, "demo"))).unwrap();
    body.resize(size, b' ');
    let response = agent
        .post(format!("http://{}{}", server.addr, wire::PATH))
        .header(wire::PROTOCOL_HEADER, wire::PROTOCOL_VERSION.to_string())
        .header("content-type", "application/json")
        .header("expect", "100-continue")
        .send(body.as_slice())
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        select_demo(server.addr)["selected"]["uuids"],
        serde_json::json!([UUID])
    );
}

#[test]
fn results_client_publishes_through_continue() {
    publish_padded("continue", 64 << 10);
}

#[test]
#[ignore = "allocates a full request on both sides of the connection"]
fn results_client_publishes_at_the_request_limit() {
    publish_padded(
        "at-limit",
        usize::try_from(wire::MAX_REQUEST_BYTES).unwrap(),
    );
}

#[test]
fn an_incomplete_body_times_out_and_releases_admission() {
    let server = server(
        "body-timeout",
        Limits {
            body: Duration::from_millis(100),
            in_flight: 1,
            ..Limits::DEFAULT
        },
    );
    let answer = exchange(
        server.addr,
        &format!(
            "POST /bench HTTP/1.1\r\nHost: t\r\n{}\r\nContent-Length: 2\r\n\r\n",
            protocol_header()
        ),
        b"{",
    );
    assert_eq!(answer.status, 408);
    assert_eq!(answer.failure().kind, "read_timeout");
    assert_eq!(
        post(server.addr, &publish(&document(UUID, "demo"))).status,
        200
    );
}

/// A mark is stored and served: the run it hides leaves the default
/// selection, a replay of the request is answered rather than reapplied, and
/// the log comes back as it was submitted.
#[test]
fn marks_are_stored_replayed_and_served_over_http() {
    let server = server("marks", Limits::DEFAULT);
    assert_eq!(
        post(server.addr, &publish(&document(UUID, "demo"))).status,
        200
    );
    let request = brokkr_bench_store::MarkRequest {
        uuid: "a".repeat(32),
        project: "demo".into(),
        at_unix_ms: 1,
        hostname: "bygg".into(),
        mark: brokkr_bench_store::Mark::Invalidate {
            run: UUID.into(),
            reason: "broken".into(),
        },
    };
    let invalidate = wire::Request::Mark {
        request: request.clone(),
    };
    assert_eq!(
        post(server.addr, &invalidate).json(),
        serde_json::json!({"marked": {"uuid": request.uuid, "outcome": "applied"}})
    );
    assert_eq!(
        post(server.addr, &invalidate).json(),
        serde_json::json!({"marked": {"uuid": request.uuid, "outcome": "already_applied"}})
    );
    assert_eq!(
        select_demo(server.addr)["selected"]["uuids"],
        serde_json::json!([])
    );
    let log = post(
        server.addr,
        &wire::Request::Marks {
            project: "demo".into(),
        },
    );
    assert_eq!(
        serde_json::from_slice::<wire::Answer>(&log.body).unwrap(),
        wire::Answer::Marks(vec![request])
    );
}

#[test]
fn publication_replay_conflict_and_reads_answer_over_http() {
    let server = server("roundtrip", Limits::DEFAULT);
    let doc = document(UUID, "demo");

    let first = post(server.addr, &publish(&doc));
    assert_eq!(first.status, 200);
    assert!(first.has_protocol(), "{}", first.headers);
    assert_eq!(
        first.json(),
        serde_json::json!({"published": {"uuid": UUID, "outcome": "stored"}})
    );
    let replay = post(server.addr, &publish(&doc));
    assert_eq!(
        replay.json(),
        serde_json::json!({"published": {"uuid": UUID, "outcome": "already_stored"}})
    );

    let mut changed = doc.clone();
    changed.bench = "inspect".into();
    let conflict = post(server.addr, &publish(&changed));
    assert_eq!(conflict.status, 409);
    assert!(conflict.has_protocol());
    let failure = conflict.failure();
    assert_eq!(failure.kind, "conflict");
    let classified = failure.classify_attempt();
    assert!(classified.unapplied && !classified.retry);

    let mut other = document("ffffffffffffffffffffffffffffffff", "other");
    other.started_unix_ms += 1;
    assert_eq!(post(server.addr, &publish(&other)).status, 200);

    assert_eq!(
        select_demo(server.addr),
        serde_json::json!({"selected": {
            "uuids": [UUID],
            "revision": {"marks": 0, "runs": 2},
            "marks": {"renames": {}, "retired": {}, "invalidated": {}},
        }})
    );

    let run = post(
        server.addr,
        &wire::Request::Run {
            uuid: UUID.into(),
            children: false,
        },
    );
    let answer: wire::Answer = serde_json::from_slice(&run.body).unwrap();
    let wire::Answer::Run(Some(stored)) = answer else {
        panic!("not a run: {answer:?}");
    };
    assert_eq!(stored.doc, doc);
    assert!(!stored.children_loaded);

    let missing = post(
        server.addr,
        &wire::Request::Run {
            uuid: "1".repeat(32),
            children: true,
        },
    );
    assert_eq!(missing.json(), serde_json::json!({"run": null}));

    let has = post(
        server.addr,
        &wire::Request::HasRuns {
            project: "nobody".into(),
        },
    );
    assert_eq!(has.json(), serde_json::json!({"has_runs": false}));

    let elsewhere = post(
        server.addr,
        &wire::Request::Elsewhere {
            project: "demo".into(),
            prefix: "FF".into(),
        },
    );
    assert_eq!(
        elsewhere.json(),
        serde_json::json!({"elsewhere": [["ffffffffffffffffffffffffffffffff", "other"]]})
    );
}

#[test]
fn a_request_is_refused_from_its_head_before_its_body_is_read() {
    let limits = Limits {
        max_request_bytes: 64,
        ..Limits::DEFAULT
    };
    let server = server("head", limits);
    let addr = server.addr;

    let identity = exchange(addr, "GET /bench HTTP/1.1\r\nHost: t\r\n\r\n", b"");
    assert_eq!(identity.status, 200);
    assert_eq!(identity.json()["protocol"], wire::PROTOCOL_VERSION);
    assert_eq!(identity.json()["build"], BUILD);
    assert!(identity.json().get("probe").is_none());
    assert!(
        identity
            .headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("cache-control: no-store")),
        "{}",
        identity.headers
    );

    let probed = exchange(
        addr,
        "GET /bench?probe=0a1b2c3d HTTP/1.1\r\nHost: t\r\n\r\n",
        b"",
    );
    assert_eq!(probed.status, 200);
    assert_eq!(probed.json()["probe"], "0a1b2c3d");
    for bad in ["probe=", "probe=XYZ", "probe=ab&probe=cd"] {
        let refused = exchange(
            addr,
            &format!("GET /bench?{bad} HTTP/1.1\r\nHost: t\r\n\r\n"),
            b"",
        );
        assert_eq!(refused.status, 400, "{bad}");
        assert_eq!(refused.failure().kind, "bad_request");
    }

    let route = exchange(addr, "GET /other HTTP/1.1\r\nHost: t\r\n\r\n", b"");
    assert_eq!(route.status, 404);
    assert_eq!(route.failure().kind, "bad_request");

    let no_protocol = exchange(
        addr,
        "POST /bench HTTP/1.1\r\nHost: t\r\nContent-Length: 2\r\n\r\n",
        b"{}",
    );
    assert_eq!(no_protocol.status, 400);
    let failure = no_protocol.failure();
    assert_eq!(failure.kind, "bad_request");
    assert_eq!(failure.applied, Some(false));
    assert!(!failure.retry);

    let other_protocol = exchange(
        addr,
        &format!(
            "POST /bench HTTP/1.1\r\nHost: t\r\nbrokkr-bench-protocol: {}\r\nContent-Length: 2\r\n\r\n",
            wire::PROTOCOL_VERSION + 1
        ),
        b"{}",
    );
    assert!(
        other_protocol
            .failure()
            .message
            .contains(&format!("protocol {}", wire::PROTOCOL_VERSION)),
        "{:?}",
        other_protocol.failure()
    );

    let header = protocol_header();
    let chunked = exchange(
        addr,
        &format!(
            "POST /bench HTTP/1.1\r\nHost: t\r\n{header}\r\nTransfer-Encoding: chunked\r\n\r\n"
        ),
        b"2\r\n{}\r\n0\r\n\r\n",
    );
    assert_eq!(chunked.status, 411);

    let large = exchange(
        addr,
        &format!("POST /bench HTTP/1.1\r\nHost: t\r\n{header}\r\nContent-Length: 65\r\n\r\n"),
        b"",
    );
    assert_eq!(large.status, 413);
    assert_eq!(large.failure().kind, "too_large");

    let malformed = exchange(
        addr,
        &format!("POST /bench HTTP/1.1\r\nHost: t\r\n{header}\r\nContent-Length: 12\r\n\r\n"),
        b"{\"drop\":{}}x",
    );
    assert_eq!(malformed.status, 400);
    assert_eq!(malformed.failure().kind, "bad_request");
}

#[test]
fn an_invalid_document_is_refused_by_the_store_and_capacity_answers_busy() {
    let server = server("refused", Limits::DEFAULT);
    let refused = post(server.addr, &publish(&document("NOT-A-UUID", "demo")));
    assert_eq!(refused.status, 400);
    let failure = refused.failure();
    assert_eq!(failure.kind, "refused");
    let classified = failure.classify_attempt();
    assert!(classified.unapplied && !classified.retry);

    let full = server_with_no_slots("busy");
    let busy = post(full.addr, &publish(&document(UUID, "demo")));
    assert_eq!(busy.status, 503);
    assert!(busy.has_protocol());
    let failure = busy.failure();
    assert_eq!(failure.kind, "busy");
    let classified = failure.classify_attempt();
    assert!(classified.unapplied && classified.retry);
}

fn server_with_no_slots(name: &str) -> Server {
    server(
        name,
        Limits {
            in_flight: 0,
            ..Limits::DEFAULT
        },
    )
}

#[test]
fn the_serve_policy_checks_subsecond_phase_totals_and_reservation_capacity() {
    assert!(Limits::DEFAULT.validate().is_ok());
    let no_egress = Limits {
        egress: Duration::ZERO,
        ..Limits::DEFAULT
    };
    let overruns = Limits {
        body: Limits::DEFAULT.body + Duration::from_nanos(1),
        ..Limits::DEFAULT
    };
    assert!(no_egress.validate().unwrap_err().contains("egress"));
    assert!(overruns.validate().unwrap_err().contains("egress"));

    let invalid_unit = Limits {
        reservation_unit: 0,
        ..Limits::DEFAULT
    };
    let small_budget = Limits {
        budget_bytes: 1024,
        ..Limits::DEFAULT
    };
    assert!(
        invalid_unit
            .validate()
            .unwrap_err()
            .contains("byte reservation")
    );
    assert!(small_budget.validate().unwrap_err().contains("admission"));
}

#[test]
fn busy_refuses_before_continue_and_releases_no_body_to_the_worker() {
    let server = server_with_no_slots("busy-continue");
    let answer = exchange(
        server.addr,
        &format!(
            "POST /bench HTTP/1.1\r\nHost: t\r\n{}\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n",
            protocol_header()
        ),
        b"",
    );
    assert_eq!(answer.status, 503);
    assert_eq!(answer.failure().kind, "busy");
}

#[test]
fn every_failure_keeps_its_http_status_and_wire_evidence() {
    for (kind, status, name, unapplied, retry) in [
        (Kind::Refused, 400, "refused", true, false),
        (Kind::Conflict, 409, "conflict", true, false),
        (Kind::Failed, 500, "failed", true, true),
        (Kind::CommitUncertain, 500, "commit_uncertain", false, true),
        (Kind::BadRequest, 400, "bad_request", true, false),
        (Kind::TooLarge, 413, "too_large", true, false),
        (Kind::Busy, 503, "busy", true, true),
        (Kind::ReadTimeout, 408, "read_timeout", true, true),
        (
            Kind::WaitExpired { withdrawn: true },
            504,
            "wait_expired",
            true,
            true,
        ),
        (
            Kind::WaitExpired { withdrawn: false },
            504,
            "wait_expired",
            false,
            true,
        ),
        (Kind::Internal, 500, "internal", false, true),
    ] {
        let failure = Failure::decode(&wire::Reply::failure(kind, "fixture").body).unwrap();
        assert_eq!(crate::http::status(kind).as_u16(), status);
        assert_eq!(failure.kind, name);
        assert_eq!(failure.applied, unapplied.then_some(false));
        let classified = failure.classify_attempt();
        assert_eq!((classified.unapplied, classified.retry), (unapplied, retry));
    }
}

fn store(name: &str) -> Store {
    Store::open(&crate::SCRATCH.dir("server_tests", name).join("bench.db")).unwrap()
}

/// Claim jobs by hand and supply the wait outcome at the point of the race.
struct Pending {
    shared: Arc<crate::http::Shared>,
    jobs: worker::Receiver,
}

impl Pending {
    fn new(wait: Duration, capacity: usize) -> Self {
        let (queue, jobs) = worker::channel(capacity);
        let limits = Limits {
            wait,
            queue: capacity,
            in_flight: 2,
            reservation_unit: 1 << 20,
            budget_bytes: 2 << 20,
            max_request_bytes: 1 << 20,
            ..Limits::DEFAULT
        };
        Self {
            shared: Arc::new(crate::http::Shared::new(
                limits,
                limits.validate().unwrap(),
                queue,
                wire::Identity::for_server("test", None, None),
            )),
            jobs,
        }
    }

    /// Submit a publication holding one in-flight slot, as `handle` does,
    /// and leave it queued for the test to claim or withdraw.
    fn submit(&self) -> worker::Waiting {
        let body = serde_json::to_vec(&publish(&document(UUID, "demo"))).unwrap();
        let admission = self
            .shared
            .admit(u64::try_from(body.len()).unwrap())
            .unwrap();
        self.shared.submit(1, body, admission).ok().unwrap()
    }

    fn available_admission(&self) -> (usize, usize) {
        self.shared.available_admission()
    }
}

#[test]
fn disconnect_while_waiting_withdraws_the_queued_job() {
    let pending = Pending::new(Duration::from_secs(60), 1);
    let shared = Arc::clone(&pending.shared);
    let listener = listener(shared.limits);
    let stop = listener.shutdown_handle();
    let addr = listener.local_addr().unwrap();
    let thread = std::thread::spawn(move || crate::http::serve(listener, shared));
    let mut stream = TcpStream::connect(addr).unwrap();
    write!(
        stream,
        "POST /bench HTTP/1.1\r\nHost: t\r\n{}\r\nContent-Length: 2\r\n\r\n{{}}",
        protocol_header()
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !pending.jobs.has_pending() {
        assert!(std::time::Instant::now() < deadline, "job never queued");
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(stream);
    assert_eq!(stop.wait(Duration::from_secs(5)), 0);
    stop.abort();
    thread.join().unwrap().unwrap();
    assert!(!pending.jobs.has_pending());
    assert_eq!(pending.available_admission(), (2, 2));
}

/// A handler dropped (its connection gone) before the worker reached its
/// job releases admission and removes the entry.
#[test]
fn a_job_whose_handler_is_dropped_before_its_claim_never_runs() {
    let store = store("withdrawn");
    let pending = Pending::new(Duration::from_secs(60), 4);
    let handler = pending.submit();
    assert_eq!(pending.available_admission(), (1, 1));
    drop(handler);
    assert_eq!(
        pending.available_admission(),
        (2, 2),
        "withdrawal releases admission"
    );
    assert!(!pending.jobs.has_pending());
    assert!(!store.has_runs("demo").unwrap());
    assert_eq!(pending.available_admission(), (2, 2));
}

/// The handler's wait expires before the worker reaches the job: withdrawn
/// and proved unapplied, with the queue entry removed.
#[test]
fn a_wait_expiring_before_the_claim_is_proved_unapplied() {
    let store = store("expired");
    let pending = Pending::new(Duration::from_secs(60), 4);
    let handler = pending.submit();
    let reply = handler.finish(Wait::Expired);
    assert_eq!(reply.failure, Some(Kind::WaitExpired { withdrawn: true }));
    assert_eq!(Failure::decode(&reply.body).unwrap().applied, Some(false));
    assert_eq!(pending.available_admission(), (2, 2));
    assert!(!pending.jobs.has_pending());
    assert!(!store.has_runs("demo").unwrap());
}

/// The worker claims the job, then the handler's wait expires: the handler
/// cannot withdraw it and answers uncertain, and the job still runs to its
/// end on the worker's path and lands.
#[test]
fn a_wait_expiring_after_the_claim_is_uncertain_and_the_job_still_lands() {
    let mut store = store("started");
    let pending = Pending::new(Duration::from_secs(60), 4);
    let handler = pending.submit();
    let claimed = pending.jobs.try_claim().unwrap();
    let reply = handler.finish(Wait::Expired);
    assert_eq!(reply.failure, Some(Kind::WaitExpired { withdrawn: false }));
    let failure = Failure::decode(&reply.body).unwrap();
    assert_eq!(failure.applied, None);
    assert!(failure.retry);
    assert_eq!(
        pending.available_admission(),
        (1, 1),
        "a running job keeps its admission"
    );
    assert!(claimed.run(&mut store));
    assert!(store.has_runs("demo").unwrap());
    assert!(!store.in_transaction());
    assert_eq!(pending.available_admission(), (2, 2));
}

#[test]
fn the_worker_withdraws_an_expired_job_before_the_waiter_is_polled() {
    let pending = Pending::new(Duration::ZERO, 4);
    let waiting = pending.submit();
    assert!(pending.jobs.try_claim().is_none());
    assert_eq!(pending.available_admission(), (2, 2));
    let reply = waiting.finish(Wait::Closed);
    assert_eq!(reply.failure, Some(Kind::WaitExpired { withdrawn: true }));
}

#[test]
fn a_withdrawal_frees_a_full_queue_before_the_worker_claims() {
    let pending = Pending::new(Duration::from_secs(60), 1);
    let first = pending.submit();
    let admission = pending.shared.admit(2).unwrap();
    let answer = pending
        .shared
        .submit(2, b"{}".to_vec(), admission)
        .err()
        .unwrap();
    assert_eq!(answer.failure, Some(Kind::Busy));
    drop(first);
    assert_eq!(pending.available_admission(), (2, 2));

    let next = pending.submit();
    assert!(pending.jobs.has_pending());
    drop(next);
}

#[test]
fn the_worker_owns_the_file_until_it_closes_the_store() {
    let db = crate::SCRATCH
        .dir("server_tests", "worker-owner")
        .join("bench.db");
    let owned = crate::owner::own(&db).unwrap();
    let listener = listener(Limits::DEFAULT);
    let (queue, worker) =
        worker::start(owned, Limits::DEFAULT.queue, listener.shutdown_handle()).unwrap();
    assert!(crate::owner::own(&db).is_err());
    drop(queue);
    worker.join().unwrap();
    assert!(crate::owner::own(&db).is_ok());
}

#[test]
fn one_file_has_one_server_whatever_it_is_called() {
    let dir = crate::SCRATCH.dir("server_tests", "owner");
    let db = dir.join("bench.db");
    let held = crate::owner::own(&db).unwrap();
    let again = crate::owner::own(&db).err().unwrap();
    assert!(again.contains("another server holds"), "{again}");

    std::os::unix::fs::symlink(&db, dir.join("alias.db")).unwrap();
    let alias = crate::owner::own(&dir.join("alias.db")).err().unwrap();
    assert!(alias.contains("another server holds"), "{alias}");
    drop(held);

    std::fs::hard_link(&db, dir.join("second.db")).unwrap();
    let linked = crate::owner::own(&db).err().unwrap();
    assert!(linked.contains("hard links"), "{linked}");

    std::os::unix::fs::symlink(dir.join("nothing.db"), dir.join("dangling.db")).unwrap();
    assert!(crate::owner::own(&dir.join("dangling.db")).is_err());
    assert!(crate::owner::own(Path::new("relative.db")).is_err());
}

#[test]
fn a_lock_fifo_fails_without_a_reader_and_still_locks_with_one() {
    let dir = crate::SCRATCH.dir("server_tests", "lock-fifo");
    let db = dir.join("bench.db");
    let fifo = dir.join("bench.db.lock");
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is NUL-terminated and lives through the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);

    let (send, receive) = std::sync::mpsc::channel();
    let db_path = db.clone();
    let opener = std::thread::spawn(move || {
        send.send(crate::owner::own(&db_path).err()).ok();
    });
    let result = receive.recv_timeout(Duration::from_secs(5));
    // Release the opener even if a regression made it wait for a reader.
    let _reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    opener.join().unwrap();
    let error = result
        .expect("opening the FIFO must not wait for a reader")
        .expect("a FIFO with no reader must fail to open");
    assert!(error.contains("bench.db.lock"), "{error}");
    assert!(!db.exists());

    let held = crate::owner::own(&db).unwrap();
    let error = crate::owner::own(&db).err().unwrap();
    assert!(error.contains("another server holds"), "{error}");
    drop(held);
}

#[test]
fn a_foreign_database_keeps_its_journal_mode_after_startup_refuses_it() {
    let db = crate::SCRATCH
        .dir("server_tests", "foreign-owner")
        .join("bench.db");
    let foreign = rusqlite::Connection::open(&db).unwrap();
    foreign
        .execute_batch("PRAGMA journal_mode = DELETE; CREATE TABLE foreign_data (id INTEGER)")
        .unwrap();
    drop(foreign);

    let error = crate::owner::own(&db).err().unwrap();
    assert!(error.contains("not a bench store"), "{error}");
    let mode: String = rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
}
