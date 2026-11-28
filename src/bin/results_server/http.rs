//! The HTTP layer: hyper's HTTP/1.1 server on tokio, one request per
//! connection, with admission and time bounds from [`Limits`].
//!
//! A request is routed and checked from its head alone (path, method,
//! protocol, declared length), then admitted (an in-flight slot and a byte
//! reservation) before its body is polled, so an unadmitted body is never
//! read: hyper sends no `100 Continue` for it, and the refusal goes out at
//! once. Delivery of such an early answer is best effort; a peer still
//! sending may see the connection reset instead. An admitted body is read
//! under its own deadline and handed to the worker as a job; the handler
//! waits for the reply until the job's deadline.
//!
//! Every answer this layer writes carries the protocol header and, for a
//! failure, the wire envelope. hyper's own refusals of malformed HTTP carry
//! neither, and a client classifies them by status alone.

use std::convert::Infallible;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::TrySendError;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, oneshot};

use crate::Limits;
use crate::store::wire::{self, Kind, Reply};
use crate::worker::{Admission, Job, Queue};

/// Validate the wire header name at compile time.
const PROTOCOL_HEADER: HeaderName = HeaderName::from_static(wire::PROTOCOL_HEADER);

/// What every connection shares.
pub(crate) struct Shared {
    pub(crate) limits: Limits,
    queue: Queue,
    connections: Arc<Semaphore>,
    in_flight: Arc<Semaphore>,
    budget: Arc<Semaphore>,
    next_request: AtomicU64,
    rejected_connections: AtomicU64,
    busy_replies: AtomicU64,
    /// The digest of the executable this process runs
    /// ([`crate::identity::executable_digest`]), none when it could not be
    /// read: the identity route then omits it, and no deploy can confirm
    /// this server.
    build: Option<String>,
}

impl Shared {
    pub(crate) fn new(limits: Limits, budget: usize, queue: Queue, build: Option<String>) -> Self {
        Self {
            limits,
            queue,
            connections: Arc::new(Semaphore::new(limits.connections)),
            in_flight: Arc::new(Semaphore::new(limits.in_flight)),
            budget: Arc::new(Semaphore::new(budget)),
            next_request: AtomicU64::new(1),
            rejected_connections: AtomicU64::new(0),
            busy_replies: AtomicU64::new(0),
            build,
        }
    }

    pub(crate) fn admit(&self, length: u64) -> Option<Admission> {
        let units = u32::try_from(length.div_ceil(self.limits.reservation_unit).max(1)).ok()?;
        let slot = Arc::clone(&self.in_flight).try_acquire_owned().ok()?;
        let reservation = Arc::clone(&self.budget)
            .try_acquire_many_owned(units)
            .ok()?;
        Some(Admission {
            _slot: slot,
            _reservation: reservation,
        })
    }

    #[cfg(test)]
    pub(crate) fn available_admission(&self) -> (usize, usize) {
        (
            self.in_flight.available_permits(),
            self.budget.available_permits(),
        )
    }
}

/// Accept connections until `stop` resolves or the worker stops; the latter
/// is an error, so the process exits non-zero and its manager restarts it.
pub(crate) async fn serve(
    listener: TcpListener,
    shared: Arc<Shared>,
    mut worker_gone: oneshot::Receiver<()>,
    stop: impl Future<Output = ()>,
) -> Result<(), String> {
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = &mut worker_gone => return Err("the store worker stopped".to_owned()),
            () = &mut stop => return Ok(()),
            accepted = accept(&listener, shared.limits.accept_retry) => {
                let stream = accepted?;
                let id = shared.next_request.fetch_add(1, Ordering::Relaxed);
                let Ok(slot) = Arc::clone(&shared.connections).try_acquire_owned() else {
                    let count = shared.rejected_connections.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                    if count.is_power_of_two() {
                        crate::log(&format!("request {id}: connection cap reached; rejected {count} total"));
                    }
                    drop(stream);
                    continue;
                };
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    connection(stream, shared, id).await;
                    drop(slot);
                });
            }
        }
    }
}

async fn accept(listener: &TcpListener, retry: Duration) -> Result<TcpStream, String> {
    let mut retrying = false;
    loop {
        match listener.accept().await {
            Ok((stream, _)) => return Ok(stream),
            Err(error) if retryable_accept(&error) => {
                if !retrying {
                    crate::log(&format!("accept failed, retrying: {error}"));
                    retrying = true;
                }
                tokio::time::sleep(retry).await;
            }
            Err(error) => return Err(format!("cannot accept connections: {error}")),
        }
    }
}

// Linux can return pending network errors from the incoming socket at
// accept. Retry those and temporary resource exhaustion on this listener.
pub(crate) fn retryable_accept(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::EINTR
                | libc::EAGAIN
                | libc::ECONNABORTED
                | libc::ECONNRESET
                | libc::EPROTO
                | libc::ENETDOWN
                | libc::ENOPROTOOPT
                | libc::EHOSTDOWN
                | libc::ENONET
                | libc::EHOSTUNREACH
                | libc::EOPNOTSUPP
                | libc::ENETUNREACH
                | libc::EMFILE
                | libc::ENFILE
                | libc::ENOBUFS
                | libc::ENOMEM
        )
    )
}

