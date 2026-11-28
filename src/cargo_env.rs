//! `[cargo_env]`: environment variables brokkr computes, fresh, for every
//! cargo it launches.
//!
//! ```toml
//! [cargo_env]
//! BA_SOURCE_IDENTITY = "python3 scripts/source_identity.py"
//! FX_SOURCE_IDENTITY = { command = "python3 scripts/source_identity.py", if_exists = "scripts/source_identity.py" }
//! ```
//!
//! Before each cargo invocation brokkr launches directly - every spawn whose
//! caller names the cargo [`SpawnProfile`] (the captured, sidecar and
//! passthrough runners in `output/child.rs`, the process-group spawn in
//! `test_runner/procgroup.rs`) - every entry's
//! command runs with `sh -c` in the directory cargo is about to run in, and its
//! trimmed stdout is set on that cargo as the variable. The use it exists for:
//! a build script that must follow a content-exact input cargo cannot watch
//! through mtimes, declaring `cargo::rerun-if-env-changed=NAME` instead of
//! rerunning on every build - a rerun build script dirties its package, so the
//! difference is every consumer recompiling on every cargo invocation.
//!
//! What the contract is, precisely:
//!
//! - **Per invocation.** Nothing is cached: a source edit between two cargo
//!   invocations of one run changes the value the second one gets. Each
//!   evaluation is a point-in-time reading; an edit during the build itself is
//!   the command's to detect, not brokkr's.
//! - **cargo launched directly by brokkr.** A cargo a script check, a test or a
//!   build script runs is outside it, as is the `cargo --version` probe in
//!   `env.rs`. Invocations that run no build script skip the evaluation
//!   ([`CargoPrefix::needs_evaluation`]): `metadata`, `clean`, `tree`, ...,
//!   cargo's own `--version`/`--help`, and help for literal built-in
//!   subcommands.
//! - **Where it runs.** cwd is cargo's launch directory - the worktree for a
//!   `--commit` build, so a relative command runs that tree's own script
//!   against that tree. The entries themselves are the live tree's, so a
//!   commit older than the script has no script to run, and a plain entry
//!   that runs it fails there. The environment is the one that cargo gets (inherited
//!   with the caller's pairs and removals, the hold capability included),
//!   less every configured name, so no entry reads a stale value of itself
//!   or another.
//! - **Applicability.** `NAME = { command = "...", if_exists = "path" }`
//!   applies only to a tree in which `path`, relative to cargo's launch
//!   directory, exists; checked per invocation. Where it does not, the
//!   command is not run and the name is removed from that cargo's
//!   environment, so the build sees the variable absent - the state a plain
//!   `cargo` gives it, which its build scripts must already handle. A path
//!   whose existence cannot be determined fails like an evaluation. The
//!   cargo-config conflict check below covers skipped names too, since cargo
//!   would otherwise supply a value for one. Existence is applicability only:
//!   a command that exists and fails still fails.
//! - **Failure is fatal.** A non-zero exit, a kill on the deadline, output that
//!   is empty, too long, not UTF-8, multi-line or carries a control character,
//!   or output that did not close cleanly, fails that cargo spawn. A failure
//!   checking cargo configuration for conflicting values also fails the spawn.
//!   The first failure is recorded process-wide ([`seal`]), so later launches
//!   that need evaluation are refused and the command exits non-zero.
//! - **Build inputs, not test environment.** The value is set on cargo, so its
//!   build scripts and rustc see it, and a test `cargo test` runs inherits it
//!   incidentally. The direct-execution lanes do not set it: tests must not
//!   read it at runtime.
//! - **Not overridable by cargo.** A cargo config `[env]` entry for the name
//!   (whose `force = true` would replace what brokkr hands cargo, and whose
//!   plain form would mean two sources for one input) is refused, checked
//!   against each invocation's own config chain and `--config` arguments.
//! - **Atomic across layers.** Composition replaces an entry whole
//!   (`compose::is_atomic`), so a redefined command never inherits another
//!   layer's `if_exists` guard.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub use crate::check_cmd::Phase;
use crate::error::DevError;
use crate::output;
use crate::rustflags::{self, EffectiveEnv};

/// Wall limit on one entry's evaluation.
const EVAL_DEADLINE: Duration = Duration::from_secs(30);
/// Raw stdout an evaluation may produce; more fails it, read or not.
const STDOUT_LIMIT: usize = 4096;
/// Stderr kept for the failure message; the rest is dropped and said to be.
const STDERR_LIMIT: usize = 16 * 1024;

/// The spawn caller chooses whether this child is Cargo. This deliberately
/// avoids classifying by executable basename, which misses wrappers and
/// rustup's `+toolchain` proxy form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnProfile {
    Plain,
    Cargo { phase: Option<Phase> },
}

/// One `[cargo_env]` entry: `NAME = "command"`, or
/// `NAME = { command = "...", if_exists = "path" }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Run with `sh -c` in cargo's launch directory; its one line of stdout
    /// is the value.
    pub command: String,
    /// A path relative to cargo's launch directory. When nothing exists
    /// there, the entry does not apply to that tree: the variable is removed
    /// from that cargo's environment and the command is not run. `None`
    /// applies the entry to every tree.
    pub if_exists: Option<PathBuf>,
}

