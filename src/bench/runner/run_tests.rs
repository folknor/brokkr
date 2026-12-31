//! `brokkr bench NAME` end to end: [`run`] over a fixture crate that cargo
//! builds inside the test, in a git repository of its own, every arm rule of
//! `docs/commands/bench.md` (Arms) met for real. The fixture's executable acts
//! on its first argument: it moves HEAD (`commit`), sends brokkr the stop
//! `brokkr kill` sends (`stop`), or prints it; a fixture given the build
//! script moves HEAD or changes the tree during the build itself, by the
//! features built. Runs go to this process's
//! scratch bench store, or to a loopback results server over a real store
//! that can request a stop while acknowledging a publication, or refuse one.
//!
//! Nothing here reaches a per-user store: the lock, the bench store and the
//! lease store are this process's scratch ones under `cfg(test)`, the build is
//! pinned to the fixture's own target (`test_scratch::cargo_fixture_target`),
//! and the fixture refuses to start under an environment that would point git
//! or cargo's build directory elsewhere.

#![allow(clippy::unwrap_used, clippy::panic, clippy::expect_used)]

use crate::output::ConsoleSession;
use std::io::Write as _;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::BenchArgs;
use crate::bench::remote::tests::{identity_body, read_request};
use crate::error::DevError;
use crate::project::Detection;
use brokkr_bench_store::{self as store, wire};

const MAIN_RS: &str = r#"use std::process::Command;

unsafe extern "C" {
    safe fn kill(pid: i32, signal: i32) -> i32;
}

#[cfg(feature = "broken")]
compile_error!("the broken feature does not build");

#[cfg(layout_broken)]
compile_error!("the broken layout does not build");

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    #[cfg(feature = "profiled")]
    if let Some(path) = std::env::var_os("HOTPATH_OUTPUT_PATH") {
        std::fs::write(path, "{\"functions_timing\":{\"data\":[{\"name\":\"main\",\"calls\":1}]}}")
            .unwrap();
    }
    match mode.as_str() {
        "commit" => {
            let mut git = Command::new("git");
            for (name, _) in std::env::vars_os() {
                if name.to_string_lossy().starts_with("GIT_") {
                    git.env_remove(name);
                }
            }
            let moved = git
                .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
                .args(["commit", "--allow-empty", "--quiet", "-m", "moved"])
                .status()
                .is_ok_and(|status| status.success());
            std::process::exit(if moved { 0 } else { 1 });
        }
        "stop" => {
            let parent = i32::try_from(std::os::unix::process::parent_id()).unwrap_or(0);
            if parent > 1 {
                kill(parent, 15);
            }
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
        "check" => {
            let judged = std::env::args().nth(2).unwrap_or_default();
            if judged == "bad" {
                eprintln!("no engine takes mode bad");
                std::process::exit(2);
            }
            println!("{}", std::env::var("HOTPATH_OUTPUT_FORMAT").unwrap_or_default());
        }
        "rewrite" => {
            std::fs::write(std::env::args().nth(2).unwrap(), "rewritten").unwrap();
        }
        _ => println!("{mode}"),
    }
}
"#;

const CARGO_TOML: &str = r#"[package]
name = "probe"
version = "0.1.0"
edition = "2024"
publish = false

[features]
broken = []
moves = []
stops = []
dirties = []
cleans = []
profiled = []
instrumented = ["profiled"]

[workspace]
"#;

