//! `brokkr check` against a lock someone else holds: what its early pass
//! rejects without queueing, which selection it answers, and what it leaves for the locked run. Drives the real executable, since the pass is a
//! process of its own.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a broken fixture fails the test"
)]

use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod support;

brokkr_test_scratch::declare!(SCRATCH, root = ".");

const WAITING: &str = "waiting for the brokkr lock";

/// Past the pass's own ceiling, for a host under load.
const PATIENCE: Duration = Duration::from_secs(15);

struct Fixture {
    project: PathBuf,
    home: PathBuf,
    /// Another command's hold, as far as the check can tell.
    held: File,
    /// Whether its checks ask to go ahead of the ordinary waiters.
    first: bool,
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
            first: false,
        }
    }

    /// Run `brokkr check` until it exits or queues. Its stdout, and its exit
    /// status if it did not queue.
    fn check(&self, args: &[&str]) -> (String, Option<i32>) {
        self.check_past(args, None)
    }

    /// The same, but a check that queues is let through after `at_queue`.
    fn check_past(&self, args: &[&str], at_queue: Option<&dyn Fn()>) -> (String, Option<i32>) {
        let stderr = self.home.join("check.stderr");
        let mut command = Command::new(env!("CARGO_BIN_EXE_brokkr"));
        command
            .arg("check")
            .args(args)
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(File::create(&stderr).unwrap());
        support::isolate(&mut command);
        if self.first {
            command.env(brokkr_child_env::QUEUE_FIRST_ENV, "1");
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
        let deadline = Instant::now() + PATIENCE;
        let ended = loop {
            match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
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
        assert!(
            ended,
            "neither queued nor exited:\n{seen}{}",
            fs::read_to_string(stderr).unwrap()
        );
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

    fn fifo(&self, name: &str) {
        let made = Command::new("mkfifo")
            .arg(self.project.join(name))
            .status()
            .unwrap();
        assert!(made.success());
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

/// With the lock free, a check that goes first has nobody to wait for.
#[test]
fn a_check_that_goes_first_does_not_count_the_ordinary_waiters() {
    let mut fixture = Fixture::new("goes_first", NO_TODO, &[("a.txt", "FIXME\n")]);
    let queue = fixture.home.join(".brokkr/queue");
    fs::DirBuilder::new().mode(0o700).create(&queue).unwrap();
    let token = "0123456789abcdef0123456789abcdef";
    let waiter = File::create(queue.join(format!("{token}.queued"))).unwrap();
    waiter.set_len(8).unwrap();
    waiter.lock().unwrap();
    fs::write(queue.join("order"), format!("1 0\n1 {token}\n")).unwrap();
    fixture.held.unlock().unwrap();

    let early = "stopped before queueing for the lock";
    let (stdout, status) = fixture.check(&[]);
    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains(early), "{stdout}");

    fixture.first = true;
    let (stdout, status) = fixture.check(&[]);
    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains("finish it"), "{stdout}");
    assert!(!stdout.contains(early), "{stdout}");
    assert!(!stdout.contains(WAITING), "{stdout}");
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

const MIXED: &str = r#"
[[check]]
name = "engine"
resolve = "group"
packages = ["app"]
harness = "nextest"
[[check]]
name = "serial"
resolve = "group"
packages = ["lib"]
"#;

#[test]
fn nextest_refuses_libtest_args_before_queueing() {
    let fixture = Fixture::new("nextest_args", MIXED, &[]);
    for args in [
        &["--", "--", "name"][..],
        &["-p", "app", "--", "--bin", "app", "--", "name"],
    ] {
        let (stdout, status) = fixture.check(args);
        assert!(status.is_some_and(|code| code != 0), "{stdout}");
        assert!(!stdout.contains(WAITING), "{stdout}");
        assert!(stdout.contains("brokkr test -p PKG NAME"), "{stdout}");
        assert!(stdout.contains("every selected sweep"), "{stdout}");
    }
}

#[test]
fn libtest_args_outside_nextest_still_queue() {
    let fixture = Fixture::new("libtest_args", MIXED, &[]);
    fixture.queues(&["-p", "lib", "--", "--", "name"]);
    fixture.queues(&["--no-default-features", "--", "--", "name"]);
}

#[test]
fn nextest_accepts_a_name_or_an_empty_tail() {
    let fixture = Fixture::new("nextest_name", MIXED, &[]);
    fixture.queues(&["--", "--bin", "app", "name"]);
    fixture.queues(&["--", "--"]);
}

/// `brokkr.toml` as a repair that died right after its first marker byte
/// leaves it, with the backup that repair saved.
#[test]
fn a_config_with_an_unfinished_repair_is_read_and_then_repaired() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let config = format!("# a \u{2014} b\n{NO_TODO}");
    let files = [("a.txt", "FIXME\n")];
    let fixture = Fixture::new("config_repair", &config, &files);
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

    // The locked run must reach textlint after repair and stop before builds.
    fixture.held.unlock().unwrap();
    let (stdout, status) = fixture.check(&[]);
    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains("[no-todo] finish it"), "{stdout}");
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

/// One `[[script_check]]` that passes when `command` prints "fine".
fn script(name: &str, command: &str, rest: &str) -> String {
    format!(
        "[[script_check]]\nname = \"{name}\"\ncommand = '{command}'\nexpect = \"fine\"\n{rest}\n"
    )
}

#[test]
fn selected_scripts_can_run_without_a_complete_inventory() {
    let fixture = Fixture::new("script_inventory", &script("gate", "echo fine", ""), &[]);
    fixture.held.unlock().unwrap();
    std::os::unix::fs::symlink("loop", fixture.project.join("loop")).unwrap();
    let check = || {
        let (stdout, status) = fixture.check(&["--script", "gate"]);
        assert_eq!(status, Some(0), "{stdout}");
    };
    check();
    fs::rename(fixture.project.join(".git"), fixture.home.join("git")).unwrap();
    check();
    fs::write(fixture.home.join(".brokkr/repairs"), "not a directory").unwrap();
    let (stdout, status) = fixture.check(&["--script", "gate"]);
    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains("cannot verify script inputs"), "{stdout}");
}

#[test]
fn a_selection_of_scripts_is_answered_without_the_lock() {
    let config = [
        NO_TODO,
        &script("gate", "echo note: half; echo fine", "note = \"note:\""),
        &script("broken", "echo wrong", ""),
        &script(
            "late",
            "echo fine",
            "stage = \"post-test\"\nneeds_lock = false",
        ),
    ]
    .concat();
    let fixture = Fixture::new("selection_scripts", &config, &[("a.txt", "done\n")]);
    let (stdout, status) = fixture.check(&["--script", "gate,late"]);
    assert_eq!(status, Some(0), "{stdout}");
    assert!(
        stdout.contains("script-check: gate: note: half"),
        "{stdout}"
    );
    assert!(stdout.contains("script-check: ok (2 checks)"), "{stdout}");
    assert!(stdout.contains("selection passed"), "{stdout}");
    assert!(!stdout.contains("textlint"), "{stdout}");

    let (stdout, status) = fixture.check(&["--script", "gate,broken"]);
    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains("script-check: 1 of 2 ok"), "{stdout}");
    assert_eq!(
        stdout.matches("broken: stdout did not").count(),
        1,
        "{stdout}"
    );
    assert!(!stdout.contains("selection passed"), "{stdout}");

    // Both halves are reported, also when the first one fails.
    fs::write(fixture.project.join("a.txt"), "FIXME\n").unwrap();
    let both = ["--textlint", "no-todo", "--script", "broken"];
    let (stdout, status) = fixture.check(&both);
    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains("[no-todo] finish it"), "{stdout}");
    assert!(stdout.contains("broken: stdout did not"), "{stdout}");
    assert!(!fixture.project.join(".brokkr").exists());
}

