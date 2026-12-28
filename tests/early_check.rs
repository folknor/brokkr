//! `brokkr check` against a lock someone else holds: what its early pass
//! rejects without queueing, which textlint selection it answers, and what it
//! leaves for the locked run. Drives the real executable, since the pass is a
//! process of its own.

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
    held: File,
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
            held,
        }
    }

    /// Run `brokkr check` until it exits or queues. Its stdout, and its exit
    /// status if it did not queue.
    fn check(&self, args: &[&str]) -> (String, Option<i32>) {
        self.check_past(args, None)
    }

    /// The same, but a check that queues is let through after `at_queue`.
    fn check_past(&self, args: &[&str], at_queue: Option<&dyn Fn()>) -> (String, Option<i32>) {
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
                        if let Some(act) = at_queue {
                            act();
                            self.held.unlock().unwrap();
                            continue;
                        }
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
        // A signal leaves no exit code either.
        assert!(stdout.contains(WAITING), "{stdout}");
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

    // Its config is the user-wide one, and is refused as early as a project's.
    let broken = unconfigured("user_rule_broken", &[]);
    fs::write(broken.home.join(".config/brokkr/brokkr.toml"), "a = @").unwrap();
    let (stdout, status) = broken.check(&[]);
    assert_eq!(status, Some(1), "{stdout}");
    assert!(!broken.project.join(".brokkr").exists());

    let fixture = unconfigured("user_rule_state", &[]);
    let state = fixture.project.join(".brokkr");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("old.txt"), "FIXME\n").unwrap();
    fixture.queues(&[]);
}

/// The locked run judges by the config read before the wait.
#[test]
fn an_edit_of_the_user_config_during_the_wait_is_for_the_next_run() {
    let files = [("a.md", "a \u{2014} b\n"), ("a.txt", "FIXME\n")];
    let fixture = Fixture::new("user_rule_edited", "", &files);
    fs::remove_file(fixture.project.join("brokkr.toml")).unwrap();
    let config = fixture.home.join(".config/brokkr");
    fs::create_dir_all(&config).unwrap();
    let config = config.join("brokkr.toml");
    fs::write(&config, NO_TODO).unwrap();
    let edit = || fs::write(&config, "a = @").unwrap();
    let (stdout, status) = fixture.check_past(&[], Some(&edit));
    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains(WAITING), "{stdout}");
    assert!(stdout.contains("[no-todo] finish it"), "{stdout}");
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

/// `brokkr.toml` as a repair that died right after its first marker byte
/// leaves it, with the backup that repair saved.
#[test]
fn a_config_with_an_unfinished_repair_is_read_and_then_repaired() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let fixture = Fixture::new("config_repair", "# a \u{2014} b\n", &[]);
    let path = fixture.project.join("brokkr.toml");
    let original = fs::read_to_string(&path).unwrap();
    let fixed = original.replace('\u{2014}', "-");
    let torn = format!("{original}\0");
    fs::write(&path, &torn).unwrap();

    let name = path.canonicalize().unwrap();
    let name = name.as_os_str().as_bytes();
    let backup = [
        &(original.len() as u64).to_le_bytes()[..],
        &(name.len() as u64).to_le_bytes()[..],
        name,
        original.as_bytes(),
        fixed.as_bytes(),
    ]
    .concat();
    let meta = fs::metadata(&path).unwrap();
    let mut key = format!("{}-{}", meta.dev(), meta.ino());
    if let Ok(created) = meta.created() {
        let age = created.duration_since(std::time::UNIX_EPOCH).unwrap();
        key.push_str(&format!("-{}", age.as_nanos()));
    }
    let repairs = fixture.home.join(".brokkr/repairs");
    fs::create_dir(&repairs).unwrap();
    let saved = repairs.join(key);
    fs::write(&saved, &backup).unwrap();

    let stdout = fixture.queues(&[]);
    assert!(
        stdout.contains("brokkr.toml has gremlins to rewrite"),
        "{stdout}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), torn);
    assert_eq!(fs::read(&saved).unwrap(), backup);

    // This tree has nothing to build, so only the repair is judged.
    fixture.held.unlock().unwrap();
    let (stdout, _) = fixture.check(&[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), fixed, "{stdout}");
    assert!(!saved.exists());
}

const SELECT: &[&str] = &["--textlint", "no-todo"];

