//! The wire contract a results server and its clients share: one request
//! per HTTP exchange, its answer, and the failure envelope. No HTTP here (a
//! status code is the server's choice and only advisory); the server is
//! transport around [`serve`], and a client decodes the same types.
//!
//! Requests and answers are strict in both directions, and compatibility is
//! by one protocol version, upgraded in step: any change to how a request,
//! an answer or a type inside them encodes or decodes is a new
//! [`PROTOCOL_VERSION`]. The identity and failure envelope are tolerant
//! across versions, so a client can identify another version and understand
//! its refusals.

use serde::{Deserialize, Serialize};

use super::document::RunDocument;
use super::list::{RunFilter, Selection, StoredRun};
use super::marks::{MarkRequest, Marked, Revision};
use super::schedule::Plan;
use super::summary::RunSummary;
use super::{Published, StoreError};

mod server;
pub use server::{MAX_REQUEST_BYTES, PATH, Reply, WIRE_SERVER_POLICIES, serve};

/// The protocol both sides speak. A request naming another is refused.
pub const PROTOCOL_VERSION: u32 = 20;

/// The header carrying [`PROTOCOL_VERSION`], on every request and on every
/// answer the server itself writes.
pub const PROTOCOL_HEADER: &str = "brokkr-bench-protocol";

/// The fixed server name on the wire, independent of the binary's filename.
const SERVER: &str = "brokkr-results-server";

/// The query pair deploy sends and the server echoes in an identity reply.
pub const PROBE_QUERY_PREFIX: &str = "probe=";

/// Identity on GET. A client only interprets the optional fields it needs
/// and ignores extensions, so these fields can evolve outside the POST
/// protocol. Deploy checks the build and probe, and the version banner
/// distinguishes an absent stamp from a malformed one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    server: String,
    pub protocol: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "present_stamp",
        skip_serializing_if = "Option::is_none"
    )]
    stamp: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe: Option<serde_json::Value>,
}

impl Identity {
    pub fn for_server(version: &str, build: Option<String>, stamp: Option<String>) -> Self {
        Self {
            server: SERVER.to_owned(),
            protocol: u64::from(PROTOCOL_VERSION),
            version: Some(version.into()),
            build: build.map(Into::into),
            stamp: stamp.map(Into::into),
            probe: None,
        }
    }

    pub fn decode(body: &[u8]) -> Result<Self, &'static str> {
        let bad_identity = "its answer does not read as a brokkr results server's identity";
        let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| bad_identity)?;
        if !value.is_object() {
            return Err(bad_identity);
        }
        let identity: Self = serde_json::from_value(value).map_err(|_| bad_identity)?;
        if identity.server != SERVER {
            return Err("its answer is not a brokkr results server's");
        }
        Ok(identity)
    }

    pub fn matches_protocol(&self) -> bool {
        self.protocol == u64::from(PROTOCOL_VERSION)
    }

    /// The banner can report a malformed stamp without losing the protocol.
    pub fn stamp_line(&self) -> Result<Option<&str>, &'static str> {
        self.stamp
            .as_ref()
            .map(|stamp| stamp.as_str().ok_or("expected a string"))
            .transpose()
    }

    pub fn build_for_probe(&self, probe: &str) -> Result<String, &'static str> {
        if self.probe.as_ref().and_then(serde_json::Value::as_str) != Some(probe) {
            return Err("its answer was not made for this probe");
        }
        self.build
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .filter(|build| build.len() == 32 && build.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase)
            .ok_or("it reports no build")
    }

    pub fn encode(&self, probe: Option<String>) -> Result<Vec<u8>, serde_json::Error> {
        let mut answer = self.clone();
        answer.probe = probe.map(Into::into);
        serde_json::to_vec(&answer)
    }
}

fn present_stamp<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(Some)
}

brokkr_policy::declare! {
    pub WIRE_POLICIES in "crates/bench-store/src/wire.rs" {
        /// How long the server keeps one connection, head to the last byte of its
        /// answer. The client has its own whole-operation deadline.
        pub const CONNECTION_DEADLINE: Seconds = 300;
        "Results server whole-connection deadline";
    }
}

