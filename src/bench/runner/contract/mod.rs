//! Contract tests: a project's own Lua test files, under `bench_tests`, that
//! run its bench scripts against scripted fixtures and assert what the
//! scripts did (`brokkr man bench`, Contract tests). No build, no data, no
//! process, no store.
//!
//! A test file runs in a State of its own (`lua::run_suite`) whose `run(spec)`
//! reaches [`Session::run`]: one arm of a declared bench, through the real
//! lifecycle a run takes, but the build. The params bind with the real binder against
//! the real resolved view of the project's composed config, every host
//! section replaced by the one the spec gives (held to the host schema a
//! config load applies). `validate()` and `fstrim()` run on the real
//! validate host. The test evaluates the trim decision without trimming.
//! `preflight()`, `validate_built()` and `bench()` run on virtual hosts that
//! apply the real call policy and answer every effect from the spec (`host`). A fixture the
//! script contradicts fails the test, never the script: it is the spec
//! that is wrong, or the script does what its test did not expect.
//!
//! What this proves is the script's behaviour given the observations the
//! spec declares. It does not prove that a program exists, that an input is
//! a file brokkr may read, that admission or cache preparation would pass
//! (inode identity, other leases), or anything about a real child's
//! markers: those are the real hosts', tested against real children.

use crate::output::ConsoleSession;
mod host;
mod spec;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::freeze_with_library;
use crate::bench::library;
use crate::bench::lua::{self, Abort, Value};
use crate::bench::{FindingOwner, ScriptFinding, json, params, registry, view};
use crate::config::bench::Bench;
use crate::error::DevError;

/// The hostname a contract test's view selects: its synthetic host.
pub(crate) const TEST_HOST: &str = "contract-test";

/// What every `run()` of a test session shares: the declared benches, the
/// composed config their view derives from, and the project root.
pub(crate) struct Context {
    pub(crate) benches: BTreeMap<String, Bench>,
    pub(crate) composed: toml::Table,
    pub(crate) project_root: PathBuf,
    /// `bench_lib`, which no test file may be a module of.
    pub(crate) library: Option<PathBuf>,
}

struct Session {
    console: ConsoleSession,
    context: Context,
    sources: Mutex<Sources>,
    /// The test file being run's own, taken when it ends.
    cache_paths: Mutex<CachePaths>,
}

/// The `page_cache` paths one test file's arms were given. Arms can share a
/// table, so a path is a fault only when no arm of the file binds it, which
/// is known once the file has run.
#[derive(Default)]
struct CachePaths {
    given: BTreeSet<String>,
    bound: BTreeSet<String>,
}

impl CachePaths {
    fn note<'a>(&mut self, paths: impl Iterator<Item = &'a String>, binds: impl Fn(&str) -> bool) {
        for path in paths {
            if binds(path) {
                self.bound.insert(path.clone());
            }
            self.given.insert(path.clone());
        }
    }

    fn unbound(&self) -> impl Iterator<Item = &String> {
        self.given.difference(&self.bound)
    }
}

// Freeze on first use so a bind refusal or an unused bench needs no source.
// Keep failures too, so later cases see the same snapshot across test files.
#[derive(Default)]
struct Sources {
    scripts: BTreeMap<String, Result<Arc<lua::Script>, Arc<DevError>>>,
    libraries: library::Libraries,
}

impl Sources {
    fn script(
        &mut self,
        console: &ConsoleSession,
        bench: &Bench,
    ) -> Result<Arc<lua::Script>, Abort> {
        let libraries = &mut self.libraries;
        self.scripts
            .entry(bench.name.clone())
            .or_insert_with(|| {
                freeze_with_library(console, bench, libraries).map(|frozen| Arc::new(frozen.script))
            })
            .as_ref()
            .map(Arc::clone)
            .map_err(|error| fixture_fault(format!("run(): {error}")))
    }
}

