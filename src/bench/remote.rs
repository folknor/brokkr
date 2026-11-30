//! brokkr's client of a results server: the store's wire contract
//! (`store::wire`, `reference/bench-store.md`, On the wire) over blocking
//! HTTP, for a user whose user-wide config names one (`results_server`).
//!
//! One attempt is one HTTP exchange. Its answer is classified by the failure
//! envelope when there is one (`wire::Failure::classify_attempt`). A bare
//! 4xx leaves application uncertain and is final except for 408 and 429,
//! which can retry within the ordinary budget. Other bare statuses are
//! uncertain and retryable. A transport error proves non-application only
//! when no byte of the request can have left.
//! Retries follow [`super::publication`]'s admission; an attempt is never cut
//! short of the server's own connection deadline, so a server that is not
//! stuck always answers or closes first.

use crate::output::ConsoleSession;
use std::sync::LazyLock;

use super::publication::{self, Admission, Application, Attempt, Policy};
use super::store::wire;
use crate::config::ResultsServer;
use crate::error::DevError;

#[path = "../bin/results_server/endpoint.rs"]
pub(crate) mod endpoint;

crate::policy::declare! {
    REMOTE_POLICIES in "src/bench/remote.rs" {
        /// One attempt's whole wait, connecting to the last byte of the answer. It
        /// outlasts the server's deadline by an allowance for a proxy in between.
        const ATTEMPT_TIMEOUT: Seconds = wire::CONNECTION_DEADLINE.as_secs() + 30;
        "Results client attempt deadline";
        /// Connecting alone, after which the attempt is known never sent.
        const CONNECT_TIMEOUT: Seconds = 10;
        "Results client connect deadline";
        const IDENTITY_CONNECT_TIMEOUT: Seconds = 3;
        "Results identity client connect deadline";
        const IDENTITY_TIMEOUT: Seconds = 10;
        "Results identity client attempt deadline";
    }
}

const _: () = {
    assert!(ATTEMPT_TIMEOUT.as_nanos() > wire::CONNECTION_DEADLINE.as_nanos());
    // A failed connect can leave time to retry. A full attempt can run
    // past retry admission and still wait for the server's own deadline.
    assert!(CONNECT_TIMEOUT.as_nanos() < Policy::READ.window.as_nanos());
    assert!(Policy::READ.window.as_nanos() < ATTEMPT_TIMEOUT.as_nanos());
};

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

/// What one exchange came to.
enum Exchange {
    /// A 200 whose body was read whole.
    Answered(Vec<u8>),
    /// A 200 whose body could not be read.
    Unreadable(String),
    Failed(Failure),
}

/// A failed exchange, classified.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    application: Application,
    retry: bool,
    message: String,
}

/// A configured results server.
pub(crate) struct Client {
    server: ResultsServer,
    agent: ureq::Agent,
    read: Policy,
    publish: Policy,
}

impl Client {
    pub(crate) fn new(server: &ResultsServer) -> Self {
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
    ) -> Self {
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
            .timeout_global(Some(ATTEMPT_TIMEOUT))
            .build();
        Self {
            server: server.clone(),
            agent: ureq::Agent::new_with_config(config),
            read,
            publish,
        }
    }

    /// The server as messages name it.
    pub(crate) fn shown(&self) -> &str {
        &self.server.shown
    }

    fn named(&self, message: &str) -> DevError {
        DevError::Database(format!("results server {}: {message}", self.server.shown))
    }

    /// One `POST` of `body`.
    fn post(&self, body: &[u8]) -> Exchange {
        let sent = self
            .agent
            .post(self.server.endpoint.clone())
            .header(wire::PROTOCOL_HEADER, wire::PROTOCOL_VERSION.to_string())
            .header("content-type", "application/json")
            .send(body);
        answer(sent, true)
    }

