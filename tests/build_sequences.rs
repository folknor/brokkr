//! Drive the CLI, its sibling front end and the store together. Observe work
//! at the compiler boundary and results inside the programs that actually run.

#![allow(clippy::unwrap_used, reason = "a broken fixture fails the test")]
#![allow(
    clippy::print_stderr,
    reason = "trace the seed and each step on failure"
)]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;

mod support;
brokkr_test_scratch::declare!(SCRATCH, root = ".");

const BASE: &str = "
project='probe'
[test]
debug=true
doctests=false
";
const PLAIN: &str = "
[[check]]
name='plain'
resolve='workspace'
";
const EXTRA: &str = "
[[check]]
name='extra'
resolve='workspace'
packages=['app','shared']
features=['shared/extra']
";

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn workspace(root: &Path, value: u8) {
    let mut git = Command::new("git");
    git.env("HOME", root.with_file_name("home"));
    for key in brokkr_child_env::GIT_REPOSITORY_ENV {
        git.env_remove(key);
    }
    assert!(
        git.args(["init", "-q", "--template="])
            .arg(root)
            .status()
            .unwrap()
            .success()
    );
    write(
        &root.join("Cargo.toml"),
        "[workspace]
members=['app','shared']
resolver='3'
[profile.dev]
debug=0
incremental=false
[profile.release]
lto=true
opt-level=0
",
    );
    for name in ["app", "shared"] {
        let tail = if name == "app" {
            "[dependencies]\nshared={path='../shared'}"
        } else {
            "[features]\nextra=[]"
        };
        write(
            &root.join(name).join("Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n{tail}\n"),
        );
    }
    write(
        &root.join("shared/build.rs"),
        r#"fn main() {
    println!("cargo::rerun-if-changed=input");
    println!("cargo::rustc-env=VALUE={}", std::fs::read_to_string("input").unwrap());
}
"#,
    );
    write(&root.join("shared/input"), &value.to_string());
    write(
        &root.join("shared/src/lib.rs"),
        r#"#[cfg_attr(feature = "extra", doc = "See [missing_probe].")]
/// ```
/// shared::record("doc");
/// ```
pub fn record(who: &str) {
    use std::io::Write;
    let path = std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join("ran");
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    let line = format!("{who}-{}-{}\n", env!("VALUE"), cfg!(feature = "extra"));
    file.write_all(line.as_bytes()).unwrap();
}

#[test]
fn library() {
    record("lib");
}
"#,
    );
    write(
        &root.join("app/src/main.rs"),
        "fn main() {\n    shared::record(\"bin\");\n}\n",
    );
    write(
        &root.join("app/tests/run.rs"),
        r#"#[test]
fn starts_program() {
    assert!(
        std::process::Command::new(env!("CARGO_BIN_EXE_app"))
            .status()
            .unwrap()
            .success()
    );
}
"#,
    );
}

#[derive(Clone)]
struct Lab {
    home: PathBuf,
    root: PathBuf,
    target: PathBuf,
    flags: Option<&'static str>,
}