/// The build script a fixture gets only when it asks for one: by the
/// features built, it moves HEAD (`moves`), sends brokkr a stop (`stops`), leaves an untracked file in the
/// tree (`dirties`) or removes that file (`cleans`), all during the build.
const BUILD_RS: &str = r#"use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let root = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let root = Path::new(&root);
    if std::env::var_os("CARGO_FEATURE_MOVES").is_some() {
        let mut git = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        let moved = git
            .current_dir(root)
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
            .args(["commit", "--allow-empty", "--quiet", "-m", "moved in the build"])
            .status()
            .is_ok_and(|status| status.success());
        assert!(moved, "the build script could not move HEAD");
    }
    if std::env::var_os("CARGO_FEATURE_STOPS").is_some() {
        // This script's parent is cargo, whose parent is brokkr.
        let cargo = std::os::unix::process::parent_id();
        let status = std::fs::read_to_string(format!("/proc/{cargo}/status")).unwrap();
        let brokkr = status.lines().find_map(|l| l.strip_prefix("PPid:")).unwrap().trim();
        assert_ne!(brokkr, "1");
        assert!(Command::new("kill").args(["-TERM", brokkr]).status().unwrap().success());
        // Until cargo is gone: this process must not outlive the stop.
        for _ in 0..1000 {
            if std::os::unix::process::parent_id() != cargo {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    if std::env::var_os("CARGO_FEATURE_DIRTIES").is_some() {
        std::fs::write(root.join("dirt"), "left by the build\n").unwrap();
    }
    if std::env::var_os("CARGO_FEATURE_CLEANS").is_some() {
        std::fs::remove_file(root.join("dirt")).unwrap();
    }
}
"#;

/// Deeper than any ancestor's config, so neither the target nor the build
/// directory can come from one.
const CARGO_CONFIG: &str = "[build]\ntarget-dir = \"target\"\nbuild-dir = \"target\"\n";

const GITIGNORE: &str = "target\nCargo.lock\n.brokkr\n";

const BENCHES: &str = r#"
[bench.probe]
profile = "dev"
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
    if params.mode == "fail" then fail("asked to fail") end
    record.mode = params.mode
end"""

[bench.broken]
profile = "dev"
features = ["broken"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
end"""

[bench.moves]
profile = "dev"
features = ["moves"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
end"""

[bench.dirties]
profile = "dev"
features = ["dirties"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
end"""

[bench.cleans]
profile = "dev"
features = ["cleans"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
end"""

[bench.profiled]
profile = "dev"
hotpath_features = ["profiled"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    record.status = binary_with({hotpath = "main"}, params.mode):ok().hotpath_status
end"""

[bench.gated]
profile = "dev"
params.mode = { free = true, default = "plain" }
script = """
function preflight(params)
    if params.mode == "refused" or params.mode == "also" then
        local r = binary_with({program = "brokkr-no-such-program"}, "-v")
        fail("needs brokkr-no-such-program: " .. r.start_error)
    end
    binary_with({program = "sh"}, "-c", "true"):ok()
end
function bench(params)
    binary(params.mode):ok()
    record.mode = params.mode
end"""

[bench.leaky]
profile = "dev"
features = ["instrumented"]
hotpath_features = ["profiled"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
end"""

[bench.checked]
profile = "dev"
params.mode = { validated = true, default = "plain" }
params.cache = { choices = ["cold", "warm"], default = "cold" }
script = """
function validate(params)
    if params.mode == "typo" then fail("--mode typo is not a mode") end
end
function preflight(params)
    binary_with({program = "brokkr-no-such-program"}, "-v"):ok()
end
function bench(params)
    binary(params.mode):ok()
end"""

[bench.trimmed]
profile = "dev"
params.mode = { choices = ["a", "b"], default = "a" }
params.answer = { choices = ["bool", "number"], default = "bool" }
script = """
function fstrim(params)
    if params.answer == "number" then return 1 end
    return params.mode == "a"
end
function bench(params)
    binary(params.mode):ok()
end"""

[bench.unchecked]
profile = "dev"
params.mode = { validated = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
end"""

[bench.allocs]
profile = "dev"
alloc_features = ["profiled"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    record.status = binary_with({hotpath = "main"}, params.mode):ok().hotpath_status
end"""

[bench.allocleaky]
profile = "dev"
features = ["instrumented"]
alloc_features = ["profiled"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
end"""

[bench.stops]
profile = "dev"
features = ["stops"]
params.mode = { free = true, default = "plain" }
script = """
function bench(params)
    binary(params.mode):ok()
end"""
"#;

/// Environment that would point a git a fixture bench starts at another
/// repository or index, or override the config of any git call of this test.
/// Only brokkr's own calls drop the first kind.
const GIT_REDIRECTS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// A fixture project: its root, which is also its build root, and brokkr's
/// detection of it.
struct Fixture {
    root: PathBuf,
    detection: Detection,
}

impl Fixture {
    fn new(console: &ConsoleSession, name: &str) -> Self {
        Self::with_files(console, name, &[])
    }

    /// As [`Fixture::new`], with `files` (relative path, content) committed
    /// beside the crate.
    fn with_files(console: &ConsoleSession, name: &str, files: &[(&str, &str)]) -> Self {
        for var in GIT_REDIRECTS {
            assert!(
                std::env::var_os(var).is_none(),
                "{var} is set: a git call of the fixture would reach another repository or its config"
            );
        }
        assert!(
            std::env::var_os("CARGO_BUILD_BUILD_DIR").is_none(),
            "CARGO_BUILD_BUILD_DIR is set: the fixture build would share that build directory"
        );
        let root = crate::test_scratch::cargo_fixture(name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(root.join("src/main.rs"), MAIN_RS).unwrap();
        std::fs::write(root.join("Cargo.toml"), CARGO_TOML).unwrap();
        std::fs::write(root.join(".cargo/config.toml"), CARGO_CONFIG).unwrap();
        std::fs::write(root.join(".gitignore"), GITIGNORE).unwrap();
        std::fs::write(
            root.join("brokkr.toml"),
            format!("project = \"e2e-{name}\"\n{BENCHES}"),
        )
        .unwrap();
        for (path, content) in files {
            let path = root.join(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }
        git(console, &root, &["init", "--quiet"]);
        git(console, &root, &["config", "user.name", "brokkr test"]);
        git(
            console,
            &root,
            &["config", "user.email", "test@example.invalid"],
        );
        git(console, &root, &["add", "--all"]);
        git(console, &root, &["commit", "--quiet", "-m", "fixture"]);
        let detection = Detection::load(console, root.clone(), root.clone()).unwrap();
        Self { root, detection }
    }

    fn head(&self, console: &ConsoleSession) -> String {
        git(console, &self.root, &["rev-parse", "HEAD"])
    }

    /// `brokkr bench --iterations N BENCH PARAMS...`, its console lines
    /// captured from the run log.
    fn bench(
        &self,
        console: &ConsoleSession,
        log: &str,
        bench: &str,
        iterations: u32,
        params: &[&str],
    ) -> Ran {
        self.bench_as(
            console,
            log,
            bench,
            iterations,
            store::Measurement::Timing,
            params,
        )
    }

    /// [`Fixture::bench`], with the flag that asks for `measurement`.
    fn bench_as(
        &self,
        console: &ConsoleSession,
        log: &str,
        bench: &str,
        iterations: u32,
        measurement: store::Measurement,
        params: &[&str],
    ) -> Ran {
        self.invoke(
            console,
            log,
            bench,
            iterations,
            measurement,
            false,
            None,
            params,
        )
    }

    /// `brokkr bench --dry-run BENCH PARAMS...`.
    fn dry(&self, console: &ConsoleSession, log: &str, bench: &str, params: &[&str]) -> Ran {
        self.invoke(
            console,
            log,
            bench,
            1,
            store::Measurement::Timing,
            true,
            None,
            params,
        )
    }

    /// `brokkr bench --rounds N --versus PARAM BENCH PARAMS...`, one
    /// iteration per cell.
    fn rounds(
        &self,
        console: &ConsoleSession,
        log: &str,
        bench: &str,
        rounds: u32,
        versus: &str,
        params: &[&str],
    ) -> Ran {
        self.invoke(
            console,
            log,
            bench,
            0,
            store::Measurement::Timing,
            false,
            Some((rounds, versus)),
            params,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke(
        &self,
        console: &ConsoleSession,
        log: &str,
        bench: &str,
        iterations: u32,
        measurement: store::Measurement,
        dry_run: bool,
        rounds: Option<(u32, &str)>,
        params: &[&str],
    ) -> Ran {
        let capture = LogCapture::open(console, log);
        let args = BenchArgs {
            name: Some(bench.to_owned()),
            commits: Vec::new(),
            iterations: std::num::NonZeroU32::new(iterations),
            deadline: None,
            rounds: rounds.and_then(|(n, _)| std::num::NonZeroU32::new(n)),
            versus: rounds.map(|(_, v)| v.to_owned()),
            hotpath: measurement == store::Measurement::Hotpath,
            alloc: measurement == store::Measurement::Alloc,
            params: params.iter().map(|p| (*p).to_owned()).collect(),
            dry_run,
            test: false,
            replay: None,
        };
        let mut argv = vec!["brokkr".to_owned(), "bench".to_owned(), bench.to_owned()];
        argv.extend(args.params.iter().cloned());
        let invocation = crate::run_invocation::RunInvocation::from_argv(argv);
        let hold = (!dry_run).then(|| {
            crate::lockfile::test_hold(
                console,
                &self.detection.project_root,
                &self.detection.build_root,
            )
        });
        let result = args
            .request(&self.detection.config.benches)
            .and_then(|request| request.run(console, &self.detection, &invocation, hold.as_ref()));
        assert!(
            !crate::shutdown::should_unwind(),
            "a stop outlived the invocation that caught it"
        );
        Ran {
            result,
            console: capture.text(),
        }
    }

    /// This project's runs in the local store, by their `mode` key.
    fn stored(&self) -> Vec<store::RunDocument> {
        let path = crate::bench::evidence::store_path().unwrap();
        documents(
            &store::Store::open(&path).unwrap(),
            self.detection.project.name(),
        )
    }
}

fn documents(store: &store::Store, project: &str) -> Vec<store::RunDocument> {
    let filter = store::RunFilter {
        project: project.to_owned(),
        ..store::RunFilter::default()
    };
    let mut runs: Vec<store::RunDocument> = store
        .select(&filter, None)
        .unwrap()
        .uuids
        .iter()
        .map(|uuid| store.run(uuid).unwrap().unwrap().doc)
        .collect();
    runs.sort_by_key(|run| (run.bench.clone(), mode(run).to_owned()));
    runs
}

fn mode(run: &store::RunDocument) -> &str {
    &run.params["mode"].values[0].key
}

fn git(console: &ConsoleSession, root: &Path, args: &[&str]) -> String {
    let mut command = crate::git::git_command();
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(root);
    let output =
        crate::output::child::command_output(console, &mut command).expect("git is available");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// What one invocation returned and printed.
struct Ran {
    result: Result<(), DevError>,
    console: String,
}

impl Ran {
    fn error(&self) -> String {
        match &self.result {
            Err(error) => error.to_string(),
            Ok(()) => panic!("the invocation succeeded:\n{}", self.console),
        }
    }

    fn exited_with_failure(&self) {
        assert!(
            matches!(self.result, Err(DevError::ExitCode(1))),
            "{:?}",
            self.result
        );
    }

    fn says(&self, line: &str) {
        assert!(
            self.console.contains(line),
            "{line:?} not printed:\n{}",
            self.console
        );
    }
}

/// The run log teed to a file for one invocation, closed when dropped, so a
/// failed assertion never leaves the console redirected.
struct LogCapture<'a> {
    console: &'a ConsoleSession,
    path: PathBuf,
}

impl<'a> LogCapture<'a> {
    fn open(console: &'a ConsoleSession, name: &str) -> Self {
        let path = crate::test_scratch::SCRATCH.path("bench_runner_e2e", &format!("{name}.log"));
        console.open_run_log(std::fs::File::create(&path).unwrap());
        Self { console, path }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap()
    }
}

impl Drop for LogCapture<'_> {
    fn drop(&mut self) {
        self.console.close_run_log();
    }
}

/// What the loopback server does with a publication.
#[derive(Clone, Copy)]
enum OnPublish {
    /// Store it, and before acknowledging the Nth, request a stop.
    StoreStoppingAt(usize),
    /// Store up to N runs, then refuse every subsequent publication.
    RefuseAfter(usize),
}

/// A results server on a loopback port over a real store behind
/// `wire::serve`, stopped and joined when dropped.
struct Loopback {
    url: crate::config::ResultsServer,
    address: SocketAddr,
    store: PathBuf,
    publishes: Arc<AtomicUsize>,
    /// Reads made once a run had been sent.
    late_reads: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Loopback {
    fn serve(name: &str, on_publish: OnPublish) -> Self {
        let store = crate::test_scratch::SCRATCH
            .dir("bench_runner_e2e_server", name)
            .join("bench.db");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let publishes = Arc::new(AtomicUsize::new(0));
        let late_reads = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let late = Arc::clone(&late_reads);
            let (store, publishes, stop) =
                (store.clone(), Arc::clone(&publishes), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut served = crate::bench::evidence::open_store(&store).unwrap();
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else { continue };
                    let timeout = Some(Duration::from_secs(10));
                    drop(stream.set_read_timeout(timeout));
                    drop(stream.set_write_timeout(timeout));
                    let Some(request) = read_request(&mut stream) else {
                        continue;
                    };
                    let (status, body) = if request.method == "GET" {
                        (200, identity_body(wire::PROTOCOL_VERSION))
                    } else if !matches!(
                        serde_json::from_slice(&request.body),
                        Ok(wire::Request::Publish { .. })
                    ) {
                        if publishes.load(Ordering::SeqCst) > 0 {
                            late.fetch_add(1, Ordering::SeqCst);
                        }
                        (200, wire::serve(&mut served, &request.body).body)
                    } else {
                        let nth = publishes.fetch_add(1, Ordering::SeqCst) + 1;
                        match on_publish {
                            OnPublish::RefuseAfter(n) if nth > n => (
                                400,
                                wire::Failure::new(wire::Kind::Refused, "scripted").encode(),
                            ),
                            OnPublish::StoreStoppingAt(_) | OnPublish::RefuseAfter(_) => {
                                let reply = wire::serve(&mut served, &request.body);
                                if matches!(on_publish, OnPublish::StoreStoppingAt(at) if nth == at)
                                {
                                    crate::shutdown::request_shutdown();
                                }
                                (if reply.failure.is_none() { 200 } else { 400 }, reply.body)
                            }
                        }
                    };
                    respond(&mut stream, status, &body);
                }
            })
        };
        Self {
            url: crate::config::ResultsServer::parse(&format!("http://{address}")).unwrap(),
            address,
            store,
            publishes,
            late_reads,
            stop,
            thread: Some(thread),
        }
    }

    fn stored(&self, project: &str) -> Vec<store::RunDocument> {
        documents(&store::Store::open(&self.store).unwrap(), project)
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept the thread is blocked in, so it sees the flag.
        drop(TcpStream::connect(self.address));
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}

fn respond(stream: &mut TcpStream, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} Scripted\r\n{}: {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        store::wire::PROTOCOL_HEADER,
        store::wire::PROTOCOL_VERSION,
        body.len()
    );
    drop(
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(body)),
    );
}

fn failed_reason(run: &store::RunDocument) -> &str {
    match &run.outcome {
        store::RunOutcome::Failed { reason } => reason,
        other => panic!("expected a failed run, got {other:?}"),
    }
}

/// A run of the fixture's HEAD that built: clean, its commit and subject,
/// the dev profile's `probe`.
fn built_at(run: &store::RunDocument, head: &str) {
    assert_eq!(run.commit, head);
    assert!(!run.dirty, "the fixture tree is clean");
    assert_eq!(run.subject.as_deref(), Some("fixture"));
    assert_eq!(run.iterations_requested, 2);
    assert_eq!(run.build.profile, "dev");
    assert_eq!(run.build.resolved.as_ref().unwrap().bin, "probe");
    assert!(run.build.artifact.is_some());
}

/// A completed run of two iterations, each one child given the run's mode,
/// exiting 0, and the mode recorded.
fn completed_twice(run: &store::RunDocument) {
    assert_eq!(run.outcome, store::RunOutcome::Completed, "{run:?}");
    assert_eq!(run.iterations.len(), 2);
    for iteration in &run.iterations {
        assert_eq!(iteration.children.len(), 1);
        let child = &iteration.children[0];
        assert_eq!(child.argv.last().map(String::as_str), Some(mode(run)));
        assert_eq!(child.ending, store::ChildEnding::Exited { code: 0 });
        assert_eq!(iteration.record.as_ref().unwrap()["mode"], mode(run));
    }
}

#[test]
fn bench_iteration_default_and_cli_override_reach_the_run_document() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let config = format!(
        "project = \"e2e-iteration-default\"\n{}",
        BENCHES.replace("[bench.probe]", "[bench.probe]\niterations = 1")
    );
    let fixture = Fixture::with_files(console, "iteration-default", &[("brokkr.toml", &config)]);
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    // Zero in this test helper means no CLI override; the CLI itself refuses zero.
    for (label, override_count, expected) in [("configured", 0, 1), ("override", 4, 4)] {
        let dry = fixture.invoke(
            console,
            &format!("iteration-default-dry-{label}"),
            "probe",
            override_count,
            store::Measurement::Timing,
            true,
            None,
            &[],
        );
        assert!(dry.result.is_ok(), "{}", dry.console);
        dry.says(&format!(
            "{expected} {} of 1 arm",
            if expected == 1 {
                "iteration"
            } else {
                "iterations"
            }
        ));
        let ran = fixture.bench(
            console,
            &format!("iteration-default-run-{label}"),
            "probe",
            override_count,
            &["--mode", label],
        );
        assert!(ran.result.is_ok(), "{}", ran.console);
        let runs = fixture.stored();
        let run = runs.iter().find(|run| mode(run) == label).unwrap();
        assert_eq!(run.iterations_requested, expected);
        assert_eq!(run.iterations.len(), expected as usize);
    }
    let dry = fixture.invoke(
        console,
        "iteration-default-fallback",
        "broken",
        0,
        store::Measurement::Timing,
        true,
        None,
        &[],
    );
    assert!(dry.result.is_ok(), "{}", dry.console);
    dry.says("3 iterations of 1 arm");
}

/// A failed iteration fails its arm and does not stop the rest; every arm is
/// stored on its own, and the command then fails naming the failed ones.
#[test]
fn every_arm_runs_and_is_stored_and_the_failed_ones_are_named() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "fan-out");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let head = fixture.head(console);

    let ran = fixture.bench(console, "fan-out", "probe", 2, &["--mode", "a,fail,b"]);
    ran.exited_with_failure();
    ran.says("1 of 3 arms of bench probe failed: mode=fail");
    ran.says("arm 1/3: mode=a");
    ran.says("arm 3/3: mode=b");
    ran.says("bench probe (mode=fail) failed: iteration 1/2: ");
    assert!(!ran.console.contains("not run"), "{}", ran.console);

    let runs = fixture.stored();
    assert_eq!(
        runs.iter().map(mode).collect::<Vec<_>>(),
        ["a", "b", "fail"]
    );
    for run in &runs {
        built_at(run, &head);
    }
    for run in &runs[..2] {
        completed_twice(run);
    }
    let reason = failed_reason(&runs[2]);
    assert!(
        reason.starts_with("iteration 1/2: ") && reason.contains("asked to fail"),
        "{reason}"
    );
    assert_eq!(
        runs[2].iterations.len(),
        1,
        "the run stops at its first failure"
    );

    // One arm: its report already names the bench and the cause.
    let ran = fixture.bench(console, "single", "probe", 1, &["--mode", "fail"]);
    ran.exited_with_failure();
    ran.says("bench probe failed: ");
    assert!(
        !ran.console
            .lines()
            .any(|line| line.ends_with("bench probe failed"))
    );
    assert!(!ran.console.contains("arm 1/1"), "{}", ran.console);
}

/// `--rounds 3 --versus mode` runs each competitor once a round, the order
/// reversed every other round, one iteration per cell, the build made once;
/// every cell is stored with the whole plan and its slot, and a failing
/// competitor's cells fail without stopping the rest.
#[test]
fn rounds_interleave_the_competitors_and_store_every_cell_with_its_slot() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "rounds");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let ran = fixture.rounds(console, "rounds", "probe", 3, "mode", &["--mode", "a,b"]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    ran.says("build 1/1: probe for a");
    assert!(!ran.console.contains("build 2/"), "{}", ran.console);
    let mut runs = fixture.stored();
    runs.sort_by_key(|run| run.started_unix_ms);
    let order: Vec<(u32, &str)> = runs
        .iter()
        .map(|run| (run.schedule.as_ref().unwrap().slot.round, mode(run)))
        .collect();
    assert_eq!(
        order,
        [(0, "a"), (0, "b"), (1, "b"), (1, "a"), (2, "a"), (2, "b")]
    );
    let invocation = &runs[0].schedule.as_ref().unwrap().invocation;
    ran.says(&format!(
        "`brokkr results --invocation {}`",
        &invocation[..8]
    ));
    for run in &runs {
        let schedule = run.schedule.as_ref().unwrap();
        assert_eq!(&schedule.invocation, invocation);
        assert_eq!(schedule.plan.competitors, ["a", "b"]);
        assert_eq!(schedule.phase, store::Phase::Measure);
        assert_eq!(run.iterations_requested, 1);
        assert_eq!(run.build.artifact, runs[0].build.artifact);
        assert_eq!(run.outcome, store::RunOutcome::Completed);
    }

    let ran = fixture.rounds(
        console,
        "rounds-fail",
        "probe",
        2,
        "mode",
        &["--mode", "a,fail"],
    );
    ran.exited_with_failure();
    ran.says("bench probe: 2 failed: fail, round 1/2");
    let ran = fixture.rounds(console, "rounds-one", "probe", 2, "mode", &["--mode", "a"]);
    assert!(
        ran.error().contains("the competitors need two or more"),
        "{}",
        ran.error()
    );
    // Refused while the arms are bound: 11 of them over 10 000 rounds.
    let ran = fixture.rounds(
        console,
        "rounds-many",
        "probe",
        10_000,
        "mode",
        &["--mode", "a,b,c,d,e,f,g,h,i,j,k"],
    );
    assert!(
        ran.error().contains("more than 10 arms at --mode"),
        "{}",
        ran.error()
    );
    let ran = fixture.bench(console, "rounds-only", "probe,probe", 1, &[]);
    assert!(
        ran.error().contains("--rounds, which was not given"),
        "{}",
        ran.error()
    );
}

/// `--hotpath` builds with the bench's hotpath features and stores each
/// marked child's report; the same bench under timing builds without them,
/// and its marked call, uninstrumented, writes nothing and fails nothing. A
/// timing build that resolves a hotpath feature through another feature is
/// refused, and `--hotpath` on a bench with no hotpath features is refused
/// before anything is stored.
#[test]
fn hotpath_runs_profile_with_their_features_and_timing_runs_stay_clean() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "hotpath");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let hotpath = store::Measurement::Hotpath;
    let ran = fixture.bench_as(console, "hotpath", "profiled", 2, hotpath, &["--mode", "p"]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    let timing = store::Measurement::Timing;
    let ran = fixture.bench_as(console, "timing", "profiled", 1, timing, &["--mode", "t"]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    let runs: Vec<_> = fixture
        .stored()
        .into_iter()
        .filter(|run| run.bench == "profiled")
        .collect();
    let [profiled, timing] = runs.as_slice() else {
        panic!("{runs:?}");
    };
    assert_eq!(profiled.measurement, store::Measurement::Hotpath);
    assert!(profiled.build.features.contains(&"profiled".to_owned()));
    for iteration in &profiled.iterations {
        assert_eq!(iteration.record.as_ref().unwrap()["status"], "captured");
        let capture = iteration.children[0].hotpath.as_ref().unwrap();
        assert_eq!((capture.stage.as_str(), capture.occurrence), ("main", 1));
        assert!(matches!(
            capture.outcome,
            store::CaptureOutcome::Captured { .. }
        ));
    }
    assert!(profiled.pairing_key().contains("\"hotpath\""));
    assert_eq!(timing.measurement, store::Measurement::Timing);
    assert!(!timing.build.features.contains(&"profiled".to_owned()));
    assert_eq!(
        timing.iterations[0].record.as_ref().unwrap()["status"],
        "missing"
    );
    assert!(timing.pairing_key().starts_with("[\"bench-pair-v1\""));

    let ran = fixture.bench(console, "leaky", "leaky", 1, &[]);
    ran.error();
    ran.says("resolved profiling feature \"profiled\"");

    let ran = fixture.bench_as(console, "unprofilable", "probe", 1, hotpath, &[]);
    assert!(
        ran.error().contains("sets no hotpath_features"),
        "{}",
        ran.error()
    );
}

/// `--alloc` builds with the bench's alloc features, requires and stores
/// each marked child's report, and pairs apart from `--hotpath`; a timing
/// build that resolves an alloc feature is refused, and `--alloc` on a
/// bench with no alloc features is refused before anything is stored.
#[test]
fn alloc_runs_profile_with_their_alloc_features() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "alloc");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let alloc = store::Measurement::Alloc;
    let ran = fixture.bench_as(console, "alloc", "allocs", 1, alloc, &["--mode", "a"]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    let runs: Vec<_> = fixture
        .stored()
        .into_iter()
        .filter(|run| run.bench == "allocs")
        .collect();
    let [run] = runs.as_slice() else {
        panic!("{runs:?}");
    };
    assert_eq!(run.measurement, store::Measurement::Alloc);
    assert!(run.build.features.contains(&"profiled".to_owned()));
    assert_eq!(
        run.iterations[0].record.as_ref().unwrap()["status"],
        "captured"
    );
    assert!(run.pairing_key().contains("\"alloc\""));

    let ran = fixture.bench(console, "alloc-leaky", "allocleaky", 1, &[]);
    ran.error();
    ran.says("resolved profiling feature \"profiled\"");

    let ran = fixture.bench_as(console, "unallocable", "profiled", 1, alloc, &[]);
    assert!(
        ran.error().contains("sets no alloc_features"),
        "{}",
        ran.error()
    );
}

#[test]
fn rounds_report_every_refusing_bench_and_commit() {
    // Like the other in-process runner fixtures, this reaches the measurement
    // gate through serve::registry::dir, which uses scratch under cfg(test).
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let body = r#"
project = "rounds-refusals"
[bench.a]
script = """
function validate() fail("bad a") end
function bench() end"""
[bench.b]
script = """
function validate() fail("bad b") end
function bench() end"""
[bench.c]
script = """
function preflight() fail("bad commit") end
function bench() end"""
"#;
    let fixture = Fixture::with_files(console, "rounds-refusals", &[("brokkr.toml", body)]);
    git(
        console,
        &fixture.root,
        &["commit", "--allow-empty", "-m", "second"],
    );
    for (name, commits, reasons) in [
        ("a,b", vec![], ["bad a", "bad b"]),
        ("c", vec!["HEAD", "HEAD~1"], ["bad commit", "bad commit"]),
    ] {
        let capture = LogCapture::open(console, name);
        let args = BenchArgs {
            name: Some(name.to_owned()),
            commits: commits.into_iter().map(str::to_owned).collect(),
            iterations: None,
            deadline: None,
            rounds: std::num::NonZeroU32::new(1),
            versus: None,
            hotpath: false,
            alloc: false,
            params: Vec::new(),
            dry_run: false,
            test: false,
            replay: None,
        };
        let invocation = crate::run_invocation::RunInvocation::from_argv(vec![
            "brokkr".to_owned(),
            "bench".to_owned(),
            name.to_owned(),
        ]);
        let hold = crate::lockfile::test_hold(
            console,
            &fixture.detection.project_root,
            &fixture.detection.build_root,
        );
        let result = args
            .request(&fixture.detection.config.benches)
            .and_then(|request| request.run(console, &fixture.detection, &invocation, Some(&hold)));
        let Err(DevError::Preflight(errors)) = result else {
            panic!("expected the hook refusals");
        };
        assert_eq!(errors.len(), 2, "{errors:?}");
        if name == "c" {
            assert!(
                errors.iter().any(|line| line.contains(" at HEAD:")),
                "{errors:?}"
            );
            assert!(
                errors.iter().any(|line| line.contains(" at HEAD~1:")),
                "{errors:?}"
            );
        }
        for reason in reasons {
            assert!(
                errors.iter().any(|error| error.contains(reason)),
                "{errors:?}"
            );
        }
        assert!(!capture.text().contains("cargo build"));
        drop(capture);
    }
    assert!(fixture.stored().is_empty());
}

/// A preflight runs for every arm before anything is built: one arm's
/// refusal refuses the invocation whole, every refusing arm named, nothing
/// built and nothing stored; when every arm passes, the arms run as ever.
#[test]
fn a_preflight_refusal_refuses_every_arm_before_any_build() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "preflight");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let ran = fixture.bench(
        console,
        "refused",
        "gated",
        1,
        &["--mode", "a,refused,also"],
    );
    let error = ran.error();
    for arm in ["mode=refused", "mode=also"] {
        let line = error
            .lines()
            .find(|l| l.contains(&format!("bench gated ({arm}): preflight refused: ")))
            .unwrap_or_else(|| panic!("{arm} is not named: {error}"));
        assert!(
            line.contains("brokkr.toml:65: needs brokkr-no-such-program: resolve: ")
                && line.contains("is not on PATH"),
            "{line}"
        );
    }
    assert!(
        !error.contains("(mode=a)"),
        "a passing arm is not named: {error}"
    );
    assert!(!ran.console.contains("cargo build"), "{}", ran.console);
    assert!(!ran.console.contains("arm 1/3"), "{}", ran.console);
    assert!(fixture.stored().is_empty(), "nothing is stored");

    let ran = fixture.bench(console, "passed", "gated", 1, &["--mode", "a,b"]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    let runs = fixture.stored();
    assert_eq!(runs.iter().map(mode).collect::<Vec<_>>(), ["a", "b"]);
    for run in &runs {
        completed_once(run);
    }
}