/// The configured entries, by name (sorted - entries are independent, so the
/// order is only what makes evaluation deterministic).
static REGISTRY: Mutex<Vec<(String, Entry)>> = Mutex::new(Vec::new());

/// The active check phase and its start time. Process launch code also needs
/// this context to tag Cargo environment failures, so the shared clock lives
/// with the lower-level Cargo launch policy rather than in the check command.
static PHASE_CLOCK: Mutex<Option<(Phase, Instant)>> = Mutex::new(None);
static PHASE_CLOCK_POISON_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The first Cargo environment failure of this process, with its `check` phase.
static FAILED: FailureState = FailureState(Mutex::new(None));

#[derive(Default)]
struct FailureState(Mutex<Option<FailureRecord>>);

#[derive(Debug, Clone)]
struct FailureRecord {
    message: String,
    phase: Option<Phase>,
}

/// Install the project's `[cargo_env]` entries. Called by project detection;
/// detection of one checkout installs the same entries however often it runs.
pub fn install(entries: &BTreeMap<String, Entry>) {
    let mut reg = REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *reg = entries
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
}

fn snapshot() -> Vec<(String, Entry)> {
    REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Recover a poisoned phase clock instead of treating poison as no active
/// phase, which would silently lose Cargo failure attribution and disable the
/// check watchdog's phase deadline.
fn phase_clock_lock() -> std::sync::MutexGuard<'static, Option<(Phase, Instant)>> {
    match PHASE_CLOCK.lock() {
        Ok(clock) => clock,
        Err(poisoned) => {
            let clock = poisoned.into_inner();
            PHASE_CLOCK.clear_poison();
            if !PHASE_CLOCK_POISON_REPORTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                crate::output::warn_forced(
                    "phase clock mutex was poisoned; recovered its recorded state and will continue enforcing phase deadlines",
                );
            }
            clock
        }
    }
}

/// Start `phase` and its wall clock. Called by the check watchdog at each
/// phase boundary.
pub(crate) fn enter_phase(phase: Phase) {
    *phase_clock_lock() = Some((phase, Instant::now()));
}

/// Clear phase context when the command watchdog is disarmed.
pub(crate) fn clear_phase() {
    *phase_clock_lock() = None;
}

/// Snapshot the current phase and start time for the watchdog.
pub(crate) fn phase_clock() -> Option<(Phase, Instant)> {
    *phase_clock_lock()
}

/// The phase in flight, if any, for lower-level Cargo launch callers.
pub(crate) fn current_phase() -> Option<Phase> {
    phase_clock().map(|(phase, _)| phase)
}

/// The phase a recorded failure happened in, if one is recorded.
pub fn failure() -> Option<(String, Option<Phase>)> {
    FAILED.failure()
}

/// The command's result with any recorded failure folded in: a run that
/// swallowed an evaluation failure somewhere still ends in error. An
/// interrupt or a propagated exit code keeps its own meaning.
pub fn seal(result: Result<(), DevError>) -> Result<(), DevError> {
    match (result, failure()) {
        (Ok(()), Some(_)) => Err(DevError::CargoEnv(REPORTED.into())),
        (r, _) => r,
    }
}

/// Set every entry's value on a cargo selected by the spawn caller, with
/// `args` in `cwd` (the process's own when `None`) over `env`. A no-op for the
/// plain spawn profile, invocations that run no build script, and no entries.
pub fn apply(
    cmd: &mut Command,
    profile: SpawnProfile,
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
) -> Result<(), DevError> {
    apply_unsetting(cmd, profile, args, cwd, env, &[])
}