/// One request. Externally tagged, so a large document is decoded in place
/// rather than buffered to find its tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Request {
    /// Publish one run; its uuid is the request id, and a retry is answered
    /// from the stored run.
    Publish { document: Box<RunDocument> },
    /// The uuids a filter selects, in the store's total order, at revision
    /// `at` (the current one when null), with the marks in effect at it.
    Select {
        filter: RunFilter,
        at: Option<Revision>,
    },
    /// One run whole, with what the store derived.
    Run { uuid: String },
    /// The summaries of these runs, each with its result's `record.kv` entry
    /// `metric` unless that is null.
    Summaries {
        uuids: Vec<String>,
        metric: Option<String>,
    },
    /// The plan a scheduled summary refers to.
    Plan { id: i64 },
    /// Whether a project has any run.
    HasRuns { project: String },
    /// Runs of other projects whose uuid starts with `prefix`.
    Elsewhere { project: String, prefix: String },
    /// Append one mark; its uuid is the request id, and a retry is answered
    /// from the stored request.
    Mark { request: MarkRequest },
    /// Every mark request of a project, in the order they applied.
    Marks { project: String },
}

/// Serialize the publish envelope from an existing document without cloning it.
pub fn publication(document: &RunDocument) -> impl Serialize + '_ {
    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Borrowed<'a> {
        Publish { document: &'a RunDocument },
    }
    Borrowed::Publish { document }
}

/// A successful answer, one variant per request kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Answer {
    #[serde(deserialize_with = "object")]
    Published(Acknowledgement<Published>),
    Selected(Selection),
    Run(Option<Box<StoredRun>>),
    /// A leading part of the runs asked for, in that order, empty only when
    /// the store does not hold the first. The client asks again for the rest.
    Summaries(Vec<RunSummary>),
    Plan(Option<Plan>),
    HasRuns(bool),
    /// `(uuid, project)`, newest first.
    Elsewhere(Vec<(String, String)>),
    #[serde(deserialize_with = "object")]
    Marked(Acknowledgement<Marked>),
    Marks(Vec<MarkRequest>),
}

/// A write succeeded for this request UUID under the response's protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Acknowledgement<T> {
    pub uuid: String,
    pub outcome: T,
}

/// Why a request failed, as the server classifies it. Each kind fixes what
/// its envelope says: whether this attempt is proved unapplied, and whether a
/// retry may succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The store refused the request (an invalid document). Final.
    Refused,
    /// The request's uuid (a run's or a mark's) is stored with different
    /// content. Final.
    Conflict,
    /// The store failed before any commit. Retryable.
    Failed,
    /// The store's commit errored; the write may have landed. Retryable, and
    /// a republication settles it.
    CommitUncertain,
    /// The request is not one this server reads: malformed, an unknown kind,
    /// another protocol, no body length. Final.
    BadRequest,
    /// The body is over [`MAX_REQUEST_BYTES`]. Final.
    TooLarge,
    /// The server could not take the request (at capacity, or its store
    /// worker gone), and it never ran. Retryable.
    Busy,
    /// The body did not arrive in time. Retryable.
    ReadTimeout,
    /// The server stopped waiting for the store. Unapplied only when the
    /// request was withdrawn before it started. Retryable.
    WaitExpired { withdrawn: bool },
    /// The server failed while running or answering the request, after it
    /// started. Retryable.
    Internal,
}

impl Kind {
    /// The wire spelling.
    pub fn name(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Conflict => "conflict",
            Self::Failed => "failed",
            Self::CommitUncertain => "commit_uncertain",
            Self::BadRequest => "bad_request",
            Self::TooLarge => "too_large",
            Self::Busy => "busy",
            Self::ReadTimeout => "read_timeout",
            Self::WaitExpired { .. } => "wait_expired",
            Self::Internal => "internal",
        }
    }

    /// Whether this attempt is proved not to have applied.
    pub fn unapplied(self) -> bool {
        match self {
            Self::CommitUncertain | Self::Internal => false,
            Self::WaitExpired { withdrawn } => withdrawn,
            Self::Refused
            | Self::Conflict
            | Self::Failed
            | Self::BadRequest
            | Self::TooLarge
            | Self::Busy
            | Self::ReadTimeout => true,
        }
    }

    /// Whether repeating the same request may succeed.
    pub fn retry(self) -> bool {
        !matches!(
            self,
            Self::Refused | Self::Conflict | Self::BadRequest | Self::TooLarge
        )
    }

    /// The kind a store error is.
    pub fn of(error: &StoreError) -> Self {
        match error {
            StoreError::Refused(_) => Self::Refused,
            StoreError::Conflict { .. } => Self::Conflict,
            StoreError::Failed(_) => Self::Failed,
            StoreError::CommitUncertain(_) => Self::CommitUncertain,
        }
    }
}

