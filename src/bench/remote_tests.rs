//! The results server client against a scripted HTTP/1.1 server on a
//! loopback port: what each answer classifies as, the publication latch over
//! the wire, and reads through `brokkr results`' reader against a real store
//! behind `wire::serve`.

#![allow(clippy::unwrap_used, clippy::panic)]

use crate::output::ConsoleSession;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::super::publication::{Application, Policy};
use super::super::results::tests::{filter, run};
use super::super::results::{BenchReader, Found};
use super::{Client, classify_refusal};
use crate::config::ResultsServer;
use brokkr_bench_store::{self as store, wire};

/// Retries without pauses, so a test never waits on a backoff.
const QUICK: Policy = Policy {
    window: Duration::from_secs(30),
    attempts: 4,
    first_delay: Duration::ZERO,
    max_delay: Duration::ZERO,
};

/// One request the scripted server read.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) protocol: Option<String>,
    pub(crate) body: Vec<u8>,
}

/// What the scripted server does with a request.
enum Reply {
    Answer(u16, Vec<u8>),
    /// Close the connection without answering, after reading the request.
    Hang,
    WrongProtocol(Vec<u8>),
    /// Announce `declared` body bytes, send `body`, then close.
    Short(u16, Vec<u8>, usize),
}

/// A loopback server answering every connection with `respond`, recording
/// what it read. Its thread outlives the test, idle on `accept`.
fn serve(
    respond: impl FnMut(&Seen) -> Reply + Send + 'static,
) -> (ResultsServer, Arc<Mutex<Vec<Seen>>>) {
    serve_with_connect(false, respond)
}

/// A scripted origin can also accept CONNECT and serve the tunneled request.
fn serve_with_connect(
    allow_connect: bool,
    respond: impl FnMut(&Seen) -> Reply + Send + 'static,
) -> (ResultsServer, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let mut respond = respond;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let Some(mut request) = read_request(&mut stream) else {
                continue;
            };
            if allow_connect && request.method == "CONNECT" {
                log.lock().unwrap().push(request);
                if stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .is_err()
                {
                    continue;
                }
                let Some(tunneled) = read_request(&mut stream) else {
                    continue;
                };
                request = tunneled;
            }
            log.lock().unwrap().push(request.clone());
            let reply = match respond(&request) {
                Reply::Answer(status, body) => {
                    let declared = body.len();
                    Some((status, body, declared, wire::PROTOCOL_VERSION))
                }
                Reply::Short(status, body, declared) => {
                    Some((status, body, declared, wire::PROTOCOL_VERSION))
                }
                Reply::WrongProtocol(body) => {
                    let declared = body.len();
                    Some((200, body, declared, wire::PROTOCOL_VERSION - 1))
                }
                Reply::Hang => None,
            };
            if let Some((status, body, declared, protocol)) = reply {
                let head = format!(
                    "HTTP/1.1 {status} Scripted\r\n{}: {protocol}\r\ncontent-type: application/json\r\ncontent-length: {declared}\r\nconnection: close\r\n\r\n",
                    wire::PROTOCOL_HEADER
                );
                let written = stream
                    .write_all(head.as_bytes())
                    .and_then(|()| stream.write_all(&body));
                drop(written);
            }
        }
    });
    let server = ResultsServer::parse(&format!("http://{address}")).unwrap();
    (server, seen)
}

/// Read one HTTP/1.1 request, head and body, as the scripted server sees it.
pub(crate) fn read_request(stream: &mut TcpStream) -> Option<Seen> {
    let mut buffer = Vec::new();
    let mut byte = [0u8; 1];
    while !buffer.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        buffer.push(byte[0]);
    }
    let head = String::from_utf8(buffer).ok()?;
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let method = start.next()?.to_owned();
    let path = start.next()?.to_owned();
    let mut length = 0usize;
    let mut protocol = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.parse().ok()?,
            "brokkr-bench-protocol" => protocol = Some(value.to_owned()),
            _ => {}
        }
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    Some(Seen {
        method,
        path,
        protocol,
        body,
    })
}