impl Lab {
    fn new(seed: u64) -> Self {
        let dir = SCRATCH
            .dir("build_sequences", &format!("seed{seed}"))
            .canonicalize()
            .unwrap();
        let home = dir.join("home");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(home.join(".brokkr"))
            .unwrap();
        // Only the explicit shell flags should make a build ad hoc.
        write(
            &home.join(".config/brokkr/brokkr.toml"),
            "build_env=['RUSTC_WRAPPER','RUSTDOC']\nbuild_free_percent=0\n",
        );
        for (name, exec) in [("cc", "exec \"$@\""), ("doc", "exec rustdoc \"$@\"")] {
            let path = home.join(name);
            write(
                &path,
                &format!(
                    r#"#!/bin/sh
case " $* " in
    *" --print "*|*" --print="*) ;;
    *" --crate-name "*)
        # A long argument list can span several writes.
        {{
            flock 9 && printf '%s\n' "{name} $*" >&9
        }} 9>> "$HOME/work" || exit 1
        case " $* " in
            *" --crate-name app "*)
                if [ -f "$HOME/interrupt" ]; then
                    exec "$BUILD_SEQUENCE_HELPER" --exact collect_inside_compiler --nocapture >&2
                fi ;;
        esac ;;
esac
{exec}
"#
                ),
            );
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let root = dir.join("one");
        workspace(&root, 1);
        Self {
            root,
            home,
            flags: None,
            target: dir.join("warm"),
        }
    }

    fn config(&self, config: &str) {
        write(&self.root.join("brokkr.toml"), &format!("{BASE}{config}"));
    }

    fn cold(&self, name: &str) -> Self {
        let target = self.home.with_file_name(name);
        assert!(!target.exists());
        Self {
            target,
            ..self.clone()
        }
    }

    fn run(&self, args: &[&str], expected: &str, work: Work) -> String {
        self.expect_exit(args, expected, work, 0)
    }

    fn expect_exit(&self, args: &[&str], expected: &str, work: Work, code: i32) -> String {
        for name in ["ran", "work"] {
            write(&self.home.join(name), "");
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_brokkr"));
        support::isolate(&mut command);
        for (k, _) in std::env::vars_os() {
            let key = k.to_string_lossy();
            if key.starts_with("CARGO_") || key.starts_with("RUST") && !key.starts_with("RUSTUP") {
                command.env_remove(k);
            }
        }
        for key in brokkr_child_env::GIT_REPOSITORY_ENV {
            command.env_remove(key);
        }
        if std::env::var_os("RUSTUP_HOME").is_none() {
            command.env("RUSTUP_HOME", std::env::home_dir().unwrap().join(".rustup"));
        }
        command
            .env("BUILD_SEQUENCE_HELPER", std::env::current_exe().unwrap())
            .env("BUILD_SEQUENCE_TARGET", &self.target);
        if let Some(flags) = self.flags {
            command.env("RUSTFLAGS", flags);
        }
        eprintln!(
            "{:?} {:?} flags={:?} {args:?} {work:?}",
            self.root,
            self.target.file_name(),
            self.flags
        );
        let out = command
            .current_dir(&self.root)
            .args(args)
            .env("HOME", &self.home)
            .env("CARGO_TARGET_DIR", &self.target)
            .env("CARGO_BUILD_BUILD_DIR", &self.target)
            .env("RUSTC_WRAPPER", self.home.join("cc"))
            .env("RUSTDOC", self.home.join("doc"))
            .output()
            .unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let ran = fs::read_to_string(self.home.join("ran")).unwrap();
        let calls = fs::read_to_string(self.home.join("work")).unwrap();
        let mut actual: Vec<_> = ran.lines().collect();
        actual.sort_unstable();
        let mut wanted: Vec<_> = expected.split_whitespace().collect();
        wanted.sort_unstable();
        if matches!(work, Work::Interrupted) {
            assert!(
                !out.status.success() && self.home.join("collected").exists(),
                "{log}"
            );
            return log;
        }
        assert_eq!(out.status.code(), Some(code), "{log}");
        assert_eq!(actual, wanted, "{log}");
        let cc = calls.lines().filter(|s| s.starts_with("cc ")).count();
        let doc = calls
            .lines()
            .filter(|s| s.starts_with("doc ") && !s.contains(" --test "))
            .count();
        eprintln!("cc={cc} doc={doc}");
        match work {
            Work::Calls(c, d) => assert_eq!((cc, doc), (c, d), "{log}{calls}"),
            Work::Cold => assert!(cc > 0, "{log}"),
            Work::Warm => assert_eq!((cc, doc), (0, 0), "{log}{calls}"),
            // Known failure: documentation variants still overwrite one another.
            // Remove this exception when their output is separate.
            Work::KnownDocRebuild => {
                assert_eq!(cc, 0, "{log}{calls}");
                assert!(doc > 0, "remove the known documentation rebuild exception");
            }
            Work::Any | Work::Interrupted => {}
        }
        log
    }
}

