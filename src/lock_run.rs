//! `brokkr lock run -- COMMAND ARGS`: a command that is not a brokkr command,
//! run under the global lock after waiting in the queue.
//!
//! brokkr stays the command's parent and the lock's only owner, and the hold
//! ends when the command itself exits. The command is never handed the flock's
//! descriptor: any program may close or unlock what it inherits, and the
//! holder's record and control socket would be gone while it still held the
//! lock. The cost is that a brokkr SIGKILLed by itself releases the lock; the
//! parent-death signal then takes the command down, but not what it started.
//!
//! It is no way to run cargo. An argv that names cargo is refused before it
//! queues, and a compile started from a script gets no capability, so the
//! rustc guard refuses it (`spawn::spawn_lock_command`). Agents used to compile
//! here to get past a check that had stopped.
//!
//! A project's config, tree policy, state directory and run log have no part
//! in it. Everything brokkr prints goes to stderr.

use crate::error::DevError;
use crate::lockfile::{self, LockGuard};
use crate::output::ConsoleSession;
use crate::output::child::{Ending, run_lock_command};
use crate::process::spawn::{AbsoluteExecutable, ExactSpawnError, resolve_executable};
use crate::project;
use crate::shutdown::CommandSignals;
use std::path::{Path, PathBuf};

/// brokkr failed or was stopped before the command started, or lost track of
/// it afterwards. The values are those of `timeout(1)` and `env(1)`.
const EXIT_BROKKR: i32 = 125;
/// The command was found and could not be executed.
const EXIT_NOT_EXECUTABLE: i32 = 126;
const EXIT_NOT_FOUND: i32 = 127;
/// Added to the number of the signal that killed the command.
const EXIT_SIGNAL_BASE: i32 = 128;

/// Why the command never started, and the status that says so.
#[derive(Debug)]
struct NotStarted {
    code: i32,
    why: String,
}

impl From<DevError> for NotStarted {
    fn from(error: DevError) -> Self {
        let why = match error {
            DevError::Interrupted => "brokkr was stopped first".to_owned(),
            other => other.to_string(),
        };
        Self {
            code: EXIT_BROKKR,
            why,
        }
    }
}

pub(crate) fn cmd_lock_run(
    console: &ConsoleSession,
    argv: &[String],
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    // Before the queue: a stop while waiting has to end the wait.
    let signals = CommandSignals::install(console);
    let ending = match hold_and_run(console, argv, detection, &signals) {
        Ok(ending) => ending,
        Err(refusal) => return Err(report(console, &refusal)),
    };
    let code = match ending {
        Ending::Exited(code) => code,
        Ending::Signalled(signal) => EXIT_SIGNAL_BASE + signal,
        Ending::WaitFailed(why) => {
            console.error(&format!(
                "lock run: the command started, but brokkr lost track of it: {why}"
            ));
            EXIT_BROKKR
        }
        Ending::StopMarker(_) | Ending::Deadline(_) | Ending::Interrupted => {
            return Err(DevError::Internal(
                "a lock command has no marker, deadline or forced stop".into(),
            ));
        }
    };
    if code == 0 {
        Ok(())
    } else {
        Err(DevError::ExitCode(code))
    }
}

/// Report a failure from before dispatch the way every other one is.
pub(crate) fn refuse(console: &ConsoleSession, error: DevError) -> DevError {
    report(console, &error.into())
}

fn report(console: &ConsoleSession, refusal: &NotStarted) -> DevError {
    // Fixed wording: callers match it (docs/commands/lock-run.md).
    console.error(&format!(
        "lock run: the command did not start: {}",
        refusal.why
    ));
    DevError::ExitCode(refusal.code)
}