/// The identity answer a probe gets, as status and body.
pub(crate) fn identity_body(protocol: u32) -> Vec<u8> {
    serde_json::json!({"server": "brokkr-results-server", "version": "0", "protocol": protocol})
        .to_string()
        .into_bytes()
}

fn identity(protocol: u32) -> Reply {
    Reply::Answer(200, identity_body(protocol))
}

fn envelope(status: u16, kind: wire::Kind) -> Reply {
    Reply::Answer(status, wire::Failure::new(kind, "scripted").encode())
}

fn client(server: &ResultsServer) -> Client {
    Client::with_proxy(server, QUICK, QUICK, None).unwrap()
}

/// A real store behind the wire, as the server runs it.
fn backed_by(name: &str) -> impl FnMut(&Seen) -> Reply + Send + 'static {
    let path = crate::test_scratch::SCRATCH
        .dir("bench_remote", name)
        .join("bench.db");
    let mut store = super::super::evidence::open_store(&path).unwrap();
    move |seen| {
        if seen.method == "GET" {
            return identity(wire::PROTOCOL_VERSION);
        }
        let reply = wire::serve(&mut store, &seen.body);
        Reply::Answer(if reply.failure.is_none() { 200 } else { 400 }, reply.body)
    }
}

#[test]
fn a_run_publishes_and_reads_back_through_the_wire_with_the_protocol_on_every_request() {
    let console = &ConsoleSession::new();
    let (server, seen) = serve(backed_by("round_trip"));
    let client = client(&server);
    client.probe(console).unwrap();
    let documents = [
        run(1, "cat", 'a', 1_000, 500),
        run(2, "cat", 'b', 2_000, 400),
    ];
    for document in &documents {
        client.publish(console, document).unwrap();
    }
    // A replay is answered, not applied twice.
    client.publish(console, &documents[0]).unwrap();

    let reader = BenchReader::remote(
        Client::with_proxy(&server, QUICK, QUICK, None).unwrap(),
        "pbfhogg",
    );
    assert!(reader.has_runs().unwrap());
    let table = reader.table(&filter()).unwrap().runs;
    assert_eq!(
        table.iter().map(|r| r.uuid.clone()).collect::<Vec<_>>(),
        [documents[1].uuid.clone(), documents[0].uuid.clone()]
    );
    let found = reader.lookup(&documents[0].uuid[..], &filter()).unwrap();
    let Found::One(whole) = &found.found else {
        panic!("a full uuid names one run");
    };
    assert_eq!(whole.doc, documents[0]);
    let view = super::super::results::format_single(whole, &found.marks, &found.ids, 10);
    assert!(!view.contains("--invocation"), "{view}");
    let c = reader.compare_sides("a", "b", &filter()).unwrap();
    assert_eq!((c.a.len(), c.b.len()), (1, 1));

    // A mark goes through the same wire, its replay answered already applied
    // and a refusal final, and the reader's marks then hide the bench.
    let retire = brokkr_bench_store::MarkRequest {
        uuid: "d".repeat(32),
        project: "pbfhogg".into(),
        at_unix_ms: 1,
        hostname: "bygg".into(),
        mark: brokkr_bench_store::Mark::Retire {
            name: "cat".into(),
            reason: "gone".into(),
        },
    };
    let subject = super::publication::Subject {
        named: "mark d (retire cat)",
        uncertain_hint: "look",
    };
    assert_eq!(
        client.mark(console, &retire, &subject).unwrap(),
        store::Marked::Applied
    );
    assert_eq!(
        client.mark(console, &retire, &subject).unwrap(),
        store::Marked::AlreadyApplied
    );
    let again = brokkr_bench_store::MarkRequest {
        uuid: "c".repeat(32),
        ..retire.clone()
    };
    let error = client
        .mark(console, &again, &subject)
        .unwrap_err()
        .to_string();
    assert!(error.contains("already retired"), "{error}");
    let conflict = brokkr_bench_store::MarkRequest {
        at_unix_ms: 2,
        ..retire
    };
    let error = client
        .mark(console, &conflict, &subject)
        .unwrap_err()
        .to_string();
    assert!(error.contains("conflict"), "{error}");
    assert!(reader.table(&filter()).unwrap().runs.is_empty());

    let elsewhere = BenchReader::remote(client, "dellingr")
        .lookup(&documents[0].uuid[..], &filter())
        .unwrap();
    assert_eq!(elsewhere.elsewhere.len(), 1);

    let seen = seen.lock().unwrap();
    assert!(seen.iter().all(|s| s.path == "/bench"), "{seen:?}");
    assert!(
        seen.iter()
            .all(|s| s.protocol.as_deref() == Some(wire::PROTOCOL_VERSION.to_string().as_str())),
        "{seen:?}"
    );
}