#[test]
fn preflight_freezes_since_for_arms_and_rounds() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let config = r#"
project = "e2e-frozen-since"
[bench.probe]
profile = "dev"
params.mode = { free = true }
script = """
function preflight()
  if not since("fixture-ref") then fail("the fixture ref is not an ancestor") end
  binary_with({program = "git"}, "update-ref", "-d", "refs/heads/fixture-ref"):ok()
end
function bench()
  if not since("fixture-ref") then fail("the fixture ref moved") end
  record.frozen = true
end
"""
"#;
    let fixture = Fixture::with_files(console, "frozen-since", &[("brokkr.toml", config)]);
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let params = ["--mode", "a,b"];
    git(console, &fixture.root, &["branch", "fixture-ref"]);
    let arms = fixture.bench(console, "frozen-arms", "probe", 1, &params);
    assert!(arms.result.is_ok(), "{}", arms.console);
    git(console, &fixture.root, &["branch", "fixture-ref"]);
    let rounds = fixture.rounds(console, "frozen-rounds", "probe", 1, "mode", &params);
    assert!(rounds.result.is_ok(), "{}", rounds.console);
    let runs = fixture.stored();
    assert_eq!(runs.len(), 4);
    for run in runs {
        assert_eq!(run.outcome, store::RunOutcome::Completed);
        assert_eq!(run.iterations[0].record.as_ref().unwrap()["frozen"], true);
    }
}

