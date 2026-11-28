//! `brokkr-results-server deploy`: restart this host's server, if it has
//! one, and confirm that the endpoint it declares answers with this build.
//!
//! Meant to run after every install on every machine, as a fleet tool's hook
//! does, so the host decides by its own state: a declaration file, fixed
//! under the home directory and read without XDG lookup, so a hook with a
//! stripped environment finds the same file a login shell does. No file is
//! no server here, a success that touches nothing. Nothing about a service
//! manager is compiled in: the declaration names the restart command, and the
//! proof comes from the new process itself, which reports the digest of the
//! executable it runs on its identity route. Success means the restart
//! command succeeded and, within the deadline, the declared endpoint answered
//! a fresh probe with this executable's digest; not that the store answers
//! bench requests, that the process stays up, or which build serves once
//! overlapping deploys end.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::identity::{self, SERVER};
use crate::store::wire;

/// Where the declaration lives, relative to the home directory.
pub(crate) const DECLARATION: &str = ".config/brokkr-results-server/deploy.toml";

/// The deadline when the declaration names none.
const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// Bounds discovery of the declaration, before its own timeout is known.
const DECLARATION_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const DECLARATION_LIMIT: u64 = 64 * 1024;

/// One probe's own bound, within what remains of the deadline.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest identity answer read.
const ANSWER_LIMIT: u64 = 64 * 1024;

/// The first and the longest wait between probes.
const BACKOFF_FIRST: Duration = Duration::from_millis(100);
const BACKOFF_MAX: Duration = Duration::from_secs(2);

/// How often a running restart command is checked on.
const RESTART_POLL: Duration = Duration::from_millis(50);

/// This host's results server, as its operator declared it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Declaration {
    /// The endpoint probed: the server on this host directly, normally its
    /// loopback listen address, `http://127.0.0.1:8650/bench`.
    pub(crate) url: String,
    /// The command that restarts it, run directly (no shell) from the home
    /// directory with the environment deploy was given.
    pub(crate) restart: Vec<String>,
    /// Seconds from deploy startup on the monotonic clock.
    #[serde(default = "default_timeout")]
    pub(crate) timeout_secs: u64,
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

/// What the watchdog allows past the deadline, so the deploy's own account
/// of a deadline it reached arrives before the watchdog's.
const GRACE: Duration = Duration::from_secs(1);

/// The one line deploy says when it is done. Best effort: the deploy has
/// happened or not by now, and a closed stdout changes neither.
fn say(message: &str) {
    use std::io::Write;
    match writeln!(std::io::stdout(), "brokkr-results-server: {message}") {
        Ok(()) | Err(_) => {}
    }
}

/// The command: find the declaration under `$HOME` and act on it. The
/// work runs on a thread of its own and the caller waits for it until the
/// deadline (and [`GRACE`]), so nothing it blocks on, a spawn, a reap or a
/// TLS handshake, can hold the deploy past its declared bound.
pub(crate) fn run() -> Result<(), String> {
    let started = Instant::now();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or("HOME is unset or not an absolute path")?;
    let path = home.join(DECLARATION);
    let load_path = path.clone();
    let declaration =
        watched(started + DECLARATION_TIMEOUT, move || load(&load_path)).map_err(|error| {
            match error {
                WatchError::TimedOut => format!(
                    "reading {} exceeded {} s",
                    path.display(),
                    DECLARATION_TIMEOUT.as_secs()
                ),
                error => format!("cannot load {}: {error}", path.display()),
            }
        })??;
    let Some(declaration) = declaration else {
        say(&format!(
            "no {} here: this host serves no results server; nothing to deploy",
            path.display()
        ));
        return Ok(());
    };
    let deadline = declaration.deadline(started)?;
    let timeout = declaration.timeout_secs;
    if Instant::now() >= deadline {
        return Err(format!(
            "the {timeout} s deploy deadline passed while loading the declaration"
        ));
    }
    let watch_deadline = deadline.checked_add(GRACE).unwrap_or(deadline);
    let digest = watched(watch_deadline, move || {
        let digest = identity::executable_digest()?;
        converge(&declaration, &digest, &home, deadline)?;
        Ok::<_, String>(digest)
    })
    .map_err(|error| match error {
        WatchError::TimedOut => format!(
            "the deploy did not finish within {timeout} s; what it started may still complete"
        ),
        error => error.to_string(),
    })??;
    say(&format!(
        "the declared endpoint answers with this build ({digest})"
    ));
    Ok(())
}