#[test]
fn an_uncertain_publication_stays_uncertain_across_a_later_refusal() {
    let console = &ConsoleSession::new();
    let mut replies = vec![Reply::Hang, envelope(409, wire::Kind::Conflict)].into_iter();
    let (server, _) = serve(move |_| replies.next().unwrap());
    let error = client(&server)
        .publish(console, &run(3, "cat", 'a', 1_000, 500))
        .unwrap_err()
        .to_string();
    assert!(error.contains("may or may not have been stored"), "{error}");
    assert!(error.contains("perhaps after the request left"), "{error}");
    // The refusal that ended the retries is named beside the lost exchange.
    assert!(
        error.contains("attempt 2 failed: ") && error.contains("this failure is non-retryable"),
        "{error}"
    );
}

#[test]
fn only_a_current_acknowledgement_with_the_run_uuid_settles_publication() {
    let console = &ConsoleSession::new();
    let doc = run(4, "cat", 'a', 1_000, 500);
    let ack = |uuid: String| {
        serde_json::to_vec(&wire::Answer::Published(wire::Acknowledgement {
            uuid,
            outcome: store::Published::Stored,
        }))
        .unwrap()
    };
    let confirmed = ack(doc.uuid.clone());
    let mut replies = vec![
        Reply::WrongProtocol(confirmed.clone()),
        Reply::Answer(200, ack("wrong".into())),
        Reply::Short(200, b"{".to_vec(), 4096),
        Reply::Answer(200, confirmed),
    ]
    .into_iter();
    let (server, seen) = serve(move |_| replies.next().unwrap());
    client(&server).publish(console, &doc).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|request| request.body == seen[0].body));

    let (server, seen) = serve(|_| Reply::Answer(200, b"not json".to_vec()));
    let error = client(&server)
        .publish(console, &doc)
        .unwrap_err()
        .to_string();
    assert!(error.contains("may or may not have been stored"), "{error}");
    assert!(
        error.contains("acknowledgement could not be decoded"),
        "{error}"
    );
    assert_eq!(seen.lock().unwrap().len(), 4);
}

#[test]
fn reading_the_answer_body_uses_the_write_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server =
        ResultsServer::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let (release, stalled) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\n{}: {}\r\nContent-Length: 10\r\n\r\n{{",
            wire::PROTOCOL_HEADER,
            wire::PROTOCOL_VERSION,
        )
        .unwrap();
        // Also bound the fixture itself if the client's deadline regresses.
        stalled.recv_timeout(Duration::from_secs(3)).ok();
    });
    let rushed = Policy {
        window: Duration::from_millis(300),
        ..QUICK
    };
    let client = Client::with_proxy(&server, rushed, rushed, None).unwrap();
    let began = std::time::Instant::now();
    let error = client
        .publish(&ConsoleSession::new(), &run(91, "cat", 'a', 1_000, 500))
        .unwrap_err()
        .to_string();
    release.send(()).ok();
    worker.join().unwrap();
    assert!(began.elapsed() < Duration::from_secs(2), "{error}");
    assert!(error.contains("answer could not be read"), "{error}");
    assert!(error.contains("after 1 attempt"), "{error}");
}