/// `validate()` and `choices` refuse a value before anything is opened,
/// preflighted, built or stored, in every arm; `--dry-run` binds, validates
/// and names every arm, never reaching the preflight, which a run then meets;
/// a `validated` param with no `validate()` to check it is refused.
#[test]
fn validate_and_dry_run_judge_the_invocation_before_anything_is_built() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "validate");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let ran = fixture.bench(console, "typo", "checked", 1, &["--mode", "a,typo"]);
    let error = ran.error();
    assert!(
        error.contains("bench checked (mode=typo): validate refused: ")
            && error.contains("--mode typo is not a mode"),
        "{error}"
    );
    assert!(
        !error.contains("preflight refused"),
        "validate runs first: {error}"
    );
    assert!(!ran.console.contains("cargo build"), "{}", ran.console);

    let error = fixture
        .bench(console, "choice", "checked", 1, &["--cache", "tepid"])
        .error();
    assert!(
        error.contains("holds \"tepid\", not among its choices: cold, warm"),
        "{error}"
    );

    let ran = fixture.dry(console, "dry", "checked", &["--mode", "a,b"]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    ran.says("arm 1/2 (mode=a): --cache cold --mode a");
    ran.says("arm 2/2 (mode=b): --cache cold --mode b");
    ran.says("preflight not run");
    assert!(!ran.console.contains("cargo build"), "{}", ran.console);
    let error = fixture
        .dry(console, "dry-typo", "checked", &["--mode", "typo"])
        .error();
    assert!(error.contains("validate refused"), "{error}");

    let error = fixture
        .bench(console, "real", "checked", 1, &["--mode", "a"])
        .error();
    assert!(error.contains("preflight refused"), "{error}");
    assert!(fixture.stored().is_empty(), "nothing is stored");

    let error = fixture
        .bench(console, "unvalidated", "unchecked", 1, &[])
        .error();
    assert!(
        error.contains("--mode is validated = true, but the script declares no validate()"),
        "{error}"
    );
}

