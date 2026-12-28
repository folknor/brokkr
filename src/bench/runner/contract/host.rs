//! The virtual hosts a contract test runs a script's `preflight()`,
//! `validate_built()` and `bench()` on: the call policy the real hosts apply
//! (`crate::bench::policy`), with every effect answered from the test's fixtures instead of the disk,
//! a process or git. A fixture the script's behaviour contradicts (a call
//! nobody declared a response for, a `stopped_at` it never asked for, a file
//! it was given no contents for) is a fault of the test, kept apart in
//! `fault` so it can never read as the script's own failure.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::super::PREVIEW_BYTES;
use super::super::capture;
use super::super::completion::{Completion, not_started, program_name};
use super::super::host::{stop_pending, stopping};
use super::spec::{Ending, ProbeEnding, ProbeResponse, Report, Response};
use crate::bench::lua::{self, Abort, CallOptions, CallOutcome, HandleRef, Value, Word};
use crate::bench::policy::{self, Calls, Declared};
use crate::bench::resources::{Handle, Origin};
use crate::output::child::Ending as ChildEnding;
use crate::reservations::{Access, NameArea, Names, Preview, SpoolStream, one_component};

/// Where a virtual iteration's outputs, scratch and spools live: a path
/// nothing on disk holds, the same on every host.
pub(super) const ITERATION_ROOT: &str = "/brokkr-contract/iteration";

/// What the virtual hosts share: the `since()` answers and the fault.
#[derive(Debug, Default)]
pub(super) struct Shared {
    pub(super) since: BTreeMap<String, bool>,
    /// The first fixture fault: once set, the test fails with it whatever
    /// the script did next.
    pub(super) fault: Option<String>,
}

impl Shared {
    /// Record `why` as the test's fault and end the hook or sample.
    fn fault(&mut self, why: String) -> Abort {
        let shown = format!("the contract test's fixtures: {why}");
        if self.fault.is_none() {
            self.fault = Some(why);
        }
        Abort::Machinery(shown)
    }

    fn since(&mut self, sha: &str) -> Result<bool, Abort> {
        stopping()?;
        match self.since.get(sha) {
            Some(answer) => Ok(*answer),
            None => Err(self.fault(format!(
                "the script asked since({sha:?}), and the spec's since gives no answer for it"
            ))),
        }
    }
}

/// A fake supervisor returns the same observations as a real supervisor.
fn supervise(
    ending: Ending,
    deadline: Option<std::time::Duration>,
    stop_at: Option<&str>,
) -> Result<ChildEnding, String> {
    match ending {
        Ending::Exit(code) => Ok(ChildEnding::Exited(code)),
        Ending::Signal(signal) => Ok(ChildEnding::Signalled(signal)),
        Ending::StoppedAt(marker) if stop_at == Some(marker.as_str()) => {
            Ok(ChildEnding::StopMarker(marker))
        }
        Ending::StoppedAt(marker) => Err(format!(
            "stops at {marker:?}, and the call asked to stop at {}: a child ends at a marker \
             only when its call names it in stop_at",
            stop_at.map_or_else(|| "no marker".to_owned(), |m| format!("{m:?}"))
        )),
        Ending::Deadline => deadline
            .map(ChildEnding::Deadline)
            .ok_or_else(|| "expires at its deadline, and the call declares no deadline".into()),
        Ending::WaitFailed(why) => Ok(ChildEnding::WaitFailed(
            crate::error::WaitFailure::Recorded(why),
        )),
    }
}

fn previews(stdout: &[u8], stderr: &[u8]) -> CallOutcome {
    let stdout = Preview::from_bytes(stdout, PREVIEW_BYTES);
    let stderr = Preview::from_bytes(stderr, PREVIEW_BYTES);
    CallOutcome {
        stdout: stdout.bytes,
        stdout_truncated: stdout.truncated,
        stderr: stderr.bytes,
        stderr_truncated: stderr.truncated,
        ..CallOutcome::default()
    }
}

