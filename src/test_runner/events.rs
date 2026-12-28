//! Typed observations emitted by libtest streams.

use super::ProtocolIssue;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

// THE OBSERVATION CONTRACT. The runner reports what it saw, typed, as it sees
// it - one `Observation` per libtest record, stream end and kill - to a sink
// the caller supplies. It never interprets them: the caller resolves a stream
// against whatever plan it holds (`check_cmd::accounting`), so nothing here
// knows a sweep, a policy or an expected test. Delivered live rather than
// returned, because the interesting runs are the ones that never return
// normally - an interrupt, a watchdog kill - and a report assembled at the end
// is exactly what those paths used to drop.

/// Where an observed stream came from, as far as the runner knows.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum StreamSource {
    /// The launched process's own stdout when that process is a directly
    /// executed test binary: one harness.
    Process,
    /// Cargo's own stdout. With no harness isolated it carries every binary's
    /// suites, one after another, so a test name may recur in a later suite.
    Cargo,
    /// A harness the shim accepted, named by the executable cargo asked the
    /// runner to run - the shim's handshake carries it before the exec.
    Harness { executable: String },
    /// The rustdoc entry point the shim accepted.
    Rustdoc,
    /// The bundled nextest engine's event stream.
    Engine,
}

impl StreamSource {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Process => "the test binary".into(),
            Self::Cargo => "cargo's shared stream".into(),
            Self::Harness { executable } => format!("harness {executable}"),
            Self::Rustdoc => "rustdoc".into(),
            Self::Engine => "the nextest engine".into(),
        }
    }
}

/// How a stream stopped. Three different facts: the writer closed it, a read
/// failed, or brokkr stopped reading (the drain grace ran out with something
/// still holding the pipe) - in which case records may have been lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StreamEnd {
    Eof,
    ReadError,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StderrCaptureLoss {
    ReadError,
    Cancelled,
    DrainPanicked,
}

impl std::fmt::Display for StderrCaptureLoss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ReadError => "ended in a read error",
            Self::Cancelled => "was cut short with the pipe open",
            Self::DrainPanicked => "drain panicked",
        })
    }
}

/// A test's terminal record. libtest states the first three; the engine lane
/// also reports a timed-out test and one its own cancellation killed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TestResult {
    Ok,
    Failed,
    Ignored,
    TimedOut,
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExecutionFailure {
    EngineError,
}

/// Why the runner killed (or stopped waiting for) a process. Structured, so a
/// consumer never has to read a cause back out of a signal status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KillCause {
    /// A watched test crossed the per-test cap; `test` names it.
    PerTest,
    /// Execution under way and nothing completed within the cap.
    NoCompletion,
    /// Nothing in flight for the idle window.
    Idle,
    /// The run's own wall backstop.
    Wall,
    /// A sibling run's failure cancelled this one (the parallel lane's abort).
    Cancelled,
    /// A cooperative shutdown: an interrupt or the phase watchdog.
    Stopped,
}

/// Why the harness shim refused to provide an attributable stream. Variant
/// names and fields are part of the durable journal shape; dynamic OS error
/// text is retained only on the I/O variants where it helps diagnose a local
/// failure.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum AttributionRefusal {
    HandshakeIo {
        detail: String,
    },
    AuthenticationIo {
        detail: String,
    },
    SessionIo {
        detail: String,
    },
    UnplannedExecutable {
        executable: String,
    },
    RebuiltExecutable {
        executable: String,
    },
    /// The build cargo was about to run did not verify against the plan
    /// (drifted, failed, or never seen): every connection of the run is
    /// refused before any test executes.
    UnverifiedBuild {
        detail: String,
    },
    MissingPlannedStream {
        executable: String,
        unit: String,
    },
    RustdocWithoutCarrier,
    /// A derived doctest carrier's rustdoc named a package directory its
    /// admission table does not hold (or named none): neither run nor
    /// declined, since only a positively identified library may be either.
    UnidentifiedRustdoc {
        package_dir: String,
    },
    UnknownRole {
        role: u8,
    },
    ExecutableHashFailed {
        executable: String,
        detail: String,
    },
    RunnerMismatch,
    RunnerExitedDuringHandshake,
    ProcessIdentityUnavailable,
    DuplicateConnection,
    SessionClosing,
    StatePoisoned {
        name: String,
    },
}