/// `fstrim()` is asked per arm as `validate()` is: `--dry-run` names the
/// arms that trim without probing anything, a run that would trim refuses
/// before anything is built when the helper is unavailable, and an
/// answer that is not one boolean is a script error.
#[test]
fn fstrim_answers_per_arm_and_a_trimming_run_needs_the_helper() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "fstrim");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let ran = fixture.dry(console, "fstrim-dry", "trimmed", &["--mode", "a,b"]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    ran.says("arm 1/2 (mode=a): --answer bool --mode a, trims scratch before each iteration");
    assert!(
        !ran.console.contains("--mode b, trims"),
        "arm b does not trim: {}",
        ran.console
    );

    // The fixture helper is absent, and on some hosts so is the directory it
    // would be in. In a user namespace the helper walk can refuse an unmapped
    // root-owned ancestor before it reaches that path.
    let unavailable = match crate::fstrim::require_ready(console) {
        Err(error) => error,
        Ok(_) => panic!("the fixture unexpectedly found a usable trim helper"),
    };
    assert!(
        unavailable.contains("brokkr-fstrim-never-installed does not exist")
            || unavailable.contains("/usr/local/libexec does not exist")
            || unavailable.contains("is not root-owned and writable by root alone"),
        "{unavailable}"
    );
    let error = fixture
        .bench(console, "fstrim-real", "trimmed", 1, &["--mode", "a"])
        .error();
    assert_eq!(
        error,
        format!("fstrim() asks for a trimmed scratch: {unavailable}")
    );
    assert!(fixture.stored().is_empty(), "nothing is stored");

    let error = fixture
        .dry(
            console,
            "fstrim-broken",
            "trimmed",
            &["--mode", "a", "--answer", "number"],
        )
        .error();
    assert!(
        error.contains("fstrim script error") && error.contains("exactly one boolean"),
        "{error}"
    );
}

