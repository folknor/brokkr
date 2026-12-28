//! `brokkr check` against a lock someone else holds: what its early pass
//! rejects without queueing, and what it leaves for the locked run. Drives the
//! real executable, since the pass is a process of its own.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a broken fixture fails the test"
)]

use std::fs::{self, File};
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

brokkr_test_scratch::declare!(SCRATCH, root = ".");

const WAITING: &str = "waiting for the brokkr lock";

/// Past the pass's own ceiling, for a host under load.
const PATIENCE: Duration = Duration::from_mins(1);

struct Fixture {
    project: PathBuf,
    home: PathBuf,
    /// Another command's hold, as far as the check can tell.
    _held: File,
}

impl Fixture {
    fn new(name: &str, config: &str, files: &[(&str, &str)]) -> Self {
        let root = SCRATCH.dir("early_check", name);
        let (project, home) = (root.join("project"), root.join("home"));
        let state = home.join(".brokkr");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state)
            .unwrap();
        fs::create_dir(&project).unwrap();
        let git = Command::new("git")
            .args(["init", "--quiet", "--template="])
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(git.success());
        fs::write(
            project.join("brokkr.toml"),
            format!("project = \"fixture\"\n{config}"),
        )
        .unwrap();
        for (path, text) in files {
            fs::write(project.join(path), text).unwrap();
        }
        let held = File::create(state.join("brokkr.lock")).unwrap();
        held.lock().unwrap();
        Self {
            project,
            home,
            _held: held,
        }
    }

    /// Run `brokkr check` until it exits or queues. Its stdout, and its exit
    /// status if it did not queue.
    fn check(&self, args: &[&str]) -> (String, Option<i32>) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_brokkr"));
        command
            .arg("check")
            .args(args)
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // This test runs under a brokkr of its own, whose hold and lease the
        // fixture's brokkr must not take for an ancestor's.
        for (name, _) in std::env::vars_os() {
            let name_text = name.to_string_lossy();
            if name_text.starts_with("BROKKR_") || name_text.starts_with("XDG_") {
                command.env_remove(&name);
            }
        }
        let mut child = command.spawn().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut seen = String::new();
        let mut queued = false;
        let ended = loop {
            match lines.recv_timeout(PATIENCE) {
                Ok(line) => {
                    seen.push_str(&line);
                    seen.push('\n');
                    if line.contains(WAITING) {
                        queued = true;
                        break true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break true,
                Err(mpsc::RecvTimeoutError::Timeout) => break false,
            }
        };
        if queued || !ended {
            child.kill().unwrap();
        }
        let status = child.wait().unwrap();
        drop(lines);
        reader.join().unwrap();
        assert!(ended, "neither queued nor exited:\n{seen}");
        (seen, if queued { None } else { status.code() })
    }

    /// The check must fail without queueing, blame `phase` and leave no
    /// project state behind.
    fn rejects(&self, phase: &str, shown: &str) {
        let (stdout, status) = self.check(&["--json"]);
        assert_eq!(status, Some(1), "{stdout}");
        assert!(stdout.contains(shown), "{stdout}");
        assert!(
            stdout.contains("stopped before queueing for the lock"),
            "{stdout}"
        );
        let trailers: Vec<&str> = stdout.lines().filter(|l| l.starts_with('{')).collect();
        let [trailer] = trailers[..] else {
            panic!("expected one trailer:\n{stdout}");
        };
        assert_eq!(stdout.lines().last(), Some(trailer), "{stdout}");
        assert!(
            trailer.contains(&format!("\"failed_phase\":\"{phase}\"")),
            "{trailer}"
        );
        assert!(!self.project.join(".brokkr").exists());
    }

    fn queues(&self, args: &[&str]) -> String {
        let (stdout, status) = self.check(args);
        assert_eq!(status, None, "{stdout}");
        assert!(!stdout.contains("a brokkr bug"), "{stdout}");
        stdout
    }
}

