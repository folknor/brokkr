//! Tree policies and stray reaping before a build. Drives the real
//! executable, since dispatch decides the order.

#![allow(clippy::unwrap_used, reason = "a broken fixture fails the test")]

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

mod support;

brokkr_test_scratch::declare!(SCRATCH, root = ".");

/// A crate two levels below anything that could hold a `brokkr.toml`.
fn checkout(name: &str) -> (PathBuf, PathBuf) {
    let root = SCRATCH
        .dir("tree_policy_order", name)
        .canonicalize()
        .unwrap();
    let home = root.join("home");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home.join(".brokkr"))
        .unwrap();
    let checkout = root.join("outer/checkout");
    fs::create_dir_all(checkout.join(".cargo")).unwrap();
    fs::create_dir(checkout.join("src")).unwrap();
    fs::write(checkout.join("src/lib.rs"), "").unwrap();
    fs::write(
        checkout.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n",
    )
    .unwrap();
    (home, checkout)
}

fn brokkr(home: &Path, checkout: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_brokkr"));
    command
        .args(args)
        .current_dir(checkout)
        .env("HOME", home)
        .stdin(Stdio::null());
    // rustup's default toolchain is the host's, not the fixture home's.
    if std::env::var_os("RUSTUP_HOME").is_none()
        && let Some(home) = std::env::home_dir()
    {
        command.env("RUSTUP_HOME", home.join(".rustup"));
    }
    support::isolate(&mut command);
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The `brokkr.toml` that asked for the edit can be gone by the time the next
/// command finds what a killed one left.
#[test]
fn an_interrupted_edit_is_recovered_without_a_config() {
    let (home, checkout) = checkout("recovery");
    let config = checkout.join(".cargo/config.toml");
    let aside = checkout.join(".cargo/config.toml.brokkr-original");
    let text = "[build]\ntarget-dir = \"elsewhere\"\n";

    // Without the lock, unless there is something to recover.
    fs::write(&aside, text).unwrap();
    let ran = brokkr(&home, &checkout, &["deps", "--metadata"])
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", stderr(&ran));
    let stdout = String::from_utf8_lossy(&ran.stdout);
    let target = checkout.join("elsewhere");
    assert!(stdout.contains(target.to_str().unwrap()), "{stdout}");
    assert_eq!(fs::read_to_string(&config).unwrap(), text);
    assert!(!aside.exists());

    // Under it. The crate has nothing to run, which is found out by asking
    // Cargo.
    fs::rename(&config, &aside).unwrap();
    let ran = brokkr(&home, &checkout, &["run", "absent"])
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(1), "{}", stderr(&ran));
    assert_eq!(fs::read_to_string(&config).unwrap(), text);
    assert!(!aside.exists());
}

/// A fresh hold checks the rustc guards before any policy applies, when
/// rustup would still see a pin the policy hides.
#[test]
fn taking_the_lock_asks_rustup_nothing() {
    let (home, checkout) = checkout("rustup");
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let rustup = bin.join("rustup");
    let asked = home.join("asked");
    let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", asked.display());
    fs::write(&rustup, script).unwrap();
    fs::set_permissions(&rustup, fs::Permissions::from_mode(0o755)).unwrap();
    // One file under both names is how the proxy is recognised.
    fs::hard_link(&rustup, bin.join("cargo")).unwrap();

    let ran = brokkr(&home, &checkout, &["lock", "run", "--", "/bin/true"])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", stderr(&ran));
    let asked = fs::read_to_string(&asked).unwrap_or_default();
    assert_eq!(asked, "");
}

/// A worktree's target directory lies under the live checkout's target root,
/// so Cargo is asked there, where the pin is not the one being hidden.
#[test]
fn a_worktree_run_does_not_ask_cargo_under_the_live_pin() {
    let (home, checkout) = checkout("live_pin");
    let pin = checkout.join("rust-toolchain.toml");
    // Cargo could not run under this pin.
    let channel = "[toolchain]\nchannel = \"brokkr-no-such-toolchain\"\n";
    fs::write(&pin, channel).unwrap();
    fs::write(
        checkout.join("brokkr.toml"),
        "project = \"sample\"\ndisable_toolchain = true\n",
    )
    .unwrap();
    fs::write(
        checkout.join(".gitignore"),
        "/target\n/.brokkr\nCargo.lock\n",
    )
    .unwrap();
    for args in [
        &["init", "--quiet", "--template="][..],
        &["add", "--force", "--all"],
        &[
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ],
    ] {
        let git = Command::new("git")
            .args(args)
            .current_dir(&checkout)
            .env("HOME", &home)
            .output()
            .unwrap();
        assert!(git.status.success(), "{}", stderr(&git));
    }

    // The crate has nothing to run, which is found out in the worktree.
    let ran = brokkr(&home, &checkout, &["run", "--commit", "HEAD", "absent"])
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(1), "{}", stderr(&ran));
    let slots = home.join(".brokkr/worktrees");
    let only = |dir: &Path| {
        let mut entries = fs::read_dir(dir).unwrap();
        let entry = entries.next().unwrap().unwrap().path();
        assert!(entries.next().is_none(), "{}", dir.display());
        entry
    };
    let slot = only(&only(&slots));
    let target = fs::read_link(slot.join(".brokkr-target")).unwrap();
    assert!(target.starts_with(checkout.join("target")), "{target:?}");
    assert_eq!(fs::read_to_string(&pin).unwrap(), channel);

    // A command started inside the worktree asks the same checkout.
    let inside = slot.join("checkout");
    let ran = brokkr(&home, &inside, &["deps", "--metadata"])
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", stderr(&ran));
    let stdout = String::from_utf8_lossy(&ran.stdout);
    assert!(stdout.contains(target.to_str().unwrap()), "{stdout}");
    assert_eq!(fs::read_to_string(&pin).unwrap(), channel);
    assert_eq!(
        fs::read_to_string(inside.join("rust-toolchain.toml")).unwrap(),
        channel
    );
}