/// `require` loads from `bench_lib` in the validate, the preflight and every
/// iteration, and the run's stored config holds every module asked for, with its
/// source, as the script's own is held: a changed helper shows when two runs
/// are compared.
#[test]
fn modules_from_bench_lib_are_required_and_stored_with_the_run() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let config = "project = \"e2e-modules\"\n\
                  bench_lib = \"lib\"\n\
                  [bench.mods]\n\
                  profile = \"dev\"\n\
                  script = \"\"\"\n\
                  local gate = require('gate')\n\
                  function validate() require('rules').check() end\n\
                  function preflight() gate.check() end\n\
                  function bench()\n\
                  \x20   binary(require('io.word').word):ok()\n\
                  \x20   record.word = require('io.word').word\n\
                  end\"\"\"\n";
    let fixture = Fixture::with_files(
        console,
        "modules",
        &[
            ("brokkr.toml", config),
            (
                "lib/gate.lua",
                "local M = {}\nfunction M.check() binary_with({program = 'sh'}, '-c', 'true'):ok() end\nreturn M\n",
            ),
            ("lib/io/word.lua", "return { word = 'plain' }\n"),
            (
                "lib/rules.lua",
                "local M = {}\nfunction M.check() end\nreturn M\n",
            ),
            ("lib/unused.lua", "return {}\n"),
        ],
    );
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let ran = fixture.bench(console, "modules", "mods", 1, &[]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    let runs = fixture.stored();
    let [run] = runs.as_slice() else {
        panic!("{runs:?}");
    };
    assert_eq!(run.iterations[0].record.as_ref().unwrap()["word"], "plain");
    let stored: toml::Table = run.config.parse().unwrap();
    let modules = stored["modules"].as_table().unwrap();
    assert_eq!(
        modules.keys().cloned().collect::<Vec<_>>(),
        ["gate", "io.word", "rules"],
        "what was asked for, a validate's module too, never the rest of the library"
    );
    assert_eq!(
        modules["io.word"]["source"].as_str(),
        Some("return { word = 'plain' }\n")
    );
    assert!(
        modules["gate"]["origin"]
            .as_str()
            .unwrap()
            .ends_with("lib/gate.lua")
    );
}

fn completed_once(run: &store::RunDocument) {
    assert_eq!(run.outcome, store::RunOutcome::Completed, "{run:?}");
    assert_eq!(run.iterations.len(), 1);
}

/// A build failure is an arm's failure like any other: every arm builds,
/// fails and is stored, and the command names them all.
#[test]
fn a_build_failure_fails_its_arm_and_the_rest_still_run() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "build-fails");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let ran = fixture.bench(console, "broken", "broken", 1, &["--mode", "a,b"]);
    ran.exited_with_failure();
    ran.says("2 of 2 arms of bench broken failed: mode=a; mode=b");
    ran.says("arm 2/2: mode=b");
    ran.says("bench broken (mode=b) failed: build: ");
    ran.says("the broken feature does not build");
    let broken: Vec<_> = fixture
        .stored()
        .into_iter()
        .filter(|run| run.bench == "broken")
        .collect();
    assert_eq!(broken.iter().map(mode).collect::<Vec<_>>(), ["a", "b"]);
    for run in &broken {
        assert_eq!(failed_reason(run), "build: cargo build failed");
        assert!(run.build.resolved.is_none() && run.build.artifact.is_none());
        assert!(run.iterations.is_empty());
    }
}

/// The arms share one build, made before any of them ran: HEAD moved by a
/// child's doing changes no snapshot, so every arm completes under the commit
/// the invocation resolved and built.
#[test]
fn head_moving_after_the_build_leaves_every_arm_on_its_snapshot() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "head-moves");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let before = fixture.head(console);

    let ran = fixture.bench(console, "head-moves", "probe", 1, &["--mode", "commit,b,c"]);
    let after = fixture.head(console);
    assert_ne!(before, after, "the fixture's child moved HEAD");
    assert!(ran.result.is_ok(), "{:?}\n{}", ran.result, ran.console);

    let runs = fixture.stored();
    assert_eq!(
        runs.iter().map(mode).collect::<Vec<_>>(),
        ["b", "c", "commit"]
    );
    for run in &runs {
        completed_once(run);
        assert_eq!(run.commit, before);
        assert_eq!(run.build.artifact, runs[0].build.artifact);
    }
}

/// HEAD moving during a build fails every arm it was for: each stored with
/// what was built and no iteration, under the commit it was meant to be.
#[test]
fn head_moving_during_the_build_fails_the_arms_it_serves() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::with_files(console, "build-moves", &[("build.rs", BUILD_RS)]);
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let before = fixture.head(console);

    let ran = fixture.bench(console, "build-moves", "moves", 1, &["--mode", "a,b"]);
    let after = fixture.head(console);
    assert_ne!(before, after, "the build script moved HEAD");
    let moved = format!("HEAD moved from {before} to {after}");
    ran.says(&format!(
        "bench moves (mode=a) failed: {moved} during the build"
    ));
    ran.exited_with_failure();

    let runs: Vec<_> = fixture
        .stored()
        .into_iter()
        .filter(|run| run.bench == "moves")
        .collect();
    assert_eq!(runs.iter().map(mode).collect::<Vec<_>>(), ["a", "b"]);
    for run in &runs {
        assert_eq!(run.commit, before);
        assert!(
            failed_reason(run).starts_with(&format!("{moved} during the build")),
            "{run:?}"
        );
        assert!(run.build.resolved.is_some() && run.build.artifact.is_some());
        assert!(run.iterations.is_empty());
    }
}

