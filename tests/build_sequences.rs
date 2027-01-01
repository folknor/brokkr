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

#[path = "build_sequences/refusals.rs"]
mod refusals;
mod support;
#[path = "build_sequences/upgrade.rs"]
mod upgrade;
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

    fn command(&self, binary: &Path) -> Command {
        for name in ["ran", "work"] {
            write(&self.home.join(name), "");
        }
        let mut command = Command::new(binary);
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
        command
            .current_dir(&self.root)
            .env("HOME", &self.home)
            .env("CARGO_TARGET_DIR", &self.target)
            .env("CARGO_BUILD_BUILD_DIR", &self.target)
            .env("RUSTC_WRAPPER", self.home.join("cc"))
            .env("RUSTDOC", self.home.join("doc"));
        command
    }

    fn expect_exit(&self, args: &[&str], expected: &str, work: Work, code: i32) -> String {
        eprintln!(
            "{:?} {:?} flags={:?} {args:?} {work:?}",
            self.root,
            self.target.file_name(),
            self.flags
        );
        self.observe(
            Path::new(env!("CARGO_BIN_EXE_brokkr")),
            args,
            expected,
            work,
            code,
        )
        .0
    }

    fn observe(
        &self,
        binary: &Path,
        args: &[&str],
        expected: &str,
        work: Work,
        code: i32,
    ) -> (String, usize) {
        let out = self.command(binary).args(args).output().unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let ran = fs::read_to_string(self.home.join("ran")).unwrap();
        let calls = fs::read_to_string(self.home.join("work")).unwrap();
        let cc = calls.lines().filter(|s| s.starts_with("cc ")).count();
        let mut actual: Vec<_> = ran.lines().collect();
        actual.sort_unstable();
        let mut wanted: Vec<_> = expected.split_whitespace().collect();
        wanted.sort_unstable();
        if matches!(work, Work::Interrupted) {
            assert!(
                !out.status.success() && self.home.join("collected").exists(),
                "{log}"
            );
            return (log, cc);
        }
        assert_eq!(out.status.code(), Some(code), "{binary:?} {args:?}\n{log}");
        assert_eq!(actual, wanted, "{binary:?} {args:?}\n{log}");
        let doc = calls
            .lines()
            .filter(|s| s.starts_with("doc ") && !s.contains(" --test "))
            .count();

        match work {
            Work::Calls(c, d) => assert_eq!((cc, doc), (c, d), "{log}{calls}"),
            Work::Cold => assert!(cc > 0, "{log}"),
            Work::Warm => assert_eq!((cc, doc), (0, 0), "{log}{calls}"),
            Work::Any | Work::Interrupted => {}
        }
        (log, cc)
    }
}

#[derive(Debug, Clone, Copy)]
enum Work {
    Cold,
    /// Compiler calls and documentation calls, excluding probes and doctests.
    Calls(usize, usize),
    Warm,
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
    lab.run(CHECK, ONE, Calls(0, 2));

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
    let source = lab.root.join("shared/src/lib.rs");
    let text = fs::read_to_string(&source).unwrap();
    write(
        &source,
        &format!(
            r#"#[cfg_attr(not(feature = "extra"), doc = "See [plain_probe].")]
{text}"#
        ),
    );
    let first = lab.expect_exit(CHECK, "", Calls(16, 4), 1);
    let again = lab.expect_exit(CHECK, "", Calls(0, 4), 1);
    let diagnostics = |log: &str| {
        log.lines()
            .filter(|line| line.contains("error["))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let messages = diagnostics(&first);
    assert_eq!(messages.len(), 2, "{first}");
    for (sweep, link) in [("extra", "missing_probe"), ("plain", "plain_probe")] {
        assert!(
            messages.iter().any(|line| line
                .contains(&format!("[{sweep}] error[rustdoc::broken_intra_doc_links]"))
                && line.contains(&format!("unresolved link to `{link}`"))),
            "{first}"
        );
    }
    assert_eq!(messages, diagnostics(&again), "{again}");

    // Retiring extra must remove only its copies of the two targets.
    let records = || {
        files(&lab.target)
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b"dep-doc-")
            })
            .collect::<BTreeSet<_>>()
    };
    let both = records();
    assert_eq!(both.len(), 4, "{both:?}");
    lab.config(&format!("\n[rustdoc]\n{PLAIN}"));
    let plain = lab.expect_exit(CHECK, "", Calls(0, 2), 1);
    assert!(
        plain.contains("plain_probe") && !plain.contains("missing_probe"),
        "{plain}"
    );
    let kept = records();
    assert!(kept.is_subset(&both) && kept.len() == 2, "{kept:?}");
}

#[test]
fn build_sequence_custom_rustdoc_always_runs() {
    let lab = Lab::new(11);
    lab.config(&format!("\n[rustdoc]\n{EXTRA}"));
    for work in [Calls(8, 2), Calls(0, 2)] {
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
fn graph_scratch_requires_ownership_and_an_idle_front_end() -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, symlink};

    let lab = Lab::new(21);
    lab.config(PLAIN);
    let state = lab.home.join(".brokkr");
    let token = "0123456789abcdef0123456789abcdef";
    let root = state.join(format!("graph-{token}"));
    write(&root.join("request"), "payload");
    let dir = fs::File::open(&root)?;
    let meta = dir.metadata()?;
    let marker = root.join(format!(
        ".brokkr-graph-{token}-{}-{}",
        meta.dev(),
        meta.ino()
    ));
    symlink(&state, &marker)?;
    let inspect = || lab.expect_exit(&["check", "--graph"], "", Warm, 1);
    inspect();
    fs::remove_file(&marker)?;
    fs::create_dir(&marker)?;
    dir.try_lock_shared().map_err(std::io::Error::from)?;
    inspect();
    assert!(root.join("request").exists());
    drop(dir);
    inspect();
    assert!(!root.exists());
    Ok(())
}

#[test]
fn build_sequence_graph_readers_leave_the_real_sweeps_warm() -> std::io::Result<()> {
    let lab = Lab::new(20);
    let graph = &["check", "--graph"][..];
    let fanout = &["profiling", "fanout", "shared"][..];
    let profiling = &["profiling"][..];
    let lock = lab.root.join("Cargo.lock");
    lab.config(PLAIN);
    for args in [graph, fanout, profiling] {
        let log = lab.expect_exit(args, "", Warm, 1);
        assert!(log.contains("--locked"), "{log}");
        assert!(!lock.exists());
        assert!(!lab.target.join(".brokkr-build").exists());
    }

    lab.run(CHECK, ONE, Cold);
    let original = fs::read(&lock)?;
    let db = lab.target.join(".brokkr-build/records.db");
    let records = fs::read(&db)?;
    let built = files(&lab.target);
    lab.config(EXTRA);
    for args in [fanout, profiling, graph] {
        let log = lab.run(args, "", Warm);
        if args == fanout {
            assert!(log.contains("build script file watches"), "{log}");
        } else if args == profiling {
            assert!(
                log.contains("Integration tests | Cargo features only"),
                "{log}"
            );
            assert!(log.contains("Test helpers"), "{log}");
        }
        assert_eq!(fs::read(&lock)?, original);
        write(&lock, "version = 4\n");
        let log = lab.expect_exit(args, "", Warm, 1);
        assert!(log.contains("--locked"), "{log}");
        assert_eq!(fs::read_to_string(&lock)?, "version = 4\n");
        fs::write(&lock, &original)?;
        assert!(fs::read(&db)? == records);
        assert_eq!(files(&lab.target), built);
    }
    lab.config(PLAIN);
    lab.run(CHECK, ONE, Warm);
    Ok(())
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
