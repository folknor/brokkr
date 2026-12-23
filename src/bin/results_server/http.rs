//! The HTTP layer: straumr's blocking HTTP/1.1 server, one request per
//! connection, with admission and time bounds from [`Limits`].
//!
//! A request is routed and checked from its head alone (path, method,
//! protocol, declared length), then admitted (an in-flight slot and a byte
//! reservation) before its body is polled, so an unadmitted body is never
//! read: straumr sends no `100 Continue` for it, and the refusal goes out at
//! once. Delivery of such an early answer is best effort; a peer still
//! sending may see the connection reset instead. An admitted body is read
//! under its own deadline and handed to the worker as a job; the handler
//! waits for the reply until the job's deadline.
//!
//! Every answer this layer writes carries the protocol header and, for a
//! failure, the wire envelope. straumr's own refusals of malformed HTTP carry
//! neither, and a client classifies them by status alone.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;
use straumr_server::blocking::{Config, Context, Decision, Server};
use straumr_server::{
    BodyError, BodyLimit, FinalStatus, HeadErrors, ListenerEvent, RequestHead, Response,
};
use ureq::http::StatusCode;

use crate::Limits;
use crate::worker::{Admission, Capacity, EnqueueError, Queue, Waiting};
use brokkr_bench_store::wire::{self, Kind, Reply};

pub(crate) fn config(limits: Limits) -> Result<Config, String> {
    let head = limits.head_buffer_bytes;
    // Let the route and protocol checks precede our own size refusal.
    let http_limits = straumr_server::Limits::new()
        .with_max_body(BodyLimit(u64::MAX))
        .try_with_max_head_bytes(head)
        .and_then(|l| l.try_with_max_start_line(head))
        .and_then(|l| l.try_with_max_header_bytes(head))
        .and_then(|l| l.try_with_max_field_line(head))
        .map_err(|error| format!("invalid request head limit: {error}"))?;
    Ok(Config {
        transport: straumr_server::TransportConfig {
            connection_timeout: Some(limits.connection),
            write_timeout: limits.connection,
            ..straumr_server::TransportConfig::default()
        },
        exchange: straumr_server::ExchangeConfig {
            head_timeouts: straumr_server::HeadTimeouts {
                head: limits.head,
                idle: None,
            },
            head_errors: HeadErrors::Empty,
            route_unknown_expectations: true,
            limits: http_limits,
            ..straumr_server::ExchangeConfig::default()
        },
        cancel_on_disconnect: true,
        body_timeout: limits.body,
        // One connection past the limit is closed unanswered, never queued.
        admission: straumr_server::Admission {
            max_connections: limits.connections,
            max_pending: 0,
            accept_retry: limits.accept_retry,
            drain_timeout: Duration::ZERO,
            ..straumr_server::Admission::default()
        },
        collection_limit: BodyLimit(limits.max_request_bytes),
        ..Config::default()
    })
}

/// What every connection shares.
pub(crate) struct Shared {
    pub(crate) limits: Limits,
    queue: Queue,
    capacity: Arc<Mutex<Capacity>>,
    busy_replies: AtomicU64,
    /// Identity resolved before serving, shared by every GET.
    identity: wire::Identity,
}

impl Shared {
    pub(crate) fn new(
        limits: Limits,
        budget: usize,
        queue: Queue,
        identity: wire::Identity,
    ) -> Self {
        Self {
            limits,
            queue,
            capacity: Arc::new(Mutex::new(Capacity {
                slots: limits.in_flight,
                units: budget,
            })),
            busy_replies: AtomicU64::new(0),
            identity,
        }
    }

    pub(crate) fn admit(&self, length: u64) -> Option<Admission> {
        let units = usize::try_from(length.div_ceil(self.limits.reservation_unit).max(1)).ok()?;
        let mut free = self.capacity.lock().unwrap_or_else(PoisonError::into_inner);
        if free.slots == 0 || free.units < units {
            return None;
        }
        free.slots -= 1;
        free.units -= units;
        Some(Admission {
            capacity: Arc::clone(&self.capacity),
            units,
        })
    }