/// One `preflight()` or `validate_built()` call as observed; the build is no
/// `program` the script named.
fn observed_probe(
    program: Option<&str>,
    argv: &[String],
    env: &[(String, String)],
    deadline: Option<std::time::Duration>,
) -> Value {
    let mut fields = vec![
        (
            "argv".into(),
            Value::List(argv.iter().cloned().map(Value::Text).collect()),
        ),
        ("env".into(), env_table(env)),
    ];
    if let Some(program) = program {
        fields.push(("program".into(), Value::Text(program.to_owned())));
    }
    if let Some(deadline) = deadline {
        fields.push(("deadline".into(), Value::Number(deadline.as_secs_f64())));
    }
    Value::Table(fields)
}

fn env_table(env: &[(String, String)]) -> Value {
    Value::Table(
        env.iter()
            .map(|(name, value)| (name.clone(), Value::Text(value.clone())))
            .collect(),
    )
}

fn paths(handles: &[Handle]) -> Value {
    Value::List(
        handles
            .iter()
            .map(|h| Value::Text(h.path().display().to_string())) // display-contract: Lua fixture path
            .collect(),
    )
}

/// What a hook's child ended as, from its fixture: the completion a real
/// probe child goes through. `what` names the fixture.
fn answer_probe(
    shared: &mut Shared,
    what: &str,
    name: &str,
    deadline: Option<std::time::Duration>,
    response: ProbeResponse,
) -> Result<CallOutcome, Abort> {
    match response.ending {
        ProbeEnding::StartError { operation, message } => Ok(not_started(
            name,
            operation,
            None,
            format!("{operation}: {name}: {message}"),
        )),
        ProbeEnding::Ran(ending) => {
            let ending = supervise(ending, deadline, None)
                .map_err(|why| shared.fault(format!("{what} {why}")))?;
            Completion::Probe { requested: name }
                .finish(
                    program_name(Path::new(name)),
                    &ending,
                    response.lease.release(),
                    |()| Ok(previews(&response.stdout, &response.stderr)),
                )
                .map(|(outcome, ())| outcome)
        }
    }
}

/// The builtins' side of one arm's `validate_built()` in a contract test.
pub(super) struct VirtualBuilt {
    pub(super) config: Arc<Value>,
    /// The build's file name, or why it could not be named.
    pub(super) program: Result<String, String>,
    pub(super) responses: VecDeque<ProbeResponse>,
    pub(super) shared: Shared,
    pub(super) observed: Vec<Value>,
}

impl lua::Host for VirtualBuilt {
    fn stop(&mut self) -> Result<(), Abort> {
        stopping()
    }

    fn stop_requested() -> bool {
        stop_pending()
    }

    fn config(&mut self) -> Result<Arc<Value>, Abort> {
        stopping()?;
        Ok(Arc::clone(&self.config))
    }

    fn built_effects(&mut self) -> Option<&mut dyn lua::LaunchEffects> {
        Some(self)
    }
}

impl lua::LaunchEffects for VirtualBuilt {
    fn binary(&mut self, words: Vec<Word>, options: CallOptions) -> Result<CallOutcome, Abort> {
        stopping()?;
        let call = policy::declare_built(words, options)?;
        self.observed
            .push(observed_probe(None, &call.argv, &call.env, call.deadline));
        let n = self.observed.len();
        let name = match &self.program {
            Ok(name) => name.clone(),
            Err(why) => return Err(self.shared.fault(unnamed_build(why))),
        };
        let Some(response) = self.responses.pop_front() else {
            return Err(self.shared.fault(format!(
                "validate_built() made call {n} ({}), and the spec's validate_built_calls \
                 declares only {}",
                call.argv.join(" "),
                n - 1
            )));
        };
        let what = format!("validate_built_calls[{n}]");
        answer_probe(&mut self.shared, &what, &name, call.deadline, response)
    }

    fn since(&mut self, sha: &str) -> Result<bool, Abort> {
        self.shared.since(sha)
    }
}

fn unnamed_build(why: &str) -> String {
    format!("cannot name the build a binary() call runs: {why}")
}

/// The builtins' side of one arm's `preflight()` in a contract test.
pub(super) struct VirtualPreflight {
    pub(super) config: Arc<Value>,
    pub(super) inputs: Vec<PathBuf>,
    pub(super) responses: VecDeque<ProbeResponse>,
    pub(super) page_cache: BTreeMap<String, String>,
    pub(super) shared: Shared,
    pub(super) observed: Vec<Value>,
}