/// The failure envelope, `{"error": {...}}`. `applied` is present, and
/// `false`, only when this attempt is proved not to have applied; it speaks
/// for this attempt alone, never for earlier ones. Extra fields and kinds a
/// client does not know are tolerated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<bool>,
    pub retry: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Envelope {
    #[serde(deserialize_with = "object")]
    error: Failure,
}

#[derive(Deserialize)]
struct FailureBody(#[serde(deserialize_with = "object")] Envelope);

/// Require a JSON object before handing fields to a derived struct visitor.
/// Serde also accepts positional structs and skips repeated extension names.
/// Keep the original map stream so nested objects see every key too.
fn object<'de, D, T>(decoder: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object with unique fields")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(UniqueFields {
                map,
                names: std::collections::BTreeSet::new(),
            }))
        }
    }

    decoder.deserialize_map(Object(std::marker::PhantomData))
}

struct UniqueFields<M> {
    map: M,
    names: std::collections::BTreeSet<String>,
}

impl<'de, M: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for UniqueFields<M> {
    type Error = M::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: serde::de::DeserializeSeed<'de>,
    {
        let Some(name) = self.map.next_key::<String>()? else {
            return Ok(None);
        };
        if !self.names.insert(name.clone()) {
            return Err(serde::de::Error::custom("duplicate object field"));
        }
        seed.deserialize(serde::de::value::StringDeserializer::new(name))
            .map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: serde::de::DeserializeSeed<'de>,
    {
        self.map.next_value_seed(seed)
    }
}

impl Failure {
    /// The envelope in an answer's body, if it holds a well-formed one. A
    /// body without one (a proxy's page, a truncated answer) is `None`, and
    /// the answer is then classified by its status alone.
    pub fn decode(body: &[u8]) -> Option<Self> {
        serde_json::from_slice::<FailureBody>(body)
            .ok()
            .map(|body| body.0.error)
    }

    /// What a client may conclude from this envelope. `applied: true` is no
    /// value the protocol uses and proves nothing, so it is read as
    /// uncertain.
    pub fn classify_attempt(&self) -> Classification {
        Classification {
            unapplied: self.applied == Some(false) && self.consistent(),
            retry: self.retry,
        }
    }

    /// Whether a kind this code knows carries the `applied` and `retry` that
    /// kind always has; an unknown kind is read by those fields alone. An
    /// envelope that contradicts its own kind proves nothing.
    fn consistent(&self) -> bool {
        let kinds = [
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
        ];
        let named: Vec<Kind> = kinds
            .into_iter()
            .filter(|kind| kind.name() == self.kind)
            .collect();
        named.is_empty()
            || named.iter().any(|kind| {
                kind.unapplied() == (self.applied == Some(false))
                    && self.applied != Some(true)
                    && kind.retry() == self.retry
            })
    }
}

/// A client's reading of a failure envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    /// This attempt is proved not to have applied. False is uncertain, not
    /// applied.
    pub unapplied: bool,
    /// Repeating the request may succeed.
    pub retry: bool,
}

/// Each shipped protocol's fingerprint, indexed by version - 1: the xxh3-128
/// of the canonical encoding of the frozen wire fixtures. A shipped entry
/// never changes; a change to the encoding is a new entry and a new
/// [`PROTOCOL_VERSION`].
#[cfg(test)]
pub(crate) const SHIPPED_PROTOCOLS: &[&str] = &[
    "79350d76b49bcb1a44e2d467a7cc838c",
    "84fb92d68285c0f19cfad661fa755ac3",
    "4ab725018fac45420ed6d582e73d0a89",
    "3341f4cc40b72b5785abaf67f37cfceb",
    "f9a997279ffdef69db647a67b6027e5e",
    "5b8ad9c9cd6a77399f256cd3fc44da4a",
    "383819e5a115ff02500d2b4d2e351da6",
    "6a652ad9dc62bea16e41d59f565a41cb",
    "d32e251e2c669867f51d727f77cf80ca",
    "20213aae4341a92e40fb67591d87a787",
    "90cb7e5e08a66e385fd784cf838648d9",
    "8efa4d90a6164c6eb6c343a396600667",
    "74b2f8d079082cd82de8026d8988a1aa",
    "8126a1d80b1a61905f62ba4c702d55d8",
    "54d4f8158b9e426b61783f1855bc4f7b",
    "1cc1d83077df7b214cacff9ce8f63be3",
    // Protocol 17 tightens decoding alone.
    "1cc1d83077df7b214cacff9ce8f63be3",
    "abc1ffa5a30d80f954bc2dc73d61a958",
    "723d07cb5e4aac3311c87db1e9e73a22",
    "c99261dd295905ef25b47aeec639d37e",
];