/// One entry that needs the lock takes the whole selection with it.
#[test]
fn a_script_that_needs_the_lock_queues_its_selection() {
    let config = [
        NO_TODO,
        // Would be the reason given, had it run.
        &script("gate", "kill -TERM $$", ""),
        &script("writer", "echo fine", "writes = true"),
        &script("staged", "echo fine", "stage = \"background\""),
        &script("marked", "echo fine", "needs_lock = true"),
    ]
    .concat();
    let fixture = Fixture::new("selection_locked", &config, &[("a.txt", "FIXME\n")]);
    for (name, why) in [
        ("writer", "script-check \"writer\" can write files"),
        ("staged", "script-check \"staged\" needs the lock"),
        ("marked", "script-check \"marked\" needs the lock"),
    ] {
        let names = format!("gate,{name}");
        let stdout = fixture.queues(&["--textlint", "no-todo", "--script", &names]);
        assert!(stdout.contains(why), "{stdout}");
        assert!(!stdout.contains("finish it"), "{stdout}");
    }
}

/// Out of an ordinary early pass too, where only a writer holds back the
/// entries after it.
#[test]
fn an_entry_that_needs_the_lock_is_left_out_of_an_ordinary_pass() {
    let marked = script("marked", "echo wrong", "needs_lock = true");
    Fixture::new("marked_script", &marked, &[]).queues(&[]);
    let after = marked + &script("gate", "echo broken", "");
    Fixture::new("after_marked_script", &after, &[]).rejects("script_check", "broken");
}