#[test]
fn a_refusal_before_sending_names_the_unstored_run() {
    let (server, seen) = serve(|_| Reply::Hang);
    let mut doc = run(91, "cat", 'a', 1_000, 500);
    doc.format = 0;
    let outbox = super::super::outbox::Outbox::open().unwrap();
    let error = outbox
        .publish(&ConsoleSession::new(), &client(&server), &doc)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!("run {} was not stored", doc.uuid)),
        "{error}"
    );
    assert!(error.contains("document format 0"), "{error}");
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn an_unconfirmed_run_can_replay_the_same_outbox_entry() {
    let console = &ConsoleSession::new();
    let mut origin = backed_by("outbox_replay");
    let doc = run(90, "cat", 'a', 1_000, 500);
    let uuid = doc.uuid.clone();
    let mut calls = 0;
    let (server, seen) = serve(move |request| {
        calls += 1;
        if calls == 2 {
            return Reply::Answer(503, wire::Failure::new(wire::Kind::Busy, "full").encode());
        }
        let reply = origin(request);
        if calls == 1 {
            assert!(matches!(reply, Reply::Answer(200, _)));
            let malformed = serde_json::json!({"published": [uuid, "stored"]});
            return Reply::Answer(200, malformed.to_string().into_bytes());
        }
        let Reply::Answer(200, body) = &reply else {
            panic!("expected an acknowledgement");
        };
        let wire::Answer::Published(ack) = serde_json::from_slice(body).unwrap() else {
            panic!("expected a publication");
        };
        assert_eq!(ack.outcome, store::Published::AlreadyStored);
        reply
    });
    let mut client = client(&server);
    client.publish.attempts = 1;
    let outbox = super::super::outbox::Outbox::open().unwrap();
    let error = outbox.publish(console, &client, &doc).unwrap_err();
    assert!(error.to_string().contains("unknown on attempt 1"));
    let error = outbox
        .replay(console, &client, &doc.uuid, &doc.project)
        .unwrap_err()
        .to_string();
    assert!(error.contains("outcome unknown before replay"), "{error}");
    assert!(!error.contains("was not stored"), "{error}");
    outbox
        .replay(console, &client, &doc.uuid, "other-project")
        .unwrap_err();
    outbox
        .replay(console, &client, &doc.uuid, &doc.project)
        .unwrap();
    outbox
        .replay(console, &client, &doc.uuid, &doc.project)
        .unwrap_err();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].body, seen[2].body);
    assert_eq!(seen[0].body, seen[1].body);
}

#[test]
fn an_incomplete_refusal_keeps_the_body_read_error() {
    let (server, _) = serve(|_| Reply::Short(400, b"{".to_vec(), 4096));
    let error = client(&server)
        .publish(&ConsoleSession::new(), &run(8, "cat", 'a', 1_000, 500))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("HTTP 400 error body could not be read:"),
        "{error}"
    );
    assert!(error.contains("may or may not have been stored"), "{error}");
}

#[test]
fn a_refusal_before_any_uncertainty_is_final_and_not_stored() {
    let console = &ConsoleSession::new();
    let (server, seen) = serve(|_| envelope(400, wire::Kind::Refused));
    let error = client(&server)
        .publish(console, &run(5, "cat", 'a', 1_000, 500))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("was not stored") && error.contains("refused (HTTP 400)"),
        "{error}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_proxy_forwards_plain_http_writes_by_default() {
    let (proxy, seen) = serve(backed_by("forward"));
    let proxy = ureq::Proxy::new(&proxy.endpoint.to_string()).unwrap();
    let server = ResultsServer::parse("http://results.invalid:8650").unwrap();
    let client = Client::with_proxy(&server, QUICK, QUICK, Some(proxy)).unwrap();
    assert_eq!(client.route(), "HTTP forward proxy");
    client
        .publish(&ConsoleSession::new(), &run(10, "cat", 'a', 1_000, 500))
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path, "http://results.invalid:8650/bench");
}