    #[cfg(test)]
    pub(crate) fn available_admission(&self) -> (usize, usize) {
        let free = self.capacity.lock().unwrap_or_else(PoisonError::into_inner);
        (free.slots, free.units)
    }

    pub(crate) fn submit(
        &self,
        id: u64,
        body: Vec<u8>,
        admission: Admission,
    ) -> Result<Waiting, Reply> {
        self.queue
            .enqueue(id, body, admission, self.limits.wait)
            .map_err(|error| match error {
                EnqueueError::Full => Reply::failure(Kind::Busy, "the store's queue is full"),
                EnqueueError::Closed => Reply::failure(Kind::Busy, "the store worker has stopped"),
            })
    }
}

fn events(rx: mpsc::Receiver<ListenerEvent>) {
    for event in rx {
        match event {
            ListenerEvent::Rejected { id, total, .. } if total.is_power_of_two() => crate::log(
                &format!("request {id}: connection cap reached; rejected {total} total"),
            ),
            ListenerEvent::AcceptRetry { error, .. } => {
                crate::log(&format!("accept failed, retrying: {error}"));
            }
            ListenerEvent::Failure {
                id, phase, error, ..
            } if error.kind() == std::io::ErrorKind::TimedOut => {
                crate::log(&format!("request {id}: deadline expired during {phase:?}"));
            }
            ListenerEvent::Panicked { id, phase, .. } => {
                crate::log(&format!("request {id}: panic during {phase:?}"));
            }
            _ => {}
        }
    }
}

pub(crate) fn serve(listener: Server, shared: Arc<Shared>) -> Result<(), String> {
    let stop = listener.shutdown_handle();
    let (tx, rx) = mpsc::sync_channel(256);
    std::thread::Builder::new()
        .name("listener-events".into())
        .spawn(move || events(rx))
        .map_err(|e| format!("cannot start listener diagnostics: {e}"))?;
    let result = listener
        .with_events(tx)
        .serve_with_context(move |head, ctx| {
            let id = ctx.id();
            let admission = match route(head, &shared, id) {
                Ok(admission) => admission,
                Err(response) => return Decision::Respond(response),
            };
            let shared = Arc::clone(&shared);
            Decision::ReadBody(move |body: Result<Vec<u8>, BodyError>, ctx: &Context<'_>| {
                ctx.check()?;
                let answer = match body {
                    Ok(body) => match shared.submit(id, body, admission) {
                        Ok(waiting) => waiting.answer(ctx)?,
                        Err(failure) => failure,
                    },
                    Err(BodyError::Timeout(_)) => {
                        Reply::failure(Kind::ReadTimeout, "the request body did not arrive in time")
                    }
                    Err(error) => Reply::failure(
                        Kind::BadRequest,
                        format!("the request body could not be read: {error}"),
                    ),
                };
                Ok(reply(
                    &shared,
                    id,
                    answer.failure.map_or(StatusCode::OK, status),
                    answer,
                ))
            })
        });
    let survivors = stop.wait(Duration::from_secs(5));
    if survivors != 0 {
        crate::log(&format!(
            "{survivors} connections still active after shutdown"
        ));
    }
    result
        .map(|_| ())
        .map_err(|e| format!("cannot accept connections: {e}"))
}

/// The HTTP adapter's status for a failure. Wire spellings and evidence
/// about application and retries belong to the shared protocol.
pub(crate) fn status(kind: Kind) -> StatusCode {
    match kind {
        Kind::Refused | Kind::BadRequest => StatusCode::BAD_REQUEST,
        Kind::Conflict => StatusCode::CONFLICT,
        Kind::Failed | Kind::CommitUncertain | Kind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        Kind::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        Kind::Busy => StatusCode::SERVICE_UNAVAILABLE,
        Kind::ReadTimeout => StatusCode::REQUEST_TIMEOUT,
        Kind::WaitExpired { .. } => StatusCode::GATEWAY_TIMEOUT,
    }
}