/// What an entry leaves running is gone before the next one starts, even if it
/// left the process group.
#[test]
fn a_script_run_early_leaves_nothing_to_the_next() {
    let config = [
        script(
            "first",
            // The substitution ends once sleep runs, in a session of its own.
            "exec 9< a.txt; flock 9; \
             x=$(setsid sh -c \"exec sleep 60 > /dev/null 2>&1\" &); echo fine",
            "",
        ),
        script("second", "exec 9< a.txt; flock -n 9 && echo fine", ""),
    ]
    .concat();
    let fixture = Fixture::new("script_leftover", &config, &[("a.txt", "done\n")]);
    let (stdout, status) = fixture.check(&["--script", "first,second"]);
    assert_eq!(status, Some(0), "{stdout}");
    assert!(stdout.contains("script-check: ok (2 checks)"), "{stdout}");
}

/// A command that prints `says` once [`queues_after_edit`] has made its edit.
fn edited_while_it_runs(says: &str) -> String {
    format!("read -r x < go; echo {says}")
}

/// Run a check that has to queue, and write `file` while its script runs.
fn queues_after_edit(fixture: &Fixture, args: &[&str], file: &str) -> String {
    fixture.fifo("go");
    let project = fixture.project.clone();
    let edited = project.join(file);
    let (send, done) = mpsc::channel();
    std::thread::spawn(move || {
        // Opens once the script has it open for reading, and only reading
        // works there under every restriction.
        let mut go = fs::File::options()
            .write(true)
            .open(project.join("go"))
            .unwrap();
        fs::write(edited, "changed\n").unwrap();
        go.write_all(b"\n").unwrap();
        send.send(()).ok();
    });
    let stdout = fixture.queues(args);
    // Bounded, since a script that never ran leaves the editor blocked.
    assert!(
        done.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the script did not run:\n{stdout}"
    );
    stdout
}

/// A script's own reads can't be seen, so any file of the project counts.
#[test]
fn a_file_that_changes_under_a_script_defers_its_verdict() {
    let files = [("a.txt", "done\n")];
    let passing = script("gate", &edited_while_it_runs("fine"), "");
    let fixture = Fixture::new("script_edit", &passing, &files);
    let stdout = queues_after_edit(&fixture, &["--script", "gate"], "a.txt");
    assert!(stdout.contains("a.txt changed during the run"), "{stdout}");

    let failing = script("gate", &edited_while_it_runs("broken"), "");
    let fixture = Fixture::new("script_edit_ordinary", &failing, &files);
    let stdout = queues_after_edit(&fixture, &[], "a.txt");
    assert!(stdout.contains("a.txt changed during the run"), "{stdout}");
    assert!(!stdout.contains("broken"), "{stdout}");
}

