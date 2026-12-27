//! brokkr's client of a results server: the store's wire contract
//! (`brokkr_bench_store::wire`, `reference/bench-store.md`, On the wire) over blocking
//! HTTP, for a user whose user-wide config names one (`results_server`).
//!
//! An exchange contributes proof only through a current protocol reply or
//! a transport error that occurred before the request could be sent.

use crate::output::ConsoleSession;
use std::sync::LazyLock;
use std::time::Duration;

use super::publication::{self, Admission, Application, Failure, Policy};
use crate::config::ResultsServer;
use crate::error::DevError;
use brokkr_bench_store::wire;
use brokkr_results_client as endpoint;

brokkr_policy::declare! {
    pub(crate) REMOTE_POLICIES in "src/bench/remote.rs" {
        /// Connecting alone, after which the attempt is known never sent.
        const CONNECT_TIMEOUT: Seconds = 10;
        "Results client connect deadline";
        const IDENTITY_CONNECT_TIMEOUT: Seconds = 3;
        "Results identity client connect deadline";
        const IDENTITY_TIMEOUT: Seconds = 10;
        "Results identity client attempt deadline";
    }
}

// Keep ureq's environment precedence, bypass matching, and environment-origin
// flag. Rebuilding a proxy by hand would lose some of that behavior. The
// first client captures it lazily: brokkr never sets or removes a proxy
// variable in its own process, so a startup capture would read the same
// values and only add work to commands that never reach the server.
static ENV_PROXY: LazyLock<Option<ureq::Proxy>> = LazyLock::new(ureq::Proxy::try_from_env);

/// Fix the proxy settings for this invocation on the first call.
pub(crate) fn proxy_from_environment() -> Option<ureq::Proxy> {
    LazyLock::force(&ENV_PROXY).clone()
}

fn named(server: &ResultsServer, message: &str) -> DevError {
    DevError::Database(format!("results server {}: {message}", server.shown))
}

/// A configured results server.
pub(crate) struct Client {
    server: ResultsServer,
    agent: ureq::Agent,
    read: Policy,
    publish: Policy,
}

impl Client {
    pub(crate) fn new(server: &ResultsServer) -> Result<Self, DevError> {
        Self::with_proxy(
            server,
            Policy::READ,
            Policy::PUBLISH,
            proxy_from_environment(),
        )
    }

    fn with_proxy(
        server: &ResultsServer,
        read: Policy,
        publish: Policy,
        proxy: Option<ureq::Proxy>,
    ) -> Result<Self, DevError> {
        let config = ureq::Agent::config_builder()
            .proxy(proxy)
            // Every status is an answer to classify, not an error.
            .http_status_as_error(false)
            // A request is never re-sent elsewhere, a publication least of all.
            .max_redirects(0)
            // The server takes one request per connection; every attempt
            // connects afresh, which is what lets a refused connection prove
            // an attempt unsent.
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .build();
        let agent = endpoint::agent(config).map_err(|error| named(server, &error))?;
        Ok(Self {
            server: server.clone(),
            agent,
            read,
            publish,
        })
    }

    /// The server as messages name it.
    pub(crate) fn shown(&self) -> &str {
        &self.server.shown
    }

    fn named(&self, message: &str) -> DevError {
        named(&self.server, message)
    }

    /// One `POST` of `body`.
    fn post(&self, body: &[u8], remaining: Duration) -> Result<Vec<u8>, Failure> {
        if remaining.is_zero() {
            return Err(Failure {
                application: Application::ProvedUnapplied,
                retry: false,
                message: "the exchange deadline expired before sending".into(),
            });
        }
        let sent = self
            .agent
            .post(self.server.endpoint.clone())
            .config()
            .timeout_global(Some(remaining))
            .build()
            .header(wire::PROTOCOL_HEADER, wire::PROTOCOL_VERSION.to_string())
            .header("content-type", "application/json")
            .send(body);
        answer(sent, true, true)
    }

    /// Retry `exchange` under the read policy until it answers, a failure is
    /// final, or admission ends it. Reads are idempotent, so nothing latches.
    fn retried(
        &self,
        mut exchange: impl FnMut(Duration) -> Result<Vec<u8>, Failure>,
    ) -> Result<Vec<u8>, DevError> {
        let mut admission = Admission::new(self.read);
        loop {
            admission.attempt();
            let failure = match exchange(admission.remaining()) {
                Ok(body) => return Ok(body),
                Err(failure) => failure,
            };
            if !failure.retry || admission.another().is_err() {
                let attempts = crate::output::count(
                    usize::try_from(admission.made()).unwrap_or(usize::MAX),
                    "attempt",
                );
                return Err(self.named(&format!("{} ({attempts})", failure.message)));
            }
        }
    }