#[derive(Debug, Clone, Copy)]
enum Work {
    Cold,
    /// Compiler calls and documentation calls, excluding probes and doctests.
    Calls(usize, usize),
    Warm,
    KnownDocRebuild,
    Interrupted,
    Any,
}
use Work::{Any, Calls, Cold, Warm};

const FLAGS: &str = "-Cdebuginfo=0";
const CHECK: &[&str] = &["check"];
const TEST: &[&str] = &["test", "-p", "app"];
const LIB: &[&str] = &["test", "-p", "shared", "library"];
const BOTH: &str = "bin-1-false lib-1-false bin-1-true lib-1-true";
const ONE: &str = "bin-1-false lib-1-false";

#[test]
fn build_sequence_shell() {
    let mut lab = Lab::new(1);
    lab.config(PLAIN);
    lab.flags = Some(FLAGS);
    lab.run(CHECK, ONE, Calls(14, 0));
    // Select just one test of app. The next check still needs its other targets.
    lab.run(&["check", "--", "--test", "run"], "bin-1-false", Warm);
    lab.run(CHECK, ONE, Warm);
    lab.run(&["check", "-p", "shared"], "lib-1-false", Warm);
    lab.run(CHECK, ONE, Warm);
}

fn alternate_shells(mut lab: Lab, first: Option<&'static str>) {
    lab.config(PLAIN);
    for work in [Calls(14, 0), Warm] {
        for flags in [first, Some(FLAGS)] {
            lab.flags = flags;
            lab.run(CHECK, ONE, work);
        }
    }
}

#[test]
fn build_sequence_configured_and_shell() {
    alternate_shells(Lab::new(13), None);
}

#[test]
fn build_sequence_two_shells() {
    alternate_shells(Lab::new(14), Some("-Cdebuginfo=1"));
}

#[test]
fn build_sequence_checkout() {
    let mut lab = Lab::new(2);
    let other = lab.home.with_file_name("two");
    workspace(&other, 2);
    lab.config(PLAIN);
    lab.run(TEST, "bin-1-false", Cold);
    let first = std::mem::replace(&mut lab.root, other);
    lab.config(PLAIN);
    lab.run(TEST, "bin-2-false", Cold);
    lab.run(TEST, "bin-2-false", Warm);
    lab.root = first;
    lab.run(TEST, "bin-1-false", Warm);
}

#[test]
fn build_sequence_release() {
    let lab = Lab::new(3);
    lab.config(
        "
[[check]]
name='release'
resolve='workspace'
packages=['shared']
profile='release'
[[check]]
name='dev'
resolve='workspace'
packages=['shared']
profile='dev'
[test.profiles.other]
sweeps=['dev']
certifies='partial'
skip_phases=['member_check','clippy']
",
    );
    let release = &["test", "-p", "shared", "--sweep", "release", "library"];
    lab.run(release, "lib-1-false", Cold);
    // A selected library alone would never exercise the widened roots.
    let calls = fs::read_to_string(lab.home.join("work")).unwrap();
    assert!(calls.contains(" --crate-name app "), "{calls}");
    lab.expect_exit(
        &["check", "--profile", "other"],
        "lib-1-false",
        Calls(2, 0),
        10,
    );
    lab.run(release, "lib-1-false", Warm);
}

#[test]
fn build_sequence_release_selection() {
    let lab = Lab::new(15);
    lab.config(&format!("{PLAIN}packages=['shared']\nprofile='release'\n"));
    // Link-time optimization widens the build. Even without a name
    // filter only the selected library's tests may run.
    lab.run(CHECK, "lib-1-false", Calls(15, 0));
    lab.run(CHECK, "lib-1-false", Warm);
}

