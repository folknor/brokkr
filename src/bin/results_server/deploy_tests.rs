//! Deploy's declaration, restart and watchdog policy, and identity probes
//! against loopback responders.

#![allow(clippy::unwrap_used)]

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use crate::Limits;
use crate::deploy::{self, Clock, Declaration, RestartChild, RestartPlan, WatchError};
use crate::tests::{BUILD, server};

fn declared(url: &str, restart: &[&str], timeout_secs: u64) -> Declaration {
    Declaration {
        url: brokkr_results_client::from_identity_url(url).unwrap(),
        restart: restart.iter().map(|&s| s.to_owned()).collect(),
        timeout_secs,
    }
}

/// `converge` under the declaration's own deadline, from now.
fn converge(declaration: &Declaration, digest: &str, cwd: &Path) -> Result<(), String> {
    let deadline = declaration.deadline(Instant::now())?;
    deploy::converge(declaration, digest, cwd, deadline)
}

/// Send one scripted response over loopback and return the probe's verdict.
#[allow(
    clippy::unwrap_in_result,
    reason = "the Result is the probe's verdict; fixture failures should panic"
)]
fn observe_response(answer: Vec<u8>) -> Result<String, String> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    let responder = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        // A probe may stop reading as soon as it sees an error status or limit.
        drop(stream.write_all(&answer));
        done.send(()).unwrap();
    });
    let answer = deploy::observe(
        &deploy::probe_agent().unwrap(),
        &brokkr_results_client::from_identity_url(&format!("http://{addr}/bench")).unwrap(),
        Duration::from_secs(5),
    );
    finished.recv_timeout(Duration::from_secs(5)).unwrap();
    responder.join().unwrap();
    answer
}

#[test]
fn a_server_answering_with_this_build_confirms_the_deploy() {
    let server = server("deploy-ok", Limits::DEFAULT);
    let cwd = crate::SCRATCH.dir("deploy_tests", "deploy-ok-home");
    let declaration = declared(
        &format!("http://{}/bench", server.addr),
        &["touch", "ran"],
        10,
    );
    converge(&declaration, BUILD, &cwd).unwrap();
    assert!(
        cwd.join("ran").exists(),
        "the restart runs from the home directory"
    );
}

struct ManualClock {
    now: Cell<Instant>,
    delays: RefCell<Vec<Duration>>,
}

impl Default for ManualClock {
    fn default() -> Self {
        Self {
            now: Cell::new(Instant::now()),
            delays: RefCell::new(Vec::new()),
        }
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.now.get()
    }

    fn sleep(&self, delay: Duration) {
        self.delays.borrow_mut().push(delay);
        self.now.set(self.now() + delay);
    }
}

#[test]
fn deploy_accepts_userinfo_with_and_without_an_explicit_port() {
    for url in [
        "https://user:example@host/bench",
        "https://user:example@host:443/bench",
    ] {
        assert!(brokkr_results_client::from_identity_url(url).is_ok());
        assert!(brokkr_results_client::from_base(url).is_err());
    }
    let error = brokkr_results_client::from_identity_url("https://user:example@host:99999/bench")
        .unwrap_err();
    assert!(error.contains("port") && !error.contains("example"));
}

#[test]
fn a_failed_probe_keeps_the_latest_different_build() {
    let clock = ManualClock::default();
    let deadline = clock.now() + Duration::from_millis(350);
    let mut builds = ["a".repeat(32), "f".repeat(32)].into_iter();
    let error = deploy::probe_until(BUILD, deadline, &clock, |_| {
        builds.next().ok_or_else(|| "connection refused".to_owned())
    })
    .unwrap_err();
    assert!(error.contains("connection refused"));
    assert!(error.contains(&"f".repeat(32)));
    assert!(!error.contains(&"a".repeat(32)));
}