impl AttributionRefusal {
    pub(crate) fn detail(&self) -> String {
        match self {
            Self::HandshakeIo { detail } => {
                format!("a cargo child failed the harness handshake: {detail}")
            }
            Self::AuthenticationIo { detail } => {
                format!("a cargo child failed harness authentication: {detail}")
            }
            Self::SessionIo { detail } => {
                format!("the harness session failed: {detail}")
            }
            Self::UnplannedExecutable { executable } => {
                format!("a harness ran an executable this run did not plan: {executable}")
            }
            Self::RebuiltExecutable { executable } => format!(
                "{executable} is not the content the plan enumerated - it was rebuilt since the plan"
            ),
            Self::UnverifiedBuild { detail } => format!("a harness was refused because {detail}"),
            Self::MissingPlannedStream { executable, unit } => format!(
                "cargo exited successfully but the planned harness {unit} ({executable}) never presented its stream"
            ),
            Self::RustdocWithoutCarrier => {
                "a rustdoc connected on a run the plan holds no doctest carrier for".into()
            }
            Self::UnidentifiedRustdoc { package_dir } if package_dir.is_empty() => {
                "a derived doctest carrier's rustdoc named no package directory".into()
            }
            Self::UnidentifiedRustdoc { package_dir } => format!(
                "a derived doctest carrier's rustdoc ran for {package_dir}, which is no workspace \
                 member library the plan knows"
            ),
            Self::UnknownRole { role } => format!("unknown harness handshake role {role}"),
            Self::ExecutableHashFailed { executable, detail } => {
                format!("{executable} could not be hashed: {detail}")
            }
            Self::RunnerMismatch => "the runner is not this brokkr binary".into(),
            Self::RunnerExitedDuringHandshake => "runner exited before handshake".into(),
            Self::ProcessIdentityUnavailable => "runner has no process starttime".into(),
            Self::DuplicateConnection => "second connection from one runner".into(),
            Self::SessionClosing => "the harness session is closing".into(),
            Self::StatePoisoned { name } => format!("harness session {name} mutex poisoned"),
        }
    }
}

/// One thing the runner saw on one stream.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum ObsEvent {
    SuiteStarted {
        test_count: u64,
    },
    SuiteFinished {
        passed: u64,
        failed: u64,
        ignored: u64,
    },
    /// The full libtest summary. Older journals used `SuiteFinished`.
    LibtestSuiteFinished {
        passed: u64,
        failed: u64,
        ignored: u64,
        measured: u64,
        filtered_out: u64,
    },
    Started {
        name: String,
    },
    Finished {
        name: String,
        result: TestResult,
    },
    /// A native benchmark's terminal record in libtest's benchmark mode.
    Measured {
        name: String,
    },
    /// libtest's `test/timeout`: a test past libtest's own 60s warning. Not a
    /// terminal record - the test is still running.
    SlowWarning {
        name: String,
    },
    /// A libtest record failed schema or lifecycle validation.
    RejectedLibtest {
        issue: ProtocolIssue,
    },
    StreamEnded {
        end: StreamEnd,
    },
    /// Diagnostic capture was incomplete. Stderr has no test lifecycle
    /// records of its own, and losing it does not change stdout's evidence.
    StderrCaptureLost {
        reason: StderrCaptureLoss,
    },
    /// The launched process's exit status, alongside the stream's end.
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    Killed {
        cause: KillCause,
        test: Option<String>,
    },
    /// An execution engine failed after it stopped producing test events.
    RunFailed {
        reason: ExecutionFailure,
    },
    /// The shim could not authenticate or attribute a harness.
    AttributionRefused {
        refusal: AttributionRefusal,
    },
    /// A derived doctest carrier's rustdoc for a library whose manifest sets
    /// `doctest = false`: authenticated, identified, and not run. Policy
    /// evidence, not an execution - it counts toward nothing a carrier must
    /// present.
    DoctestDeclined {
        package: String,
    },
}

/// What a failed test's own record said about the failure. It travels beside
/// the event rather than in it, since the journal stores the event and a
/// message can carry a program's whole output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FailureText {
    /// The captured output, then libtest's own verdict on it as notes.
    pub(crate) text: Arc<str>,
    /// Whether the record carried captured output. Without it (under
    /// `--nocapture`) the panic message went to the process's stderr.
    pub(crate) captured: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Observation {
    /// Unique within this brokkr process; one per stream the runner reads.
    pub(crate) stream: u64,
    pub(crate) source: StreamSource,
    pub(crate) event: ObsEvent,
    /// Set on an accepted failed libtest record, and on nothing else.
    pub(crate) failure: Option<FailureText>,
}

/// Returns whether the sink accepted the observation. A journal sink accepts
/// a record only after its append succeeds.
pub(crate) type ObservationSink = Arc<dyn Fn(Observation) -> bool + Send + Sync>;

static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);

/// A fresh stream id, for a caller that reports observations of its own (the
/// engine lane, whose events come from the engine rather than a pipe).
pub(crate) fn next_stream_id() -> u64 {
    NEXT_STREAM.fetch_add(1, Ordering::Relaxed)
}

/// One stream's handle on the sink.
#[derive(Clone)]
pub(crate) struct StreamTap {
    sink: ObservationSink,
    stream: u64,
    source: StreamSource,
}

impl StreamTap {
    pub(crate) fn new(sink: &ObservationSink, source: StreamSource) -> Self {
        Self {
            sink: Arc::clone(sink),
            stream: next_stream_id(),
            source,
        }
    }

    pub(super) fn source(&self) -> StreamSource {
        self.source.clone()
    }

    pub(crate) fn emit(&self, event: ObsEvent) {
        self.emit_acknowledged(event);
    }

    pub(super) fn emit_acknowledged(&self, event: ObsEvent) -> bool {
        self.send(event, None)
    }

    pub(super) fn emit_failure(&self, event: ObsEvent, failure: FailureText) {
        self.send(event, Some(failure));
    }

    fn send(&self, event: ObsEvent, failure: Option<FailureText>) -> bool {
        (self.sink)(Observation {
            stream: self.stream,
            source: self.source.clone(),
            event,
            failure,
        })
    }
}