/// The file name a `binary()` result names the build by: the spec's
/// `program`, else the bench's `target`. A bench without a `target` has its
/// build found by cargo's runnable discovery, which a test, running no
/// process, does not do: its spec names the file.
fn program(spec: &spec::Spec, bench: &Bench) -> Result<String, String> {
    // A fixture may stand for an older commit, so the target of any
    // `before` entry is one a spec may name too.
    let declared = || {
        bench
            .before
            .iter()
            .filter_map(|b| b.recipe.target.as_ref())
            .chain(bench.recipe.target.as_ref())
    };
    match (&spec.program, &bench.recipe.target) {
        (Some(given), Some(target)) if !declared().any(|t| t == given) => Err(format!(
            "the spec's program {given:?} is not [bench.{}]'s target {target:?}{}",
            bench.name,
            if bench.before.is_empty() {
                ""
            } else {
                " nor a before entry's"
            }
        )),
        (Some(given), _) => Ok(given.clone()),
        (None, Some(target)) => Ok(target.clone()),
        (None, None) => Err(format!(
            "[bench.{}] names no target, so its build is the one runnable discovery finds: give \
             the spec's program, the build's file name",
            bench.name
        )),
    }
}

/// A test file's driver: `run(spec)` against the context.
struct Driver {
    session: Arc<Session>,
}

impl lua::Driver for Driver {
    fn stop(&mut self) -> Result<(), Abort> {
        super::host::stopping()
    }
    fn stop_requested() -> bool {
        super::host::stop_pending()
    }
    fn run(&mut self, spec: Value) -> Result<Value, Abort> {
        self.session.run(spec)
    }
}

/// The files visited by a suite and the findings from discovery and execution.
pub(crate) struct SuiteRun {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) discovery: Vec<ScriptFinding>,
    pub(crate) execution: Vec<ScriptFinding>,
}

/// Check each held descriptor for overlap before running it. A stop ends the run.
pub(crate) fn run_files(
    console: &ConsoleSession,
    context: Context,
    dir: &Path,
) -> Result<SuiteRun, DevError> {
    let session = Arc::new(Session {
        console: console.clone(),
        context,
        sources: Mutex::default(),
        cache_paths: Mutex::default(),
    });
    let context = &session.context;
    let libraries: std::collections::BTreeSet<&std::path::Path> = context
        .benches
        .values()
        .filter_map(|bench| bench.library.as_deref())
        .chain(context.library.as_deref())
        .collect();
    let overlaps = crate::bench::TestOverlaps::new(&context.benches, libraries);
    let mut execution = Vec::new();
    let mut cases = Vec::new();
    let (paths, discovery) = registry::discover_tests(dir, |file, held| {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        let conflicts = overlaps.findings(file, held);
        if conflicts.is_empty() {
            run_file(&session, file, held, &mut cases)?;
        } else {
            execution.extend(conflicts);
        }
        Ok(())
    })?;
    execution.extend(cases);
    Ok(SuiteRun {
        paths,
        discovery,
        execution,
    })
}