    fn route(&self) -> &'static str {
        match self.agent.config().proxy() {
            None => "direct (no proxy configured)",
            Some(proxy) if proxy.is_no_proxy(&self.server.endpoint) => {
                "direct (proxy bypass matches)"
            }
            Some(proxy) => {
                let forward =
                    self.server.endpoint.scheme_str() == Some("http") && !proxy.force_tunnel();
                match proxy.protocol() {
                    ureq::ProxyProtocol::Http if forward => "HTTP forward proxy",
                    ureq::ProxyProtocol::Https if forward => "HTTPS forward proxy",
                    ureq::ProxyProtocol::Http => "HTTP CONNECT proxy",
                    ureq::ProxyProtocol::Https => "HTTPS CONNECT proxy",
                    _ => "configured proxy protocol unsupported by this build",
                }
            }
        }
    }

    /// The destination check before a run is measured: the server answers
    /// and speaks this brokkr's protocol. It proves reachability, not that a
    /// publication will be stored.
    pub(crate) fn probe(&self, console: &ConsoleSession) -> Result<(), DevError> {
        let route = self.route();
        console.detail(&format!("results server {} route: {route}", self.shown()));
        let body = self.retried(|remaining| {
            let sent = endpoint::get(&self.agent, self.server.endpoint.clone())
                .config()
                .timeout_global(Some(remaining))
                .build()
                .call();
            answer(sent, true, true)
        })?;
        let identity = wire::Identity::decode(&body).map_err(|error| self.named(error))?;
        if !identity.matches_protocol() {
            return Err(self.named(&format!(
                "it speaks protocol {}, this brokkr protocol {}: upgrade them together",
                identity.protocol,
                wire::PROTOCOL_VERSION
            )));
        }
        Ok(())
    }

    /// The server's identity answer from one quick attempt, for `brokkr
    /// --version`: a version banner must not sit through the read policy's
    /// retries against a server that is down.
    pub(crate) fn identity_once(server: &ResultsServer) -> Result<Vec<u8>, String> {
        let config = ureq::Agent::config_builder()
            .proxy(proxy_from_environment())
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(IDENTITY_CONNECT_TIMEOUT))
            .timeout_global(Some(IDENTITY_TIMEOUT))
            .build();
        let agent = endpoint::agent(config)?;
        let sent = endpoint::get(&agent, server.endpoint.clone()).call();
        answer(sent, false, false).map_err(|failure| failure.message)
    }

    /// One read request, retried, and its answer.
    pub(crate) fn request(&self, request: &wire::Request) -> Result<wire::Answer, DevError> {
        let body = serde_json::to_vec(request)
            .map_err(|e| self.named(&format!("the request cannot be encoded: {e}")))?;
        let answer = self.retried(|remaining| self.post(&body, remaining))?;
        serde_json::from_slice(&answer).map_err(|e| {
            self.named(&format!(
                "its answer does not decode as protocol {}: {e}",
                wire::PROTOCOL_VERSION
            ))
        })
    }

    /// Send the same encoded publication on each attempt and require its UUID.
    pub(crate) fn publish_bytes(
        &self,
        origin: publication::Origin,
        console: &ConsoleSession,
        uuid: &str,
        body: &[u8],
    ) -> Result<(), DevError> {
        let (named, hint) = publication::Subject::run(uuid);
        self.write_request(
            origin,
            console,
            &publication::Subject {
                named: &named,
                uncertain_hint: &hint,
            },
            uuid,
            body,
            |answer| match answer {
                wire::Answer::Published(ack) => Some(ack),
                _ => None,
            },
        )
        .map(drop)
    }

    #[cfg(test)]
    pub(crate) fn publish(
        &self,
        console: &ConsoleSession,
        document: &brokkr_bench_store::RunDocument,
    ) -> Result<(), DevError> {
        let body = super::document_budget::encode(document)?;
        self.publish_bytes(publication::Origin::Fresh, console, &document.uuid, &body)
    }

    /// Append a mark and require its request UUID on the acknowledgement.
    pub(crate) fn mark(
        &self,
        console: &ConsoleSession,
        request: &brokkr_bench_store::MarkRequest,
        subject: &publication::Subject<'_>,
    ) -> Result<brokkr_bench_store::Marked, DevError> {
        let body = serde_json::to_vec(&wire::Request::Mark {
            request: request.clone(),
        })
        .map_err(|e| DevError::Database(format!("{} cannot be encoded: {e}", subject.named)))?;
        self.write_request(
            publication::Origin::Fresh,
            console,
            subject,
            &request.uuid,
            &body,
            |answer| match answer {
                wire::Answer::Marked(ack) => Some(ack),
                _ => None,
            },
        )
    }

    fn write_request<T>(
        &self,
        origin: publication::Origin,
        console: &ConsoleSession,
        subject: &publication::Subject<'_>,
        uuid: &str,
        body: &[u8],
        acknowledgement: impl Fn(wire::Answer) -> Option<wire::Acknowledgement<T>>,
    ) -> Result<T, DevError> {
        publication::write_from(
            console,
            subject,
            self.shown(),
            self.publish,
            origin,
            |remaining| {
                self.post(body, remaining).and_then(|body| {
                    let answer = serde_json::from_slice(&body).map_err(|error| {
                        Failure::uncertain(
                            true,
                            format!("its acknowledgement could not be decoded: {error}"),
                        )
                    })?;
                    let ack = acknowledgement(answer).ok_or_else(|| {
                        Failure::uncertain(
                            true,
                            "it returned the wrong acknowledgement kind".into(),
                        )
                    })?;
                    if ack.uuid != uuid {
                        return Err(Failure::uncertain(
                            true,
                            format!("it acknowledged UUID {:?}, expected {uuid}", ack.uuid),
                        ));
                    }
                    Ok(ack.outcome)
                })
            },
        )
    }
}

