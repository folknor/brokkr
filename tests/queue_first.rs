//! Queue priority and self-install under contention. Drive the real executable
//! with a private home and lock.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a broken fixture fails the test"
)]

use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod support;

brokkr_test_scratch::declare!(SCRATCH, root = ".");

/// For a host under load.
const PATIENCE: Duration = Duration::from_secs(15);

struct Host {
    project: PathBuf,
    home: PathBuf,
    /// Another command's hold, as far as the waiters can tell.
    held: File,
}

impl Host {
    fn new(name: &str) -> Self {
        let root = SCRATCH.dir("queue_first", name).canonicalize().unwrap();
        let (project, home) = (root.join("project"), root.join("home"));
        let state = home.join(".brokkr");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state)
            .unwrap();
        fs::create_dir(&project).unwrap();
        fs::write(project.join("Cargo.toml"), "[workspace]\n").unwrap();
        let mut git = Command::new("git");
        for name in brokkr_child_env::GIT_REPOSITORY_ENV {
            git.env_remove(name);
        }
        let git = git
            .args(["init", "--quiet", "--template="])
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(git.success());
        fs::write(project.join("brokkr.toml"), "project = \"fixture\"\n").unwrap();
        let held = File::create(state.join("brokkr.lock")).unwrap();
        held.lock().unwrap();
        Self {
            project,
            home,
            held,
        }
    }

    fn brokkr(&self, args: &[&str]) -> Command {
        self.command(env!("CARGO_BIN_EXE_brokkr").as_ref(), args)
    }

    fn command(&self, exe: &std::path::Path, args: &[&str]) -> Command {
        let mut command = Command::new(exe);
        command
            .args(args)
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        support::isolate(&mut command);
        command
    }

    /// The invocations waiting for the lock, in queue order.
    fn queue(&self) -> Vec<String> {
        let output = self
            .brokkr(&["lock", "--json"])
            .stdout(Stdio::piped())
            .output()
            .unwrap();
        let listing: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let waiting = listing["queue"].as_array().unwrap();
        let args = |entry: &serde_json::Value| entry["waiter"]["args"].as_str().unwrap().to_owned();
        waiting.iter().map(args).collect()
    }

    /// Start a command and see it queued before anything else joins.
    fn join(&self, args: &[&str], first: &str) -> Waiter {
        let mut command = self.brokkr(args);
        command.env(brokkr_child_env::QUEUE_FIRST_ENV, first);
        self.enqueue(command)
    }

    fn enqueue(&self, mut command: Command) -> Waiter {
        let already = self.queue().len();
        let waiter = Waiter(command.spawn().unwrap());
        let started = Instant::now();
        while self.queue().len() == already {
            assert!(started.elapsed() < PATIENCE, "{command:?} never queued");
            std::thread::sleep(Duration::from_millis(20));
        }
        waiter
    }
}

/// Ended with the test, however that ends.
struct Waiter(Child);

impl Waiter {
    fn finishes(&mut self) {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < PATIENCE, "never got the lock");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "{status}");
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

#[test]
fn any_command_can_go_first() {
    let host = Host::new("host");
    let note = |name: &str| {
        let key = brokkr_child_env::QUEUE_FIRST_ENV;
        format!("echo {name} ${{{key}-unset}} >> ran")
    };
    let (slow, quick) = (note("ordinary"), note("first"));
    // Only 1 asks for it.
    let mut ordinary = host.join(&["lock", "run", "--", "sh", "-c", &slow], "0");
    let check = host.join(&["check"], "1");
    let clean = host.join(&["clean"], "1");
    let mut first = host.join(&["lock", "run", "--", "sh", "-c", &quick], "1");

    let queue = host.queue();
    let [one, two, three, four] = &queue[..] else {
        panic!("four commands wait: {queue:?}");
    };
    assert_eq!([one, two], ["check", "clean"]);
    assert!(three.contains("first"), "{queue:?}");
    assert!(four.contains("ordinary"), "{queue:?}");

    drop((check, clean));
    host.held.unlock().unwrap();
    first.finishes();
    ordinary.finishes();
    let ran = fs::read_to_string(host.project.join("ran")).unwrap();
    assert_eq!(ran, "first unset\nordinary unset\n");
}