    /// Retry `exchange` under the read policy until it answers, a failure is
    /// final, or admission ends it. Reads are idempotent, so nothing latches.
    fn retried(&self, mut exchange: impl FnMut() -> Exchange) -> Result<Vec<u8>, DevError> {
        let mut admission = Admission::new(self.read);
        loop {
            admission.attempt();
            let failure = match exchange() {
                Exchange::Answered(body) => return Ok(body),
                Exchange::Unreadable(why) => Failure {
                    application: Application::Uncertain,
                    retry: true,
                    message: format!("its answer could not be read: {why}"),
                },
                Exchange::Failed(failure) => failure,
            };
            if !failure.retry || admission.another(false).is_err() {
                let attempts = crate::output::count(
                    usize::try_from(admission.made()).unwrap_or(usize::MAX),
                    "attempt",
                );
                return Err(self.named(&format!("{} ({attempts})", failure.message)));
            }
        }
    }

    /// The destination check before a run is measured: the server answers
    /// and speaks this brokkr's protocol. It proves reachability, not that a
    /// publication will be stored.
    pub(crate) fn probe(&self, console: &ConsoleSession) -> Result<(), DevError> {
        let route = match self.agent.config().proxy() {
            None => "direct (no proxy configured)",
            Some(proxy) if proxy.is_no_proxy(&self.server.endpoint) => {
                "direct (proxy bypass matches)"
            }
            Some(proxy) => match proxy.protocol() {
                ureq::ProxyProtocol::Http => "HTTP CONNECT proxy",
                ureq::ProxyProtocol::Https => "HTTPS CONNECT proxy",
                _ => "configured proxy protocol unsupported by this build",
            },
        };
        console.detail(&format!("results server {} route: {route}", self.shown()));
        let body = self.retried(|| get_identity(&self.agent, &self.server, true))?;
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
        let agent = ureq::Agent::new_with_config(config);
        match get_identity(&agent, server, false) {
            Exchange::Answered(body) => Ok(body),
            Exchange::Unreadable(why) => Err(format!("its answer could not be read: {why}")),
            Exchange::Failed(failure) => Err(failure.message),
        }
    }

    /// One read request, retried, and its answer.
    pub(crate) fn request(&self, request: &wire::Request) -> Result<wire::Answer, DevError> {
        let body = serde_json::to_vec(request)
            .map_err(|e| self.named(&format!("the request cannot be encoded: {e}")))?;
        let answer = self.retried(|| self.post(&body))?;
        serde_json::from_slice(&answer).map_err(|e| {
            self.named(&format!(
                "its answer does not decode as protocol {}: {e}",
                wire::PROTOCOL_VERSION
            ))
        })
    }

    /// Publish `document`, retried and latched ([`publication::publish`]).
    /// A 200 acknowledges the publication whatever its body says.
    pub(crate) fn publish(
        &self,
        console: &ConsoleSession,
        document: &super::store::RunDocument,
    ) -> Result<(), DevError> {
        let request = wire::Request::Publish {
            document: Box::new(document.clone()),
        };
        // Encoded once: every retry sends the same bytes, under the same uuid.
        let body = serde_json::to_vec(&request).map_err(|e| {
            DevError::Database(format!("run {} cannot be encoded: {e}", document.uuid))
        })?;
        publication::publish(
            console,
            &document.uuid,
            &self.server.shown,
            self.publish,
            || match self.post(&body) {
                Exchange::Answered(answer) => {
                    if !matches!(
                        serde_json::from_slice::<wire::Answer>(&answer),
                        Ok(wire::Answer::Published(_))
                    ) {
                        console.warn(&format!(
                            "results server {} acknowledged run {} with an answer that does not read as a publication's",
                            self.server.shown, document.uuid
                        ));
                    }
                    Attempt::Settled
                }
                Exchange::Unreadable(why) => {
                    console.warn(&format!(
                        "results server {} acknowledged run {}, but its answer could not be read: {why}",
                        self.server.shown, document.uuid
                    ));
                    Attempt::Settled
                }
                Exchange::Failed(failure) => Attempt::Failed {
                    application: failure.application,
                    retry: failure.retry,
                    message: failure.message,
                },
            },
        )
    }