fn respond(code: StatusCode, body: Vec<u8>) -> Response {
    // Every code this layer answers with is a final status.
    Response::new(FinalStatus::new(code.as_u16()).unwrap_or(FinalStatus::INTERNAL_SERVER_ERROR))
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .header(wire::PROTOCOL_HEADER, wire::PROTOCOL_VERSION.to_string())
        .body(body)
}

fn reply(shared: &Shared, id: u64, code: StatusCode, answer: Reply) -> Response {
    if let Some(kind) = answer.failure {
        let count = if kind == Kind::Busy {
            let n = shared
                .busy_replies
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            format!("; busy total {n}")
        } else {
            String::new()
        };
        crate::log(&format!(
            "request {id}: answered {} {}{count}",
            code.as_u16(),
            kind.name()
        ));
    }
    // Send the complete serialized reply so a successful read preserves
    // all requested evidence. Connection admission limits concurrent replies.
    respond(code, answer.body)
}

// The route, method and length refusals have their own HTTP statuses.
fn refuse(
    shared: &Shared,
    id: u64,
    code: StatusCode,
    kind: Kind,
    message: impl Into<String>,
) -> Response {
    reply(shared, id, code, Reply::failure(kind, message))
}

/// The server's identity, for a health check and for `deploy`: no store
/// access. `build` is the running executable's digest; `probe`, when the
/// query gives one, is echoed, so a caller knows the answer was made for its
/// request.
fn identity(shared: &Shared, id: u64, query: Option<&str>) -> Response {
    let probe = match crate::identity::probe_of(query) {
        Ok(probe) => probe,
        Err(message) => {
            return refuse(
                shared,
                id,
                StatusCode::BAD_REQUEST,
                Kind::BadRequest,
                message,
            );
        }
    };
    match shared.identity.encode(probe) {
        Ok(body) => respond(StatusCode::OK, body),
        Err(_) => refuse(
            shared,
            id,
            StatusCode::INTERNAL_SERVER_ERROR,
            Kind::Internal,
            "cannot encode the server identity",
        ),
    }
}

fn route(request: &RequestHead<'_>, shared: &Shared, id: u64) -> Result<Admission, Response> {
    if request.path() != wire::PATH {
        return Err(refuse(
            shared,
            id,
            StatusCode::NOT_FOUND,
            Kind::BadRequest,
            "no such route",
        ));
    }
    match request.method_str() {
        // Health checks can discover the protocol without knowing it first.
        "GET" => return Err(identity(shared, id, request.query())),
        "POST" => {}
        _ => {
            return Err(refuse(
                shared,
                id,
                StatusCode::METHOD_NOT_ALLOWED,
                Kind::BadRequest,
                "only GET and POST are served",
            ));
        }
    }
    let protocol = request.header_str(wire::PROTOCOL_HEADER).map(str::trim);
    if protocol != Some(wire::PROTOCOL_VERSION.to_string().as_str()) {
        return Err(refuse(
            shared,
            id,
            StatusCode::BAD_REQUEST,
            Kind::BadRequest,
            format!(
                "this server speaks protocol {}; the request names {}",
                wire::PROTOCOL_VERSION,
                protocol.unwrap_or("none")
            ),
        ));
    }
    let Some(length) = request.content_length() else {
        return Err(refuse(
            shared,
            id,
            StatusCode::LENGTH_REQUIRED,
            Kind::BadRequest,
            "a request needs a Content-Length",
        ));
    };
    if length > shared.limits.max_request_bytes {
        return Err(refuse(
            shared,
            id,
            StatusCode::PAYLOAD_TOO_LARGE,
            Kind::TooLarge,
            format!(
                "the request is {length} bytes; this server reads at most {}",
                shared.limits.max_request_bytes
            ),
        ));
    }
    let Some(admission) = shared.admit(length) else {
        return Err(refuse(
            shared,
            id,
            StatusCode::SERVICE_UNAVAILABLE,
            Kind::Busy,
            "the server is at capacity",
        ));
    };
    Ok(admission)
}