/// The live tree is read again once the build is done: a run is dirty if the
/// tree was before its build or is after it, and a dirty run still runs and
/// completes.
#[test]
fn a_tree_dirty_before_or_after_the_build_marks_the_run_dirty() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::with_files(console, "build-dirt", &[("build.rs", BUILD_RS)]);
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let head = fixture.head(console);
    let run_of = |bench: &str| {
        let runs: Vec<_> = fixture
            .stored()
            .into_iter()
            .filter(|run| run.bench == bench)
            .collect();
        assert_eq!(runs.len(), 1, "{runs:?}");
        let run = runs.into_iter().next().unwrap();
        assert_eq!(run.outcome, store::RunOutcome::Completed, "{run:?}");
        assert_eq!(run.commit, head);
        run
    };

    // Clean before, dirty after: the build left a file.
    let ran = fixture.bench(console, "dirties", "dirties", 1, &[]);
    assert!(ran.result.is_ok(), "{:?}\n{}", ran.result, ran.console);
    assert!(fixture.root.join("dirt").exists());
    assert!(run_of("dirties").dirty);

    // Dirty before, clean after: the build removed it.
    let ran = fixture.bench(console, "cleans", "cleans", 1, &[]);
    assert!(ran.result.is_ok(), "{:?}\n{}", ran.result, ran.console);
    assert!(!fixture.root.join("dirt").exists());
    assert!(run_of("cleans").dirty);

    // Clean on both sides.
    let ran = fixture.bench(console, "clean", "probe", 1, &[]);
    assert!(ran.result.is_ok(), "{:?}\n{}", ran.result, ran.console);
    assert!(!run_of("probe").dirty);
}

/// A stop while a child runs (what `brokkr kill` sends, from the child
/// itself) stops the child, stores the arm interrupted and ends the
/// invocation with the rest named and not run.
#[test]
fn a_stop_inside_an_iteration_stores_its_arm_interrupted_and_ends_the_invocation() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new(console, "stopped");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );

    let ran = fixture.bench(console, "stopped", "probe", 1, &["--mode", "stop,b"]);
    assert!(
        matches!(ran.result, Err(DevError::Interrupted)),
        "{:?}\n{}",
        ran.result,
        ran.console
    );
    ran.says("not run, so not stored: mode=b");

    let runs = fixture.stored();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(mode(&runs[0]), "stop");
    assert_eq!(runs[0].outcome, store::RunOutcome::Interrupted);
    let iteration = &runs[0].iterations[0];
    assert_eq!(iteration.outcome, store::IterationOutcome::Interrupted);
    assert_eq!(iteration.children.len(), 1);
    assert_eq!(
        iteration.children[0].ending,
        store::ChildEnding::Interrupted
    );
}

/// A stop that lands while an arm is being stored ends the invocation once
/// that arm is stored; one landing while the last arm is stored ends nothing.
#[test]
fn a_stop_while_an_arm_is_stored_ends_the_invocation_unless_it_was_the_last() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let mut fixture = Fixture::new(console, "stored-stop");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let project = fixture.detection.project.name().to_owned();

    let first = Loopback::serve("stop-at-first", OnPublish::StoreStoppingAt(1));
    fixture.detection.config.results_server = Some(first.url.clone());
    let ran = fixture.bench(console, "stop-at-first", "probe", 1, &["--mode", "a,b,c"]);
    assert!(
        matches!(ran.result, Err(DevError::Interrupted)),
        "{:?}\n{}",
        ran.result,
        ran.console
    );
    ran.says("not run, so not stored: mode=b; mode=c");
    assert_eq!(first.publishes.load(Ordering::SeqCst), 1);
    let runs = first.stored(&project);
    assert_eq!(runs.iter().map(mode).collect::<Vec<_>>(), ["a"]);
    assert_eq!(runs[0].outcome, store::RunOutcome::Completed);
    drop(first);

    let last = Loopback::serve("stop-at-last", OnPublish::StoreStoppingAt(2));
    fixture.detection.config.results_server = Some(last.url.clone());
    let ran = fixture.bench(console, "stop-at-last", "probe", 1, &["--mode", "a,b"]);
    assert!(ran.result.is_ok(), "{:?}\n{}", ran.result, ran.console);
    assert!(!ran.console.contains("not run"), "{}", ran.console);
    let runs = last.stored(&project);
    assert_eq!(runs.iter().map(mode).collect::<Vec<_>>(), ["a", "b"]);
    assert!(
        fixture.stored().is_empty(),
        "nothing went to the local store"
    );
}

#[test]
fn interrupted_rounds_report_the_invocation_even_on_the_first_publication() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    for (name, bench) in [("stop-cell", "probe"), ("stop-build", "stops")] {
        let fixture = Fixture::with_files(console, name, &[("build.rs", BUILD_RS)]);
        let _hold = crate::lockfile::test_hold(
            console,
            &fixture.detection.project_root,
            &fixture.detection.build_root,
        );
        let ran = fixture.rounds(console, name, bench, 2, "mode", &["--mode", "stop,b"]);
        assert!(
            matches!(ran.result, Err(DevError::Interrupted)),
            "{}",
            ran.console
        );
        let runs = fixture.stored();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].outcome, store::RunOutcome::Interrupted);
        let id = &runs[0].schedule.as_ref().unwrap().invocation;
        ran.says(&format!("`brokkr results --invocation {}`", &id[..8]));
        assert_eq!(
            ran.console.matches("brokkr results --invocation").count(),
            1
        );
    }
}

/// A run that cannot be stored ends the invocation: a failed arm's cause is
/// printed, since it is stored nowhere, and the arms after it are named.
#[test]
fn a_run_that_cannot_be_stored_ends_the_invocation() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let mut fixture = Fixture::new(console, "unstored");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );

    let server = Loopback::serve("refusing", OnPublish::RefuseAfter(0));
    fixture.detection.config.results_server = Some(server.url.clone());
    let ran = fixture.bench(console, "unstored", "probe", 1, &["--mode", "fail,b"]);
    let error = ran.error();
    assert!(error.contains("was not stored"), "{error}");
    ran.says("bench probe (mode=fail) failed: iteration 1/1: ");
    ran.says("not run, so not stored: mode=b");
    assert_eq!(server.publishes.load(Ordering::SeqCst), 1);
    assert!(server.stored(fixture.detection.project.name()).is_empty());

    let ran = fixture.rounds(
        console,
        "unstored-rounds",
        "probe",
        2,
        "mode",
        &["--mode", "a,b"],
    );
    assert!(ran.error().contains("was not stored"));
    assert!(!ran.console.contains("brokkr results --invocation"));

    let partial = Loopback::serve("partial-rounds", OnPublish::RefuseAfter(1));
    fixture.detection.config.results_server = Some(partial.url.clone());
    let ran = fixture.rounds(
        console,
        "partial-rounds",
        "probe",
        2,
        "mode",
        &["--mode", "a,b"],
    );
    assert!(ran.error().contains("was not stored"));
    // Nothing is asked of the server between cells or after its refusal.
    assert_eq!(partial.late_reads.load(Ordering::SeqCst), 0);
    let runs = partial.stored(fixture.detection.project.name());
    assert_eq!(runs.len(), 1);
    let id = &runs[0].schedule.as_ref().unwrap().invocation;
    ran.says(&format!("`brokkr results --invocation {}`", &id[..8]));
}

/// Set in the child process of the committed-stop test below: the stop is
/// sticky and process-wide, so it is committed only in a process of its own.
const STOP_CHILD: &str = "BROKKR_TEST_COMMITTED_STOP_CHILD";

