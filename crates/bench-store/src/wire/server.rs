//! Server-side encoding and execution for the shared bench protocol.

use super::super::{Store, StoreError};
use super::{Acknowledgement, Answer, Envelope, Failure, Kind, PROTOCOL_VERSION, Request};

/// The one route: `POST` a [`Request`], or `GET` the server's identity.
pub const PATH: &str = "/bench";

brokkr_policy::declare! {
    pub WIRE_SERVER_POLICIES in "crates/bench-store/src/wire/server.rs" {
        /// The largest request body the server reads. A larger document is
        /// publishable to a local store but refused remotely as `too_large`.
        pub const MAX_REQUEST_BYTES: Bytes(u64) = 256 << 20;
        "Results server wire request cap";
    }
}

/// Run one decoded request against the store.
fn execute(store: &mut Store, request: Request) -> Result<Answer, StoreError> {
    Ok(match request {
        Request::Publish { document } => Answer::Published(Acknowledgement {
            outcome: store.publish(&document)?,
            uuid: document.uuid,
        }),
        Request::Select { filter, at } => Answer::Selected(store.select(&filter, at)?),
        Request::Run { uuid } => Answer::Run(store.run(&uuid)?.map(Box::new)),
        Request::Summaries { uuids, metric } => {
            Answer::Summaries(store.summaries(&uuids, metric.as_deref())?)
        }
        Request::Plan { id } => Answer::Plan(store.plan(id)?),
        Request::HasRuns { project } => Answer::HasRuns(store.has_runs(&project)?),
        Request::Elsewhere { project, prefix } => {
            Answer::Elsewhere(store.elsewhere(&project, &prefix)?)
        }
        Request::Mark { request } => Answer::Marked(Acknowledgement {
            outcome: store.mark(&request)?,
            uuid: request.uuid,
        }),
        Request::Marks { project } => Answer::Marks(store.marks(&project)?),
    })
}

impl Failure {
    /// The envelope for `kind`.
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind: kind.name().to_owned(),
            message: message.into(),
            applied: kind.unapplied().then_some(false),
            retry: kind.retry(),
        }
    }

    /// The envelope as the body of an answer.
    pub fn encode(&self) -> Vec<u8> {
        // Strings and booleans only: encoding cannot fail, and an empty body
        // would still classify as no envelope at all.
        serde_json::to_vec(&Envelope {
            error: self.clone(),
        })
        .unwrap_or_default()
    }
}

/// The server's reply to one request body: the failure kind, if any, and
/// the bytes to send. Success bytes exist before a success is reported, so
/// an answer that cannot be encoded is a failure, never a success without a
/// body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub failure: Option<Kind>,
    pub body: Vec<u8>,
}

impl Reply {
    /// A failure reply.
    pub fn failure(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            failure: Some(kind),
            body: Failure::new(kind, message).encode(),
        }
    }
}

/// Decode a request body, run it and encode the answer: everything a server
/// does with a body once it holds the store.
pub fn serve(store: &mut Store, body: &[u8]) -> Reply {
    let request: Request = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => {
            return Reply::failure(
                Kind::BadRequest,
                format!("the request does not decode as protocol {PROTOCOL_VERSION}: {error}"),
            );
        }
    };
    match execute(store, request) {
        Ok(answer) => match serde_json::to_vec(&answer) {
            Ok(body) => Reply {
                failure: None,
                body,
            },
            Err(error) => Reply::failure(
                Kind::Internal,
                format!("the answer could not be encoded: {error}"),
            ),
        },
        Err(error) => Reply::failure(Kind::of(&error), error.to_string()),
    }
}