/// Git doesn't list the pin, so only the policy can notice it.
#[test]
fn a_pin_that_appears_under_a_script_defers_its_verdict() {
    let gate = script("gate", &edited_while_it_runs("fine"), "");
    let config = format!("disable_toolchain = true\n{gate}");
    let ignored = [(".gitignore", "rust-toolchain.toml\n")];
    let fixture = Fixture::new("script_pin_appears", &config, &ignored);
    let stdout = queues_after_edit(&fixture, &["--script", "gate"], "rust-toolchain.toml");
    assert!(stdout.contains("disable_toolchain"), "{stdout}");
}

#[test]
fn a_script_that_is_cut_off_leaves_the_whole_selection_to_the_lock() {
    let config = script("broken", "echo wrong", "") + &script("cut", "kill -TERM $$", "");
    let fixture = Fixture::new("script_cut_off", &config, &[]);
    let stdout = fixture.queues(&["--script", "broken,cut"]);
    assert!(stdout.contains("\"cut\" did not finish"), "{stdout}");
    assert!(!stdout.contains("did not match"), "{stdout}");
}

/// The reader can depend on what the writer before it writes.
#[test]
fn a_reader_after_a_writer_waits() {
    let config = script("writer", "echo fine", "writes = true") + &script("gate", "echo no", "");
    Fixture::new("reader_after_writer", &config, &[]).queues(&[]);
}

/// A script would see the pin that the locked run hides.
#[test]
fn a_script_waits_where_the_pin_would_be_hidden() {
    let config = format!(
        "disable_toolchain = true\n{}",
        script("gate", "echo fine", "")
    );
    let fixture = Fixture::new("script_pin", &config, &[]);
    // The policy alone changes nothing without a pin to hide.
    let (stdout, status) = fixture.check(&["--script", "gate"]);
    assert_eq!(status, Some(0), "{stdout}");
    fs::write(
        fixture.project.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"stable\"\n",
    )
    .unwrap();
    let stdout = fixture.queues(&["--script", "gate"]);
    assert!(stdout.contains("disable_toolchain"), "{stdout}");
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
            "[workspace]\n[package]\nname = \"fixture\"\nversion = \"0.0.0\"\n[lib]\npath = \"a.rs\"\n",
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
        "{NO_TODO}[[check]]\nname = \"all\"\nresolve = \"workspace\"\n\
         [test.profiles.quiet]\nsweeps = [\"all\"]\ncertifies = \"partial\"\nskip_phases = [\"textlint\"]\n"
    );
    Fixture::new("skipped", &skipping, &[("a.txt", "FIXME\n")]).queues(&["--profile", "quiet"]);
}

/// Git can add a file to the scan without a single working-tree write.
#[test]
fn early_scans_check_the_locked_index() {
    let fixture = Fixture::new(
        "index_change",
        NO_TODO,
        &[
            (".gitignore", "ignored.txt\n.brokkr/\n"),
            ("ignored.txt", "FIXME\n"),
        ],
    );
    let stage = || {
        let mut git = Command::new("git");
        for name in brokkr_child_env::GIT_REPOSITORY_ENV {
            git.env_remove(name);
        }
        assert!(
            git.current_dir(&fixture.project)
                .args(["add", "-f", "ignored.txt"])
                .status()
                .unwrap()
                .success()
        );
    };
    let (stdout, status) = fixture.check_past(&["--json"], Some(&stage));
    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains(WAITING), "{stdout}");
    assert!(stdout.contains("ignored.txt:1: [no-todo]"), "{stdout}");
    assert!(stdout.contains("\"failed_phase\":\"textlint\""), "{stdout}");
}