const NO_TODO: &str = "[[textlint]]\nname = \"no-todo\"\npattern = 'FIXME'\n\
                       paths = [\"**/*.txt\"]\nmessage = \"finish it\"\n";

#[test]
fn a_finding_ends_the_check_before_it_queues() {
    Fixture::new("textlint", NO_TODO, &[("a.txt", "FIXME\n")]).rejects("textlint", "a.txt");
    // Bytes no repair can fix, so there is nothing to wait for.
    Fixture::new(
        "gremlins",
        "[gremlins]\nban = [\"U+0021\"]\n",
        &[("a.md", "stop!\n")],
    )
    .rejects("gremlins", "a.md");
    Fixture::new(
        "header",
        "[header]\npaths = [\"*.txt\"]\npattern = \"Copyright\"\n",
        &[("a.txt", "none\n")],
    )
    .rejects("header", "a.txt");
}

#[test]
fn a_read_only_script_is_judged_and_a_writer_waits() {
    let script = |writes: bool| {
        format!(
            "[[script_check]]\nname = \"gate\"\ncommand = \"echo broken\"\n\
             expect = \"fine\"\nwrites = {writes}\n"
        )
    };
    Fixture::new("script", &script(false), &[]).rejects("script_check", "broken");
    Fixture::new("script_writer", &script(true), &[]).queues(&[]);
}

#[test]
fn a_background_writer_keeps_every_script_out() {
    let config = "[[script_check]]\nname = \"gate\"\ncommand = \"echo broken\"\n\
                  expect = \"fine\"\n\
                  [[script_check]]\nname = \"slow\"\ncommand = \"true\"\n\
                  expect = \"fine\"\nstage = \"background\"\nwrites = true\n";
    Fixture::new("background_writer", config, &[]).queues(&[]);
}

#[test]
fn state_git_does_not_ignore_yet_is_not_judged() {
    let fixture = Fixture::new("visible_state", NO_TODO, &[]);
    let state = fixture.project.join(".brokkr");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("old.txt"), "FIXME\n").unwrap();
    fixture.queues(&[]);
}

/// Without a `brokkr.toml` the user-wide rules still run, over the same files.
#[test]
fn an_unconfigured_checkout_follows_the_same_rule() {
    let unconfigured = |name: &str, files: &[(&str, &str)]| {
        let fixture = Fixture::new(name, "", files);
        fs::remove_file(fixture.project.join("brokkr.toml")).unwrap();
        let config = fixture.home.join(".config/brokkr");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("brokkr.toml"), NO_TODO).unwrap();
        fixture
    };
    unconfigured("user_rule", &[("a.txt", "FIXME\n")]).rejects("textlint", "a.txt");

    let fixture = unconfigured("user_rule_state", &[]);
    let state = fixture.project.join(".brokkr");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("old.txt"), "FIXME\n").unwrap();
    fixture.queues(&[]);
}

#[test]
fn a_tree_that_needs_a_repair_is_left_alone_until_the_lock() {
    let fixture = Fixture::new(
        "repair",
        NO_TODO,
        &[("a.md", "a \u{2014} b\n"), ("a.txt", "FIXME\n")],
    );
    let stdout = fixture.queues(&[]);
    assert!(stdout.contains("a.md has gremlins to rewrite"), "{stdout}");
    assert_eq!(
        fs::read_to_string(fixture.project.join("a.md")).unwrap(),
        "a \u{2014} b\n"
    );
}

#[test]
fn a_clean_tree_and_a_skipped_phase_queue() {
    Fixture::new("clean", NO_TODO, &[("a.txt", "done\n")]).queues(&[]);
    let skipping = format!(
        "{NO_TODO}[[check]]\nname = \"all\"\n\
         [test.profiles.quiet]\nsweeps = [\"all\"]\ncertifies = \"partial\"\nskip_phases = [\"textlint\"]\n"
    );
    Fixture::new("skipped", &skipping, &[("a.txt", "FIXME\n")]).queues(&["--profile", "quiet"]);
}