#[test]
fn a_textlint_selection_is_answered_without_the_lock() {
    // The code file is uncommitted, as it is for someone working on a rule.
    let code = ("a.rs", "fn main() {}\n");
    let passing = Fixture::new("selection_passes", NO_TODO, &[("a.txt", "done\n"), code]);
    let (stdout, status) = passing.check(SELECT);
    assert_eq!(status, Some(0), "{stdout}");
    assert!(stdout.contains("textlint: ok (1 rule, 1 file)"), "{stdout}");
    assert!(stdout.contains("selection passed"), "{stdout}");
    assert!(!passing.project.join(".brokkr").exists());

    let failing = Fixture::new("selection_fails", NO_TODO, &[("a.txt", "FIXME\n"), code]);
    let (stdout, status) = failing.check(SELECT);
    assert_eq!(status, Some(1), "{stdout}");
    assert_eq!(stdout.matches("[no-todo] finish it").count(), 1, "{stdout}");
    assert!(!stdout.contains("selection passed"), "{stdout}");
    assert!(!failing.project.join(".brokkr").exists());
}

#[test]
fn a_selection_that_names_a_script_takes_the_lock() {
    let config = format!(
        "{NO_TODO}[[script_check]]\nname = \"gate\"\ncommand = \"echo fine\"\nexpect = \"fine\"\n"
    );
    let fixture = Fixture::new("selection_script", &config, &[("a.txt", "FIXME\n")]);
    fixture.queues(&["--script", "gate"]);
    let both = fixture.queues(&["--textlint", "no-todo", "--script", "gate"]);
    assert!(!both.contains("finish it"), "{both}");
}

#[test]
fn a_name_no_entry_has_never_waits() {
    let fixture = Fixture::new("selection_typo", NO_TODO, &[]);
    for flag in ["--textlint", "--script"] {
        let (stdout, status) = fixture.check(&[flag, "no-tood"]);
        assert_eq!(status, Some(1), "{stdout}");
        assert!(stdout.contains("no-tood"), "{stdout}");
    }
}

/// The holder can be a brokkr working in this same checkout.
#[test]
fn a_checkout_brokkr_is_editing_is_not_judged() {
    let aside = ("rust-toolchain.toml.brokkr-disabled", "[toolchain]\n");
    let fixture = Fixture::new("standing_edit", NO_TODO, &[("a.txt", "FIXME\n"), aside]);
    for args in [&[][..], SELECT] {
        let stdout = fixture.queues(args);
        assert!(stdout.contains("brokkr's own edits stand"), "{stdout}");
        assert!(!stdout.contains("finish it"), "{stdout}");
    }
}

/// Cargo would read a pin the locked run hides, so only a rule that needs
/// Cargo waits.
#[test]
fn a_rule_that_asks_cargo_waits_where_the_pin_would_be_hidden() {
    let config = format!(
        "disable_toolchain = true\n{NO_TODO}[[textlint]]\nname = \"scoped\"\npattern = 'FIXME'\n\
         paths = [\"**/*.rs\"]\nmessage = \"finish it\"\ntest_code = \"skip\"\n"
    );
    let files = [
        ("a.txt", "done\n"),
        ("a.rs", "// FIXME\n"),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        (
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.0.0\"\n[lib]\npath = \"a.rs\"\n",
        ),
    ];
    let fixture = Fixture::new("selection_probe", &config, &files);
    let (stdout, status) = fixture.check(SELECT);
    assert_eq!(status, Some(0), "{stdout}");
    // The other rule has a finding now. It must not show before the wait.
    fs::write(fixture.project.join("a.txt"), "FIXME\n").unwrap();
    let stdout = fixture.queues(&["--textlint", "no-todo,scoped"]);
    assert!(stdout.contains("cargo can't be asked yet"), "{stdout}");
    assert!(stdout.contains("disable_toolchain"), "{stdout}");
    assert!(!stdout.contains("finish it"), "{stdout}");
}

/// State brokkr keeps out of Git's sight is in nobody's way. State that Git
/// lists is, even with a marker, since a locked run writes there.
#[test]
fn only_state_that_git_lists_defers_a_selection() {
    let state = |name: &str, marker: &str| {
        let fixture = Fixture::new(name, NO_TODO, &[("a.txt", "done\n")]);
        let dir = fixture.project.join(".brokkr");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(".gitignore"), marker).unwrap();
        fs::write(dir.join("old.txt"), "FIXME\n").unwrap();
        fixture
    };
    let (stdout, status) = state("hidden_state", "*\n").check(SELECT);
    assert_eq!(status, Some(0), "{stdout}");
    let stdout = state("listed_state", "").queues(SELECT);
    assert!(stdout.contains("Git lists brokkr's own state"), "{stdout}");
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
