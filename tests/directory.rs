//! `brokkr -C DIR` acts as a brokkr started in DIR. Drives the real
//! executable, since the option moves the process before anything else reads
//! its directory or its arguments.

#![allow(clippy::unwrap_used, reason = "a broken fixture fails the test")]

use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

mod support;

brokkr_test_scratch::declare!(SCRATCH, root = ".");

/// A project with a checkout below it, and a caller who is in neither.
struct Host {
    root: PathBuf,
}

struct Ran {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Host {
    fn new(name: &str) -> Self {
        let root = SCRATCH.dir("directory", name).canonicalize().unwrap();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join("home/.brokkr"))
            .unwrap();
        fs::create_dir_all(root.join("project/checkout")).unwrap();
        fs::create_dir(root.join("caller")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(
            root.join("project/brokkr.toml"),
            "project = \"fixture\"\n[program.where]\ncommand = [\"/bin/pwd\", \"-P\"]\n\
             [[textlint]]\nname = \"no-todo\"\npattern = 'FIXME'\n\
             paths = [\"**/*.txt\"]\nmessage = \"finish it\"\n",
        )
        .unwrap();
        fs::write(root.join("project/a.txt"), "FIXME\n").unwrap();
        fs::write(root.join("project/b.rs"), "").expect("tracked source");
        for args in [
            &["init", "--quiet", "--template="][..],
            &["add", "a.txt", "b.rs"],
        ] {
            let mut git = Command::new("git");
            for name in brokkr_child_env::GIT_REPOSITORY_ENV {
                git.env_remove(name);
            }
            let git = git.args(args).current_dir(root.join("project")).status();
            assert!(git.unwrap().success());
        }
        Self { root }
    }