#[test]
fn build_sequence_clippy() {
    let lab = Lab::new(16);
    lab.config(PLAIN);
    write(
        &lab.root.join("app/tests/run.rs"),
        r#"#[test]
fn empty() {
    let items = Vec::<u8>::new();
    assert!(items.len() == 0);
}
"#,
    );
    for work in [Calls(6, 0), Warm] {
        let log = lab.expect_exit(CHECK, "", work, 1);
        assert!(log.contains("clippy::len_zero"), "{log}");
    }
}

#[test]
fn build_sequence_doc_input() {
    let lab = Lab::new(17);
    lab.config(&format!("\n[rustdoc]\n{PLAIN}"));
    lab.run(CHECK, ONE, Calls(14, 2));
    lab.run(LIB, "lib-1-false", Warm);
    lab.run(CHECK, ONE, Warm);

    let source = lab.root.join("shared/src/lib.rs");
    let text = fs::read_to_string(&source).unwrap();
    replace_at_old_time(&source, &format!("/// See [old_time_probe].\n{text}"));
    let log = lab.expect_exit(CHECK, "", Any, 1);
    assert!(log.contains("unresolved link to `old_time_probe`"), "{log}");
}

#[test]
fn build_sequence_docs() {
    let lab = Lab::new(4);
    lab.config(&format!("\n[rustdoc]\n{PLAIN}{EXTRA}"));
    let first = lab.expect_exit(CHECK, "", Calls(16, 4), 1);
    let again = lab.expect_exit(CHECK, "", Work::KnownDocRebuild, 1);
    let diagnostics = |log: &str| {
        log.lines()
            .filter(|line| line.contains("error["))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let messages = diagnostics(&first);
    assert_eq!(messages.len(), 1, "{first}");
    assert!(
        messages[0].contains("[extra] error[rustdoc::broken_intra_doc_links]")
            && messages[0].contains("unresolved link to `missing_probe`"),
        "{first}"
    );
    assert_eq!(messages, diagnostics(&again), "{again}");
}

#[test]
fn build_sequence_cached_warning() {
    let lab = Lab::new(11);
    lab.config(&format!("\n[rustdoc]\n{EXTRA}"));
    for work in [Calls(8, 2), Warm] {
        let log = lab.expect_exit(CHECK, "", work, 1);
        assert!(log.contains("unresolved link to `missing_probe`"), "{log}");
    }
}

fn replace_at_old_time(path: &Path, content: &str) {
    let time = path.metadata().unwrap().modified().unwrap();
    write(path, content);
    fs::File::open(path).unwrap().set_modified(time).unwrap();
}

#[test]
fn build_sequence_inputs() {
    let lab = Lab::new(5);
    lab.config(PLAIN);
    lab.run(TEST, "bin-1-false", Cold);
    let input = lab.root.join("shared/input");
    replace_at_old_time(&input, "2");
    lab.run(TEST, "bin-2-false", Cold);
    lab.run(TEST, "bin-2-false", Warm);
    lab.config(EXTRA);
    lab.run(TEST, "bin-2-true", Cold);
    lab.run(TEST, "bin-2-true", Warm);
    let source = lab.root.join("app/src/main.rs");
    replace_at_old_time(
        &source,
        &fs::read_to_string(&source).unwrap().replace("bin", "new"),
    );
    lab.run(TEST, "new-2-true", Cold);
    lab.run(TEST, "new-2-true", Warm);
}

fn files(target: &Path) -> BTreeSet<PathBuf> {
    fn visit(root: &Path, path: &Path, set: &mut BTreeSet<PathBuf>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if path != root.join("tmp") {
                    visit(root, &path, set);
                }
            } else {
                set.insert(path.strip_prefix(root).unwrap().to_owned());
            }
        }
    }
    let mut out = BTreeSet::new();
    let root = target.join(".brokkr-build/target");
    visit(&root, &root, &mut out);
    out
}