#[test]
fn probe_backoff_and_attempt_timeouts_fit_the_deadline() {
    let clock = ManualClock::default();
    let deadline = clock.now() + Duration::from_millis(350);
    let mut timeouts = Vec::new();
    let error = deploy::probe_until(BUILD, deadline, &clock, |timeout| {
        timeouts.push(timeout);
        if timeouts.len() == 1 {
            Err("it did not answer".into())
        } else {
            Ok("f".repeat(32))
        }
    })
    .unwrap_err();
    assert_eq!(error, format!("it answered with build {}", "f".repeat(32)));
    assert_eq!(timeouts, [350, 250, 50].map(Duration::from_millis));
    assert_eq!(
        *clock.delays.borrow(),
        [100, 200, 50].map(Duration::from_millis)
    );
    assert_eq!(clock.now(), deadline);
}

#[test]
fn a_probe_has_a_per_attempt_cap_and_only_an_on_time_match_counts() {
    let clock = ManualClock::default();
    let deadline = clock.now() + Duration::from_secs(12);
    deploy::probe_until(BUILD, deadline, &clock, |timeout| {
        assert_eq!(timeout, Duration::from_secs(10));
        Ok(BUILD.into())
    })
    .unwrap();
    assert!(clock.delays.borrow().is_empty());

    let error = deploy::probe_until(BUILD, deadline, &clock, |_| {
        clock.now.set(deadline);
        Ok(BUILD.into())
    })
    .unwrap_err();
    assert!(error.contains("after the deadline"), "{error}");
}

#[test]
fn a_failed_status_or_an_oversized_answer_never_counts() {
    let busy = observe_response(
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_vec(),
    )
    .unwrap_err();
    assert!(busy.contains("status 503"), "{busy}");

    let padding = " ".repeat(70 * 1024);
    let large = observe_response(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{padding}",
            padding.len()
        )
        .into_bytes(),
    )
    .unwrap_err();
    assert!(large.contains("could not be read"), "{large}");
}

struct FakeChild {
    poll: io::Result<Option<ExitStatus>>,
    kill: io::Result<()>,
    reap: Option<io::Result<ExitStatus>>,
}

impl RestartChild for FakeChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        std::mem::replace(&mut self.poll, Ok(None))
    }

    fn kill(&mut self) -> io::Result<()> {
        std::mem::replace(&mut self.kill, Ok(()))
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        self.reap.take().unwrap()
    }
}

#[test]
fn restart_keeps_argv_and_cwd_and_reports_failure_status() {
    let clock = ManualClock::default();
    let argv = ["env", "NAME=two words", "restart", ""].map(str::to_owned);
    let cwd = Path::new("/restart-home");
    let error = RestartPlan::new(&argv)
        .unwrap()
        .run(
            cwd,
            clock.now() + Duration::from_secs(1),
            &clock,
            |command| {
                assert_eq!(command.get_program(), "env");
                assert!(command.get_args().eq(argv[1..].iter().map(OsStr::new)));
                assert_eq!(command.get_current_dir(), Some(cwd));
                assert_eq!(command.get_envs().count(), 0);
                Ok(FakeChild {
                    poll: Ok(Some(ExitStatus::from_raw(1 << 8))),
                    kill: Ok(()),
                    reap: None,
                })
            },
        )
        .unwrap_err();
    assert!(error.contains("exit status: 1"), "{error}");
    assert!(clock.delays.borrow().is_empty());
}

#[test]
fn restart_caps_polling_and_reports_the_result_of_termination() {
    for (kill, reap, message) in [
        (
            Ok(()),
            Some(Ok(ExitStatus::from_raw(libc::SIGKILL))),
            "was killed and reaped",
        ),
        (
            Ok(()),
            Some(Ok(ExitStatus::from_raw(0))),
            "was reaped (exit status: 0)",
        ),
        (
            Ok(()),
            Some(Err(io::Error::from_raw_os_error(libc::ECHILD))),
            "reaping failed",
        ),
        (
            Err(io::Error::from_raw_os_error(libc::EPERM)),
            None,
            "kill failed",
        ),
    ] {
        let clock = ManualClock::default();
        let argv = ["restart".to_owned()];
        let error = RestartPlan::new(&argv)
            .unwrap()
            .run(
                Path::new("."),
                clock.now() + Duration::from_millis(55),
                &clock,
                |_| {
                    Ok(FakeChild {
                        poll: Ok(None),
                        kill,
                        reap,
                    })
                },
            )
            .unwrap_err();
        assert!(
            error.contains("did not finish within the deadline"),
            "{error}"
        );
        assert!(error.contains(message), "{error}");
        assert_eq!(*clock.delays.borrow(), [50, 5].map(Duration::from_millis));
    }
}

