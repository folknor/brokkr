//! `brokkr lock --live` beside real commands, which write the lines it
//! prints or die before they can.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a broken fixture fails the test"
)]

use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::Value;

brokkr_test_scratch::declare!(SCRATCH, root = ".");

/// For a host under load.
const PATIENCE: Duration = Duration::from_mins(1);

struct Host {
    project: PathBuf,
    home: PathBuf,
}

impl Host {
    fn new(name: &str) -> Self {
        let root = SCRATCH.dir("lock_live", name);
        let (project, home) = (root.join("project"), root.join("home"));
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&home).unwrap();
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
        std::fs::write(project.join("brokkr.toml"), "project = \"fixture\"\n").unwrap();
        Self { project, home }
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
        // This test runs under a brokkr of its own, whose hold and lease the
        // fixture's brokkr must not take for an ancestor's.
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.starts_with("BROKKR_") || text.starts_with("XDG_") {
                command.env_remove(&name);
            }
        }
        command
    }

    /// A `lock run` whose command ends when its stdin closes.
    fn holds(&self) -> (Ended, ChildStdin) {
        let mut child = self
            .brokkr(&["lock", "run", "--", "cat"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        (Ended(child), stdin)
    }

    fn follow(&self) -> Stream {
        let mut child = self
            .brokkr(&["lock", "--live"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let line: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Stream {
            _child: Ended(child),
            lines,
        }
    }
}

/// Ended with the test, however that ends.
struct Ended(Child);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

struct Stream {
    _child: Ended,
    lines: Receiver<Value>,
}

impl Stream {
    fn next(&self, event: &str) -> Value {
        let line = self.lines.recv_timeout(PATIENCE).unwrap();
        assert_eq!(line["event"], event, "{line}");
        line
    }
}

#[test]
fn the_stream_follows_commands_from_arrival_to_end() {
    let host = Host::new("follows");
    let stream = host.follow();
    assert_eq!(stream.next("version")["version"], 1);
    stream.next("ready");
    assert!(
        !host.home.join(".brokkr").exists(),
        "a follower creates no state"
    );

    // A hold far shorter than the time between two looks.
    let status = host
        .brokkr(&["lock", "run", "--", "true"])
        .status()
        .unwrap();
    assert!(status.success());
    let queued = stream.next("queued");
    let acquired = stream.next("acquired");
    let released = stream.next("released");
    assert_eq!(queued["args"], "lock run -- true");
    assert_eq!(queued["project"], "fixture");
    assert_eq!(queued["id"], acquired["id"]);
    assert_eq!(queued["id"], released["id"]);
    let times = [&queued, &acquired, &released].map(|line| line["at_unix_ms"].as_i64().unwrap());
    assert!(times.is_sorted(), "{times:?}");

    let (holder, _holder_stdin) = host.holds();
    stream.next("queued");
    let holds = stream.next("acquired");
    let (waiter, _waiter_stdin) = host.holds();
    let waits = stream.next("queued");

    // One that starts now shows both as they were first reported.
    let late = host.follow();
    late.next("version");
    assert_eq!(late.next("acquired"), holds);
    assert_eq!(late.next("queued"), waits);
    late.next("ready");

    // Killed commands write nothing.
    drop(waiter);
    for stream in [&stream, &late] {
        assert_eq!(stream.next("left")["id"], waits["id"]);
    }
    drop(holder);
    for stream in [&stream, &late] {
        assert_eq!(stream.next("released")["id"], holds["id"]);
    }

    let (_holder, _holder_stdin) = host.holds();
    stream.next("queued");
    let holds = stream.next("acquired");
    let (_waiter, _waiter_stdin) = host.holds();
    let waits = stream.next("queued");
    let status = host.brokkr(&["kill"]).status().unwrap();
    assert!(status.success());
    // The cancelled waiter and the stopped holder end side by side.
    let mut ends = [(); 2].map(|()| {
        let line = stream.lines.recv_timeout(PATIENCE).unwrap();
        (line["event"].clone(), line["id"].clone())
    });
    ends.sort_by_key(|(event, _)| event.to_string());
    assert_eq!(
        ends,
        [
            ("left".into(), waits["id"].clone()),
            ("released".into(), holds["id"].clone())
        ]
    );
}

#[test]
fn the_stream_ends_when_its_reader_goes() {
    let host = Host::new("ends");
    let mut child = host
        .brokkr(&["lock", "--live"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("ready") {
        line.clear();
        assert_ne!(stdout.read_line(&mut line).unwrap(), 0);
    }
    let mut child = Ended(child);
    drop(stdout);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < PATIENCE, "it outlived its reader");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{status}");
}