pub(crate) fn apply_unsetting(
    cmd: &mut Command,
    profile: SpawnProfile,
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &str)],
    unset: &[&str],
) -> Result<(), DevError> {
    let SpawnProfile::Cargo { phase } = profile else {
        return Ok(());
    };
    let entries = snapshot();
    if entries.is_empty() {
        return Ok(());
    }
    let prefix = CargoPrefix::parse(args);
    if !prefix.needs_evaluation() {
        return Ok(());
    }
    if failure().is_some() {
        // Refused for the rest of the run; the failure was printed once,
        // when it was recorded.
        return Err(DevError::CargoEnv(REPORTED.into()));
    }
    let dir: PathBuf = match cwd {
        Some(d) => d.to_path_buf(),
        None => std::env::current_dir().map_err(|error| {
            FAILED.record(
                format!("could not determine the cargo launch directory: {error}"),
                phase,
            )
        })?,
    };
    // Every configured name, applicable to this tree or not: a cargo config
    // `[env]` entry would hand cargo a value for a skipped name too, and the
    // evaluator must not read a stale value of any of them.
    let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
    let effective_env = EffectiveEnv::unsetting(env, unset);
    FAILED.check_config(config_conflict(&names, &dir, &prefix, effective_env), phase)?;
    for (name, entry) in &entries {
        if crate::shutdown::is_shutdown_requested() {
            return Err(DevError::Interrupted);
        }
        let command = &entry.command;
        match applies(entry, &dir) {
            Ok(true) => {}
            Ok(false) => {
                // Removed, not merely left unset: an inherited or caller
                // value must not stand in for one this tree does not have.
                cmd.env_remove(name);
                let guard = entry.if_exists.as_deref().unwrap_or(Path::new(""));
                output::detail_or_console(&format!(
                    "cargo_env {name} unset: {} does not exist in {} (for cargo {})",
                    crate::output::path(guard),
                    output::path(&dir),
                    prefix.subcommand.unwrap_or("?")
                ));
                continue;
            }
            Err(why) => {
                return Err(FAILED.record(
                    format!("{name}: if_exists {why} (in {})", output::path(&dir)),
                    phase,
                ));
            }
        }
        let started = Instant::now();
        match evaluate(command, &dir, env, unset, &names) {
            Ok(value) => {
                output::detail(&format!(
                    "cargo_env {name}={value} ({} in {}, for cargo {})",
                    fmt_ms(started.elapsed()),
                    crate::output::path(&dir),
                    prefix.subcommand.unwrap_or("?")
                ));
                cmd.env(name, value);
            }
            Err(Failure::Interrupted) => return Err(DevError::Interrupted),
            Err(Failure::Failed(why)) => {
                return Err(FAILED.record(
                    format!(
                        "{name}: `{command}` (in {}) {why}",
                        crate::output::path(&dir)
                    ),
                    phase,
                ));
            }
        }
    }
    if crate::shutdown::is_shutdown_requested() {
        return Err(DevError::Interrupted);
    }
    Ok(())
}

/// Whether `entry` applies to the tree cargo launches in at `dir`: always
/// without `if_exists`, else exactly when something exists at that path (a
/// directory counts; a dangling symlink does not). A path whose existence
/// cannot be determined fails rather than reading as absent - a permissions
/// fault must not silently unset the variable.
fn applies(entry: &Entry, dir: &Path) -> Result<bool, String> {
    let Some(guard) = &entry.if_exists else {
        return Ok(true);
    };
    dir.join(guard)
        .try_exists()
        .map_err(|e| format!("{} could not be checked: {e}", crate::output::path(guard)))
}

/// The label every `[cargo_env]` error carries: the detail is printed once,
/// when the first failure is recorded, and never again.
const REPORTED: &str = "cargo_env failed";

impl FailureState {
    fn failure(&self) -> Option<(String, Option<Phase>)> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|record| (record.message.clone(), record.phase))
    }

    fn check_config(
        &self,
        result: Result<Option<String>, DevError>,
        phase: Option<Phase>,
    ) -> Result<(), DevError> {
        match result {
            Ok(None) => Ok(()),
            Ok(Some(conflict)) => Err(self.record(conflict, phase)),
            Err(DevError::Interrupted) => Err(DevError::Interrupted),
            Err(error) => Err(self.record(
                format!("could not check cargo configuration: {error}"),
                phase,
            )),
        }
    }

    /// Print the first failure so callers can propagate or tolerate the error
    /// without losing its detail or printing it again.
    fn record(&self, message: String, phase: Option<Phase>) -> DevError {
        let mut failed = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if failed.is_none() {
            output::error(&format!("cargo_env: {message}"));
            *failed = Some(FailureRecord { message, phase });
        }
        DevError::CargoEnv(REPORTED.into())
    }
}

fn fmt_ms(d: Duration) -> String {
    format!("{}ms", d.as_millis())
}

/// Subcommands that run no build script, and so get no evaluation.
const NO_BUILD: &[&str] = &[
    "metadata",
    "clean",
    "tree",
    "locate-project",
    "pkgid",
    "version",
    "help",
    "fmt",
    "search",
    "owner",
    "login",
    "logout",
    "read-manifest",
    "verify-project",
];

// The literal Cargo subcommands that need a help check. Entries in NO_BUILD
// already skip evaluation. Cargo aliases can be redefined in config and
// external subcommands own their flags, so neither is included here.
const BUILTIN_WITH_HELP: &[&str] = &[
    "add",
    "bench",
    "build",
    "check",
    "config",
    "doc",
    "fetch",
    "fix",
    "generate-lockfile",
    "git-checkout",
    "info",
    "init",
    "install",
    "new",
    "package",
    "publish",
    "remove",
    "report",
    "run",
    "rustc",
    "rustdoc",
    "test",
    "uninstall",
    "update",
    "vendor",
    "yank",
];

/// Each short option and the rest of its cluster. An option that takes a
/// value owns the entire tail, or the next word if the tail is empty.
fn short_options(arg: &str) -> impl Iterator<Item = (char, &str)> {
    let cluster = arg
        .strip_prefix('-')
        .filter(|tail| !tail.starts_with('-'))
        .unwrap_or_default();
    cluster
        .char_indices()
        .map(move |(index, flag)| (flag, &cluster[index + flag.len_utf8()..]))
}

#[derive(Default)]
struct CargoPrefix<'a> {
    subcommand: Option<&'a str>,
    directory: Option<&'a str>,
    install_path: Option<&'a str>,
    informational: bool,
    cargo_args: &'a [&'a str],
}

