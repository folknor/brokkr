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

mod support;

brokkr_test_scratch::declare!(SCRATCH, root = ".");

/// Shared by all commands and stream reads, leaving room for teardown.
const PATIENCE: Duration = Duration::from_secs(15);

struct Host {
    deadline: Instant,
    project: PathBuf,
    home: PathBuf,
}

impl Host {
    fn new(name: &str) -> Self {
        let deadline = Instant::now() + PATIENCE;
        let root = SCRATCH.dir("lock_live", name);
        let (project, home) = (root.join("project"), root.join("home"));
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::create_dir(&home).unwrap();
        let mut git = Command::new("git");
        for name in brokkr_child_env::GIT_REPOSITORY_ENV {
            git.env_remove(name);
        }
        let git = git
            .args(["init", "--quiet", "--template="])
            .current_dir(&project)
            .spawn()
            .unwrap();
        Ended(git).success(deadline);
        std::fs::write(project.join("brokkr.toml"), "project = \"fixture\"\n").unwrap();
        Self {
            project,
            home,
            deadline,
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

    fn follow(&self, close_after_ready: bool) -> Stream {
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
                let stop = close_after_ready && line["event"] == "ready";
                if send.send(line).is_err() || stop {
                    break;
                }
            }
        });
        Stream {
            child: Ended(child),
            deadline: self.deadline,
            lines,
        }
    }
}

/// Ended with the test, however that ends.
struct Ended(Child);

impl Ended {
    fn success(&mut self, deadline: Instant) {
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "PID {} still running",
                self.0.id()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.kill().ok();
        let until = Instant::now() + Duration::from_millis(400);
        while matches!(self.0.try_wait(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

struct Stream {
    child: Ended,
    deadline: Instant,
    lines: Receiver<Value>,
}

impl Stream {
    fn read(&self) -> Value {
        self.lines
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
            .unwrap()
    }

    fn next(&self, event: &str) -> Value {
        let line = self.read();
        assert_eq!(line["event"], event, "{line}");
        line
    }
}

#[test]
fn the_stream_follows_commands_from_arrival_to_end() {
    let host = Host::new("follows");
    let stream = host.follow(false);
    assert_eq!(stream.next("version")["version"], 1);
    stream.next("ready");
    assert!(
        !host.home.join(".brokkr").exists(),
        "a follower creates no state"
    );

    // A hold far shorter than the time between two looks.
    Ended(host.brokkr(&["lock", "run", "--", "true"]).spawn().unwrap()).success(host.deadline);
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
    let late = host.follow(false);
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
    Ended(host.brokkr(&["kill"]).spawn().unwrap()).success(host.deadline);
    // The cancelled waiter and the stopped holder end side by side.
    let mut ends = [(); 2].map(|()| {
        let line = stream.read();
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
    let mut stream = host.follow(true);
    stream.next("version");
    stream.next("ready");
    stream.child.success(host.deadline);
}