#[test]
fn build_sequence_inventory() {
    // Compare the two feature variants of just the library. The app and
    // build script would multiply the cost of all four sweep builds.
    let library = |seed| {
        let lab = Lab::new(seed);
        let manifest = lab.root.join("Cargo.toml");
        write(
            &manifest,
            &fs::read_to_string(&manifest).unwrap().replace("'app',", ""),
        );
        fs::remove_file(lab.root.join("shared/build.rs")).unwrap();
        let source = lab.root.join("shared/src/lib.rs");
        write(
            &source,
            &fs::read_to_string(&source)
                .unwrap()
                .replace(r#"env!("VALUE")"#, r#""1""#),
        );
        lab
    };
    let lab = library(6);
    let extra_config = EXTRA.replace("'app',", "");
    // The cold builds can run alongside the combined one. Each has
    // its own workspace, HOME, lock, target and list of stores.
    let alone = |seed, config: &str, expected: &str| {
        let cold = library(seed);
        cold.config(config);
        cold.run(CHECK, expected, Calls(4, 0));
        files(&cold.target)
    };
    let wanted = std::thread::scope(|scope| {
        let plain = scope.spawn(|| alone(61, PLAIN, "lib-1-false"));
        let extra = scope.spawn(|| alone(62, &extra_config, "lib-1-true"));
        lab.config(&format!("{PLAIN}{extra_config}"));
        lab.run(CHECK, "lib-1-false lib-1-true", Calls(7, 0));
        &plain.join().unwrap() | &extra.join().unwrap()
    });
    let actual = files(&lab.target);
    assert!(
        wanted == actual,
        "missing {:?} extra {:?}",
        &wanted - &actual,
        &actual - &wanted
    );
}

#[test]
fn build_sequence_sweeps() {
    let lab = Lab::new(12);
    lab.config(&format!("{PLAIN}{EXTRA}"));
    lab.run(CHECK, BOTH, Calls(26, 0));
    lab.run(LIB, "lib-1-false lib-1-true", Warm);
    lab.run(CHECK, BOTH, Warm);
}

// The compiler wrapper execs this harness after Cargo has built shared.
// Reenter the real store while the front end is waiting for this compiler.
#[test]
fn collect_inside_compiler() {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    let Some(target) = std::env::var_os("BUILD_SEQUENCE_TARGET") else {
        return;
    };
    let target = PathBuf::from(target);
    let home = std::env::home_dir().unwrap();
    assert_eq!(target, home.with_file_name("warm"));
    let pid = std::os::unix::process::parent_id();
    // SAFETY: the syscall returns a new owned descriptor on success.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    assert!(fd >= 0);
    let front = unsafe { fs::File::from_raw_fd(i32::try_from(fd).unwrap()) };
    assert_eq!(std::os::unix::process::parent_id(), pid);
    assert_eq!(
        fs::read_link(format!("/proc/{pid}/exe")).unwrap(),
        PathBuf::from(env!("CARGO_BIN_EXE_brokkr"))
            .with_file_name("brokkr-cargo")
            .canonicalize()
            .unwrap()
    );
    fs::remove_file(home.join("interrupt")).unwrap();
    let dir = target.join(".brokkr-build/attempts");
    let plan: brokkr_build_plan::Plan = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter_map(|e| {
            brokkr_build_plan::read::<brokkr_build_plan::Plan>(&e.path().join("plan.json")).ok()
        })
        .find(|p| {
            p.units
                .iter()
                .any(|u| u.package == "app" && u.mode == brokkr_build_plan::Mode::Build)
        })
        .unwrap();
    let app = plan
        .units
        .iter()
        .find(|u| u.package == "app" && u.mode == brokkr_build_plan::Mode::Build)
        .unwrap();
    let lib = plan
        .units
        .iter()
        .find(|u| {
            u.package == "shared"
                && u.mode == brokkr_build_plan::Mode::Build
                && u.target == "shared"
        })
        .unwrap();
    assert!(
        app.deps.iter().any(|d| d.unit == lib.index),
        "missing app -> shared"
    );
    let rlib = lib
        .outputs
        .iter()
        .find(|o| o.path.extension().is_some_and(|x| x == "rlib"))
        .unwrap();
    assert!(rlib.path.is_file());
    let lock = home.join(".brokkr/brokkr.lock").metadata().unwrap();
    let store = brokkr_build_store::Store::open(&target, &lock).unwrap();
    assert!(!store.collect().unwrap().deferred);
    assert!(rlib.path.is_file(), "collected a live dependency");
    drop(store);
    write(&home.join("collected"), "");
    // SAFETY: only the pinned parent can receive this signal.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                front.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        },
        0
    );
}