    /// Append the mark `request`, retried and latched as a publication is,
    /// with the mark's own uuid. A 200 settles it; its answer is `None`
    /// when the body does not read as a mark's, which is warned.
    pub(crate) fn mark(
        &self,
        console: &ConsoleSession,
        request: &super::store::MarkRequest,
        subject: &publication::Subject<'_>,
    ) -> Result<Option<super::store::Marked>, DevError> {
        let body = serde_json::to_vec(&wire::Request::Mark {
            request: request.clone(),
        })
        .map_err(|e| DevError::Database(format!("{} cannot be encoded: {e}", subject.named)))?;
        let mut marked = None;
        publication::write(
            console,
            subject,
            &self.server.shown,
            self.publish,
            || match self.post(&body) {
                Exchange::Answered(answer) => {
                    match serde_json::from_slice::<wire::Answer>(&answer) {
                        Ok(wire::Answer::Marked(m)) => marked = Some(m),
                        _ => console.warn(&format!(
                            "results server {} acknowledged {} with an answer that does not read as a mark's",
                            self.server.shown, subject.named
                        )),
                    }
                    Attempt::Settled
                }
                Exchange::Unreadable(why) => {
                    console.warn(&format!(
                        "results server {} acknowledged {}, but its answer could not be read: {why}",
                        self.server.shown, subject.named
                    ));
                    Attempt::Settled
                }
                Exchange::Failed(failure) => Attempt::Failed {
                    application: failure.application,
                    retry: failure.retry,
                    message: failure.message,
                },
            },
        )?;
        Ok(marked)
    }
}

fn get_identity(agent: &ureq::Agent, server: &ResultsServer, read_refusal: bool) -> Exchange {
    let sent = endpoint::get(agent, server.endpoint.clone()).call();
    answer(sent, read_refusal)
}

/// Read what one exchange came to.
fn answer(
    sent: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    read_refusal: bool,
) -> Exchange {
    let mut response = match sent {
        Ok(response) => response,
        Err(error) => return Exchange::Failed(transport(&error)),
    };
    let status = response.status().as_u16();
    // The version query reports the status immediately. It has no retry
    // policy depending on an envelope and displays no remote error text.
    if status != 200 && !read_refusal {
        return Exchange::Failed(Failure {
            application: Application::Uncertain,
            retry: false,
            message: format!("answered HTTP {status}"),
        });
    }
    let body = if read_refusal {
        // The server does not cap its answers, so the store client does not
        // cap its reading.
        response
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_vec()
    } else {
        response.body_mut().read_to_vec()
    };
    if status == 200 {
        return match body {
            Ok(body) => Exchange::Answered(body),
            Err(error) => Exchange::Unreadable(error.to_string()),
        };
    }
    Exchange::Failed(classify_refusal(status, &body.unwrap_or_default()))
}

/// Classify a non-200 answer. Without an envelope, status controls retries.
fn classify_refusal(status: u16, body: &[u8]) -> Failure {
    if let Some(envelope) = wire::Failure::decode(body) {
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
    let message = format!("HTTP {status} without an error envelope");
    if (400..500).contains(&status) {
        // Even a direct or bypassed connection can end at a reverse proxy
        // that replaces the reply after forwarding the request. Keep the
        // status-based retry decision without treating it as delivery proof.
        Failure {
            application: Application::UnverifiedRefusal,
            retry: matches!(status, 408 | 429),
            message,
        }
    } else {
        // A proxy's 5xx (a 502 or 503 included), or anything else: the
        // request may have reached the server.
        Failure {
            application: Application::Uncertain,
            retry: true,
            message,
        }
    }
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
        // The write's extra attempt exists to settle a request that may have
        // committed; a refused tunnel earns none of its own.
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