    /// Run brokkr from the caller's directory.
    fn brokkr(&self, args: &[&str]) -> Ran {
        let mut command = Command::new(env!("CARGO_BIN_EXE_brokkr"));
        command
            .args(args)
            .current_dir(self.root.join("caller"))
            .env("HOME", self.root.join("home"))
            .env("PWD", self.root.join("caller"))
            .stdin(Stdio::null());
        support::isolate(&mut command);
        let output = command.output().unwrap();
        Ran {
            status: output.status.code(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_str().unwrap().to_owned()
    }
}

#[test]
fn the_command_runs_in_the_named_directory() {
    let host = Host::new("runs_there");
    let checkout = host.path("project/checkout");
    // Each option is relative to the one before.
    let ran = host.brokkr(&[
        "-C",
        "../project",
        "-Ccheckout",
        "lock",
        "run",
        "--",
        "/bin/pwd",
        "-P",
    ]);
    assert_eq!(ran.status, Some(0), "{}", ran.stderr);
    assert_eq!(ran.stdout, format!("{checkout}\n"));
    let first = ran.stderr.lines().next().unwrap();
    assert_eq!(first, format!("[dir]     working in {checkout}"));

    // Asked without a shell, which would repair a stale PWD itself.
    let ran = host.brokkr(&["-C", &checkout, "lock", "run", "--", "printenv", "PWD"]);
    assert_eq!(ran.stdout, format!("{checkout}\n"), "{}", ran.stderr);

    // The configured name is still recognised, its config found one level up,
    // and a -C after it belongs to the program.
    let ran = host.brokkr(&["-C", &checkout, "run", "where"]);
    assert_eq!(ran.status, Some(0), "{}", ran.stderr);
    assert_eq!(ran.stdout, format!("{}\n", host.path("project")));
    let ran = host.brokkr(&["-C", &checkout, "run", "where", "-C", "x"]);
    assert_eq!(ran.status, Some(1), "{}", ran.stderr);

    // The record names the command as one typed there would be.
    let ran = host.brokkr(&["history", "--project", "fixture"]);
    assert_eq!(ran.status, Some(0), "{}", ran.stderr);
    assert!(
        ran.stdout.contains("  \"run\" \"where\"\n"),
        "{}",
        ran.stdout
    );
    assert!(!ran.stdout.contains("../project"), "{}", ran.stdout);
    assert!(!ran.stderr.contains("[dir]"), "{}", ran.stderr);
}

#[test]
fn the_checkout_keeps_only_the_failed_check_and_no_private_argument() {
    let host = Host::new("recording");
    let project = host.root.join("project");
    fs::write(project.join("brokkr.toml"), "project='fixture'\n[test]\n")
        .expect("recording fixture");
    // Make a tracked input unreadable before the planner validates the profile.
    fs::remove_file(project.join("b.rs")).expect("recording fixture");
    std::os::unix::fs::symlink("b.rs", project.join("b.rs")).expect("recording fixture");
    let ran = host.brokkr(&["-C", "../project", "check", "--profile", "private_marker"]);
    assert_eq!(ran.status, Some(1));
    assert!(ran.stdout.contains("gremlins"), "{}", ran.stdout);
    assert_eq!(
        host.brokkr(&["-C", "../project", "man", "profiling"])
            .status,
        Some(0)
    );
    let show = host.brokkr(&["-C", "../project", "profiling", "show", "--json"]);
    assert_eq!(show.status, Some(0), "{}", show.stderr);
    let report: serde_json::Value = serde_json::from_str(&show.stdout).expect("recording fixture");
    assert_eq!(report["command"], "check");
    assert_eq!(report["exit"], 1);
    assert!(!show.stdout.contains("private_marker"));
}

/// The early pass is a process of its own, which gets the same directory and
/// arguments.
#[test]
fn check_judges_the_named_checkout() {
    let host = Host::new("check");
    let ran = host.brokkr(&["-C", "../project", "check", "--textlint", "no-todo"]);
    assert_eq!(ran.status, Some(1), "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("a.txt:1"), "{}", ran.stdout);
    assert!(!ran.stdout.contains("[dir]"), "{}", ran.stdout);
    assert!(!host.root.join("caller/.brokkr").exists());
}

#[test]
fn a_directory_that_cannot_be_entered_stops_the_command() {
    let host = Host::new("missing");
    let ran = host.brokkr(&["-C", "../project", "-C", "gone", "man"]);
    assert_eq!(ran.status, Some(1), "{}", ran.stderr);
    let why = "-C: cannot enter ../project/gone: No such file or directory";
    assert!(
        format!("{}{}", ran.stdout, ran.stderr).contains(why),
        "{}{}",
        ran.stdout,
        ran.stderr
    );

    // The whole prefix is taken, so the command is still known: `lock run`
    // keeps its own status and wording.
    let ran = host.brokkr(&["-C", "gone", "-C", "/", "lock", "run", "--", "true"]);
    assert_eq!(ran.status, Some(125), "{}", ran.stderr);
    let why = "lock run: the command did not start: -C: cannot enter gone:";
    assert!(ran.stderr.contains(why), "{}", ran.stderr);

    // An unset shell variable is not the current directory.
    assert_eq!(host.brokkr(&["-C", "", "man"]).status, Some(1));
    // A missing value and an option after the command are clap's to refuse.
    assert_eq!(host.brokkr(&["-C"]).status, Some(2));
    assert_eq!(host.brokkr(&["man", "-C", "/"]).status, Some(2));
    // Help needs no directory.
    let ran = host.brokkr(&["-C", "gone", "--help"]);
    assert_eq!(ran.status, Some(0), "{}", ran.stderr);
    assert!(ran.stdout.contains("-C <DIR>"), "{}", ran.stdout);
}

#[test]
fn the_version_flag_is_recognised_behind_a_directory() {
    let host = Host::new("version");
    let ran = host.brokkr(&["-C", "../project", "--version"]);
    assert_eq!(ran.status, Some(0), "{}", ran.stderr);
    // Only brokkr's own banner has this line; clap's would not.
    assert!(ran.stdout.contains("\nlocal:"), "{}", ran.stdout);
    for args in [
        &["-C", "gone", "--version"][..],
        &["-C", "gone", "-V", "check"],
    ] {
        let ran = host.brokkr(args);
        assert_eq!(ran.status, Some(1), "{args:?} {}", ran.stdout);
    }
    // A private entry point is not reachable behind the option.
    let ran = host.brokkr(&["-C", "/", "--brokkr-early-check", "1", "check"]);
    assert_eq!(ran.status, Some(2), "{}", ran.stderr);
}

#[test]
fn env_reports_the_host_beyond_the_config_search_depth() {
    let host = Host::new("env_absent");
    fs::create_dir(host.root.join("project/checkout/deeper")).unwrap();
    let dir = "../project/checkout/deeper";
    for args in [vec!["env"], vec!["-C", dir, "env", "--hash"]] {
        let ran = host.brokkr(&args);
        assert_eq!(ran.status, Some(0), "{}", ran.stderr);
        assert!(
            ran.stdout
                .lines()
                .any(|line| line == "project cfg: none found")
        );
        for row in [
            "hostname:",
            "kernel:",
            "cpu:",
            "tools:       cargo ",
            "fstrim:",
            "state:",
        ] {
            assert!(
                ran.stdout.lines().any(|line| line.starts_with(row)),
                "{row} in {}",
                ran.stdout
            );
        }
        for row in ["user cfg:", "drives:", "storage:", "datasets:"] {
            assert!(!ran.stdout.contains(row), "{}", ran.stdout);
        }
        assert!(!ran.stderr.contains("target storage"), "{}", ran.stderr);
    }
    assert!(!host.root.join("caller/.brokkr").exists());
    let defaults = host.brokkr(&["env", "--policies"]);
    assert_eq!(defaults.status, Some(0), "{}", defaults.stderr);
    assert!(defaults.stdout.starts_with("| Policy |"));
    assert!(!defaults.stdout.contains("## Effective values"));
    let effective = host.brokkr(&["env", "--policies", "--effective"]);
    assert_eq!(effective.status, Some(0), "{}", effective.stderr);
    let extra = effective.stdout.strip_prefix(&defaults.stdout).unwrap();
    assert!(extra.contains("project cfg: none found"));
    assert!(extra.contains("Default parallel test budget"));
    assert!(!extra.contains("Retained worktrees"));
}

#[test]
fn env_fails_when_the_selected_config_cannot_load() {
    let host = Host::new("env_invalid");
    fs::write(host.root.join("project/brokkr.toml"), "project = [").unwrap();
    for flags in [
        &[][..],
        &["--hash"],
        &["--policies"],
        &["--policies", "--effective"],
    ] {
        let mut args = vec!["-C", "../project/checkout", "env"];
        args.extend_from_slice(flags);
        let ran = host.brokkr(&args);
        assert_eq!(ran.status, Some(1), "{}", ran.stderr);
        assert!(ran.stderr.contains("brokkr.toml"), "{}", ran.stderr);
        assert!(ran.stdout.is_empty(), "{}", ran.stdout);
    }
}