fn run_file(
    session: &Arc<Session>,
    file: &Path,
    held: &std::fs::File,
    findings: &mut Vec<ScriptFinding>,
) -> Result<(), DevError> {
    let finding = |problem: String| ScriptFinding {
        owner: FindingOwner::Test,
        file: file.to_path_buf(),
        problem,
    };
    let source = match registry::read_pinned(held) {
        Ok(source) => source,
        Err(e) => {
            findings.push(finding(format!("cannot be read: {e}")));
            return Ok(());
        }
    };
    let script = match lua::load_script(&source, Some(&crate::output::path(file).to_string()), None)
    {
        Ok(script) => script,
        Err(error) => {
            findings.push(finding(error.to_string()));
            return Ok(());
        }
    };
    let root = session.context.project_root.display().to_string(); // display-contract: Lua host root
    let ran = lua::run_suite(
        &session.console,
        &script,
        &[("project_root", root)],
        Driver {
            session: Arc::clone(session),
        },
    );
    // Taken however the file ended, so the next one starts empty.
    let cache_paths = std::mem::take(
        &mut *session
            .cache_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for case in &ran.cases {
        if let Some(why) = &case.failure {
            findings.push(finding(format!("test {:?}: {why}", case.name)));
        }
    }
    // A file cut short may hold the binding arm in a case it never reached.
    if ran.ended == lua::SuiteEnd::Done {
        findings.extend(cache_paths.unbound().map(|path| {
            finding(format!(
                "a spec's page_cache gives {path}, which is no input any run() in this file binds"
            ))
        }));
    }
    match ran.ended {
        lua::SuiteEnd::Interrupted => return Err(DevError::Interrupted),
        lua::SuiteEnd::Failed(why) => findings.push(finding(why)),
        lua::SuiteEnd::Done if ran.cases.is_empty() => findings.push(finding(
            "declares no test case: wrap each in test(name, function() ... end)".into(),
        )),
        lua::SuiteEnd::Done => {}
    }
    Ok(())
}

/// A fault of the test, never the script's: `run()` raises it in the test
/// file, failing the case that called it.
fn fixture_fault(why: impl Into<String>) -> Abort {
    Abort::Failed(why.into())
}

/// Where one `run()` stopped, and how.
struct Ended {
    stage: &'static str,
    outcome: &'static str,
    reason: Option<String>,
    verdict: Option<String>,
    record: Option<Value>,
}

impl Ended {
    fn at(stage: &'static str, outcome: &'static str, reason: Option<String>) -> Self {
        Self {
            stage,
            outcome,
            reason,
            verdict: None,
            record: None,
        }
    }
}

/// The calls each launching phase made of a run, as observed.
#[derive(Default)]
struct Observed {
    preflight: Vec<Value>,
    validate_built: Vec<Value>,
    bench: Vec<Value>,
}

/// How many of the spec's responses each launching phase asked for.
#[derive(Default)]
struct Asked {
    preflight: usize,
    validate_built: usize,
    bench: usize,
}

impl Session {
    /// One arm of the spec's bench, through bind, `validate()`,
    /// `preflight()`, `validate_built()` and `bench()`, as far as it gets: the result table,
    /// or the fault that fails the test.
    fn run(&self, spec: Value) -> Result<Value, Abort> {
        let spec = spec::parse(spec).map_err(|why| fixture_fault(format!("run(): {why}")))?;
        let benches = &self.context.benches;
        let bench = benches.get(&spec.bench).ok_or_else(|| {
            fixture_fault(format!(
                "run(): no bench named {}; declared: {}",
                spec.bench,
                benches.keys().cloned().collect::<Vec<_>>().join(", ")
            ))
        })?;
        let view = self.view(spec.host.as_ref())?;
        let mut modules = std::collections::BTreeSet::new();
        let mut observed = Observed::default();
        // The script's prints are the run's result, not check output.
        let (ended, printed) = lua::capture_prints(|| {
            self.lifecycle(bench, &spec, &view, &mut modules, &mut observed)
        });
        let ended = ended?;
        let mut fields = vec![
            ("stage".into(), Value::Text(ended.stage.into())),
            ("outcome".into(), Value::Text(ended.outcome.into())),
            ("calls".into(), Value::List(observed.bench)),
            ("preflight_calls".into(), Value::List(observed.preflight)),
            (
                "validate_built_calls".into(),
                Value::List(observed.validate_built),
            ),
            (
                "modules".into(),
                Value::List(modules.into_iter().map(Value::Text).collect()),
            ),
            (
                "printed".into(),
                Value::List(printed.into_iter().map(Value::Text).collect()),
            ),
        ];
        if let Some(reason) = ended.reason {
            fields.push(("reason".into(), Value::Text(reason)));
        }
        if let Some(verdict) = ended.verdict {
            fields.push(("verdict".into(), Value::Text(verdict)));
        }
        if let Some(record) = ended.record {
            fields.push(("record".into(), record));
        }
        Ok(Value::Table(fields))
    }

    /// The view the spec's bench binds against: the composed config with
    /// every host section dropped and the spec's host, judged as a config
    /// load judges one, as the selected host.
    fn view(&self, host: Option<&toml::Table>) -> Result<view::View, Abort> {
        let mut composed: toml::Table = self
            .context
            .composed
            .iter()
            .filter(|(key, value)| *key != "host" && !crate::config::is_host_key(key, value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if let Some(host) = host {
            let section = toml::Value::Table(host.clone());
            crate::config::check_host_section(TEST_HOST, &section)
                .map_err(|e| fixture_fault(format!("run(): the spec's host: {e}")))?;
            let mut hosts = toml::Table::new();
            hosts.insert(TEST_HOST.into(), section);
            composed.insert("host".into(), toml::Value::Table(hosts));
        }
        Ok(view::build(
            &composed,
            TEST_HOST,
            &self.context.project_root,
        ))
    }

    #[allow(clippy::too_many_lines)] // The lifecycle in its order, each stage's ending beside it.
    fn lifecycle(
        &self,
        bench: &Bench,
        spec: &spec::Spec,
        view: &view::View,
        modules: &mut std::collections::BTreeSet<String>,
        observed: &mut Observed,
    ) -> Result<Ended, Abort> {
        let console = &self.console;
        let refused = |stage, error: DevError| Ended::at(stage, "refused", Some(error.to_string()));
        let given = match params::parse(bench, &spec.params) {
            Ok(given) if given.help => {
                return Err(fixture_fault(
                    "run(): the params ask for --help, which describes a bench rather than \
                     running it",
                ));
            }
            Ok(given) => given,
            Err(error) => {
                return unconsumed(spec, &Asked::default()).map(|()| refused("bind", error));
            }
        };
        let mut arms = match params::bind(bench, &given, view) {
            Ok(arms) => arms,
            Err(error) => {
                return unconsumed(spec, &Asked::default()).map(|()| refused("bind", error));
            }
        };
        if arms.len() != 1 {
            return Err(fixture_fault(format!(
                "run(): the params bind {} arms ({}): a contract test runs one arm, so give \
                 every fanned-out param one value",
                arms.len(),
                params::arm_labels(&arms).join("; ")
            )));
        }

        // A splice the arm cannot resolve refuses the run before validate(),
        // as the real binder's check does.
        if let Err(error) = super::resolve_flags(bench, &mut arms, &[String::new()]) {
            return unconsumed(spec, &Asked::default()).map(|()| refused("bind", error));
        }
        let bound = arms.remove(0);
        // A contradiction is the spec's whatever the script calls; only an
        // absent name waits for a call that needs it.
        let program = program(spec, bench);
        if let (Err(why), Some(_)) = (&program, &spec.program) {
            return Err(fixture_fault(format!("run(): {why}")));
        }
        // Only an input exists before the iteration: its outputs, scratch
        // and spools are made in it.
        let inputs = bound.inputs();
        let root = std::path::Path::new(host::ITERATION_ROOT);
        if let Some(input) = inputs
            .iter()
            .find(|input| input.starts_with(root) || root.starts_with(input))
        {
            return Err(fixture_fault(format!(
                "run(): the input {} lies in {}, where the virtual iteration makes its outputs, \
                 scratch and spools",
                crate::output::path(input),
                host::ITERATION_ROOT
            )));
        }
        let binds = |path: &str| inputs.iter().any(|input| input.as_os_str() == path);
        if let Some(path) = spec.files.keys().find(|path| !binds(path)) {
            return Err(fixture_fault(format!(
                "run(): the spec's files gives {path}, which is no input this arm binds: files \
                 holds the inputs' contents, and the iteration makes everything else"
            )));
        }
        self.cache_paths
            .lock()
            .map_err(|_| fixture_fault("run(): the file's page_cache paths are poisoned"))?
            .note(spec.page_cache.keys(), binds);
        let script = self
            .sources
            .lock()
            .map_err(|_| fixture_fault("run(): the suite's source cache is poisoned"))?
            .script(console, bench)?;
        let config = Arc::new(view.lua());
        if let Err(error) = super::require_validation(bench, &script) {
            return unconsumed(spec, &Asked::default()).map(|()| refused("validate", error));
        }
        for hook in super::pure_hooks(&script) {
            let ran = super::pure_hook(console, hook, &script, &bound, &config);
            modules.extend(ran.modules);
            if let Some(ended) = hook_ended(hook.name(), ran.outcome, None)? {
                unconsumed(spec, &Asked::default())?;
                return Ok(ended);
            }
        }
        let mut shared = host::Shared {
            since: spec.since.clone(),
            fault: None,
        };
        let mut asked = Asked::default();
        if script.has_preflight() {
            let host = host::VirtualPreflight {
                config: Arc::clone(&config),
                inputs: inputs.clone(),
                responses: spec.preflight_calls.clone(),
                page_cache: spec.page_cache.clone(),
                shared,
                observed: Vec::new(),
            };
            let (ran, host) =
                super::preparation_hook(console, lua::Hook::Preflight, &script, &bound, host);
            modules.extend(ran.modules);
            observed.preflight.extend(host.observed);
            asked.preflight = spec.preflight_calls.len() - host.responses.len();
            shared = host.shared;
            if let Some(ended) = hook_ended("preflight", ran.outcome, shared.fault.take())? {
                unconsumed(spec, &asked)?;
                return Ok(ended);
            }
        }
        if script.has_validate_built() {
            let host = host::VirtualBuilt {
                config: Arc::clone(&config),
                program: program.clone(),
                responses: spec.validate_built_calls.clone(),
                shared,
                observed: Vec::new(),
            };
            let hook = lua::Hook::ValidateBuilt;
            let (ran, host) = super::preparation_hook(console, hook, &script, &bound, host);
            modules.extend(ran.modules);
            observed.validate_built.extend(host.observed);
            asked.validate_built = spec.validate_built_calls.len() - host.responses.len();
            shared = host.shared;
            if let Some(ended) = hook_ended(hook.name(), ran.outcome, shared.fault.take())? {
                unconsumed(spec, &asked)?;
                return Ok(ended);
            }
        }
        let iteration = host::VirtualIteration::new(
            Arc::clone(&config),
            program,
            &inputs,
            spec.calls.clone(),
            spec.files.clone(),
            shared,
        );
        let (sample, iteration) = lua::run_sample(console, &script, &bound.args(), iteration);
        modules.extend(sample.modules);
        observed.bench.extend(iteration.observed);
        if let Some(fault) = iteration.shared.fault {
            return Err(fixture_fault(fault));
        }
        asked.bench = spec.calls.len() - iteration.responses.len();
        unconsumed(spec, &asked)?;
        Ok(match sample.outcome {
            lua::SampleOutcome::Interrupted => return Err(Abort::Interrupted),
            lua::SampleOutcome::Failed(reason) => Ended::at("bench", "failed", Some(reason)),
            lua::SampleOutcome::Completed(verdict) => {
                let record = match sample.record {
                    Some(record) => {
                        let text = serde_json::to_vec(&record).map_err(|e| {
                            fixture_fault(format!("run(): cannot hand back the record: {e}"))
                        })?;
                        Some(json::decode(&text).map_err(|e| {
                            fixture_fault(format!("run(): cannot hand back the record: {e}"))
                        })?)
                    }
                    None => None,
                };
                Ended {
                    stage: "bench",
                    outcome: "completed",
                    reason: None,
                    verdict,
                    record,
                }
            }
        })
    }
}

/// How a hook's outcome ends the run, `None` when it passed: a refusal or a
/// script error is the script's, a fault or brokkr's own failure the test's.
fn hook_ended(
    stage: &'static str,
    outcome: lua::HookOutcome,
    fault: Option<String>,
) -> Result<Option<Ended>, Abort> {
    if let Some(fault) = fault {
        return Err(fixture_fault(fault));
    }
    match outcome {
        lua::HookOutcome::Passed | lua::HookOutcome::Decided(_) => Ok(None),
        lua::HookOutcome::Refused(why) => Ok(Some(Ended::at(stage, "refused", Some(why)))),
        lua::HookOutcome::Broken(why) => Ok(Some(Ended::at(stage, "broken", Some(why)))),
        lua::HookOutcome::Failed(why) => {
            Err(fixture_fault(format!("{stage}() could not run: {why}")))
        }
        lua::HookOutcome::Interrupted => Err(Abort::Interrupted),
    }
}

/// Refuse a run that left declared responses unused: a response nobody
/// asked for means the script skipped the call its test meant to exercise.
fn unconsumed(spec: &spec::Spec, asked: &Asked) -> Result<(), Abort> {
    for (what, declared, used) in [
        (
            "preflight_calls",
            spec.preflight_calls.len(),
            asked.preflight,
        ),
        (
            "validate_built_calls",
            spec.validate_built_calls.len(),
            asked.validate_built,
        ),
        ("calls", spec.calls.len(), asked.bench),
    ] {
        if used < declared {
            return Err(fixture_fault(format!(
                "run(): the spec's {what} declares {declared} response{}, and the script made {used} \
                 such call{}: every declared response must be asked for",
                if declared == 1 { "" } else { "s" },
                if used == 1 { "" } else { "s" }
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