fn bootstrap_host(name: &str) -> Host {
    let host = Host::new(name);
    let dir = &host.project;
    fs::write(
        dir.join("brokkr.toml"),
        "project = 'brokkr'\n[bin]\nfuture_key = true\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\n[package]\nname = 'brokkr'\n",
    )
    .unwrap();
    fs::write(dir.join("Cargo.lock"), "").unwrap();
    fs::create_dir(dir.join("cargo-front")).unwrap();
    fs::write(
        dir.join("cargo-front/Cargo.toml"),
        "[package]\nname = 'brokkr-cargo'\n",
    )
    .unwrap();
    let cargo = dir.join("cargo");
    fs::write(
        &cargo,
        r#"#!/bin/sh
set -eu
[ "$1" = install ] || exit 1
echo "$@" >> attempts
test -n "$BROKKR_HOLD_NONCE"
test "$CARGO_TARGET_DIR" = "$CARGO_BUILD_BUILD_DIR"
test -d "$CARGO_TARGET_DIR"
test ! -e "$CARGO_TARGET_DIR/release"
echo "$CARGO_TARGET_DIR" > bootstrap-dir
test -z "${BROKKR_CARGO-}"
if flock -n "$HOME/.brokkr/brokkr.lock" true; then exit 2; fi
if [ -z "${REPLACEMENT-}" ]; then
    echo "fixture build failed" >&2
    exit 1
fi
mkdir -p "$CARGO_INSTALL_ROOT/bin"
ln -s "$REPLACEMENT" "$CARGO_INSTALL_ROOT/bin/brokkr"
"#,
    )
    .unwrap();
    fs::set_permissions(cargo, fs::Permissions::from_mode(0o755)).unwrap();
    host
}

fn install(host: &Host, args: &[&str]) -> Command {
    let mut command = host.brokkr(args);
    command
        .env("CARGO_INSTALL_ROOT", host.home.join("install"))
        .env_remove("REPLACEMENT")
        .env(
            "PATH",
            std::env::join_paths([host.project.as_path(), std::path::Path::new("/usr/bin")])
                .unwrap(),
        )
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    command
}

#[test]
fn self_install_queues_then_restarts_outside_the_hold() {
    let host = bootstrap_host("upgrade");
    // Exec a real binary through the close-on-exec descriptor. The shell
    // interprets the first argument as its script.
    let replacement = host.project.join("install");
    fs::write(
        &replacement,
        r#"#!/bin/sh
set -eu
flock -n "$HOME/.brokkr/brokkr.lock" true
echo "$0 $@" > restarted
"#,
    )
    .unwrap();
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = install(&host, &["install", "--debug", "--unlocked"]);
    let shared = host.project.join("shared");
    fs::create_dir_all(shared.join("release")).unwrap();
    command
        .env("CARGO_TARGET_DIR", &shared)
        .env("CARGO_BUILD_BUILD_DIR", &shared);
    command.env("REPLACEMENT", "/bin/sh");
    let mut waiter = host.enqueue(command);
    let attempts = host.project.join("attempts");
    assert!(!attempts.exists());
    host.held.unlock().unwrap();
    waiter.finishes();
    let scratch = fs::read_to_string(host.project.join("bootstrap-dir")).unwrap();
    assert!(!host.project.join(scratch.trim()).exists());
    assert!(shared.join("release").exists());
    let args = fs::read_to_string(attempts).unwrap();
    assert!(
        args.split_whitespace().any(|arg| arg == "--locked"),
        "{args}"
    );
    assert!(!args.contains("--debug"));
    assert_eq!(
        fs::read_to_string(host.project.join("restarted")).unwrap(),
        "install --debug --unlocked\n"
    );
}