fn hold_and_run(
    console: &ConsoleSession,
    argv: &[String],
    detection: Option<&project::Detection>,
    signals: &CommandSignals,
) -> Result<Ending, NotStarted> {
    refuse_cargo(argv)?;
    let fallback;
    let (project_root, build_root) = match detection {
        Some(d) => (&d.project_root, &d.build_root),
        None => {
            fallback = project::unconfigured_roots()?;
            (&fallback.0, &fallback.1)
        }
    };
    let cwd = crate::startup::cwd().map_err(DevError::from)?;
    let lock = lockfile::acquire_without_tree(
        console,
        &lockfile::LockContext {
            project: detection.map(|d| d.project.name()),
            command: crate::cli::CommandId::Lock,
            project_root,
            build_root,
            tree: None,
            run_log: None,
            share: None,
        },
    )?;
    crate::stray::reap_after_lock(console, build_root.as_path(), &lock)?;
    run_under(console, argv, cwd, &lock, signals)
}

/// Refuse cargo whatever its subcommand, by the words alone: a cargo that the
/// shell would never reach counts too.
fn refuse_cargo(argv: &[String]) -> Result<(), NotStarted> {
    if !crate::config::argv_names_cargo(argv) {
        return Ok(());
    }
    Err(NotStarted {
        code: EXIT_BROKKR,
        why: "it runs cargo, which `brokkr lock run` doesn't do. Use `brokkr check -p PKG`, \
              `brokkr test -p PKG`, `brokkr clippy`, `brokkr build` or `brokkr run`. If none of \
              them can do what you need, don't run cargo another way: stop, and tell the user \
              what you could not run"
            .into(),
    })
}

/// Look the command up only now: a toolchain or `PATH` directory can change
/// while brokkr waits.
fn run_under(
    console: &ConsoleSession,
    argv: &[String],
    cwd: &Path,
    lock: &LockGuard,
    signals: &CommandSignals,
) -> Result<Ending, NotStarted> {
    let Some((name, args)) = argv.split_first() else {
        return Err(DevError::Internal("lock run parsed no command".into()).into());
    };
    let path = resolve(name, cwd, crate::startup::lookup_path())?;
    let program = AbsoluteExecutable::new(path.clone())
        .ok_or_else(|| DevError::Internal("the working directory is not absolute".into()))?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_lock_command(console, &program, &args, cwd, name, lock, signals).map_err(|error| {
        match error {
            ExactSpawnError::Setup(error) => error.into(),
            ExactSpawnError::Exec(error) => NotStarted {
                // A script whose interpreter is missing also fails as ENOENT.
                code: if std::fs::metadata(&path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    EXIT_NOT_FOUND
                } else {
                    EXIT_NOT_EXECUTABLE
                },
                why: format!("cannot execute {}: {error}", crate::output::path(&path)),
            },
        }
    })
}