/// A launch takes its hold before the spawn, so a stop committed between the
/// spawn and the stamp still records the child where `kill --hard` reads it;
/// a launch after the stop is refused instead of spawning.
#[test]
fn a_committed_stop_refuses_a_launch_but_not_its_stamp() {
    let console = &ConsoleSession::new();
    if std::env::var_os(STOP_CHILD).is_some() {
        let roots = crate::project::detect_roots().unwrap();
        let _hold = crate::lockfile::test_hold(console, &roots.0, &roots.1);
        let hold = super::host::launch_hold().unwrap().expect("the test hold");
        crate::shutdown::commit_stop();
        assert!(matches!(
            super::host::launch_hold(),
            Err(crate::bench::lua::Abort::Interrupted)
        ));
        assert!(crate::lockfile::hold_for_new_work().is_err());
        assert!(
            crate::lockfile::live_hold().is_some(),
            "the run log still finds it"
        );
        let me = std::process::id();
        let _registration = hold.register_child(console, me).unwrap();
        let info = crate::lockfile::status().unwrap().expect("a held lock");
        assert!(
            info.children.iter().any(|child| child.pid.get() == me),
            "{:?}",
            info.children
        );
        return;
    }
    let ran = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bench::runner::run_tests::a_committed_stop_refuses_a_launch_but_not_its_stamp",
            "--nocapture",
        ])
        .env(STOP_CHILD, "1")
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
}

/// A bench whose build judges `--mode` itself, over layouts one of which does
/// not compile and an input its harness can be told to overwrite.
const JUDGED: &str = r#"
bench_lib = "lib"
[data.layouts]
plain = []
broken = ["--cfg", "layout_broken"]
[data.inputs.one]
file = "input.txt"
[bench.judged]
profile = "dev"
hotpath_features = ["profiled"]
params.mode = { free = true, default = "a" }
params.layout = { from = "data.layouts", default = "plain" }
params.input = { from = "data.inputs", default = "one" }
rustflags = [{ from_param = "layout" }]
script = """
function validate_built(params)
    print("judging " .. params.mode)
    if params.mode == "rewrite" or params.mode == "stop" then
        binary(params.mode, params.input.file)
        return
    end
    local r = require("judge").check(params.mode)
    if r.stdout ~= "none\\n" then fail("stdout holds " .. r.stdout) end
end
function bench(params)
    binary_with({hotpath = "main"}, params.mode):ok()
end"""
"#;

fn judged(console: &ConsoleSession, name: &str) -> Fixture {
    let config = format!("project = \"e2e-{name}\"\n{JUDGED}");
    Fixture::with_files(
        console,
        name,
        &[
            ("brokkr.toml", &config),
            ("input.txt", "as bound"),
            (
                "lib/judge.lua",
                "local M = {}\nfunction M.check(mode) return binary('check', mode):ok() end\nreturn M\n",
            ),
        ],
    )
}

/// The harness an arm measures judges its params once built: one refusal
/// refuses every arm and every cell before any is measured or stored, a build
/// that failed beside it included. Passing, each arm is asked once however
/// many rounds it runs, and its runs store the modules the hook asked for.
#[test]
fn validate_built_asks_the_build_before_anything_is_measured_or_stored() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = judged(console, "judged");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );

    let ran = fixture.dry(console, "judged-dry", "judged", &["--mode", "bad"]);
    assert!(ran.result.is_ok(), "{}", ran.console);
    ran.says("validate_built not run");

    let refusal = "validate_built refused: ";
    let params = ["--mode", "a,bad", "--layout", "plain,broken"];
    let ran = fixture.bench(console, "judged-refused", "judged", 1, &params);
    let error = ran.error();
    assert!(
        error.contains("mode=bad") && error.contains(refusal),
        "{error}"
    );
    assert!(
        error.contains("exited 2: no engine takes mode bad"),
        "{error}"
    );
    assert!(
        !error.contains("mode=a"),
        "a passing arm is not named: {error}"
    );
    ran.says("failed too, and is not stored: build: cargo build failed");
    assert!(!ran.console.contains("arm 1/"), "{}", ran.console);
    let params = ["--mode", "a,bad"];
    let ran = fixture.rounds(console, "judged-cells", "judged", 2, "mode", &params);
    assert!(ran.error().contains(refusal), "{}", ran.error());
    assert!(fixture.stored().is_empty(), "nothing is stored");

    let params = ["--mode", "a,b"];
    let hotpath = store::Measurement::Hotpath;
    let ran = fixture.bench_as(console, "judged-passed", "judged", 1, hotpath, &params);
    assert!(ran.result.is_ok(), "{:?}\n{}", ran.result, ran.console);
    let ran = fixture.rounds(console, "judged-rounds", "judged", 3, "mode", &params);
    assert!(ran.result.is_ok(), "{:?}\n{}", ran.result, ran.console);
    assert_eq!(
        ran.console.matches("judging ").count(),
        2,
        "{}",
        ran.console
    );
    let runs = fixture.stored();
    assert_eq!(runs.len(), 2 + 6);
    for run in &runs {
        completed_once(run);
        let stored: toml::Table = run.config.parse().unwrap();
        assert!(stored["modules"].as_table().unwrap().contains_key("judge"));
    }
}

/// With nothing refused, a failed build is stored for every arm it served,
/// started when it did, and the other builds' arms still run.
#[test]
fn a_failed_build_is_stored_for_each_arm_once_the_rest_are_validated() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = judged(console, "judged-build");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let params = ["--mode", "a,b", "--layout", "broken,plain"];
    let ran = fixture.bench(console, "judged-build", "judged", 1, &params);
    ran.exited_with_failure();
    ran.says("2 of 4 arms of bench judged failed: ");
    let runs = fixture.stored();
    let (failed, completed): (Vec<_>, Vec<_>) = runs
        .iter()
        .partition(|run| run.params["layout"].values[0].key == "broken");
    assert_eq!((failed.len(), completed.len()), (2, 2));
    for run in &failed {
        assert_eq!(failed_reason(run), "build: cargo build failed");
        assert_eq!(run.started_unix_ms, failed[0].started_unix_ms);
    }
    for run in &completed {
        completed_once(run);
        assert!(run.started_unix_ms > failed[0].started_unix_ms);
    }
}

/// What the hook's children can do to the invocation: an input one rewrote no
/// longer has the digest the runs would record, and a stop ends it. Neither
/// stores anything.
#[test]
fn a_changed_input_or_a_stop_in_validate_built_stores_nothing() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = judged(console, "judged-ends");
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let ran = fixture.bench(console, "judged-stop", "judged", 1, &["--mode", "stop,b"]);
    assert!(
        matches!(ran.result, Err(DevError::Interrupted)),
        "{:?}\n{}",
        ran.result,
        ran.console
    );
    assert!(!ran.console.contains("judging b"), "{}", ran.console);

    let ran = fixture.bench(
        console,
        "judged-input",
        "judged",
        1,
        &["--mode", "a,rewrite"],
    );
    let error = ran.error();
    assert!(
        error.contains("--input one: ")
            && error.contains("input.txt changed while the invocation was validated"),
        "{error}"
    );
    assert!(fixture.stored().is_empty(), "nothing is stored");
}

/// A stop during a build two arms share stores one interrupted run, for the
/// first of them; the other was never attempted.
#[test]
fn a_stop_inside_a_shared_build_stores_its_first_arm_alone() {
    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let fixture = Fixture::with_files(console, "build-stops", &[("build.rs", BUILD_RS)]);
    let _hold = crate::lockfile::test_hold(
        console,
        &fixture.detection.project_root,
        &fixture.detection.build_root,
    );
    let ran = fixture.bench(console, "build-stops", "stops", 1, &["--mode", "a,b"]);
    assert!(
        matches!(ran.result, Err(DevError::Interrupted)),
        "{:?}\n{}",
        ran.result,
        ran.console
    );
    ran.says("not run, so not stored: mode=b");
    let runs = fixture.stored();
    assert_eq!(runs.iter().map(mode).collect::<Vec<_>>(), ["a"]);
    assert_eq!(runs[0].outcome, store::RunOutcome::Interrupted);
    assert!(runs[0].iterations.is_empty());
}