impl lua::Host for VirtualPreflight {
    fn stop(&mut self) -> Result<(), Abort> {
        stopping()
    }

    fn stop_requested() -> bool {
        stop_pending()
    }

    fn config(&mut self) -> Result<Arc<Value>, Abort> {
        stopping()?;
        Ok(Arc::clone(&self.config))
    }

    fn preflight_effects(&mut self) -> Option<&mut dyn lua::PreflightEffects> {
        Some(self)
    }
}

impl lua::LaunchEffects for VirtualPreflight {
    fn binary(&mut self, words: Vec<Word>, options: CallOptions) -> Result<CallOutcome, Abort> {
        stopping()?;
        let call = policy::declare_preflight(words, options)?;
        self.observed.push(observed_probe(
            Some(&call.program),
            &call.argv,
            &call.env,
            call.deadline,
        ));
        let Some(response) = self.responses.pop_front() else {
            return Err(self.shared.fault(format!(
                "preflight() made call {} ({}), and the spec's preflight_calls declares only {}",
                self.observed.len(),
                call.program,
                self.observed.len() - 1
            )));
        };
        let what = format!("preflight_calls[{}]", self.observed.len());
        answer_probe(
            &mut self.shared,
            &what,
            &call.program,
            call.deadline,
            response,
        )
    }

    fn since(&mut self, sha: &str) -> Result<bool, Abort> {
        self.shared.since(sha)
    }
}

impl lua::PreflightEffects for VirtualPreflight {
    fn page_cache(&mut self, path: &str, _: lua::CacheMode) -> Result<Option<String>, Abort> {
        stopping()?;
        policy::page_cache_input(&self.inputs, path)?;
        Ok(self.page_cache.get(path).cloned())
    }
}

/// The builtins' side of one arm's `bench()` in a contract test.
pub(super) struct VirtualIteration {
    pub(super) config: Arc<Value>,
    /// The build's file name, as a `binary()` result names it, or why it
    /// could not be named.
    pub(super) program: Result<String, String>,
    pub(super) calls: Calls,
    pub(super) names: Names,
    report_bytes_left: usize,
    pub(super) responses: VecDeque<Response>,
    /// Every virtual file by path: the inputs the spec gave contents for,
    /// the outputs written, the spools.
    pub(super) files: BTreeMap<PathBuf, Vec<u8>>,
    pub(super) shared: Shared,
    pub(super) observed: Vec<Value>,
}

impl VirtualIteration {
    pub(super) fn new(
        config: Arc<Value>,
        program: Result<String, String>,
        inputs: &[PathBuf],
        responses: VecDeque<Response>,
        files: BTreeMap<String, Vec<u8>>,
        shared: Shared,
    ) -> Self {
        let handles = inputs
            .iter()
            .map(|path| Handle::new(path.clone(), Origin::Input))
            .collect();
        Self {
            config,
            program,
            calls: Calls::new(handles),
            names: Names::default(),
            report_bytes_left: brokkr_bench_store::RUN_REPORT_BYTES,
            responses,
            files: files
                .into_iter()
                .map(|(path, bytes)| (PathBuf::from(path), bytes))
                .collect(),
            shared,
            observed: Vec::new(),
        }
    }

    fn handle(&self, index: usize, function: &str) -> Result<Handle, Abort> {
        self.calls.handles.get(index, function)
    }

    /// The bytes of the file `handle` names: an input without contents in
    /// the spec is the test's fault; an output never written does not exist.
    fn contents(&mut self, handle: &Handle, function: &str) -> Result<Vec<u8>, Abort> {
        if let Some(bytes) = self.files.get(handle.path()) {
            return Ok(bytes.clone());
        }
        let shown = crate::output::path(handle.path()).to_string();
        if handle.origin() == Origin::Input {
            return Err(self.shared.fault(format!(
                "{function} read the input {shown}, and the spec's files gives no contents for \
                 it"
            )));
        }
        Err(Abort::Failed(format!(
            "{function}: cannot open {shown}: no such file (nothing wrote it)"
        )))
    }