impl<'a> CargoPrefix<'a> {
    fn parse(args: &'a [&'a str]) -> Self {
        let end = args
            .iter()
            .position(|&arg| arg == "--")
            .unwrap_or(args.len());
        let args = &args[..end];
        let mut prefix = Self {
            cargo_args: args,
            ..Self::default()
        };
        let mut rest = args.iter();
        while let Some(&arg) = rest.next() {
            match arg {
                "--version" | "--help" | "--list" => prefix.informational = true,
                "--config" | "--color" | "--explain" => {
                    rest.next();
                }
                arg if arg.starts_with('-') => {
                    match short_options(arg).find(|&(flag, _)| !matches!(flag, 'v' | 'q')) {
                        Some(('h' | 'V', _)) => prefix.informational = true,
                        Some(('C', "")) => prefix.directory = rest.next().copied(),
                        Some(('C', tail)) => {
                            prefix.directory = Some(tail.strip_prefix('=').unwrap_or(tail));
                        }
                        Some(('Z', "")) => {
                            rest.next();
                        }
                        _ => {}
                    }
                }
                arg if arg.starts_with('+') => {}
                subcommand => {
                    prefix.subcommand = Some(subcommand);
                    if BUILTIN_WITH_HELP.contains(&subcommand) {
                        let tail = rest.as_slice();
                        let (count, help) = builtin_arg_boundary(subcommand, tail);
                        let subcommand_end = args.len() - tail.len();
                        prefix.cargo_args = &args[..subcommand_end + count];
                        prefix.informational |= help;
                    }
                    break;
                }
            }
        }
        if prefix.subcommand == Some("install") {
            while let Some(&arg) = rest.next() {
                match arg {
                    "--path" => {
                        prefix.install_path = rest.next().copied();
                        break;
                    }
                    "--config" | "-Z" | "--color" => {
                        rest.next();
                    }
                    arg => {
                        if let Some(path) = arg.strip_prefix("--path=") {
                            prefix.install_path = Some(path);
                            break;
                        }
                    }
                }
            }
        }
        prefix
    }

    /// Unknown commands evaluate. Built-in help is Cargo's own only before
    /// the forwarded arguments, which start after `--` in `cargo test`.
    fn needs_evaluation(&self) -> bool {
        !self.informational && !self.subcommand.is_some_and(|s| NO_BUILD.contains(&s))
    }
}

/// Find Cargo's help flag or the end of its own arguments. Run, rustc and
/// rustdoc can start forwarding at the first positional word.
fn builtin_arg_boundary(subcommand: &str, args: &[&str]) -> (usize, bool) {
    let forwards_positionals = matches!(subcommand, "run" | "rustc" | "rustdoc");
    let is_value = |&(_, arg): &(usize, &str)| arg == "-" || !arg.starts_with('-');
    let mut words = args.iter().copied().enumerate().peekable();
    while let Some((index, arg)) = words.next() {
        match arg {
            "--help" => return (args.len(), true),
            // Cargo lets --jobs and -j take a value beginning with a hyphen.
            "--jobs" => {
                words.next();
            }
            "--color" | "--config" => {
                words.next_if(is_value);
            }
            "--package" | "--bin" | "--example" | "--test" | "--bench" | "--features"
            | "--profile" | "--target" | "--target-dir" | "--manifest-path" | "--lockfile-path"
            | "--message-format" | "--print" | "--crate-type" | "--output-format"
                if forwards_positionals =>
            {
                words.next_if(is_value);
            }
            arg if arg != "-" && arg.starts_with('-') => {
                let flag =
                    short_options(arg).find(|&(flag, _)| !matches!(flag, 'v' | 'q' | 'r' | 'f'));
                match flag {
                    Some(('h', _)) => return (args.len(), true),
                    Some(('j', "")) => {
                        words.next();
                    }
                    Some(('F' | 'p' | 'Z', "")) => {
                        words.next_if(is_value);
                    }
                    _ => {}
                }
            }
            _ if forwards_positionals => return (index, false),
            _ => {}
        }
    }
    (args.len(), false)
}