#[test]
fn build_sequence_recovery() {
    let lab = Lab::new(7);
    lab.config(PLAIN);
    write(&lab.home.join("interrupt"), "");
    lab.run(
        &["test", "-p", "app", "-j", "1", "starts_program"],
        "",
        Work::Interrupted,
    );
    lab.run(TEST, "bin-1-false", Any);
    lab.run(TEST, "bin-1-false", Warm);
}

#[test]
fn build_sequence_pressure() {
    let lab = Lab::new(8);
    lab.config(PLAIN);
    lab.run(TEST, "bin-1-false", Cold);
    let user = lab.home.join(".config/brokkr/brokkr.toml");
    let original = fs::read_to_string(&user).unwrap();
    write(&user, &format!("{original}build_budget='1'\n"));
    let log = lab.run(LIB, "lib-1-false", Any);
    assert!(log.contains("evicted "), "{log}");
    write(&user, &original);
    lab.run(TEST, "bin-1-false", Cold);
    lab.run(&["clean", "--cargo"], "", Warm);
    lab.run(TEST, "bin-1-false", Cold);
    lab.run(TEST, "bin-1-false", Warm);
}

#[test]
fn build_sequence_other_store() {
    let first = Lab::new(18);
    first.config(PLAIN);
    first.run(TEST, "bin-1-false", Cold);
    let mut second = first.cold("other");
    second.root = first.home.with_file_name("two");
    workspace(&second.root, 2);
    second.config(PLAIN);
    let user = first.home.join(".config/brokkr/brokkr.toml");
    let original = fs::read_to_string(&user).unwrap();
    write(&user, &format!("{original}build_budget='1'\n"));
    second.run(TEST, "bin-2-false", Cold);
    write(&user, &original);
    first.run(TEST, "bin-1-false", Calls(5, 0));
}

#[test]
fn build_sequence_doctest_retention() {
    let lab = Lab::new(19);
    lab.config(&format!("{PLAIN}{EXTRA}doc_only=true\n"));
    let args = &["test", "-p", "shared"];
    let expected = "lib-1-false doc-1-true";
    lab.run(args, expected, Cold);
    lab.run(TEST, "bin-1-false", Cold);
    lab.run(args, expected, Warm);
}

#[test]
fn build_sequence_doctest() {
    let lab = Lab::new(9);
    lab.config(&format!("{PLAIN}doc_only=true\n"));
    let args = &["test", "-p", "shared"];
    lab.run(args, "doc-1-false", Cold);
    lab.run(args, "doc-1-false", Warm);
}