#[test]
fn a_deadline_already_passed_runs_no_restart() {
    let clock = ManualClock::default();
    let argv = ["restart".to_owned()];
    let launched = Cell::new(false);
    let error = RestartPlan::new(&argv)
        .unwrap()
        .run::<FakeChild>(Path::new("."), clock.now(), &clock, |_| {
            launched.set(true);
            Err(io::Error::other("unexpected launch"))
        })
        .unwrap_err();
    assert!(!launched.get());
    assert!(error.contains("before the restart command"), "{error}");
}

#[test]
fn the_watchdog_distinguishes_a_timeout_from_a_worker_that_stopped() {
    let (send, receive) = std::sync::mpsc::channel();
    assert!(matches!(
        deploy::watch_outcome(&receive, Duration::ZERO),
        Err(WatchError::TimedOut)
    ));
    send.send(7).unwrap();
    assert_eq!(deploy::watch_outcome(&receive, Duration::ZERO).unwrap(), 7);
    drop(send);
    assert!(matches!(
        deploy::watch_outcome(&receive, Duration::ZERO),
        Err(WatchError::Disconnected)
    ));
}

#[test]
fn only_an_answer_made_for_the_probe_by_this_protocol_counts() {
    let current = brokkr_bench_store::wire::PROTOCOL_VERSION;
    let next = current + 1;
    let good = format!(
        r#"{{"server":"brokkr-results-server","protocol":{current},"probe":"ab","build":"{BUILD}"}}"#
    );
    assert_eq!(deploy::judge(good.as_bytes(), "ab").unwrap(), BUILD);
    assert!(
        deploy::judge(good.as_bytes(), "cd")
            .unwrap_err()
            .contains("not made for this probe")
    );
    let other = good.replace("brokkr-results-server", "nginx");
    assert!(deploy::judge(other.as_bytes(), "ab").is_err());
    let protocol = good.replace(
        &format!(r#""protocol":{current}"#),
        &format!(r#""protocol":{next}"#),
    );
    assert!(
        deploy::judge(protocol.as_bytes(), "ab")
            .unwrap_err()
            .contains(&format!("protocol {next}"))
    );
    let no_build =
        format!(r#"{{"server":"brokkr-results-server","protocol":{current},"probe":"ab"}}"#);
    assert!(
        deploy::judge(no_build.as_bytes(), "ab")
            .unwrap_err()
            .contains("no build")
    );
    assert!(deploy::judge(b"<html>", "ab").is_err());
}

#[test]
fn a_missing_declaration_is_no_server_and_a_bad_one_is_refused() {
    let dir = crate::SCRATCH.dir("deploy_tests", "deploy-declaration");
    let path = dir.join("deploy.toml");
    assert!(deploy::load(&path).unwrap().is_none());

    std::fs::write(
        &path,
        "url = \"http://127.0.0.1:8650/bench\"\nrestart = [\"true\"]\n",
    )
    .unwrap();
    let loaded = deploy::load(&path).unwrap().unwrap();
    assert_eq!(loaded.timeout_secs, 300);

    let huge = format!(
        "url = \"http://h/bench\"\nrestart = [\"true\"]\ntimeout_secs = {}\n",
        i64::MAX
    );
    std::fs::write(&path, huge).unwrap();
    let loaded = deploy::load(&path).unwrap().unwrap();
    assert!(
        loaded
            .deadline(Instant::now())
            .unwrap_err()
            .contains("too large")
    );

    for (text, expect) in [
        (
            "url = \"ftp://h/bench\"\nrestart = [\"true\"]\n",
            "not http",
        ),
        ("url = \"http://\"\nrestart = [\"true\"]\n", "url"),
        (
            "url = \"http://h/bench?x=1\"\nrestart = [\"true\"]\n",
            "query",
        ),
        ("url = \"http://h/bench\"\nrestart = []\n", "no command"),
        (
            "url = \"http://h/bench\"\nrestart = [\"true\"]\ntimeout_secs = 0\n",
            "is 0",
        ),
        (
            "url = \"http://h/bench\"\nrestart = [\"true\"]\nhost = \"x\"\n",
            "invalid deploy declaration at line 3",
        ),
    ] {
        std::fs::write(&path, text).unwrap();
        let error = deploy::load(&path).unwrap_err();
        assert!(error.contains(expect), "{text}: {error}");
    }

    let dangling = dir.join("dangling.toml");
    std::os::unix::fs::symlink(dir.join("gone.toml"), &dangling).unwrap();
    let error = deploy::load(&dangling).unwrap_err();
    assert!(error.contains("cannot read"), "{error}");
}

#[test]
fn declaration_decode_errors_omit_source_and_custom_field_names() {
    let dir = crate::SCRATCH.dir("deploy_tests", "deploy-decode-errors");
    let path = dir.join("deploy.toml");
    for (text, line) in [
        (
            "restart = [\"true\"]\nurl = \"https://user:secret@host/bench\" trailing\n",
            2,
        ),
        (
            "restart = [\"true\"]\nurl = \"http://h/bench\"\n\"user:secret\" = true\n",
            3,
        ),
    ] {
        std::fs::write(&path, text).unwrap();
        let error = deploy::load(&path).unwrap_err();
        assert!(error.contains("deploy.toml"), "{error}");
        assert!(
            error.contains(&format!("invalid deploy declaration at line {line}")),
            "{error}"
        );
        assert!(!error.contains("secret"), "{error}");
    }
}

#[test]
fn the_declaration_allows_regular_symlinks_and_refuses_fifos_and_oversized_files() {
    let dir = crate::SCRATCH.dir("deploy_tests", "deploy-file-bounds");
    let regular = dir.join("regular.toml");
    let link = dir.join("linked.toml");
    let fifo = dir.join("fifo.toml");
    let text = "url = \"http://h/bench\"\nrestart = [\"true\"]\n";
    let mut padded = text.to_owned();
    let limit = usize::try_from(deploy::DECLARATION_LIMIT).unwrap();
    padded.extend(std::iter::repeat_n(' ', limit - text.len()));
    std::fs::write(&regular, &padded).unwrap();
    std::os::unix::fs::symlink(&regular, &link).unwrap();
    assert!(deploy::load(&link).unwrap().is_some());
    padded.push(' ');
    std::fs::write(&regular, padded).unwrap();
    assert!(deploy::load(&link).unwrap_err().contains("exceeds"));

    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is NUL-terminated and lives through the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    assert!(deploy::load(&fifo).unwrap_err().contains("regular file"));

    // A readable open of a socket fails with ENXIO, so only a type check
    // before any open reports it as not a regular file. The scratch path can
    // exceed SUN_LEN, so bind through a short procfs name for the directory.
    use std::os::fd::AsRawFd as _;
    let handle = std::fs::File::open(&dir).unwrap();
    let short = format!("/proc/self/fd/{}/socket.toml", handle.as_raw_fd());
    let _listener = std::os::unix::net::UnixListener::bind(short).unwrap();
    let socket = dir.join("socket.toml");
    assert!(deploy::load(&socket).unwrap_err().contains("regular file"));
    let device = dir.join("device.toml");
    std::os::unix::fs::symlink("/dev/null", &device).unwrap();
    assert!(deploy::load(&device).unwrap_err().contains("regular file"));
}

#[test]
fn restart_nul_bytes_are_refused_without_echoing_the_argv() {
    let dir = crate::SCRATCH.dir("deploy_tests", "deploy-invalid-argv");
    let path = dir.join("deploy.toml");
    std::fs::write(
        &path,
        "url = \"http://h/bench\"\nrestart = [\"true\", \"secret\\u0000\"]\n",
    )
    .unwrap();
    let error = deploy::load(&path).unwrap_err();
    assert!(error.contains("NUL byte"), "{error}");
    assert!(!error.contains("secret"), "{error}");
}
