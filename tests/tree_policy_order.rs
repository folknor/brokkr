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
    command_in(
        Command::new(env!("CARGO_BIN_EXE_brokkr")),
        home,
        checkout,
        args,
    )
}

fn command_in(mut command: Command, home: &Path, checkout: &Path, args: &[&str]) -> Command {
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

use std::os::fd::{AsRawFd, FromRawFd};
use std::time::{Duration, Instant};

struct Compile {
    home: PathBuf,
    project: PathBuf,
    other: PathBuf,
    target: PathBuf,
    deadline: Instant,
}

struct Run {
    child: std::process::Child,
    log: PathBuf,
    deadline: Instant,
}

impl Run {
    fn output(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }

    fn until(&mut self, what: &str, mut ready: impl FnMut(u32) -> bool) {
        while !ready(self.child.id()) {
            assert!(
                self.child.try_wait().unwrap().is_none() && Instant::now() < self.deadline,
                "waiting for {what}: {}",
                self.output()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish(&mut self, success: bool) {
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert_eq!(status.success(), success, "{status}: {}", self.output());
                return;
            }
            assert!(
                Instant::now() < self.deadline,
                "timed out: {}",
                self.output()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.child.kill().ok();
        let until = Instant::now() + Duration::from_millis(500);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn has_open(pid: u32, path: &Path) -> bool {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
        .any(|entry| fs::read_link(entry.path()).is_ok_and(|link| link == path))
}

/// Pin the process before killing its parent. Poll also sees an exited
/// orphan whose new parent hasn't collected its status yet.
struct Process(fs::File);

impl Process {
    #[allow(
        clippy::print_stderr,
        reason = "identify the executable in the test log"
    )]
    fn open(pid: u32, name: &str) -> Self {
        // SAFETY: pidfd_open returns a new descriptor on success.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        assert!(fd >= 0);
        let file = unsafe { fs::File::from_raw_fd(i32::try_from(fd).unwrap()) };
        assert_eq!(
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .unwrap()
                .trim(),
            name
        );
        if name == "brokkr-cargo" {
            let exe = fs::read_link(format!("/proc/{pid}/exe")).unwrap();
            eprintln!("front end under test: {}", exe.display());
            assert!(
                fs::read_dir(format!("/proc/{pid}/fd"))
                    .unwrap()
                    .flatten()
                    .filter_map(|entry| fs::read_link(entry.path()).ok())
                    .any(|path| path.join("request.json").is_file()),
                "{} has no attempt descriptor",
                exe.display()
            );
        }
        let process = Self(file);
        assert!(process.alive());
        process
    }

    fn alive(&self) -> bool {
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll gets one writable row and a zero timeout.
        let result = unsafe { libc::poll(&mut poll, 1, 0) };
        assert!(result >= 0);
        result == 0
    }

    fn signal(&self, signal: i32) -> bool {
        // SAFETY: the owned descriptor names only this generation.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            ) == 0
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}

struct Build {
    holder: Run,
    front: Process,
    script: Process,
}

impl Build {
    fn orphan(&mut self) {
        self.holder.child.kill().unwrap();
        self.holder.finish(false);
        assert!(self.front.alive() && self.script.alive());
    }
}

impl Drop for Compile {
    fn drop(&mut self) {
        fs::write(self.project.join("finish"), "").ok();
    }
}

impl Compile {
    fn run(&self, home: &Path, name: &str, args: &[&str]) -> Run {
        self.spawn(brokkr(home, &self.project, args), name)
    }

    fn spawn(&self, mut command: Command, name: &str) -> Run {
        let log = self.project.join(name);
        let file = fs::File::create(&log).unwrap();
        let child = command
            .env("CARGO_TARGET_DIR", &self.target)
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env("WAIT_FOR_TEST", if name == "holder" { "yes" } else { "no" })
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap();
        Run {
            child,
            log,
            deadline: self.deadline,
        }
    }

    fn new(name: &str) -> Self {
        // One budget for startup, all contenders and exit. Leave time for
        // diagnostics and teardown before the harness's 20s watchdog.
        let deadline = Instant::now() + Duration::from_secs(16);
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
    println!("cargo:rerun-if-env-changed=WAIT_FOR_TEST");
    if std::path::Path::new("start-helper").exists() {
        use std::process::{Command, Stdio};
        // Let the launcher exit before the crash. A direct child of
        // the waiting script would be reaped with it by the host.
        let status = Command::new("/bin/sh")
            .args(["-c", "/usr/bin/sleep 30 & echo $! > helper"])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .status().unwrap();
        assert!(status.success());
        std::fs::remove_file("start-helper").unwrap();
    }
    if std::env::var("WAIT_FOR_TEST").unwrap() != "yes" { return; }
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let parent = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(1).unwrap();
    std::fs::write("ids", format!("{} {parent}", std::process::id())).unwrap();
    std::fs::rename("ids", "building").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !std::path::Path::new("finish").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}
"#,
        )
        .unwrap();
        let target = home.with_file_name("shared");
        Self {
            home,
            project,
            other,
            target,
            deadline,
        }
    }

    fn start(&self) -> Build {
        let mut holder = self.run(&self.home, "holder", RUN);
        let ready = self.project.join("building");
        holder.until("waiting script", |_| ready.exists());
        let ids = fs::read_to_string(ready).unwrap();
        let (script, front) = ids.split_once(' ').unwrap();
        Build {
            holder,
            front: Process::open(front.parse().unwrap(), "brokkr-cargo"),
            script: Process::open(script.parse().unwrap(), "build_script_bu"),
        }
    }

    fn recovered(&self, build: &Build, mut retry: Run) {
        retry.finish(true);
        while build.front.alive() || build.script.alive() {
            assert!(
                Instant::now() < self.deadline,
                "survivors front={} script={}: {}",
                build.front.alive(),
                build.script.alive(),
                retry.output()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!self.project.join("finish").exists());
        assert!(retry.output().contains("[strays]"), "{}", retry.output());
    }
}

#[test]
fn ordinary_build_and_plain_clean_recover_abandoned_targets() {
    let fixture = Compile::new("abandoned");
    let container = fixture.target.join(".brokkr-targets");
    // Listing another target for budgeting does not authorize a sweep there.
    let retired = fixture
        .home
        .with_file_name("old-target")
        .join(".brokkr-targets/.retire-11111111111111111111111111111111");
    fs::create_dir_all(&retired).unwrap();
    fs::write(
        retired.join(".brokkr-isolated-target"),
        format!("brokkr isolated target v2\n{}\0", fixture.other.display()),
    )
    .unwrap();
    fs::write(
        fixture.home.join(".brokkr/build-stores"),
        format!("{}\n", retired.with_file_name(".fixture-before").display()),
    )
    .unwrap();
    for (name, args) in [("normal", RUN), ("plain", &["clean"][..])] {
        let gone = fixture.project.join("vanished");
        fs::create_dir(&gone).unwrap();
        for (leaf, owner) in [
            (".fixture-gone", &gone),
            (".fixture-old", &fixture.other),
            (".retire-22222222222222222222222222222222", &fixture.other),
            (".fixture-legacy", &fixture.other),
        ] {
            let path = container.join(leaf);
            fs::create_dir_all(path.join("debug")).unwrap();
            let marker = path.join(".brokkr-isolated-target");
            let record = if leaf == ".fixture-legacy" {
                "brokkr isolated target v1\n".to_owned()
            } else {
                format!("brokkr isolated target v2\n{}\0", owner.display())
            };
            fs::write(&marker, record).unwrap();
            if leaf == ".fixture-old" {
                fs::File::open(marker)
                    .unwrap()
                    .set_modified(std::time::UNIX_EPOCH)
                    .unwrap();
            }
        }
        fs::remove_dir(gone).unwrap();
        fixture.run(&fixture.home, name, args).finish(true);
        assert_eq!(fs::read_dir(&container).unwrap().count(), 0);
        assert!(retired.exists());
    }
}

#[test]
fn isolated_disposal_runs_with_the_global_lock_free() {
    let fixture = Compile::new("slow_disposal");
    fixture.run(&fixture.home, "warm", RUN).finish(true);
    let container = fixture.target.join(".brokkr-targets");
    let leaf = container.join(".fixture-large");
    let payload = leaf.join("out");
    fs::create_dir_all(&payload).unwrap();
    fs::write(
        leaf.join(".brokkr-isolated-target"),
        "brokkr isolated target v1\n",
    )
    .unwrap();
    fs::File::create(payload.join("large"))
        .unwrap()
        .set_len(100_000_000_000)
        .unwrap();
    fs::set_permissions(&payload, fs::Permissions::from_mode(0o555)).unwrap();

    // Stall the command between unlocking and disposal. Keep the global
    // lock ourselves through exit, so a second acquisition would hang.
    let history = fixture.home.join(".local/share/brokkr/history.db");
    let db = rusqlite::Connection::open(&history).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut run = fixture.run(&fixture.home, "retry", RUN);
    run.until("history after retirement", |pid| {
        !leaf.exists() && has_open(pid, &history)
    });
    let lock = fs::File::open(fixture.home.join(".brokkr/brokkr.lock")).unwrap();
    lock.try_lock().unwrap();
    let retired = fs::read_dir(&container)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(retired.join("out/large").exists());
    db.execute_batch("ROLLBACK").unwrap();
    run.finish(true);
    assert!(!retired.exists(), "{}", run.output());
}

#[test]
fn a_missing_pinned_toolchain_makes_preview_incomplete() {
    let fixture = Compile::new("missing_preview");
    fs::write(
        fixture.project.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = 'brokkr-no-such-toolchain'\n",
    )
    .unwrap();
    let mut command = brokkr(&fixture.home, &fixture.project, &["clean", "--dry-run"]);
    command.env_remove("RUSTUP_TOOLCHAIN");
    let mut run = fixture.spawn(command, "preview");
    run.finish(false);
    assert!(
        run.output().contains("incomplete clean preview"),
        "{}",
        run.output()
    );
}

#[test]
fn package_clean_settles_a_killed_build() {
    let fixture = Compile::new("killed_clean");
    let mut build = fixture.start();
    build.orphan();
    fixture.recovered(
        &build,
        fixture.run(&fixture.home, "retry", &["clean", "--cargo", "sample"]),
    );
    assert_eq!(
        fs::read_dir(fixture.target.join(".brokkr-build/attempts"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn preview_resolves_a_members_workspace_and_configured_target() {
    let (home, project) = checkout("member_preview");
    let root = project.parent().unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['checkout']\nresolver = '3'\n",
    )
    .unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'sample'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(project.join("brokkr.toml"), "project = 'sample'\n").unwrap();
    for dir in ["target", "configured"] {
        if dir == "configured" {
            fs::write(
                project.join(".cargo/config.toml"),
                "[build]\ntarget-dir = '../configured'\n",
            )
            .unwrap();
        }
        let leaf = root.join(dir).join(".brokkr-targets/.fixture-member");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(
            leaf.join(".brokkr-isolated-target"),
            format!("brokkr isolated target v2\n{}\0", project.display()),
        )
        .unwrap();
        let preview = brokkr(&home, &project, &["clean", "--dry-run"])
            .output()
            .unwrap();
        let output = format!(
            "{}{}",
            stderr(&preview),
            String::from_utf8_lossy(&preview.stdout)
        );
        assert!(
            preview.status.success() && output.contains(".fixture-member"),
            "{output}"
        );
        assert!(leaf.is_dir());
        let clean = brokkr(&home, &project, &["clean"]).output().unwrap();
        assert!(
            clean.status.success() && !leaf.exists(),
            "{}",
            stderr(&clean)
        );
    }
}

#[test]
fn preview_and_clean_select_the_same_checkout_in_a_shared_target() {
    let fixture = Compile::new("shared_preview");
    let container = fixture.target.join(".brokkr-targets");
    let mine = container.join(".fixture-mine");
    let other = container.join(".fixture-other");
    let legacy = container.join(".fixture-old");
    for (path, owner) in [(&mine, &fixture.project), (&other, &fixture.other)] {
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join(".brokkr-isolated-target"),
            format!("brokkr isolated target v2\n{}\0", owner.display()),
        )
        .unwrap();
    }
    fs::write(mine.join("payload"), vec![1; 2 << 20]).unwrap();
    fs::create_dir(&legacy).unwrap();
    fs::write(
        legacy.join(".brokkr-isolated-target"),
        "brokkr isolated target v1\n",
    )
    .unwrap();
    let run = |name, args: &[&str]| {
        let mut run = fixture.run(&fixture.home, name, args);
        run.finish(true);
        run.output()
    };
    let preview = run("preview", &["clean", "--dry-run"]);
    for expected in [
        "would remove isolated target",
        ".fixture-mine (2",
        ".fixture-other for checkout",
        ".fixture-old (",
    ] {
        assert!(preview.contains(expected), "{preview}");
    }
    assert!(mine.is_dir() && other.is_dir() && legacy.is_dir());
    run("plain", &["clean"]);
    assert!(!mine.exists() && other.is_dir() && !legacy.exists());
    let wide = run("preview-wide", &["clean", "--dry-run", "--all-projects"]);
    assert_eq!(
        wide.matches("would remove isolated target").count(),
        1,
        "{wide}"
    );
    assert!(other.is_dir());
    run("wide", &["clean", "--all-projects"]);
    assert!(!other.exists() && !legacy.exists());
}

#[test]
fn another_lock_cannot_reap_a_compile_or_clean_its_caches() {
    let fixture = Compile::new("shared_store");
    let mut build = fixture.start();
    let leaf = fixture.target.join(".brokkr-targets/.unify-package");
    fs::create_dir_all(&leaf).unwrap();
    let marker = leaf.join(".brokkr-isolated-target");
    fs::write(&marker, "brokkr isolated target v1\n").unwrap();
    for (name, args) in [
        ("second", RUN),
        ("clean", &["clean"][..]),
        ("package", &["clean", "--cargo", "sample"]),
    ] {
        let mut contender = fixture.run(&fixture.other, name, args);
        contender.finish(false);
        assert!(
            contender.output().contains("another brokkr lock"),
            "{}",
            contender.output()
        );
        assert!(
            !contender.output().contains("cargo clean -p"),
            "{}",
            contender.output()
        );
        assert!(build.front.alive() && build.script.alive());
        assert!(marker.is_file());
    }
    fs::write(fixture.project.join("finish"), "").unwrap();
    build.holder.finish(true);
    fixture
        .run(&fixture.other, "retry", &["clean"])
        .finish(true);
    assert!(!leaf.exists());
}

#[test]
fn another_lock_reaps_the_compile_after_brokkr_dies() {
    let fixture = Compile::new("orphan_store");
    let mut build = fixture.start();
    build.orphan();
    fixture.recovered(&build, fixture.run(&fixture.other, "retry", RUN));
}

#[test]
fn same_lock_reaps_a_standalone_build_script() {
    let fixture = Compile::new("orphan_script");
    let mut build = fixture.start();
    build.orphan();
    assert!(build.front.signal(libc::SIGKILL));
    while build.front.alive() {
        assert!(Instant::now() < fixture.deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(build.script.alive());
    fixture.recovered(&build, fixture.run(&fixture.home, "retry", RUN));
}

#[test]
fn same_lock_reaps_through_history_and_gate_contention() {
    let fixture = Compile::new("handoff");
    fixture.run(&fixture.home, "warm", RUN).finish(true);
    let history = fixture.home.join(".local/share/brokkr/history.db");
    assert!(history.is_file());
    let db = rusqlite::Connection::open(&history).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut previous = fixture.run(&fixture.home, "previous", RUN);
    let store = fixture.target.join(".brokkr-build");
    let marker = store.join(".brokkr-build-store");
    previous.until("history after unlocking", |pid| {
        has_open(pid, &history) && has_open(pid, &marker)
    });
    // Keep this exact tail alive independent of the SQLite busy timeout.
    let tail = Process::open(previous.child.id(), "brokkr");
    assert!(tail.signal(libc::SIGSTOP));
    previous.until("stopped history writer", |pid| {
        fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap()
            .contains("State:\tT")
    });
    db.execute_batch("ROLLBACK").unwrap();
    let mut build = fixture.start();
    build.orphan();
    assert!(matches!(
        fs::File::open(&marker).unwrap().try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    let gate = fs::File::open(&store).unwrap();
    gate.try_lock().unwrap();
    // A different project can be next in the same queue.
    make_peer(&fixture);
    let mut retry = fixture.run(
        &fixture.home,
        "retry",
        &["-C", "../peer", "run", "--debug", "peer"],
    );
    retry.until("store gate probe", |pid| has_open(pid, &store));
    drop(gate);
    fixture.recovered(&build, retry);
    assert!(has_open(previous.child.id(), &marker));
    assert!(tail.signal(libc::SIGCONT));
    previous.finish(true);
}

fn make_peer(fixture: &Compile) {
    let peer = fixture.project.with_file_name("peer");
    fs::create_dir_all(peer.join("src")).unwrap();
    fs::write(peer.join("brokkr.toml"), "project = \"peer\"\n").unwrap();
    fs::write(
        peer.join("Cargo.toml"),
        "[package]\nname = \"peer\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(peer.join("src/main.rs"), "fn main() {}").unwrap();
}

#[test]
fn host_reaps_before_cargo_locks_on_first_retry() {
    let fixture = Compile::new("early_front");
    make_peer(&fixture);
    let wrapper = fixture.project.join("wrapper");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
if [ "$(cat /proc/$PPID/comm)" = brokkr-cargo ] && mkdir "$HOME/once"; then
    echo "$$ $PPID" > ids
    mv ids probing
    /usr/bin/sleep 30
fi
exec "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = brokkr(&fixture.home, &fixture.project, RUN);
    command.env("RUSTC_WRAPPER", wrapper);
    let mut holder = fixture.spawn(command, "holder");
    let ready = fixture.project.join("probing");
    holder.until("front end probe", |_| ready.exists());
    let ids = fs::read_to_string(ready).unwrap();
    let (script, front) = ids.trim().split_once(' ').unwrap();
    let pid = front.parse().unwrap();
    let mut build = Build {
        holder,
        front: Process::open(pid, "brokkr-cargo"),
        script: Process::open(script.parse().unwrap(), "wrapper"),
    };
    for entry in fs::read_dir(format!("/proc/{pid}/fd")).unwrap().flatten() {
        if let Ok(path) = fs::read_link(entry.path()) {
            assert!(!matches!(
                path.file_name().and_then(|n| n.to_str()),
                Some(".cargo-lock" | ".cargo-build-lock" | ".cargo-artifact-lock")
            ));
        }
    }
    build.orphan();
    let retry = fixture.run(
        &fixture.home,
        "beta",
        &["-C", "../peer", "run", "--debug", "peer"],
    );
    fixture.recovered(&build, retry);
}

#[test]
fn a_lookalike_with_a_shared_attempt_lock_survives() {
    let fixture = Compile::new("lookalike");
    fixture.run(&fixture.home, "warm", RUN).finish(true);
    let dir = fixture
        .target
        .join(".brokkr-build/attempts/0123456789abcdef0123456789abcdef");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("owner"), "").unwrap();
    let exe = fixture.project.join("brokkr-cargo");
    fs::copy("/bin/sh", &exe).unwrap();
    let request = dir.join("request.json");
    fs::write(
        &request,
        r#"
exec 9<"${0%/*}"
flock -sn 9 || exit 1
touch ready
read -r line
"#,
    )
    .unwrap();
    let mut command = Command::new(exe);
    command
        .arg(request)
        .current_dir(&fixture.project)
        .stdin(Stdio::piped());
    let mut fake = fixture.spawn(command, "fake");
    fake.until("lookalike flock", |_| {
        fixture.project.join("ready").exists()
    });
    let mut retry = fixture.run(&fixture.home, "retry", RUN);
    retry.finish(false);
    assert!(
        retry
            .output()
            .contains("an earlier build front end still holds"),
        "{}",
        retry.output()
    );
    assert!(fake.child.try_wait().unwrap().is_none());
}

#[test]
fn sandbox_handoff_with_front() {
    sandbox_handoff("hidden_front", false);
}

#[test]
fn sandbox_handoff_with_script_only() {
    sandbox_handoff("hidden_script", true);
}

fn helper(fixture: &Compile) -> Process {
    let pid = fs::read_to_string(fixture.project.join("helper")).unwrap();
    let pid = pid.trim().parse().unwrap();
    // The launcher can publish $! and exit before its child execs sleep.
    let comm = format!("/proc/{pid}/comm");
    loop {
        let name = fs::read_to_string(&comm).unwrap();
        if name.trim() == "sleep" {
            return Process::open(pid, "sleep");
        }
        assert!(
            Instant::now() < fixture.deadline,
            "helper {pid} still {name}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn build_script_helper_outlives_success_and_two_more_builds() {
    successful_helper("script_helper", false);
}

#[test]
fn wrapper_helper_outlives_success_and_two_more_builds() {
    successful_helper("wrapper_helper", true);
}

fn successful_helper(name: &str, wrapper: bool) {
    let fixture = Compile::new(name);
    make_peer(&fixture);
    let mut command = brokkr(&fixture.home, &fixture.project, RUN);
    if wrapper {
        let path = fixture.project.join("wrapper");
        fs::write(
            &path,
            r#"#!/bin/sh
case " $* " in
    *" --crate-name sample "*)
        if mkdir "$HOME/once" 2>/dev/null; then
            /usr/bin/sleep 30 </dev/null >/dev/null 2>&1 &
            echo $! > helper
        fi ;;
esac
exec "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        command.env("RUSTC_WRAPPER", path);
    } else {
        fs::write(fixture.project.join("start-helper"), "").unwrap();
    }
    fixture.spawn(command, "first").finish(true);
    let daemon = helper(&fixture);
    handoff(&fixture, Command::new(env!("CARGO_BIN_EXE_brokkr")), None);
    assert!(daemon.alive());
}

fn sandbox_handoff(name: &str, script_only: bool) {
    let fixture = Compile::new(name);
    make_peer(&fixture);
    fs::write(fixture.project.join("start-helper"), "").unwrap();
    let mut build = fixture.start();
    let daemon = helper(&fixture);
    build.orphan();
    if script_only {
        assert!(build.front.signal(libc::SIGKILL));
        while build.front.alive() {
            assert!(Instant::now() < fixture.deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let mut sandbox = Command::new("unshare");
    sandbox.args([
        "--user",
        "--map-current-user",
        "--mount",
        "--pid",
        "--fork",
        "--kill-child",
        "--mount-proc",
        env!("CARGO_BIN_EXE_brokkr"),
    ]);
    handoff(&fixture, sandbox, Some(&build));
    assert!(daemon.alive());
    fixture.run(&fixture.home, "again", RUN).finish(true);
    assert!(daemon.alive());
}

fn handoff(fixture: &Compile, command: Command, orphan: Option<&Build>) {
    let blocked = orphan.is_some_and(|build| build.front.alive());
    // Keep even a fast successful peer under the lock until the third
    // command has queued. The host can release it across namespaces.
    let peer = fixture.project.with_file_name("peer");
    fs::write(
        peer.join("build.rs"),
        r#"
fn main() {
    let start = std::time::Instant::now();
    while !std::path::Path::new("continue").exists() {
        assert!(start.elapsed().as_secs() < 15);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
"#,
    )
    .unwrap();
    let mut beta = fixture.spawn(
        command_in(
            command,
            &fixture.home,
            &fixture.project,
            &["-C", "../peer", "run", "--debug", "peer"],
        ),
        "beta",
    );
    let lock = fs::File::open(fixture.home.join(".brokkr/brokkr.lock")).unwrap();
    beta.until("sandbox lock", |_| match lock.try_lock_shared() {
        Err(fs::TryLockError::WouldBlock) => true,
        Err(error) => panic!("probing the sandbox lock: {error}"),
        Ok(()) => {
            lock.unlock().unwrap();
            false
        }
    });
    let mut third = fixture.run(&fixture.home, "third", RUN);
    let log = third.log.clone();
    third.until("queued third command", |_| {
        fs::read_to_string(&log)
            .unwrap()
            .contains("waiting for the brokkr lock")
    });
    if let Some(build) = orphan {
        assert!(build.script.alive());
    }
    fs::write(peer.join("continue"), "").unwrap();
    beta.finish(!blocked);
    if blocked {
        assert!(
            beta.output().contains("earlier build front end"),
            "{}",
            beta.output()
        );
    }
    if let Some(build) = orphan {
        fixture.recovered(build, third);
    } else {
        third.finish(true);
    }
}

/// A waiting CLI still has to build both packages after a different
/// generation has replaced the plain name.
#[test]
fn install_uses_the_matching_planner() {
    let (home, project) = checkout("upgrade");
    let tools = home.join("tools");
    fs::create_dir(&tools).unwrap();
    let cli = tools.join("brokkr");
    let plain = tools.join("brokkr-cargo");
    let dir = PathBuf::from(std::env::var_os("BROKKR_TEST_BIN_DIR").unwrap());
    for path in [&cli, &plain] {
        let source = dir.join(path.file_name().unwrap());
        if fs::hard_link(&source, path).is_err() {
            fs::copy(source, path).unwrap();
        }
    }
    assert!(
        Command::new(&plain)
            .arg("--publish")
            .status()
            .unwrap()
            .success()
    );
    let paired = tools.join(brokkr_build_plan::COMPATIBLE);
    assert!(paired.is_file());
    fs::remove_file(&plain).unwrap();
    fs::write(&plain, "#!/bin/sh\ntouch wrong-format\nexit 2\n").unwrap();
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(project.join("cargo-front/src")).unwrap();
    fs::write(
        project.join("brokkr.toml"),
        "project='brokkr'\n[bin]\ninstall=['brokkr-cargo','brokkr']\n",
    )
    .unwrap();
    fs::write(project.join("Cargo.toml"),
        "[workspace]\nmembers=['cargo-front']\n[package]\nname='brokkr'\nversion='0.1.0'\nedition='2024'\n").unwrap();
    fs::write(
        project.join("cargo-front/Cargo.toml"),
        "[package]\nname='brokkr-cargo'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    for main in ["src/main.rs", "cargo-front/src/main.rs"] {
        fs::write(project.join(main), "fn main() {}").unwrap();
    }
    let run = |args: &[&str]| {
        command_in(Command::new(&cli), &home, &project, args)
            .output()
            .unwrap()
    };
    let banner = run(&["version"]);
    assert!(String::from_utf8_lossy(&banner.stdout).contains(brokkr_build_plan::COMPATIBLE));
    let result = run(&["install", "--debug"]);
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(home.join(".cargo/bin/brokkr-cargo").is_file());
    assert!(home.join(".cargo/bin/brokkr").is_file());
    assert!(!project.join("wrong-format").exists());
}

#[test]
fn nested_build_refuses_an_ambient_store() {
    let (home, project) = checkout("outside");
    fs::write(project.join("src/main.rs"), "fn main() {}").unwrap();
    let outside = SCRATCH
        .run_root()
        .unwrap()
        .parent()
        .unwrap()
        .join("forbidden");
    let ran = brokkr(&home, &project, &["build", "sample"])
        .env("CARGO_TARGET_DIR", &outside)
        .output()
        .unwrap();
    assert!(!ran.status.success());
    assert!(stderr(&ran).contains("outside scratch"), "{}", stderr(&ran));
}

#[test]
fn listing_store_never_migrates_even_inside_scratch() {
    let (home, project) = checkout("listing");
    fs::write(project.join("brokkr.toml"), "project='brokkr'\n").unwrap();
    let target = SCRATCH.dir("tree_policy_order", "listing-canary");
    let lock = project.metadata().unwrap();
    let store = brokkr_build_store::Store::open(&target, &lock).unwrap();
    let path = store.root().join("records.db");
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "ALTER TABLE configured DROP COLUMN packages;
        ALTER TABLE configured DROP COLUMN scope;
        ALTER TABLE selections DROP COLUMN evidence;
        PRAGMA user_version=5;",
    )
    .unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    for outside in [true, false] {
        let mut command = brokkr(&home, &project, &["env"]);
        if outside {
            command.env(brokkr_child_env::TEST_SCRATCH_ENV, home.parent().unwrap());
        }
        let ran = command.env("CARGO_TARGET_DIR", &target).output().unwrap();
        let after = fs::read(&path).unwrap();
        assert_eq!(&after[60..64], &5_i32.to_be_bytes(), "SQLite user_version");
        assert!(before == after);
        assert!(ran.status.success(), "{}", stderr(&ran));
        assert_eq!(
            stderr(&ran).contains("outside scratch"),
            outside,
            "{}",
            stderr(&ran)
        );
    }

    let owner = path.with_file_name("owner");
    let identity = fs::read(&owner).unwrap();
    let clean = brokkr(&home, &project, &["clean"])
        .env(brokkr_child_env::TEST_SCRATCH_ENV, home.parent().unwrap())
        .env("CARGO_TARGET_DIR", &target)
        .output()
        .unwrap();
    let message = format!(
        "{}{}",
        stderr(&clean),
        String::from_utf8_lossy(&clean.stdout)
    );
    assert!(
        !clean.status.success() && message.contains("outside scratch"),
        "{message}"
    );
    assert_eq!(identity, fs::read(owner).unwrap());
    assert!(before == fs::read(path).unwrap());
}