#[test]
fn empty_sweeps_need_a_test_elsewhere() {
    let lab = Lab::new(20);
    let app = "[[check]]\nname='app'\nresolve='group'\npackages=['app']\n";
    let shared = "[[check]]\nname='shared'\nresolve='group'\npackages=['shared']\n";
    write(
        &lab.root.join("app/tests/run.rs"),
        "#[test]\n#[ignore]\nfn optional() { shared::record(\"optional\"); }\n",
    );
    lab.config(&format!("{shared}{app}"));
    let ignored = &["check", "--", "--", "--ignored"];
    let log = lab.run(ignored, "optional-1-false", Cold);
    assert!(log.contains("no tests ran in shared"), "{log}");
    let log = lab.expect_exit(&["check", "--", "missing"], "", Warm, 1);
    assert!(
        log.contains("zero tests ran") && log.contains("sweep: shared"),
        "{log}"
    );
    lab.run(ignored, "optional-1-false", Warm);

    let isolated = "[test.profiles.iso]\nisolation='process'\nsweeps=['app','shared']\n";
    lab.config(&format!("{shared}{app}{isolated}"));
    let log = lab.run(&["check", "--profile", "iso"], "lib-1-false", Any);
    assert!(log.contains("no tests ran in app"), "{log}");

    let log = lab.expect_exit(&["check", "--profile", "iso", "-p", "app"], "", Any, 1);
    assert!(log.contains("zero tests ran"), "{log}");

    let targets = "[[check]]\nname='targeted'\nresolve='alone'\npackages=['app','shared']\ntests=['run']\nskip=['optional']\n";
    lab.config(&format!("{targets}{shared}"));
    let narrowed = &["check", "-p", "shared"];
    let log = lab.run(narrowed, "lib-1-false", Any);
    assert!(log.contains("no tests ran in targeted"), "{log}");
    lab.config(targets);
    let log = lab.expect_exit(narrowed, "", Any, 1);
    assert!(log.contains("zero tests ran"), "{log}");

    lab.config(&format!("{shared}{app}"));
    write(
        &lab.root.join("app/tests/run.rs"),
        "#[test]\n#[ignore]\nfn broken() { panic!(\"failed probe\"); }\n",
    );
    let log = lab.expect_exit(ignored, "", Any, 1);
    assert!(
        log.contains("no tests ran in shared") && log.contains("broken"),
        "{log}"
    );
}

#[test]
fn forwarded_sweeps_serial() {
    forwarded_sweeps(21, "", "");
}

#[test]
fn forwarded_sweeps_parallel() {
    forwarded_sweeps(22, "parallel={budget=2}", "");
}

#[test]
fn forwarded_sweeps_isolated() {
    forwarded_sweeps(23, "", "isolation='process'");
}

#[test]
fn forwarded_sweeps_nextest() {
    forwarded_sweeps(24, "harness='nextest'", "");
}

fn forwarded_sweeps(seed: u64, lane: &str, isolation: &str) {
    let lab = Lab::new(seed);
    let sweep =
        |name| format!("[[check]]\nname='{name}'\nresolve='group'\npackages=['{name}']\n{lane}\n");
    let app = sweep("app");
    let shared = sweep("shared");
    let profile = |order| format!("[test.profiles.probe]\nsweeps=[{order}]\n{isolation}\n");
    let first = profile("'shared','app'");
    let last = profile("'app','shared'");
    let typo = &["check", "--profile", "probe", "--", "read_merket_latency"];
    let ignored = &["check", "--profile", "probe", "--", "--", "--ignored"];
    let empty = |log: &str| {
        assert!(
            log.contains("zero tests ran")
                || log.contains("zero runnable tests")
                || log.contains("nextest selected no tests"),
            "{log}"
        );
    };

    // The configured name runs even though the forwarded one matches nowhere.
    lab.config(&format!("{shared}only=['library']\n{app}{first}"));
    empty(&lab.expect_exit(typo, "lib-1-false", Any, 1));

    if lane.contains("nextest") {
        let log = lab.expect_exit(ignored, "", Any, 1);
        assert!(log.contains("takes no raw libtest args"), "{log}");
    } else {
        write(
            &lab.root.join("app/tests/run.rs"),
            "#[test]\n#[ignore]\nfn optional() { shared::record(\"optional\"); }\n",
        );
        lab.config(&format!("{app}{shared}only=['library']\n{last}"));
        let log = lab.run(ignored, "optional-1-false", Any);
        assert!(
            log.contains("no tests ran in") && log.contains("shared"),
            "{log}"
        );
        lab.config(&format!("{app}{shared}only=['removed_test']\n{last}"));
        empty(&lab.expect_exit(ignored, "optional-1-false", Any, 1));
        lab.config(&format!("{shared}{}", profile("'shared'")));
        let log = lab.expect_exit(ignored, "", Any, 1);
        assert!(log.contains("zero tests ran across"), "{log}");
    }

    // Keep a passing sibling, but remove every harness in shared.
    let manifest = lab.root.join("shared/Cargo.toml");
    write(
        &manifest,
        &format!(
            "{}\n[lib]\ntest=false\n",
            fs::read_to_string(&manifest).unwrap()
        ),
    );
    lab.config(&format!("{app}{shared}{last}"));
    let log = if lane.contains("nextest") {
        lab.expect_exit(
            &["check", "--profile", "probe", "--", "starts_program"],
            "bin-1-false",
            Any,
            1,
        )
    } else {
        lab.expect_exit(ignored, "optional-1-false", Any, 1)
    };
    assert!(
        log.contains("no test binaries") || log.contains("zero runnable tests"),
        "{log}"
    );
}