    fn make(
        &mut self,
        area: NameArea,
        origin: Origin,
        name: &str,
        function: &str,
    ) -> Result<HandleRef, Abort> {
        stopping()?;
        self.names
            .claim(area, name)
            .map_err(|e| Abort::Failed(format!("{function}({name:?}): {e}")))?;
        let path = Path::new(ITERATION_ROOT).join(area.name()).join(name);
        self.calls.handles.give(Handle::new(path, origin))
    }

    fn observe(declared: &Declared) -> Value {
        let mut fields = vec![
            (
                "argv".into(),
                Value::List(declared.words.iter().cloned().map(Value::Text).collect()),
            ),
            (
                "origins".into(),
                Value::List(
                    declared
                        .word_handles
                        .iter()
                        .map(|h| {
                            Value::Text(h.as_ref().map_or("text", |h| h.origin().word()).into())
                        })
                        .collect(),
                ),
            ),
            ("env".into(), env_table(&declared.env)),
            ("reads".into(), paths(&declared.reads)),
            ("writes".into(), paths(&declared.writes)),
            ("measured".into(), Value::Bool(declared.measured)),
        ];
        let cache = |mode: brokkr_bench_store::CacheMode| {
            let listed: Vec<Handle> = declared
                .cache
                .iter()
                .filter(|(m, _)| *m == mode)
                .map(|(_, h)| h.clone())
                .collect();
            paths(&listed)
        };
        fields.push(("cold".into(), cache(brokkr_bench_store::CacheMode::Cold)));
        fields.push(("warm".into(), cache(brokkr_bench_store::CacheMode::Warm)));
        if let Some(deadline) = declared.deadline {
            fields.push(("deadline".into(), Value::Number(deadline.as_secs_f64())));
        }
        for (key, value) in [
            (
                "stdin",
                declared
                    .stdin
                    .as_ref()
                    .map(|h| h.path().display().to_string()), // display-contract: Lua fixture path
            ),
            ("stop_at", declared.stop_at.clone()),
            ("hotpath", declared.hotpath.clone()),
            ("program", declared.program.clone()),
        ] {
            if let Some(value) = value {
                fields.push((key.into(), Value::Text(value)));
            }
        }
        Value::Table(fields)
    }

    /// The spool of call `n`'s `stream`, holding `bytes`, as a handle.
    fn spool(&mut self, stream: SpoolStream, n: usize, bytes: &[u8]) -> Result<HandleRef, Abort> {
        let path = stream.path(Path::new(ITERATION_ROOT), n);
        self.files.insert(path.clone(), bytes.to_vec());
        self.calls.handles.give(Handle::new(path, Origin::Spool))
    }
}

impl lua::Host for VirtualIteration {
    fn stop(&mut self) -> Result<(), Abort> {
        stopping()
    }

    fn stop_requested() -> bool {
        stop_pending()
    }

    fn config(&mut self) -> Result<Arc<Value>, Abort> {
        stopping()?;
        Ok(Arc::clone(&self.config))
    }

    fn iteration_effects(&mut self) -> Option<&mut dyn lua::IterationEffects> {
        Some(self)
    }
}