/// A name with a slash is a path, which the exec itself judges. Any other is
/// searched on `PATH`.
fn resolve(name: &str, cwd: &Path, path: Option<&std::ffi::OsStr>) -> Result<PathBuf, NotStarted> {
    if name.contains('/') {
        return Ok(cwd.join(name));
    }
    resolve_executable(name, cwd, path).map_err(|error| NotStarted {
        code: if error.found {
            EXIT_NOT_EXECUTABLE
        } else {
            EXIT_NOT_FOUND
        },
        why: error.reason,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::time::{Duration, Instant};

    /// Run `argv` under this test process's scratch lock.
    fn run(argv: &[&str], cwd: &Path) -> Result<Ending, NotStarted> {
        let console = &ConsoleSession::new();
        let (project_root, build_root) = project::detect_roots()?;
        let lock = lockfile::test_hold(console, &project_root, &build_root);
        let signals = CommandSignals::install(console);
        let argv: Vec<String> = argv.iter().map(|&arg| arg.to_owned()).collect();
        run_under(console, &argv, cwd, &lock, &signals)
    }

    /// These set process-wide signal state, so each runs in a process of its
    /// own. Returns whether this is that process.
    fn isolated(name: &str) -> bool {
        const CHILD: &str = "BROKKR_TEST_LOCK_RUN_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("lock_run::tests::{name}"),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{}{}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
        false
    }

    #[test]
    fn path_search_remembers_refusals_until_a_runnable_match() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = crate::test_scratch::SCRATCH.dir("lock_run", "lookup");
        let task = dir.join("task");
        std::fs::write(&task, "").unwrap();
        std::fs::set_permissions(&task, std::fs::Permissions::from_mode(0o644)).unwrap();
        let path = Some(std::ffi::OsStr::new("missing::other"));
        assert_eq!(
            resolve("task", &dir, path).unwrap_err().code,
            EXIT_NOT_EXECUTABLE
        );
        assert_eq!(
            resolve("absent", &dir, path).unwrap_err().code,
            EXIT_NOT_FOUND
        );
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let runnable = dir.join("other/task");
        std::fs::write(&runnable, "").unwrap();
        std::fs::set_permissions(&runnable, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve("task", &dir, path).map_err(|e| e.why).unwrap(),
            runnable
        );
    }

    #[test]
    fn the_command_reports_its_own_status_or_why_it_never_started() {
        use std::os::unix::fs::PermissionsExt as _;
        if !isolated("the_command_reports_its_own_status_or_why_it_never_started") {
            return;
        }
        let dir = crate::test_scratch::SCRATCH.dir("lock_run", "status");
        assert!(matches!(
            run(&["sh", "-c", "exit 7"], &dir),
            Ok(Ending::Exited(7))
        ));
        assert!(matches!(
            run(&["sh", "-c", "kill -KILL $$"], &dir),
            Ok(Ending::Signalled(libc::SIGKILL))
        ));
        std::os::unix::fs::symlink("/bin/sh", dir.join("task")).unwrap();
        // With no operand after the script, `$0` is the shell's own argv[0].
        for name in ["sh", "./task"] {
            let script = format!(r#"test "$0" = {name}"#);
            assert!(
                matches!(run(&[name, "-c", &script], &dir), Ok(Ending::Exited(0))),
                "{name}"
            );
        }
        let script = dir.join("script");
        std::fs::write(&script, "#!/no/such/interpreter\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (name, code) in [
            ("brokkr-no-such-command", EXIT_NOT_FOUND),
            ("./absent", EXIT_NOT_FOUND),
            ("./script", EXIT_NOT_EXECUTABLE),
        ] {
            assert_eq!(run(&[name], &dir).unwrap_err().code, code, "{name}");
        }
    }

    #[test]
    fn cargo_is_refused_before_the_queue_and_told_what_to_do_instead() {
        let argv =
            |words: &[&str]| -> Vec<String> { words.iter().map(|&word| word.to_owned()).collect() };
        for words in [&["cargo", "test"][..], &["sh", "-c", "cd a && cargo tree"]] {
            let refusal = refuse_cargo(&argv(words)).unwrap_err();
            assert_eq!(refusal.code, EXIT_BROKKR);
            assert!(refusal.why.contains("tell the user"), "{}", refusal.why);
        }
        refuse_cargo(&argv(&["./swap-toolchain.sh", "cargo"])).unwrap();
    }

    /// The guard goes by the marker, and nothing beneath the command can pass
    /// for the hold itself.
    #[test]
    fn the_command_carries_the_marker_and_no_capability() {
        if !isolated("the_command_carries_the_marker_and_no_capability") {
            return;
        }
        let dir = crate::test_scratch::SCRATCH.dir("lock_run", "marker");
        let script = format!(
            "test \"${}\" = 1 && test -z \"${}\"",
            brokkr_child_env::LOCK_RUN_ENV,
            brokkr_child_env::CAPABILITY_ENV,
        );
        assert!(matches!(
            run(&["sh", "-c", &script], &dir),
            Ok(Ending::Exited(0))
        ));
    }

    /// A stop reaches the command as one SIGTERM, and a command that finishes
    /// its work after it keeps its own exit status, well past the grace other
    /// children get. A hangup is not a stop.
    #[test]
    fn a_stop_waits_for_the_command_and_a_hangup_is_absorbed() {
        if !isolated("a_stop_waits_for_the_command_and_a_hangup_is_absorbed") {
            return;
        }
        let dir = crate::test_scratch::SCRATCH.dir("lock_run", "stop");
        let ready = dir.join("ready");
        let watched = ready.clone();
        let stopper = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !watched.exists() {
                assert!(Instant::now() < deadline, "the command never got ready");
                std::thread::sleep(Duration::from_millis(10));
            }
            for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGQUIT, libc::SIGTERM] {
                // SAFETY: a signal to this test process, which handles it.
                assert_eq!(unsafe { libc::kill(libc::getpid(), signal) }, 0);
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let script = "n=0; trap 'n=$((n+1))' TERM; trap 'exit 99' HUP QUIT; touch ready; \
                      while [ $n = 0 ]; do sleep 0.05; done; \
                      i=0; while [ $i -lt 40 ]; do sleep 0.05; i=$((i+1)); done; exit $((40+n))";
        assert!(matches!(
            run(&["sh", "-c", script], &dir),
            Ok(Ending::Exited(41))
        ));
        stopper.join().unwrap();
    }

    #[test]
    fn hangup_at_final_admission() {
        if !isolated("hangup_at_final_admission") {
            return;
        }
        let signals = CommandSignals::install(&ConsoleSession::new());
        signals.before_launch();
        let permit = crate::shutdown::launch_permit().unwrap().unwrap();
        assert!(permit.admit_command());
        // Model the parent still inside spawn, before registration.
        // SAFETY: these signals target this isolated process with handlers installed.
        unsafe {
            assert_eq!(libc::raise(libc::SIGHUP), 0);
            assert!(permit.allowed());
            assert_eq!(libc::raise(libc::SIGTERM), 0);
            assert!(!permit.allowed());
        }
    }

    #[test]
    fn inherited_auto_reap_is_cleared_before_supervision() {
        if !isolated("inherited_auto_reap_is_cleared_before_supervision") {
            return;
        }
        // SAFETY: this isolated test owns the disposition.
        unsafe {
            assert_ne!(libc::signal(libc::SIGCHLD, libc::SIG_IGN), libc::SIG_ERR);
        }
        crate::shutdown::require_waitable_children();
        // SAFETY: query the disposition by replacing it with the same default.
        assert_eq!(
            unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) },
            libc::SIG_DFL
        );
    }

    #[test]
    fn a_stop_before_the_launch_starts_nothing() {
        if !isolated("a_stop_before_the_launch_starts_nothing") {
            return;
        }
        let console = &ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("lock_run", "stopped_first");
        let (project_root, build_root) = project::detect_roots().unwrap();
        let lock = lockfile::test_hold(console, &project_root, &build_root);
        let signals = CommandSignals::install(console);
        // SAFETY: a signal to this test process, which handles it.
        assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
        let argv = ["touch".to_owned(), "ran".to_owned()];
        let refusal = run_under(console, &argv, &dir, &lock, &signals).unwrap_err();
        assert_eq!(refusal.code, EXIT_BROKKR);
        assert!(!dir.join("ran").exists());
    }

    /// What the command leaves in its group is gone before the hold can end.
    #[test]
    fn leftovers_in_the_group_are_killed_when_the_command_exits() {
        if !isolated("leftovers_in_the_group_are_killed_when_the_command_exits") {
            return;
        }
        let dir = crate::test_scratch::SCRATCH.dir("lock_run", "leftovers");
        assert!(matches!(
            run(&["sh", "-c", "sleep 60 & echo $! > pid"], &dir),
            Ok(Ending::Exited(0))
        ));
        let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
        let stat = PathBuf::from(format!("/proc/{}/stat", pid.trim()));
        let deadline = Instant::now() + Duration::from_secs(5);
        // Reparented, so whoever adopts it reaps it.
        while std::fs::read_to_string(&stat).is_ok_and(|stat| !stat.contains(") Z ")) {
            assert!(Instant::now() < deadline, "the leftover is still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