#[derive(Debug)]
pub(crate) enum WatchError {
    Spawn(io::Error),
    TimedOut,
    Disconnected,
}

impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "cannot start the deploy worker: {error}"),
            Self::TimedOut => f.write_str("the deploy worker timed out"),
            Self::Disconnected => {
                f.write_str("the deploy worker stopped without reporting an outcome")
            }
        }
    }
}

/// Run work on its own thread and wait until the supplied deadline. The
/// process may exit while blocked work is still pending.
fn watched<T: Send + 'static>(
    deadline: Instant,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, WatchError> {
    let (done, outcome) = mpsc::channel();
    std::thread::Builder::new()
        .name("deploy".into())
        .spawn(move || {
            // The caller may have stopped waiting; then nobody needs this.
            drop(done.send(work()));
        })
        .map_err(WatchError::Spawn)?;
    watch_outcome(&outcome, deadline.saturating_duration_since(Instant::now()))
}

pub(crate) fn watch_outcome<T>(outcome: &Receiver<T>, wait: Duration) -> Result<T, WatchError> {
    outcome.recv_timeout(wait).map_err(|error| match error {
        RecvTimeoutError::Timeout => WatchError::TimedOut,
        RecvTimeoutError::Disconnected => WatchError::Disconnected,
    })
}

/// The declaration at `path`, none when there is no file. A link to
/// nothing is a broken declaration, not an absent one.
pub(crate) fn load(path: &Path) -> Result<Option<Declaration>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot inspect {}: {e}", path.display())),
    }
    // Nonblocking open also covers a FIFO substituted between inspection and open.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "{}: the deploy declaration must be a regular file",
            path.display()
        ));
    }
    let too_large = || {
        format!(
            "{}: the deploy declaration exceeds {DECLARATION_LIMIT} bytes",
            path.display()
        )
    };
    if metadata.len() > DECLARATION_LIMIT {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(DECLARATION_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if !u64::try_from(bytes.len()).is_ok_and(|length| length <= DECLARATION_LIMIT) {
        return Err(too_large());
    }
    let text =
        std::str::from_utf8(&bytes).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let declaration: Declaration = toml::from_str(text).map_err(|e| {
        // The source excerpt and the decoder's message can expose values or keys.
        let location = e
            .span()
            .and_then(|span| text.as_bytes().get(..span.start))
            .map_or_else(String::new, |before| {
                let line = before.iter().filter(|&&byte| byte == b'\n').count() + 1;
                format!(" at line {line}")
            });
        format!("{}: invalid deploy declaration{location}", path.display())
    })?;
    declaration
        .check()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(declaration))
}

impl Declaration {
    fn check(&self) -> Result<(), String> {
        // The declaration may contain userinfo, even when its URL fails to
        // parse. Name the setting in diagnostics without printing its value.
        if self.url.contains(['?', '#']) {
            return Err("url has a query or fragment; deploy adds its own probe".to_owned());
        }
        let uri: ureq::http::Uri = self
            .url
            .parse()
            .map_err(|e| format!("url does not parse: {e}"))?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) {
            return Err("url is not http or https".to_owned());
        }
        if uri.host().is_none_or(str::is_empty) {
            return Err("url names no host".to_owned());
        }
        RestartPlan::new(&self.restart)?;
        if self.timeout_secs == 0 {
            return Err("timeout_secs is 0".to_owned());
        }
        Ok(())
    }

    /// The instant the deploy must be done by, counted from `start`.
    pub(crate) fn deadline(&self, start: Instant) -> Result<Instant, String> {
        start
            .checked_add(Duration::from_secs(self.timeout_secs))
            .ok_or_else(|| format!("timeout_secs {} is too large", self.timeout_secs))
    }
}

