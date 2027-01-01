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
        let mut command = Command::new(env!("CARGO_BIN_EXE_brokkr"));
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
    let replacement = host.project.join("replacement");
    fs::write(
        &replacement,
        r#"#!/bin/sh
set -eu
flock -n "$HOME/.brokkr/brokkr.lock" true
echo "$@" > restarted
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
    command.env("REPLACEMENT", replacement);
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

// Use two copies of the integration binary. Change just the advertised
// build date so even a reproducible build can exercise both directions.
impl Host {
    fn installed(&self) -> PathBuf {
        self.home.join("bin/brokkr")
    }

    fn prepare(&self) {
        let dir = self.home.join("bin");
        fs::create_dir(&dir).unwrap();
        assert!(
            Command::new("objcopy")
                .arg("--strip-all")
                .arg(env!("CARGO_BIN_EXE_brokkr"))
                .arg(self.installed())
                .status()
                .unwrap()
                .success()
        );
        for name in ["brokkr-cargo", "brokkr-rustc-guard"] {
            fs::copy("/bin/true", dir.join(name)).unwrap();
        }
        fs::hard_link(
            dir.join("brokkr-cargo"),
            dir.join(brokkr_build_plan::COMPATIBLE),
        )
        .unwrap();
    }

    fn replace(&self, year: u16) {
        use std::os::unix::fs::MetadataExt as _;
        let dir = self.home.join("bin");
        let info = format!(
            "{}{} (fixture {year:04}-01-01 00:00:00 UTC)",
            brokkr_build_plan::COMPATIBLE,
            env!("CARGO_PKG_VERSION")
        );
        fs::write(dir.join("info"), info).unwrap();
        let status = Command::new("objcopy")
            .current_dir(&dir)
            .args([
                "--update-section",
                ".brokkr.restart.v1=info",
                "brokkr",
                "next",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        fs::rename(dir.join("next"), self.installed()).unwrap();
        let mut receipt = String::new();
        for name in ["brokkr", "brokkr-cargo", "brokkr-rustc-guard"] {
            let m = dir.join(name).metadata().unwrap();
            receipt.push_str(&format!(
                "{} {} {} {} {}\n",
                m.dev(),
                m.ino(),
                m.len(),
                m.ctime(),
                m.ctime_nsec()
            ));
        }
        fs::write(dir.join(".brokkr-installed-v1"), receipt).unwrap();
    }

    fn installed_run(&self, script: &str) -> Command {
        let mut cmd = Command::new(self.installed());
        support::isolate(&mut cmd);
        cmd.current_dir(&self.home)
            .env("HOME", &self.home)
            .args(["-C", "../project", "lock", "run", "--", "sh", "-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }
}

impl Waiter {
    fn output(&mut self, code: i32, updated: bool) -> String {
        let (out, err) = self.streams(code);
        assert_eq!(
            err.matches("updated while waiting").count(),
            usize::from(updated),
            "{err}"
        );
        out
    }

    fn combined(&mut self, code: i32) -> String {
        let (out, err) = self.streams(code);
        out + &err
    }

    fn streams(&mut self, code: i32) -> (String, String) {
        use std::io::Read as _;
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < PATIENCE, "never exited");
            std::thread::sleep(Duration::from_millis(15));
        };
        let mut err = String::new();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        assert_eq!(status.code(), Some(code), "{err}");
        let mut out = String::new();
        self.0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        (out, err)
    }
}

#[test]
fn replacement_restarts_waiters_once_with_the_same_invocation() {
    use std::io::Write as _;
    let host = Host::new("move");
    host.prepare();
    let mut waiters = Vec::new();
    for arg in ["a b", "", "c\n'd"] {
        let mut cmd = host.installed_run(
            r#"read line
printf '%s:%s:%s:%s:%s' "$PPID" "$PWD" "$line" "$1" "$VALUE"
test -z "${BROKKR_QUEUE_FIRST+x}" || exit 1
echo ran >> ran
exit 42"#,
        );
        cmd.args(["sh", arg])
            .stdin(Stdio::piped())
            .env("VALUE", "x=y");
        let mut waiter = host.enqueue(cmd);
        waiter
            .0
            .stdin
            .take()
            .unwrap()
            .write_all(b"hello\n")
            .unwrap();
        waiters.push((arg, waiter));
    }
    host.replace(2999);
    std::thread::sleep(Duration::from_millis(200));
    host.held.unlock().unwrap();
    for (arg, mut waiter) in waiters {
        let expected = format!(
            "{}:{}:hello:{arg}:x=y",
            waiter.0.id(),
            host.project.display()
        );
        assert_eq!(waiter.output(42, true), expected);
    }
    assert_eq!(
        fs::read_to_string(host.project.join("ran")).unwrap(),
        "ran\n".repeat(3)
    );
    assert!(host.queue().is_empty());
    let db = rusqlite::Connection::open(host.home.join(".local/share/brokkr/history.db")).unwrap();
    let rows: i64 = db.query_row("SELECT count(*) FROM history WHERE exit_status=42 AND lock_wait_ms>=200 AND elapsed_ms>=lock_wait_ms", [], |row| row.get(0)).unwrap();
    assert_eq!(rows, 3);
}

#[test]
fn replacement_requires_a_finished_newer_installation() {
    for case in ["older", "partial", "gone", "failed-exec"] {
        let host = Host::new(case);
        host.prepare();
        let mut waiter = host.enqueue(host.installed_run("echo original"));
        host.replace(if case == "older" { 1900 } else { 2999 });
        match case {
            "gone" => fs::remove_file(host.installed()).unwrap(),
            "partial" => fs::remove_file(host.home.join("bin/brokkr-rustc-guard")).unwrap(),
            _ => {}
        }
        // A writable descriptor makes Linux refuse exec with ETXTBSY.
        let _busy = (case == "failed-exec")
            .then(|| File::options().write(true).open(host.installed()).unwrap());
        host.held.unlock().unwrap();
        assert_eq!(waiter.output(0, false), "original\n");
        assert!(host.queue().is_empty());
    }
}

fn until(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < PATIENCE,
            "waiter did not reach the expected stage"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Host {
    // Hold the replacement in project detection, after exec but before
    // Ticket::join. Only the waiter sees this user-wide configuration.
    fn restart_barrier(&self, script: &str) -> (Waiter, File) {
        use std::os::unix::fs::OpenOptionsExt as _;
        self.prepare();
        let path = self.home.join("once");
        fs::write(&path, "").unwrap();
        let mut cmd = self.installed_run(script);
        cmd.env("BROKKR_USER_CONFIG", &path);
        let waiter = self.enqueue(cmd);
        self.replace(2999);
        fs::remove_file(&path).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        self.held.unlock().unwrap();
        let mut writer = None;
        until(|| {
            writer = File::options()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .ok();
            writer.is_some()
        });
        fs::remove_file(&path).unwrap();
        fs::write(&path, "").unwrap();
        assert_eq!(self.queue().len(), 1);
        self.held.try_lock().unwrap();
        (waiter, writer.unwrap())
    }

    fn stop_waiter(&self, waiter: &Waiter, kill: bool) {
        if kill {
            let answer = self
                .brokkr(&["kill"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .unwrap();
            assert!(
                String::from_utf8_lossy(&answer.stdout).contains("cancelled"),
                "{answer:?}"
            );
        } else {
            // SAFETY: an unreaped child of this test.
            assert_eq!(
                unsafe { libc::kill(i32::try_from(waiter.0.id()).unwrap(), libc::SIGINT) },
                0
            );
        }
    }
}

#[test]
fn replacement_stops_during_exec_and_after_rejoining() {
    for kill in [true, false] {
        for stage in ["before", "between", "after"] {
            let host = Host::new(&format!("stop-{stage}-{kill}"));
            let script = "touch ran";
            let (mut waiter, barrier) = if stage == "before" {
                host.prepare();
                (host.enqueue(host.installed_run(script)), None)
            } else {
                let (waiter, barrier) = host.restart_barrier(script);
                (waiter, Some(barrier))
            };
            let mut barrier = barrier;
            if stage == "after" {
                drop(barrier.take());
                let mut ordinary = host.join(&["lock", "run", "--", "true"], "0");
                until(|| {
                    host.queue()
                        .first()
                        .is_some_and(|line| line.contains("touch ran"))
                });
                ordinary.0.kill().unwrap();
                ordinary.0.wait().unwrap();
            }
            host.stop_waiter(&waiter, kill);
            drop(barrier);
            assert_eq!(waiter.output(125, stage != "before"), "");
            assert!(!host.project.join("ran").exists());
            assert!(host.queue().is_empty());
            host.held.unlock().unwrap();
            host.held.try_lock().unwrap();
        }
    }
}

#[test]
fn replacement_goes_behind_first_and_ahead_of_ordinary_only_once() {
    let host = Host::new("again");
    let (mut waiter, barrier) = host.restart_barrier("echo resumed >> ran");
    let mut ordinary = host.join(
        &["lock", "run", "--", "sh", "-c", "echo ordinary >> ran"],
        "0",
    );
    let mut first = host.join(&["lock", "run", "--", "sh", "-c", "echo first >> ran"], "1");
    drop(barrier);
    until(|| {
        host.queue()
            .get(1)
            .is_some_and(|line| line.contains("echo resumed"))
    });
    host.replace(3000);
    host.held.unlock().unwrap();
    first.finishes();
    assert_eq!(waiter.output(0, true), "");
    ordinary.finishes();
    assert_eq!(
        fs::read_to_string(host.project.join("ran")).unwrap(),
        "first\nresumed\nordinary\n"
    );
}

#[test]
fn replacement_preserves_install_config_check() {
    let host = Host::new("install-changed");
    host.prepare();
    let mut cmd = Command::new(host.installed());
    support::isolate(&mut cmd);
    cmd.current_dir(&host.project)
        .env("HOME", &host.home)
        .env("CARGO_INSTALL_ROOT", host.home.join("private"))
        .arg("install")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut waiter = host.enqueue(cmd);
    host.replace(2999);
    fs::write(host.project.join("brokkr.toml"), "project = 'fixture'\n").unwrap();
    host.held.unlock().unwrap();
    let text = waiter.combined(1);
    assert!(
        text.contains("updated while waiting") && text.contains("install config changed"),
        "{text}"
    );
    assert!(!host.home.join("private").exists());
    assert!(host.queue().is_empty());
}

#[test]
fn replacement_shares_the_new_run() {
    let host = Host::new("share");
    host.prepare();
    fs::write(
        host.project.join("brokkr.toml"),
        r#"project = "fixture"
[[script_check]]
name = "gate"
command = "echo ran >> ran && echo fine"
expect = "fine"
writes = true
"#,
    )
    .unwrap();
    let check = || {
        let mut cmd = Command::new(host.installed());
        support::isolate(&mut cmd);
        cmd.current_dir(&host.project)
            .env("HOME", &host.home)
            .args(["check", "--script", "gate"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        host.enqueue(cmd)
    };
    let mut old = check();
    host.replace(2999);
    let mut new = check();
    // Keep the ordinary waiter queued through the fresh join. Otherwise it
    // can legitimately begin its own run while the old image is in exec.
    let pid = i32::try_from(new.0.id()).unwrap();
    // SAFETY: this test owns the unreaped child.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    until(|| {
        fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap()
            .contains("State:\tT")
    });
    host.held.unlock().unwrap();
    let first = old.combined(0);
    // SAFETY: still our unreaped child.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    let second = new.combined(0);
    assert!(first.contains("updated while waiting"), "{first}");
    assert!(!second.contains("updated while waiting"), "{second}");
    assert_eq!(
        fs::read_to_string(host.project.join("ran")).unwrap(),
        "ran\n",
        "{first}\n{second}"
    );
}

#[test]
fn replacement_forwards_stops_to_the_running_child() {
    for kill in [true, false] {
        let host = Host::new(&format!("running-{kill}"));
        host.prepare();
        let mut waiter = host.enqueue(
            host.installed_run("trap 'exit 36' TERM; touch started; while :; do sleep 1; done"),
        );
        host.replace(2999);
        host.held.unlock().unwrap();
        until(|| host.project.join("started").exists());
        if kill {
            assert!(host.brokkr(&["kill"]).status().unwrap().success());
        } else {
            host.stop_waiter(&waiter, false);
        }
        assert_eq!(waiter.output(36, true), "");
        assert!(host.queue().is_empty());
        host.held.try_lock().unwrap();
    }
}

#[test]
fn replacement_keeps_one_json_trailer() {
    let host = Host::new("json");
    host.prepare();
    fs::write(
        host.project.join("brokkr.toml"),
        r#"project = "fixture"
[[script_check]]
name = "gate"
command = "echo wrong"
expect = "fine"
needs_lock = true
"#,
    )
    .unwrap();
    let mut cmd = Command::new(host.installed());
    support::isolate(&mut cmd);
    cmd.current_dir(&host.project)
        .env("HOME", &host.home)
        .args(["check", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut waiter = host.enqueue(cmd);
    host.replace(2999);
    host.held.unlock().unwrap();
    let (out, err) = waiter.streams(1);
    assert_eq!(
        out.matches("updated while waiting").count(),
        1,
        "{out}{err}"
    );
    assert_eq!(
        out.lines().filter(|line| line.starts_with('{')).count(),
        1,
        "{out}{err}"
    );
    let trailer: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(trailer["failed_phase"], "script_check", "{out}{err}");
}