impl lua::LaunchEffects for VirtualIteration {
    fn binary(&mut self, words: Vec<Word>, options: CallOptions) -> Result<CallOutcome, Abort> {
        stopping()?;
        let declared = self.calls.declare(words, options)?;
        self.observed.push(Self::observe(&declared));
        let n = self.observed.len();
        // The real admission opens stdin before anything launches.
        if let Some(stdin) = &declared.stdin {
            self.contents(stdin, "binary_with(): stdin")?;
        }
        let program = match declared.program.as_deref() {
            Some(external) => program_name(Path::new(external)),
            None => match &self.program {
                Ok(name) => program_name(Path::new(name)),
                Err(why) => return Err(self.shared.fault(unnamed_build(why))),
            },
        };
        let Some(response) = self.responses.pop_front() else {
            return Err(self.shared.fault(format!(
                "bench() made call {n} ({}), and the spec's calls declares only {}",
                declared.words.join(" "),
                n - 1
            )));
        };
        let ending = supervise(
            response.ending,
            declared.deadline,
            declared.stop_at.as_deref(),
        )
        .map_err(|why| self.shared.fault(format!("calls[{n}] {why}")))?;
        for (name, contents) in &response.outputs {
            if !one_component(name) {
                return Err(self.shared.fault(format!(
                    "calls[{n}].outputs names {name:?}, which is no name output() takes"
                )));
            }
            let path = Path::new(ITERATION_ROOT)
                .join(NameArea::Out.name())
                .join(name);
            let declared_written = declared
                .access
                .iter()
                .any(|(p, access)| *p == path && *access == Access::Write);
            if !declared_written {
                return Err(self.shared.fault(format!(
                    "calls[{n}] writes output {name:?}, and the call does not declare it \
                     written: pass output({name:?})'s handle, or list it in writes"
                )));
            }
            self.files.insert(path, contents.clone());
        }
        let released = response.lease.release();
        let hotpath = match (&declared.hotpath, response.hotpath) {
            (None, Some(_)) => {
                return Err(self.shared.fault(format!(
                    "calls[{n}] gives a hotpath report, and the call is not marked hotpath"
                )));
            }
            (None, None) => None,
            (Some(_), report) => {
                let outcome = capture::collect(
                    &mut self.report_bytes_left,
                    released.is_ok(),
                    |_| match report {
                        None => Ok(Some(Vec::new())),
                        Some(Report::OverBudget) => Ok(None),
                        Some(Report::Json(bytes)) => Ok(Some(bytes)),
                        Some(Report::Table(table)) => crate::bench::json::to_json(&table)
                            .and_then(|json| {
                                serde_json::to_vec(&json).map_err(|error| error.to_string())
                            })
                            .map(Some),
                    },
                );
                Some(capture::split(outcome).1)
            }
        };
        let (mut outcome, ()) = Completion::Measured.finish(program, &ending, released, |()| {
            let mut outcome = previews(&response.stdout, &response.stderr);
            outcome.stderr_tail = Some(Preview::tail_bytes(&response.stderr, PREVIEW_BYTES));
            Ok(outcome)
        })?;
        declared.ended(&outcome.program, &outcome)?;
        outcome.stdout_file = Some(self.spool(SpoolStream::Stdout, n - 1, &response.stdout)?);
        outcome.stderr_file = Some(self.spool(SpoolStream::Stderr, n - 1, &response.stderr)?);
        outcome.hotpath = hotpath;
        Ok(outcome)
    }

    fn since(&mut self, sha: &str) -> Result<bool, Abort> {
        self.shared.since(sha)
    }
}

impl lua::IterationEffects for VirtualIteration {
    fn begin_block(&mut self, _at: std::time::Instant) {}

    fn output(&mut self, name: &str) -> Result<HandleRef, Abort> {
        self.make(NameArea::Out, Origin::Output, name, "output")
    }

    fn scratch(&mut self, name: &str) -> Result<HandleRef, Abort> {
        self.make(NameArea::Scratch, Origin::Scratch, name, "scratch")
    }

    fn read(&mut self, index: usize) -> Result<Vec<u8>, Abort> {
        stopping()?;
        let handle = self.handle(index, "read()")?;
        handle
            .openable()
            .map_err(|e| Abort::Failed(format!("read(): {e}")))?;
        let bytes = self.contents(&handle, "read()")?;
        if bytes.len() > lua::MAX_STRING_BYTES {
            return Err(Abort::Failed(format!(
                "read(): {} holds more than {} bytes, the most a script's string holds",
                crate::output::path(handle.path()),
                lua::MAX_STRING_BYTES
            )));
        }
        Ok(bytes)
    }

    fn write(&mut self, index: usize, contents: &[u8]) -> Result<(), Abort> {
        stopping()?;
        let handle = self.handle(index, "write()")?;
        handle
            .rewritable()
            .map_err(|e| Abort::Failed(format!("write(): {e}")))?;
        self.files
            .insert(handle.path().to_path_buf(), contents.to_vec());
        Ok(())
    }

    fn filesize(&mut self, index: usize) -> Result<u64, Abort> {
        stopping()?;
        let handle = self.handle(index, "filesize()")?;
        handle
            .openable()
            .map_err(|e| Abort::Failed(format!("filesize(): {e}")))?;
        let bytes = self.contents(&handle, "filesize()")?;
        Ok(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
    }
}