/// Run the restart command from `cwd`, then probe until the endpoint answers
/// with `digest`, all by `deadline`.
pub(crate) fn converge(
    declaration: &Declaration,
    digest: &str,
    cwd: &Path,
    deadline: Instant,
) -> Result<(), String> {
    RestartPlan::new(&declaration.restart)?.run(cwd, deadline, &Monotonic, Command::spawn)?;
    confirm(&declaration.url, digest, deadline).map_err(|last| {
        format!(
            "the declared endpoint did not answer with this build ({digest}) within {} s of deploy starting; last: {last}",
            declaration.timeout_secs
        )
    })
}

pub(crate) trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, delay: Duration);
}

struct Monotonic;

impl Clock for Monotonic {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, delay: Duration) {
        std::thread::sleep(delay);
    }
}

pub(crate) struct RestartPlan<'a> {
    argv: &'a [String],
    program: &'a str,
    args: &'a [String],
}

impl<'a> RestartPlan<'a> {
    pub(crate) fn new(argv: &'a [String]) -> Result<Self, String> {
        let (program, args) = argv.split_first().ok_or("restart names no command")?;
        if program.is_empty() {
            return Err("restart names no command".into());
        }
        if argv.iter().any(|arg| arg.contains('\0')) {
            return Err("restart contains a NUL byte".into());
        }
        Ok(Self {
            argv,
            program,
            args,
        })
    }

    pub(crate) fn run<C: RestartChild>(
        &self,
        cwd: &Path,
        deadline: Instant,
        clock: &impl Clock,
        launch: impl FnOnce(&mut Command) -> io::Result<C>,
    ) -> Result<(), String> {
        let shown = || self.argv.join(" ");
        let mut command = Command::new(self.program);
        // The declaration controls PATH lookup and the environment. Output
        // remains the restart command's direct connection to the caller.
        command
            .args(self.args)
            .current_dir(cwd)
            .stdin(Stdio::null());
        // Reading the executable may have used the entire deploy budget.
        if clock.now() >= deadline {
            return Err(format!(
                "the deadline passed before the restart command `{}` was run",
                shown()
            ));
        }
        let mut child = launch(&mut command)
            .map_err(|e| format!("cannot run the restart command `{}`: {e}", shown()))?;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => {
                    return Err(format!(
                        "the restart command `{}` failed: {status}",
                        shown()
                    ));
                }
                Ok(None) => {}
                Err(e) => {
                    let ended = stop(&mut child);
                    return Err(format!(
                        "cannot wait for the restart command `{}`: {e}; {ended}",
                        shown()
                    ));
                }
            }
            let remaining = deadline.saturating_duration_since(clock.now());
            if remaining.is_zero() {
                let ended = stop(&mut child);
                return Err(format!(
                    "the restart command `{}` did not finish within the deadline; {ended}; what it started may still complete",
                    shown()
                ));
            }
            clock.sleep(RESTART_POLL.min(remaining));
        }
    }
}

pub(crate) trait RestartChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    fn kill(&mut self) -> io::Result<()>;
    fn wait(&mut self) -> io::Result<ExitStatus>;
}

impl RestartChild for Child {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }

    fn kill(&mut self) -> io::Result<()> {
        Child::kill(self)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        Child::wait(self)
    }
}

enum Termination {
    Reaped(ExitStatus),
    KillFailed(io::Error),
    ReapFailed(io::Error),
}

impl std::fmt::Display for Termination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reaped(status) if status.signal() == Some(libc::SIGKILL) => {
                f.write_str("the command was killed and reaped")
            }
            Self::Reaped(status) => write!(f, "the command was reaped ({status})"),
            Self::KillFailed(error) => write!(f, "kill failed: {error}; the command may still run"),
            Self::ReapFailed(error) => write!(f, "kill succeeded but reaping failed: {error}"),
        }
    }
}

/// A failed kill skips the reap. The deploy watchdog covers a blocked wait.
fn stop(child: &mut impl RestartChild) -> Termination {
    match child.kill() {
        Ok(()) => match child.wait() {
            Ok(status) => Termination::Reaped(status),
            Err(error) => Termination::ReapFailed(error),
        },
        Err(error) => Termination::KillFailed(error),
    }
}

