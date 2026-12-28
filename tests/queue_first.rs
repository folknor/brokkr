//! Which commands wait ahead of the others for the global lock. Drives the
//! real executable, since the choice is made from its startup environment.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a broken fixture fails the test"
)]

use std::fs::{self, File};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

brokkr_test_scratch::declare!(SCRATCH, root = ".");

/// For a host under load.
const PATIENCE: Duration = Duration::from_mins(1);

struct Host {
    project: PathBuf,
    home: PathBuf,
    /// Another command's hold, as far as the waiters can tell.
    held: File,
}

impl Host {
    fn new() -> Self {
        let root = SCRATCH.dir("queue_first", "host");
        let (project, home) = (root.join("project"), root.join("home"));
        let state = home.join(".brokkr");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state)
            .unwrap();
        fs::create_dir(&project).unwrap();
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
        let already = self.queue().len();
        let mut command = self.brokkr(args);
        command.env(brokkr_child_env::QUEUE_FIRST_ENV, first);
        let waiter = Waiter(command.spawn().unwrap());
        let started = Instant::now();
        while self.queue().len() == already {
            assert!(started.elapsed() < PATIENCE, "{args:?} never queued");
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
    let host = Host::new();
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