/// A cargo config `[env]` entry naming a configured variable, in the chain
/// this invocation reads or a `--config` it was given.
fn config_conflict(
    names: &[&str],
    cwd: &Path,
    prefix: &CargoPrefix<'_>,
    env: EffectiveEnv<'_>,
) -> Result<Option<String>, DevError> {
    let names_in = |doc: &toml::Table| -> Option<String> {
        let table = doc.get("env")?.as_table()?;
        names
            .iter()
            .find(|n| table.contains_key(**n))
            .map(|n| (*n).to_owned())
    };
    // Presence is the question, not the launch environment, so the raw
    // documents are scanned: a definition cargo would merge into a complete
    // entry counts wherever it sits. Cargo's -C changes its config cwd,
    // including resolution of relative CARGO_HOME and --config paths.
    let cwd = &rustflags::physical_cwd(&cwd.join(prefix.directory.unwrap_or(".")))?;
    let home = rustflags::cargo_home(cwd, env)?;
    let package_dir = prefix.install_path.map(|path| cwd.join(path));
    // Cargo reads its ordinary config, then install --path reloads from the
    // package while retaining the context's cwd and home (see install_root).
    for root in std::iter::once(cwd.as_path()).chain(package_dir.as_deref()) {
        for (config_path, doc) in rustflags::read_config_files_from(root, &home)? {
            if let Some(name) = names_in(&doc) {
                return Ok(Some(conflict_message(
                    &name,
                    &config_path.display().to_string(),
                )));
            }
        }
    }
    // File-valued arguments and their includes share one include set, as in
    // cargo; each inline argument walks its includes with a fresh one.
    let mut file_seen = std::collections::HashSet::new();
    let mut args = prefix.cargo_args.iter().copied();
    while let Some(a) = args.next() {
        let value = if a == "--config" {
            args.next()
        } else {
            a.strip_prefix("--config=")
        };
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            // Cargo's classification: a path that exists is a file argument,
            // a directory included (whose read then fails).
            let file = cwd.join(v);
            let docs = if file.exists() {
                let mut docs = Vec::new();
                crate::rustflags::read_config_file_into(&file, &mut docs, &mut file_seen)?;
                docs
            } else {
                if let Some(name) = names.iter().find(|n| inline_defines(v, n)) {
                    return Ok(Some(conflict_message(name, &format!("--config {v}"))));
                }
                match inline_include_doc(v) {
                    Some(doc) => crate::rustflags::read_inline_includes(
                        Path::new(&format!("--config {v}")),
                        &doc,
                        cwd,
                    )?,
                    None => Vec::new(),
                }
            };
            for (config_path, doc) in docs {
                if let Some(name) = names_in(&doc) {
                    return Ok(Some(conflict_message(
                        &name,
                        &config_path.display().to_string(),
                    )));
                }
            }
        }
    }
    Ok(None)
}

/// An inline `--config` value in cargo's accepted grammar - one dotted-key
/// assignment whose value is not an inline table - as its decoded key path.
/// `None` for anything else, which cargo refuses itself.
fn inline_assignment(value: &str) -> Option<Vec<String>> {
    let doc: toml_edit::DocumentMut = value.parse().ok()?;
    let mut table = doc.as_table();
    let mut path = Vec::new();
    let mut root = true;
    loop {
        if !(root || table.is_dotted()) || table.len() != 1 {
            return None;
        }
        root = false;
        let (key, item) = table.iter().next()?;
        path.push(key.to_owned());
        match item {
            toml_edit::Item::Table(inner) => table = inner,
            toml_edit::Item::Value(v) if !v.is_inline_table() => return Some(path),
            _ => return None,
        }
    }
}

/// Whether inline `--config` `value` defines `[env]` `name`: its second
/// decoded key segment is exactly `name` (`env."FOO".value=...` counts,
/// `env.FOOBAR` does not).
fn inline_defines(value: &str, name: &str) -> bool {
    inline_assignment(value).is_some_and(|path| {
        path.first().is_some_and(|k| k == "env") && path.get(1).is_some_and(|k| k == name)
    })
}

/// The document of an inline `--config` that sets `include`, whose files
/// cargo loads relative to its cwd.
fn inline_include_doc(value: &str) -> Option<toml::Table> {
    inline_assignment(value)
        .filter(|path| path.len() == 1 && path.first().is_some_and(|k| k == "include"))
        .and_then(|_| value.parse::<toml::Table>().ok())
}

fn conflict_message(name: &str, source: &str) -> String {
    format!(
        "{name}: cargo config sets it too ([env] in {source}); brokkr computes it per invocation, \
         so a second source is refused - remove that entry"
    )
}

enum Failure {
    Interrupted,
    Failed(String),
}