#[test]
fn writes_use_the_direct_connect_and_bypassed_routes() {
    let console = &ConsoleSession::new();
    let (direct, direct_seen) = serve(backed_by("direct_and_bypassed"));
    client(&direct)
        .publish(console, &run(9, "cat", 'a', 1_000, 500))
        .unwrap();

    let mut origin = backed_by("connect");
    let (proxy, proxy_seen) = serve_with_connect(true, move |seen| {
        assert!(matches!(origin(seen), Reply::Answer(200, _)));
        // The write committed before the intermediary supplied its own 403.
        Reply::Answer(403, b"<html>denied</html>".to_vec())
    });
    let proxy = ureq::Proxy::builder(ureq::ProxyProtocol::Http)
        .host(proxy.endpoint.host().unwrap())
        .port(proxy.endpoint.port_u16().unwrap())
        .no_proxy("127.0.0.1")
        .force_tunnel(true)
        .build()
        .unwrap();
    let tunneled = ResultsServer::parse("http://results.invalid:8650").unwrap();
    let client = Client::with_proxy(&tunneled, QUICK, QUICK, Some(proxy.clone())).unwrap();
    assert_eq!(client.route(), "HTTP CONNECT proxy");
    let error = client
        .publish(console, &run(10, "cat", 'a', 1_000, 500))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("outcome unknown on attempt 1, after 1 attempt)"),
        "{error}"
    );
    assert!(
        error.contains("HTTP 403 without an error envelope"),
        "{error}"
    );

    Client::with_proxy(&direct, QUICK, QUICK, Some(proxy))
        .unwrap()
        .publish(console, &run(11, "cat", 'a', 1_000, 500))
        .unwrap();
    let direct_seen = direct_seen.lock().unwrap();
    assert_eq!(direct_seen.len(), 2);
    assert!(direct_seen.iter().all(|request| request.method == "POST"));
    let proxy_seen = proxy_seen.lock().unwrap();
    assert_eq!(proxy_seen.len(), 2);
    assert_eq!(proxy_seen[0].method, "CONNECT");
    assert_eq!(proxy_seen[0].path, "results.invalid:8650");
    assert_eq!(proxy_seen[1].method, "POST");
    assert_eq!(proxy_seen[1].path, "/bench");
}

#[test]
fn a_bare_408_or_429_can_retry_but_cannot_extend_the_attempt_cap() {
    let console = &ConsoleSession::new();
    for status in [408, 429] {
        let (server, seen) = serve(move |_| Reply::Answer(status, Vec::new()));
        let error = client(&server)
            .publish(console, &run(12, "cat", 'a', 1_000, 500))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("outcome unknown on attempt 4, after 4 attempts)"),
            "{error}"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert!(seen.iter().all(|request| request.body == seen[0].body));
    }
}

#[test]
fn an_unreachable_server_fails_reads_probes_and_publications_without_uncertainty() {
    let console = &ConsoleSession::new();
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let server = ResultsServer::parse(&format!("http://{address}")).unwrap();
    let client = client(&server);
    let error = client.probe(console).unwrap_err().to_string();
    assert!(
        error.contains(&server.shown) && error.contains("cannot reach it"),
        "{error}"
    );
    let error = client
        .publish(console, &run(6, "cat", 'a', 1_000, 500))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("was not stored") && error.contains("4 attempts"),
        "{error}"
    );
    let error = BenchReader::remote(client, "pbfhogg")
        .has_runs()
        .unwrap_err()
        .to_string();
    assert!(error.contains("cannot reach it"), "{error}");
}

#[test]
fn the_probe_refuses_another_protocol() {
    let console = &ConsoleSession::new();
    let (server, _) = serve(|_| identity(wire::PROTOCOL_VERSION + 1));
    let error = client(&server).probe(console).unwrap_err().to_string();
    assert!(error.contains("upgrade them together"), "{error}");
}