async fn connection(stream: TcpStream, shared: Arc<Shared>, id: u64) {
    let limits = shared.limits;
    let service = service_fn(move |request| {
        let shared = Arc::clone(&shared);
        async move { Ok::<_, Infallible>(handle(request, &shared, id).await) }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(limits.head)
        .keep_alive(false)
        .max_buf_size(limits.head_buffer_bytes);
    let served = builder.serve_connection(TokioIo::new(stream), service);
    match tokio::time::timeout(limits.connection, served).await {
        Err(_) => crate::log(&format!("request {id}: connection deadline expired")),
        Ok(Err(error)) if error.is_timeout() => {
            crate::log(&format!("request {id}: request head deadline expired"));
        }
        Ok(_) => {}
    }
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

fn respond(code: StatusCode, body: Vec<u8>) -> Response<Full<Bytes>> {
    // Typed status and headers make response construction infallible.
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = code;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    // A cached identity could report a build no live process runs.
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PROTOCOL_HEADER, HeaderValue::from(wire::PROTOCOL_VERSION));
    response
}

fn reply(shared: &Shared, id: u64, code: StatusCode, answer: Reply) -> Response<Full<Bytes>> {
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
    respond(code, answer.body)
}

// The route, method and length refusals have their own HTTP statuses.
fn refuse(
    shared: &Shared,
    id: u64,
    code: StatusCode,
    kind: Kind,
    message: impl Into<String>,
) -> Response<Full<Bytes>> {
    reply(shared, id, code, Reply::failure(kind, message))
}

/// The server's identity, for a health check and for `deploy`: no store
/// access. `build` is the running executable's digest; `probe`, when the
/// query gives one, is echoed, so a caller knows the answer was made for its
/// request.
fn identity(shared: &Shared, id: u64, query: Option<&str>) -> Response<Full<Bytes>> {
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
    let mut body = serde_json::json!({
        "server": crate::identity::SERVER,
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": wire::PROTOCOL_VERSION,
    });
    if let Some(build) = &shared.build {
        body["build"] = build.as_str().into();
    }
    if let Some(stamp) = crate::identity::own_stamp() {
        body["stamp"] = stamp.into();
    }
    if let Some(probe) = probe {
        body["probe"] = probe.into();
    }
    respond(StatusCode::OK, body.to_string().into_bytes())
}

async fn handle(request: Request<Incoming>, shared: &Shared, id: u64) -> Response<Full<Bytes>> {
    if request.uri().path() != wire::PATH {
        return refuse(
            shared,
            id,
            StatusCode::NOT_FOUND,
            Kind::BadRequest,
            "no such route",
        );
    }
    match *request.method() {
        // Health checks can discover the protocol without knowing it first.
        Method::GET => return identity(shared, id, request.uri().query()),
        Method::POST => {}
        _ => {
            return refuse(
                shared,
                id,
                StatusCode::METHOD_NOT_ALLOWED,
                Kind::BadRequest,
                "only GET and POST are served",
            );
        }
    }
    let protocol = request
        .headers()
        .get(PROTOCOL_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    if protocol != Some(wire::PROTOCOL_VERSION.to_string().as_str()) {
        return refuse(
            shared,
            id,
            StatusCode::BAD_REQUEST,
            Kind::BadRequest,
            format!(
                "this server speaks protocol {}; the request names {}",
                wire::PROTOCOL_VERSION,
                protocol.unwrap_or("none")
            ),
        );
    }
    let length = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let Some(length) = length else {
        return refuse(
            shared,
            id,
            StatusCode::LENGTH_REQUIRED,
            Kind::BadRequest,
            "a request needs a Content-Length",
        );
    };
    if length > shared.limits.max_request_bytes {
        return refuse(
            shared,
            id,
            StatusCode::PAYLOAD_TOO_LARGE,
            Kind::TooLarge,
            format!(
                "the request is {length} bytes; this server reads at most {}",
                shared.limits.max_request_bytes
            ),
        );
    }
    let Some(admission) = shared.admit(length) else {
        return refuse(
            shared,
            id,
            StatusCode::SERVICE_UNAVAILABLE,
            Kind::Busy,
            "the server is at capacity",
        );
    };
    let body = read_body(request.into_body(), length, shared.limits.body).await;
    let answer = match body {
        Ok(body) => submit(shared, id, body, admission).await,
        Err(failure) => failure,
    };
    let code = answer.failure.map_or(StatusCode::OK, status);
    reply(shared, id, code, answer)
}

async fn read_body(body: Incoming, length: u64, timeout: Duration) -> Result<Bytes, Reply> {
    let cap = usize::try_from(length).unwrap_or(usize::MAX);
    let read = Limited::new(body, cap).collect();
    let body = match tokio::time::timeout(timeout, read).await {
        Err(_) => {
            return Err(Reply::failure(
                Kind::ReadTimeout,
                "the request body did not arrive in time",
            ));
        }
        Ok(Err(error)) => {
            return Err(Reply::failure(
                Kind::BadRequest,
                format!("the request body could not be read: {error}"),
            ));
        }
        Ok(Ok(collected)) => collected.to_bytes(),
    };
    if u64::try_from(body.len()).ok() != Some(length) {
        return Err(Reply::failure(
            Kind::BadRequest,
            "the request body does not match its Content-Length",
        ));
    }
    Ok(body)
}

/// Queue a body for the worker and wait for its reply until the job's
/// deadline. However this future ends, its `Waiting` withdraws a job that has
/// not started.
pub(crate) async fn submit(shared: &Shared, id: u64, body: Bytes, admission: Admission) -> Reply {
    let (job, waiting) = Job::new(id, body, admission, shared.limits.wait);
    match shared.queue.try_send(job) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            return Reply::failure(Kind::Busy, "the store's queue is full");
        }
        Err(TrySendError::Disconnected(_)) => {
            return Reply::failure(Kind::Busy, "the store worker has stopped");
        }
    }
    waiting.answer().await
}