/// Run one entry's command and return its value.
fn evaluate(
    command: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    unset: &[&str],
    names: &[&str],
) -> Result<String, Failure> {
    // `output` owns the shared deadline, process-group, drain and interrupt
    // behavior. Scrub configured variables in the wrapper shell before the
    // command is evaluated; the names come from config validation and are
    // valid shell identifiers.
    let script = format!("unset {}; exec sh -c \"$1\" </dev/null", names.join(" "));
    let args = ["-c", script.as_str(), "brokkr-cargo-env", command];
    let signal_guard = crate::shutdown::SigtermGuard::install();
    let pgid = std::cell::Cell::new(None::<u32>);
    let observe_spawn = |pid: u32| pgid.set(Some(pid));
    // Capture one byte past each limit: enough to tell "too long" from "at
    // the limit", and no more held in memory however much the command prints.
    let capture_result = crate::output::child::run_captured_bounded_unsetting(
        "sh",
        &args,
        cwd,
        env,
        unset,
        EVAL_DEADLINE,
        Some(&observe_spawn),
        crate::shutdown::ChildIsolation::ProcessGroup(&signal_guard),
        crate::output::child::CaptureCap {
            stdout: STDOUT_LIMIT + 1,
            stderr: STDERR_LIMIT + 1,
        },
    );
    // The evaluator's shell must not leave grandchildren behind, even when it
    // exits successfully and those grandchildren closed the captured pipes.
    if let Some(pgid) = pgid.get() {
        crate::process::signal_process_group(pgid, libc::SIGKILL).ok();
    }
    let capture = capture_result.map_err(|error| match error {
        DevError::Interrupted => Failure::Interrupted,
        other => Failure::Failed(format!("could not be started or waited on: {other}")),
    })?;
    if capture.captured.ending.is_deadline() {
        return Err(Failure::Failed("was killed after 30s".into()));
    }
    let mut stderr = capture.captured.stderr;
    let stderr_was_cut = stderr.len() > STDERR_LIMIT;
    stderr.truncate(STDERR_LIMIT);
    let mut stderr_text = printable(&stderr);
    if stderr_was_cut {
        stderr_text.push_str(&format!(" [stderr cut at {STDERR_LIMIT} bytes]"));
    }
    let with_stderr = |why: String| {
        if stderr_text.trim().is_empty() {
            why
        } else {
            format!("{why}; stderr:\n{}", stderr_text.trim_end())
        }
    };
    if capture.output_cut {
        return Err(Failure::Failed(with_stderr(
            "output did not close cleanly after the command exited".into(),
        )));
    }
    if capture.captured.stdout.len() > STDOUT_LIMIT {
        return Err(Failure::Failed(with_stderr(format!(
            "printed more than {STDOUT_LIMIT} bytes"
        ))));
    }
    if !matches!(
        &capture.captured.ending,
        crate::output::child::Ending::Exited(0)
    ) {
        let ending = match &capture.captured.ending {
            crate::output::child::Ending::Exited(code) => format!("exit status: {code}"),
            crate::output::child::Ending::Signalled(signal) => format!("signal: {signal}"),
            crate::output::child::Ending::StopMarker(marker) => {
                format!("unexpected stop marker: {marker}")
            }
            crate::output::child::Ending::Deadline(_) => "deadline exceeded".into(),
            crate::output::child::Ending::Interrupted => "interrupted".into(),
            crate::output::child::Ending::WaitFailed(message) => {
                format!("wait failed: {message}")
            }
        };
        return Err(Failure::Failed(with_stderr(format!("failed ({ending})"))));
    }
    let Ok(text) = String::from_utf8(capture.captured.stdout) else {
        return Err(Failure::Failed(with_stderr(
            "printed something that is not UTF-8".into(),
        )));
    };
    let value = text.trim();
    if value.is_empty() {
        return Err(Failure::Failed(with_stderr("printed nothing".into())));
    }
    if value.chars().any(char::is_control) {
        return Err(Failure::Failed(with_stderr(
            "printed more than one line, or a control character - the value must be one line"
                .into(),
        )));
    }
    Ok(value.to_owned())
}