/// Read a response. An intermediary's status can guide retries, but only a
/// current protocol envelope supplies evidence of non-application.
fn answer(
    sent: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    read_refusal: bool,
    require_protocol: bool,
) -> Result<Vec<u8>, Failure> {
    let mut response = sent.map_err(|error| transport(&error))?;
    let status = response.status().as_u16();
    if status != 200 && !read_refusal {
        return Err(Failure::uncertain(false, format!("answered HTTP {status}")));
    }
    // Require exactly one current header on write and read exchanges. The
    // version banner keeps its tolerant identity read across versions.
    let mut protocols = response.headers().get_all(wire::PROTOCOL_HEADER).iter();
    let protocol = protocols
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u32>().ok());
    let current = protocol == Some(wire::PROTOCOL_VERSION) && protocols.next().is_none();
    let body = if status == 200 && read_refusal {
        // Successful store reads can return a whole run and its evidence.
        // A fixed cap could make locally readable history inaccessible remotely.
        // Refusals use the transport's default cap since they carry diagnostics.
        response
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_vec()
    } else {
        response.body_mut().read_to_vec()
    };
    let invalid_protocol = "missing, invalid or mismatched response protocol header";
    if status == 200 {
        let body = body.map_err(|error| {
            Failure::uncertain(true, format!("its answer could not be read: {error}"))
        })?;
        if require_protocol && !current {
            let why = match protocol {
                Some(other) if other != wire::PROTOCOL_VERSION => format!(
                    "response declared protocol {other}, this brokkr protocol {}: upgrade them together",
                    wire::PROTOCOL_VERSION
                ),
                _ => invalid_protocol.to_owned(),
            };
            return Err(Failure::uncertain(true, why));
        }
        return Ok(body);
    }
    let mut failure = classify_refusal(
        status,
        current,
        body.as_deref().map_err(ToString::to_string),
    );
    if require_protocol && !current {
        failure.message.push_str(&format!(" ({invalid_protocol})"));
    }
    Err(failure)
}

fn classify_refusal(status: u16, current: bool, body: Result<&[u8], String>) -> Failure {
    if current
        && let Ok(bytes) = &body
        && let Some(envelope) = wire::Failure::decode(bytes)
    {
        let class = envelope.classify_attempt();
        return Failure {
            application: if class.unapplied {
                Application::ProvedUnapplied
            } else {
                Application::Uncertain
            },
            retry: class.retry,
            message: format!("{} (HTTP {status}): {}", envelope.kind, envelope.message),
        };
    }
    let message = match body {
        Ok(_) => format!("HTTP {status} without an error envelope"),
        Err(error) => format!("HTTP {status} error body could not be read: {error}"),
    };
    Failure::uncertain(
        !(400..500).contains(&status) || matches!(status, 408 | 429),
        message,
    )
}

/// A transport error. Proved unsent only when the connection never existed:
/// the name did not resolve, connecting timed out, it was refused, or a
/// proxy refused or abandoned the CONNECT that would carry the tunnel. ureq
/// connects before it sends, makes one connection per attempt here (no
/// redirects, no idle pool) and retries nothing itself; and on Linux a TCP
/// socket reports `ECONNREFUSED` only from `SYN_SENT` (an established one
/// reports a reset as `ECONNRESET` or `EPIPE`), while ureq synthesizes
/// `ConnectionRefused` only in its connect loop. A change of transport (a
/// proxy protocol, another client) must re-establish this. Every other
/// error, the unreachable kinds included (an established socket can report
/// them too), may have followed a request that left.
fn transport(error: &ureq::Error) -> Failure {
    let unsent = match error {
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => true,
        ureq::Error::Timeout(timeout) => {
            matches!(timeout, ureq::Timeout::Resolve | ureq::Timeout::Connect)
        }
        ureq::Error::Io(io) => io.kind() == std::io::ErrorKind::ConnectionRefused,
        // ureq raises this when the proxy stops answering before a complete
        // CONNECT response or answers it with a status other than 200. Both
        // come before the tunnel exists, so the origin request never left.
        ureq::Error::ConnectProxyFailed(_) => true,
        _ => false,
    };
    Failure {
        application: if unsent {
            Application::ProvedUnapplied
        } else {
            Application::Uncertain
        },
        retry: true,
        message: if unsent {
            format!("cannot reach it: {error}")
        } else {
            format!("the exchange failed, perhaps after the request left: {error}")
        },
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
pub(super) mod tests;