const RUN: &[&str] = &["run", "--debug", "sample"];

struct Compile {
    project: PathBuf,
    other: PathBuf,
    target: PathBuf,
}

impl Compile {
    fn command(&self, home: &Path, args: &[&str]) -> Command {
        let mut cmd = brokkr(home, &self.project, args);
        cmd.env("CARGO_TARGET_DIR", &self.target)
            .env_remove("CARGO_BUILD_BUILD_DIR");
        cmd
    }

    /// Hold a real compile until released. A running program alone would
    /// miss the reaper's Cargo lock and build script checks.
    #[allow(clippy::panic, reason = "show the failed child output")]
    fn start(name: &str) -> (Self, std::process::Child) {
        use std::time::{Duration, Instant};

        let (home, project) = checkout(name);
        let other = home.with_file_name("other");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(other.join(".brokkr"))
            .unwrap();
        fs::write(project.join("brokkr.toml"), "project = \"sample\"\n").unwrap();
        fs::write(project.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(
            project.join("build.rs"),
            r#"
fn main() {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(12);
    std::fs::write("building", "").expect("signal build");
    while !std::path::Path::new("finish").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}
"#,
        )
        .unwrap();
        let target = home.with_file_name("shared");
        let fixture = Self {
            project,
            other,
            target,
        };
        let mut first = fixture
            .command(&home, RUN)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        while !fixture.project.join("building").exists()
            && first.try_wait().unwrap().is_none()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !fixture.project.join("building").exists() {
            if first.try_wait().unwrap().is_none() {
                first.kill().unwrap();
            }
            let failed = first.wait_with_output().unwrap();
            panic!("build script did not start: {failed:?}");
        }
        (fixture, first)
    }
}

#[test]
fn another_lock_cannot_reap_a_compile_or_clean_its_caches() {
    let (fixture, first) = Compile::start("shared_store");
    let leaf = fixture.target.join(".brokkr-targets/.unify-package");
    fs::create_dir_all(&leaf).unwrap();
    let marker = leaf.join(".brokkr-isolated-target");
    fs::write(&marker, "brokkr isolated target v1\n").unwrap();
    let second = fixture.command(&fixture.other, RUN).output().unwrap();
    let clean = fixture
        .command(&fixture.other, &["clean"])
        .output()
        .unwrap();
    fs::write(fixture.project.join("finish"), "").unwrap();
    let first = first.wait_with_output().unwrap();
    assert!(first.status.success(), "{first:?} {second:?} {clean:?}");
    for result in [second, clean] {
        assert!(!result.status.success(), "{result:?}");
        assert!(
            stderr(&result).contains("another brokkr lock")
                || String::from_utf8_lossy(&result.stdout).contains("another brokkr lock"),
            "{result:?}"
        );
    }
    assert!(marker.is_file());
    let retry = fixture
        .command(&fixture.other, &["clean"])
        .output()
        .unwrap();
    assert!(retry.status.success(), "{retry:?}");
    assert!(!leaf.exists());
}

#[test]
fn another_lock_reaps_the_compile_after_brokkr_dies() {
    let (fixture, mut first) = Compile::start("orphan_store");
    first.kill().unwrap();
    first.wait().unwrap();
    // Leave the first build script blocked. Only a newly started script
    // should finish, so remove the wait from the next build.
    fs::write(fixture.project.join("build.rs"), "fn main() {}").unwrap();
    let retry = fixture.command(&fixture.other, RUN).output().unwrap();
    assert!(retry.status.success(), "{retry:?}");
    assert!(
        String::from_utf8_lossy(&retry.stdout).contains("[strays]")
            || stderr(&retry).contains("[strays]"),
        "{retry:?}"
    );
}