#[test]
fn build_sequence_targets() {
    let lab = Lab::new(10);
    lab.config(PLAIN);
    lab.run(TEST, "bin-1-false", Cold);
    lab.config(&format!("{PLAIN}packages=['app']\ntests=['run']\n"));
    lab.run(TEST, "bin-1-false", Warm);
    let cold = lab.cold("only");
    cold.run(TEST, "bin-1-false", Cold);
    let wanted = files(&cold.target);
    let actual = files(&lab.target);
    assert!(
        wanted == actual,
        "missing {:?} extra {:?}",
        &wanted - &actual,
        &actual - &wanted
    );
}

// Each byte chooses a checkout, a sweep, a command and optional changes.
// No random choices after decoding, including on replay after a failure.
#[test]
fn build_sequence_generated() {
    let replay = std::env::var("BUILD_SEQUENCE_SEED").ok();
    let seed = replay
        .as_ref()
        .map_or(0x1e00, |s| s.parse::<u32>().unwrap());
    let mut lab = Lab::new(u64::from(seed) + 100);
    eprintln!("generated seed {seed}");
    let roots = [lab.root.clone(), lab.home.with_file_name("two")];
    workspace(&roots[1], 2);
    let mut values = [1, 2];
    // The high nonzero byte ends a sequence. Keep two steps in check.
    let steps = usize::try_from((32 - seed.leading_zeros()).div_ceil(8))
        .unwrap()
        .max(1);
    for (step, bits) in seed.to_le_bytes().into_iter().take(steps).enumerate() {
        let checkout = usize::from(bits & 1);
        lab.root.clone_from(&roots[checkout]);
        let extra = bits & 2 != 0;
        lab.config(if extra { EXTRA } else { PLAIN });
        lab.flags = (bits & 4 != 0).then_some(FLAGS);
        if bits & 8 != 0 {
            values[checkout] += 10;
            write(
                &lab.root.join("shared/input"),
                &values[checkout].to_string(),
            );
        }
        if bits & 32 != 0 {
            lab.run(&["clean", "--cargo"], "", Warm);
        }
        let (args, who) = if bits & 16 != 0 {
            (LIB, "lib")
        } else {
            (TEST, "bin")
        };
        let expected = format!("{who}-{}-{extra}", values[checkout]);
        eprintln!("step {step} input {} expected {expected}", values[checkout]);
        lab.cold(&format!("cold{step}")).run(args, &expected, Cold);
        lab.run(args, &expected, Any);
        lab.run(args, &expected, Warm);
    }
}