/// Stderr for a message: lossy, with control characters other than newline
/// and tab made visible rather than replayed onto the terminal.
fn printable(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '?'
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn only_build_capable_invocations_evaluate() {
        let needs_evaluation = |args: &[&str]| CargoPrefix::parse(args).needs_evaluation();
        assert!(needs_evaluation(&["test", "--no-run", "--tests"]));
        assert!(needs_evaluation(&["build", "-p", "x"]));
        assert!(needs_evaluation(&["+nightly", "clippy", "--all-targets"]));
        assert!(needs_evaluation(&["--config", "x=1", "test"]));
        assert!(!needs_evaluation(&[
            "metadata",
            "--no-deps",
            "--format-version",
            "1"
        ]));
        assert!(!needs_evaluation(&["--config", "x=1", "metadata"]));
        assert!(!needs_evaluation(&["clean", "-p", "x"]));
        assert!(!needs_evaluation(&["--version"]));
        assert!(!needs_evaluation(&["-V"]));
        assert!(!needs_evaluation(&["+nightly", "-C", "dir", "--help"]));
        assert!(!needs_evaluation(&["--color", "auto", "--version"]));
        assert!(!needs_evaluation(&["--config", "file.toml", "--list"]));
        assert!(needs_evaluation(&[
            "--config",
            "file.toml",
            "test",
            "--",
            "-V"
        ]));
        // The arguments after `--` go to the test harness or program.
        assert!(needs_evaluation(&["test", "--", "--help"]));
        assert!(needs_evaluation(&["run", "--", "--version"]));
        // Nothing classifiable evaluates.
        assert!(needs_evaluation(&[]));
    }

    #[test]
    fn clustered_global_options_keep_their_values_and_flags() {
        for args in [
            &["-vCproject", "build"][..],
            &["-vvC", "project", "build"][..],
            &["-qC=project", "build"][..],
        ] {
            let prefix = CargoPrefix::parse(args);
            assert_eq!(prefix.directory, Some("project"), "{args:?}");
            assert_eq!(prefix.subcommand, Some("build"), "{args:?}");
            assert!(prefix.needs_evaluation(), "{args:?}");
        }
        for args in [
            &["-vZh", "metadata"][..],
            &["-vZ", "unstable-options", "metadata"][..],
        ] {
            let prefix = CargoPrefix::parse(args);
            assert_eq!(prefix.subcommand, Some("metadata"), "{args:?}");
            assert!(!prefix.informational, "{args:?}");
            assert!(!prefix.needs_evaluation(), "{args:?}");
        }
        assert!(!CargoPrefix::parse(&["-vh"]).needs_evaluation());
        assert!(!CargoPrefix::parse(&["-Vv"]).needs_evaluation());
        assert!(CargoPrefix::parse(&["-vCpathh", "build"]).needs_evaluation());
    }

    #[test]
    fn literal_builtin_help_skips_evaluation_before_forwarded_arguments() {
        for args in [
            &["build", "--help"][..],
            &["build", "-vh"][..],
            &["test", "-p", "pkg", "--help"][..],
            &["install", "--path", ".", "-h"][..],
            &["run", "--bin", "example", "--help"][..],
            &["build", "--jobs", "-1", "--help"][..],
        ] {
            assert!(!CargoPrefix::parse(args).needs_evaluation(), "{args:?}");
        }
        for args in [
            &["build", "-pmy-path"][..],
            &["build", "-vj", "--help"][..],
            &["run", "--bin=example", "argument", "--help"][..],
            &["rustc", "argument", "-h"][..],
            &["run", "--", "--help"][..],
            &["test", "--", "--help"][..],
            &["install", "pkg", "--version", "1.2.3"][..],
            &["external", "--help"][..],
            &["b", "--help"][..],
        ] {
            assert!(CargoPrefix::parse(args).needs_evaluation(), "{args:?}");
        }
    }

    #[test]
    fn a_value_is_one_trimmed_line() {
        let dir = crate::test_scratch::scratch("cargo_env", "value");
        assert_eq!(
            evaluate("printf '  abc123 \\n'", &dir, &[], &[], &[])
                .ok()
                .unwrap(),
            "abc123"
        );
        let fails = |cmd: &str| match evaluate(cmd, &dir, &[], &[], &[]) {
            Err(Failure::Failed(why)) => why,
            _ => panic!("{cmd} should fail"),
        };
        assert!(fails("true").contains("printed nothing"));
        assert!(fails("printf 'a\\nb'").contains("one line"));
        assert!(fails("echo oops >&2; exit 3").contains("oops"));
        assert!(fails("head -c 5000 /dev/zero | tr '\\0' a").contains("more than"));
    }

    #[test]
    fn an_if_exists_entry_applies_only_where_its_path_exists() {
        let dir = crate::test_scratch::scratch("cargo_env", "if_exists");
        let guarded = |path: &str| Entry {
            command: "true".into(),
            if_exists: Some(PathBuf::from(path)),
        };
        let plain = Entry {
            command: "true".into(),
            if_exists: None,
        };
        assert_eq!(applies(&plain, &dir), Ok(true));
        assert_eq!(applies(&guarded("scripts/id.py"), &dir), Ok(false));
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/id.py"), "").unwrap();
        assert_eq!(applies(&guarded("scripts/id.py"), &dir), Ok(true));
        // A directory exists; a dangling symlink does not.
        assert_eq!(applies(&guarded("scripts"), &dir), Ok(true));
        std::os::unix::fs::symlink(dir.join("nowhere"), dir.join("dangling")).unwrap();
        assert_eq!(applies(&guarded("dangling"), &dir), Ok(false));
    }

    #[test]
    fn the_evaluator_never_sees_a_configured_name() {
        let dir = crate::test_scratch::scratch("cargo_env", "names");
        let got = evaluate(
            "printf '%s' \"${FX_ID:-unset}\"",
            &dir,
            &[("FX_ID", "stale")],
            &[],
            &["FX_ID"],
        );
        assert_eq!(got.ok().unwrap(), "unset");
    }

    #[test]
    fn the_evaluator_observes_caller_removals() {
        let dir = crate::test_scratch::scratch("cargo_env", "caller_removals");
        let got = evaluate(
            "printf '%s' \"${FX_INPUT-unset}\"",
            &dir,
            &[("FX_INPUT", "stale")],
            &["FX_INPUT"],
            &[],
        );
        assert_eq!(got.ok().unwrap(), "unset");
        assert!(
            EffectiveEnv::unsetting(&[("FX_INPUT", "stale")], &["FX_INPUT"])
                .get_os("FX_INPUT")
                .is_none()
        );
    }

    #[test]
    fn a_cargo_config_env_entry_conflicts() {
        let dir = crate::test_scratch::scratch("cargo_env", "conflict");
        let check = |args: &[&str]| {
            config_conflict(
                &["FX_ID"],
                &dir,
                &CargoPrefix::parse(args),
                EffectiveEnv::new(&[]),
            )
            .unwrap()
        };
        assert!(check(&["--config", "env.FX_ID=\"x\"", "build"]).is_some());
        assert!(check(&["--config", "env.OTHER=\"x\"", "build"]).is_none());
        std::fs::create_dir_all(dir.join(".cargo")).unwrap();
        std::fs::write(dir.join(".cargo/config.toml"), "[env]\nFX_ID = \"x\"\n").unwrap();
        assert!(check(&["build"]).is_some());
    }

    #[test]
    fn forwarded_run_arguments_cannot_supply_cargo_config() {
        let dir = crate::test_scratch::scratch("cargo_env", "run_forwarded_config");
        let name = "BROKKR_TEST_RUN_FORWARD_ONLY";
        let inline = "env.BROKKR_TEST_RUN_FORWARD_ONLY=\"x\"";
        let joined = "--config=env.BROKKR_TEST_RUN_FORWARD_ONLY=\"x\"";
        std::fs::write(
            dir.join("extra.toml"),
            "[env]\nBROKKR_TEST_RUN_FORWARD_ONLY = 'x'\n",
        )
        .unwrap();
        let check = |args: &[&str]| {
            config_conflict(
                &[name],
                &dir,
                &CargoPrefix::parse(args),
                EffectiveEnv::new(&[("CARGO_HOME", "cargo-home")]),
            )
            .unwrap()
        };

        for args in [
            &["run", "--bin", "app", "argument", "--config", inline][..],
            &["run", "-vqj", "-1", "argument", joined][..],
            &["run", "--example=app", "-", "--config", "extra.toml"][..],
            &["run", "--", "--config", "extra.toml"][..],
            &["rustc", "argument", joined][..],
            &["rustdoc", "argument", joined][..],
        ] {
            assert!(check(args).is_none(), "{args:?}");
        }
        for args in [
            &["--config", inline, "run", "argument"][..],
            &["run", "--bin", "app", joined, "argument"][..],
            &["run", "-vqj", "-1", "--config", "extra.toml", "argument"][..],
            &["test", "filter", joined][..],
        ] {
            assert!(check(args).is_some(), "{args:?}");
        }
    }

    #[test]
    fn a_changed_cargo_directory_controls_the_config_walk_and_relative_paths() {
        let dir = crate::test_scratch::scratch("cargo_env", "changed_directory");
        let project = dir.join("project");
        std::fs::create_dir_all(project.join(".cargo")).unwrap();
        std::fs::create_dir_all(project.join("cargo-home")).unwrap();
        let check = |args: &[&str]| {
            config_conflict(
                &["FX_ID"],
                &dir,
                &CargoPrefix::parse(args),
                EffectiveEnv::new(&[("CARGO_HOME", "cargo-home")]),
            )
            .unwrap()
            .unwrap()
        };
        let doc = "[env]\nFX_ID = \"x\"\n";
        std::fs::write(project.join("extra.toml"), doc).unwrap();
        assert!(
            check(&["-vCproject", "--config", "extra.toml", "build"])
                .contains("project/extra.toml")
        );
        std::fs::write(project.join("cargo-home/config.toml"), doc).unwrap();
        assert!(check(&["-C=project", "build"]).contains("project/cargo-home/config.toml"));
        std::fs::write(project.join(".cargo/config.toml"), doc).unwrap();
        assert!(check(&["-C", "project", "build"]).contains("project/.cargo/config.toml"));
    }

    #[test]
    fn cargo_config_load_error_records_the_first_failure_and_phase() {
        let dir = crate::test_scratch::scratch("cargo_env", "config_load_failure");
        std::fs::create_dir(dir.join(".cargo")).unwrap();
        let config = dir.join(".cargo/config.toml");
        std::fs::write(&config, "[env\n").unwrap();
        let args = ["build"];
        let result = config_conflict(
            &["FX_ID"],
            &dir,
            &CargoPrefix::parse(&args),
            EffectiveEnv::new(&[("CARGO_HOME", "cargo-home")]),
        );
        let filename = "config_load_failure/.cargo/config.toml";
        assert!(matches!(&result, Err(DevError::Config(message)) if message.contains(filename)));

        let failed = FailureState::default();
        let phase = Some(Phase::Prepare);
        assert!(matches!(
            failed.check_config(Err(DevError::Interrupted), phase),
            Err(DevError::Interrupted)
        ));
        assert!(failed.failure().is_none());
        assert!(matches!(
            failed.check_config(result, phase),
            Err(DevError::CargoEnv(label)) if label == REPORTED
        ));
        let (message, recorded_phase) = failed.failure().unwrap();
        assert_eq!(recorded_phase, phase);
        assert!(message.contains("could not check cargo configuration"));
        assert!(message.contains(filename));

        assert!(
            failed
                .check_config(Ok(Some("later conflict".into())), None)
                .is_err()
        );
        assert_eq!(failed.failure(), Some((message, phase)));
    }

    #[test]
    fn an_install_package_config_conflicts() {
        let dir = crate::test_scratch::scratch("cargo_env", "install_config");
        std::fs::create_dir_all(dir.join("package/.cargo")).unwrap();
        std::fs::write(
            dir.join("package/.cargo/config.toml"),
            "[env]\nFX_ID = { value = \"x\", force = true }\n",
        )
        .unwrap();
        let check = |args: &[&str]| {
            config_conflict(
                &["FX_ID"],
                &dir,
                &CargoPrefix::parse(args),
                EffectiveEnv::new(&[("CARGO_HOME", "cargo-home")]),
            )
            .unwrap()
        };
        for args in [
            &["install", "--path", "package"][..],
            &["install", "--path=package"][..],
        ] {
            assert!(check(args).unwrap().contains("package/.cargo/config.toml"));
        }
        assert!(check(&["build", "--", "--path=package"]).is_none());
    }
}
