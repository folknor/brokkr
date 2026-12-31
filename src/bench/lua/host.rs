//! What crosses the seam: the values, the calls and the traits the runner's
//! hosts implement. Nothing here names a dellingr type.

use super::CacheMode;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One argv word of a `binary()` call: text, or a handle the runner gave out
/// (`output()`, `scratch()`), by its index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Word {
    Text(String),
    Handle(usize),
}

/// A handle as the runner made it: its index and the path the script sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandleRef {
    pub(crate) index: usize,
    pub(crate) path: String,
}

/// A value crossing the seam without dellingr: the params, their keys,
/// `config()`'s table, and what `json` and `record` convert. A table's keys
/// are strings; a list is positions 1..n.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    /// JSON's null: Lua's nil at the root, `json.null` inside a table.
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Value>),
    Table(Vec<(String, Value)>),
    /// A handle the runner gave out, as `output()` returns one.
    Handle(HandleRef),
}

/// What `bench()` is called with: `bench(params, keys)`, both tables.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Args {
    /// Each bound param's entry (a plain param's string).
    pub(crate) params: Vec<(String, Value)>,
    /// Each bound param's chosen key (a list for a collection).
    pub(crate) keys: Vec<(String, Value)>,
}

/// A `binary_with()` call's options, every handle by its index.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CallOptions {
    /// Added to the child's environment, sorted by name.
    pub(crate) env: Vec<(String, String)>,
    pub(crate) reads: Vec<usize>,
    pub(crate) writes: Vec<usize>,
    /// The file the child reads as its stdin.
    pub(crate) stdin: Option<usize>,
    /// `hotpath = STAGE`: capture the child's hotpath report under this
    /// stage name.
    pub(crate) hotpath: Option<String>,
    /// `stop_at = NAME`: end the child once that exact process-stream
    /// marker is seen.
    pub(crate) stop_at: Option<String>,
    /// `program = NAME`: run this external program instead of the built
    /// snapshot, a name looked up on the child's `PATH` or a path.
    pub(crate) program: Option<String>,
    /// `measured = true`: this child's wall is the iteration's result.
    pub(crate) measured: bool,
    /// `cold = {h, ...}`: inputs advised out of the page cache before launch.
    pub(crate) cold: Vec<usize>,
    /// `warm = {h, ...}`: inputs read through into it before launch.
    pub(crate) warm: Vec<usize>,
    /// `deadline = SECONDS`: the most the child may live, from its launch.
    pub(crate) deadline: Option<Duration>,
}

/// What one `binary()` call hands back to the script.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct CallOutcome {
    /// The program's file name, for messages (`result:ok()`).
    pub(crate) program: String,
    pub(crate) exit: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr: Vec<u8>,
    pub(crate) stderr_truncated: bool,
    /// The last MiB of stderr, exact bytes; absent for a preflight, whose
    /// stderr is piped and only its first MiB kept.
    pub(crate) stderr_tail: Option<Vec<u8>>,
    /// The child's whole stdout, its spool, as a handle.
    pub(crate) stdout_file: Option<HandleRef>,
    /// The child's whole stderr, its spool, as a handle.
    pub(crate) stderr_file: Option<HandleRef>,
    /// A marked call's capture, as the script sees it.
    pub(crate) hotpath: Option<Capture>,
    /// The `stop_at` marker that ended the child; then `exit` and `signal`
    /// are absent, whatever the child did after it.
    pub(crate) stopped_at: Option<String>,
    /// Why a preflight's program could not be started; then nothing ran, and
    /// `exit`, `signal` and the streams are absent.
    pub(crate) start_error: Option<StartFailure>,
}

/// A program that never started: what was being done (`resolve` or
/// `execute`), the OS error number when there was one, and the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartFailure {
    pub(crate) operation: &'static str,
    pub(crate) errno: Option<i32>,
    pub(crate) message: String,
}

/// What a marked call's result carries of its capture: `hotpath_status`
/// always, `hotpath` the report as Lua values when captured, and
/// `hotpath_error` the reason when invalid or unreadable.
pub(crate) type Capture = brokkr_bench_store::CaptureOutcome<Value>;

/// Why a builtin ended the sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Abort {
    /// A stop was requested; the sample is interrupted.
    Interrupted,
    /// The sample fails with this reason (never empty): a builtin refused
    /// what the script asked of it.
    Failed(String),
    /// The script called `fail(reason)`, or `r:ok()` judged a child.
    Fail(String),
    /// brokkr's own machinery failed (an admission, a lease, a supervisor),
    /// not the script and not what it checked.
    Machinery(String),
}

impl std::fmt::Display for Abort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interrupted => f.write_str("interrupted"),
            Self::Failed(why) | Self::Fail(why) | Self::Machinery(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Abort {}

/// The common host used at top level and by pure hooks.
pub(crate) trait Host: Send + 'static {
    /// Remote hosts reserve the remaining publication bytes before extraction.
    fn record_budget(&mut self) -> Option<&mut Result<usize, ()>> {
        None
    }

    fn stop(&mut self) -> Result<(), Abort>;
    /// Observed from the watcher thread, including during pure Lua.
    fn stop_requested() -> bool;
    fn config(&mut self) -> Result<Arc<Value>, Abort>;

    fn preflight_effects(&mut self) -> Option<&mut dyn PreflightEffects> {
        None
    }

    /// A `validate_built()` host's launches of the build.
    fn built_effects(&mut self) -> Option<&mut dyn LaunchEffects> {
        None
    }

    fn iteration_effects(&mut self) -> Option<&mut dyn IterationEffects> {
        None
    }
}

/// Effects shared by a preflight, a built validation and an iteration, each
/// under its own call policy.
pub(crate) trait LaunchEffects {
    fn binary(&mut self, words: Vec<Word>, options: CallOptions) -> Result<CallOutcome, Abort>;
    fn since(&mut self, sha: &str) -> Result<bool, Abort>;
}

pub(crate) trait PreflightEffects: LaunchEffects {
    /// The detectable prerequisites of preparing the named input.
    fn page_cache(&mut self, path: &str, mode: CacheMode) -> Result<Option<String>, Abort>;
}

pub(crate) trait IterationEffects: LaunchEffects {
    fn begin_block(&mut self, at: Instant);
    fn output(&mut self, name: &str) -> Result<HandleRef, Abort>;
    fn scratch(&mut self, name: &str) -> Result<HandleRef, Abort>;
    /// The whole file a handle names, at most [`MAX_STRING_BYTES`](super::MAX_STRING_BYTES).
    fn read(&mut self, handle: usize) -> Result<Vec<u8>, Abort>;
    fn write(&mut self, handle: usize, contents: &[u8]) -> Result<(), Abort>;
    fn filesize(&mut self, handle: usize) -> Result<u64, Abort>;
}