#[test]
fn self_install_retries_only_once_and_only_for_its_own_checkout() {
    let host = bootstrap_host("retry");
    host.held.unlock().unwrap();
    let fails = |args: &[&str]| {
        let output = install(&host, args)
            .env("REPLACEMENT", env!("CARGO_BIN_EXE_brokkr"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(!output.status.success());
        let message = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        assert!(message.contains("future_key"), "{message}");
        assert!(!message.contains("self-install failed"), "{message}");
    };
    let attempts = host.project.join("attempts");
    fails(&["install", "--names"]);
    assert!(!attempts.exists());
    fails(&["install"]);
    assert!(host.home.join("install/bin/brokkr").exists());
    fs::write(
        host.project.join("Cargo.toml"),
        "[workspace]\n[package]\nname = 'another'\n",
    )
    .unwrap();
    fails(&["install"]);
    assert_eq!(fs::read_to_string(attempts).unwrap().lines().count(), 1);
}

#[test]
fn self_install_reports_cargo_failure_and_stops() {
    let host = bootstrap_host("failure");
    host.held.unlock().unwrap();
    let output = install(&host, &["install"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let message = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    assert!(message.contains("brokkr self-install failed"), "{message}");
    assert!(message.contains("fixture build failed"), "{message}");
    assert_eq!(
        fs::read_to_string(host.project.join("attempts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn queued_serve_survives_replacement() {
    let host = Host::new("serve");
    fs::write(
        host.project.join("brokkr.toml"),
        "project = 'fixture'\n[program.demo]\ncommand = ['/bin/sleep', '30']\n",
    )
    .unwrap();
    let exe = host.home.join("brokkr");
    fs::copy(env!("CARGO_BIN_EXE_brokkr"), &exe).unwrap();
    let mut waiter = host.enqueue(host.command(&exe, &["serve", "demo"]));
    let replacement = host.home.join("replacement");
    fs::copy("/bin/false", &replacement).unwrap();
    fs::rename(replacement, exe).unwrap();
    host.held.unlock().unwrap();
    waiter.finishes();
    assert!(
        host.brokkr(&["serve", "--stop", "demo"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn preview_reads_the_requested_commit_without_waiting_or_installing() {
    let host = bootstrap_host("preview");
    let bin = host.home.join("install/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_brokkr"), bin.join("brokkr")).unwrap();
    let file = host.project.join("compatibility.toml");
    let current = include_str!("../compatibility.toml");
    let changed = |key: &str, step: i64| {
        let mut doc = current.parse::<toml::Table>().unwrap();
        let generation = doc[key]["generation"].as_integer().unwrap();
        doc[key]["generation"] = (generation + step).into();
        toml::to_string(&doc).unwrap()
    };
    fs::write(&file, current).unwrap();
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        for key in brokkr_child_env::GIT_REPOSITORY_ENV {
            cmd.env_remove(key);
        }
        let out = cmd
            .current_dir(&host.project)
            .env("HOME", &host.home)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    git(&["add", "compatibility.toml"]);
    git(&["commit", "-qm", "fixture"]);
    let commit = git(&["rev-parse", "HEAD"]);
    let config = host.project.join("brokkr.toml");
    fs::remove_file(&config).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(config)
            .status()
            .unwrap()
            .success()
    );
    let preview = |args: &[&str]| {
        let out = host
            .command(&bin.join("brokkr"), &["install", "--preview", "--json"])
            .env("CARGO_HOME", host.home.join("install"))
            .args(args)
            .stdout(Stdio::piped())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (
            report["builds_kept"].as_bool(),
            report["install_while_busy"].as_bool(),
        )
    };
    fs::write(&file, changed("build", 1)).unwrap();
    assert_eq!(preview(&[]), (Some(false), Some(true)));
    assert_eq!(
        preview(&["--commit", commit.trim()]),
        (Some(true), Some(true))
    );
    assert_eq!(preview(&["--commit", "bad"]), (None, None));
    git(&["tag", "-am", "fixture", "tag"]);
    let tag = git(&["rev-parse", "tag"]);
    assert_eq!(preview(&["--commit", tag.trim()]), (None, None));
    let cargo = host.project.join(".cargo");
    fs::create_dir(&cargo).unwrap();
    fs::write(cargo.join("config.toml"), "install.root = 'elsewhere'").unwrap();
    git(&["add", ".cargo/config.toml"]);
    git(&["commit", "-qm", "redirect"]);
    let redirect = git(&["rev-parse", "HEAD"]);
    fs::remove_file(cargo.join("config.toml")).unwrap();
    assert_eq!(preview(&["--commit", redirect.trim()]), (None, None));
    fs::write(
        &file,
        r#"build = [0, "x"]
coexistence = [1, "y"]"#,
    )
    .unwrap();
    assert_eq!(preview(&[]), (None, None));
    fs::write(&file, changed("coexistence", 1)).unwrap();
    assert_eq!(preview(&[]), (Some(true), Some(false)));
    fs::write(&file, changed("coexistence", -1)).unwrap();
    assert_eq!(preview(&[]), (Some(true), None));
    fs::write(&file, format!("{current}\nfuture = true")).unwrap();
    assert_eq!(preview(&[]), (None, None));
    fs::remove_file(file).unwrap();
    assert_eq!(preview(&[]), (None, None));
    assert!(!host.project.join("attempts").exists());
    assert!(!host.project.join(".brokkr").exists());
}