/// An invocation is read in one selection, its summaries and its plan,
/// whatever its number of cells, and an answer that ends early is asked on
/// from where it ended.
#[test]
fn an_invocation_reads_its_cells_together_and_its_plan_once() {
    let console = &ConsoleSession::new();
    let mut origin = backed_by("invocation");
    let mut kinds = Vec::new();
    let (server, seen) = serve(move |request| {
        let mut reply = origin(request);
        let decoded = serde_json::from_slice::<wire::Request>(&request.body);
        if let (Ok(wire::Request::Summaries { .. }), Reply::Answer(200, body)) =
            (decoded, &mut reply)
        {
            let wire::Answer::Summaries(mut runs) = serde_json::from_slice(body).unwrap() else {
                panic!("expected summaries");
            };
            kinds.push(runs.len());
            if kinds.len() == 1 {
                runs.truncate(2);
            }
            *body = serde_json::to_vec(&wire::Answer::Summaries(runs)).unwrap();
        }
        reply
    });
    let client = client(&server);
    let invocation = "ab".repeat(16);
    let documents: Vec<_> = (0..6_u32)
        .map(|n| {
            let (competitor, round) = (n % 2, n / 2);
            let tail = u8::try_from(n).unwrap() + 1;
            let mut doc = run(tail, "vs", 'a', 1_000 + i64::from(n), 500);
            doc.schedule = Some(store::Schedule {
                invocation: invocation.clone(),
                plan: store::Plan {
                    axis: store::Axis::Param {
                        name: "tool".into(),
                    },
                    competitors: vec!["pbfhogg".into(), "osmium".into()],
                    workloads: vec![String::new()],
                    rounds: 3,
                    builds: vec![vec![0, 0]],
                },
                slot: store::Slot {
                    workload: 0,
                    competitor,
                    round,
                    position: store::position(competitor, 2, round),
                },
                phase: store::Phase::Measure,
            });
            doc
        })
        .collect();
    for document in &documents {
        client.publish(console, document).unwrap();
    }
    let before = seen.lock().unwrap().len();
    let reader = BenchReader::remote(client, "pbfhogg");
    let cells = reader.invocation("AB", None).unwrap();
    let out = super::super::results::format_rounds("AB", &cells);
    assert!(
        out.contains("osmium: median 0.500 ms of 3, 3 planned"),
        "{out}"
    );
    let asked: Vec<wire::Request> = seen.lock().unwrap()[before..]
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    let [
        wire::Request::Select { .. },
        wire::Request::Summaries { uuids: all, .. },
        wire::Request::Summaries { uuids: rest, .. },
        wire::Request::Plan { .. },
        // What the ids it prints are shortened among.
        wire::Request::Select { .. },
        wire::Request::Select { .. },
    ] = asked.as_slice()
    else {
        panic!("{asked:?}");
    };
    assert_eq!(all.len(), 6);
    assert_eq!(rest, &all[2..]);

    let lookup = reader.lookup(&documents[0].uuid, &filter()).unwrap();
    let Found::One(run) = &lookup.found else {
        panic!("a full uuid names one run");
    };
    let view = super::super::results::format_single(run, &lookup.marks, &lookup.ids, 10);
    assert!(
        view.contains(&format!("brokkr results --invocation {invocation}")),
        "{view}"
    );
}

#[test]
fn an_answer_without_an_envelope_is_classified_by_its_status_alone() {
    // A bare 4xx supplies no proof of application; 408 and 429 can retry.
    for (status, retry) in [
        (400, false),
        (404, false),
        (413, false),
        (408, true),
        (429, true),
    ] {
        let failure = classify_refusal(status, true, Ok(b"<html/>"));
        assert!(
            failure.application == Application::Uncertain && failure.retry == retry,
            "{status}: {failure:?}"
        );
    }
    // Anything else may have reached the server, a proxy's 502 and 503 too.
    for status in [500, 502, 503, 504, 301, 204] {
        let failure = classify_refusal(status, true, Ok(b""));
        assert!(
            failure.application == Application::Uncertain && failure.retry,
            "{status}: {failure:?}"
        );
    }
    for malformed in [
        &br#"[["refused","reason",false,false]]"#[..],
        &br#"{"error":{"kind":"refused","message":"m","applied":false,"retry":false,"x":1,"x":2}}"#
            [..],
    ] {
        let failure = classify_refusal(503, true, Ok(malformed));
        assert_eq!(failure.application, Application::Uncertain);
        assert!(failure.retry);
    }
    // An envelope decides over its status.
    let busy = wire::Failure::new(wire::Kind::Busy, "full").encode();
    let failure = classify_refusal(503, true, Ok(&busy));
    assert!(
        failure.application == Application::ProvedUnapplied && failure.retry,
        "{failure:?}"
    );
    let uncertain = wire::Failure::new(wire::Kind::CommitUncertain, "disk").encode();
    assert_eq!(
        classify_refusal(400, true, Ok(&uncertain)).application,
        Application::Uncertain
    );
}