/// Probe `url` until an answer reports `digest`. The error is the last
/// thing seen when the deadline passed.
fn confirm(url: &str, digest: &str, deadline: Instant) -> Result<(), String> {
    let agent = probe_agent();
    probe_until(digest, deadline, &Monotonic, |timeout| {
        observe(&agent, url, timeout)
    })
}

pub(crate) fn probe_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        // The declared endpoint, not whatever the environment routes it to.
        .proxy(None)
        .max_idle_connections(0)
        .max_idle_connections_per_host(0)
        .build();
    ureq::Agent::new_with_config(config)
}

// Deploy polls for identity convergence and shares one deadline with the
// restart. Publication retries admit full attempts and track write evidence.
pub(crate) fn probe_until(
    digest: &str,
    deadline: Instant,
    clock: &impl Clock,
    mut probe: impl FnMut(Duration) -> Result<String, String>,
) -> Result<(), String> {
    let mut backoff = BACKOFF_FIRST;
    let mut last = "no probe was sent".to_owned();
    loop {
        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() {
            return Err(last);
        }
        match probe(remaining.min(PROBE_TIMEOUT)) {
            Ok(build) if build == digest => {
                return if clock.now() < deadline {
                    Ok(())
                } else {
                    Err("it answered with this build after the deadline".into())
                };
            }
            Ok(build) => last = format!("it answered with build {build}"),
            Err(why) => last = why,
        }
        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() {
            return Err(last);
        }
        clock.sleep(backoff.min(remaining));
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// One probe: the build a valid answer made for it reports.
pub(crate) fn observe(agent: &ureq::Agent, url: &str, timeout: Duration) -> Result<String, String> {
    let probe = identity::fresh_probe()?;
    let mut response = agent
        .get(&format!("{url}?probe={probe}"))
        .header(wire::PROTOCOL_HEADER, wire::PROTOCOL_VERSION.to_string())
        .config()
        .timeout_global(Some(timeout))
        .build()
        .call()
        .map_err(|e| format!("it did not answer: {e}"))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!("it answered status {status}"));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(ANSWER_LIMIT)
        .read_to_vec()
        .map_err(|e| format!("its answer could not be read: {e}"))?;
    judge(&body, &probe)
}

/// The build an identity answer reports, if it is one made for `probe` by a
/// server of this protocol.
pub(crate) fn judge(body: &[u8], probe: &str) -> Result<String, String> {
    let answer: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "its answer is not JSON".to_owned())?;
    let field = |name: &str| answer.get(name).and_then(serde_json::Value::as_str);
    if field("server") != Some(SERVER) {
        return Err("its answer is not a brokkr results server's".to_owned());
    }
    let protocol = answer.get("protocol").and_then(serde_json::Value::as_u64);
    if protocol != Some(u64::from(wire::PROTOCOL_VERSION)) {
        return Err(format!(
            "it speaks protocol {}, this build {}",
            protocol.map_or_else(|| "none".to_owned(), |p| p.to_string()),
            wire::PROTOCOL_VERSION
        ));
    }
    if field("probe") != Some(probe) {
        return Err("its answer was not made for this probe".to_owned());
    }
    match field("build") {
        Some(build) if build.len() == 32 && build.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(build.to_ascii_lowercase())
        }
        _ => Err("it reports no build".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_refusal_omits_credentials() {
        let declaration = Declaration {
            url: "http://user:secret@host/bench?unexpected=1".to_owned(),
            restart: vec!["true".to_owned()],
            timeout_secs: 10,
        };
        let Err(error) = declaration.check() else {
            panic!("deploy URL with a query accepted");
        };
        assert!(error.contains("query"), "{error}");
        assert!(!error.contains("user:secret"), "{error}");
    }

    #[test]
    fn an_uppercase_build_is_normalized_for_comparison() {
        let build = "00112233445566778899aabbccddeeff";
        let answer = serde_json::json!({
            "server": SERVER,
            "protocol": wire::PROTOCOL_VERSION,
            "probe": "ab",
            "build": build.to_ascii_uppercase(),
        });
        assert_eq!(
            judge(answer.to_string().as_bytes(), "ab").as_deref(),
            Ok(build)
        );
    }
}
