//! The per-user registry of `brokkr serve` generations.
//!
//! One generation is three files under `~/.brokkr/serves/`:
//!
//! - `<token>.lock`: the liveness flock and the immutable [`Intent`]. It is
//!   created, flocked and written in full under `registry.lock`, before the
//!   supervisor exists, so no reader ever finds an entry whose flock nobody
//!   holds yet. The launcher holds the flock through the supervisor's spawn,
//!   the supervisor inherits the same open file description and holds it for
//!   the rest of its life, so the flock is free exactly when no supervisor of
//!   the generation is executing its protocol.
//! - `<token>.state`: the mutable [`State`] the supervisor publishes (its own
//!   identity, then the server's), replaced whole by rename so a reader sees
//!   one version or the other. Absent means the generation is starting.
//! - `registry.lock`: serialises publishing an entry and retiring one.
//!
//! An entry is retired - its files removed - only once its flock is free and
//! a carrier scan finds none of its processes left (`super::carriers`); a held
//! entry is never unlinked.
//!
//! Serve is a local, single-user helper. It cleans up the server's process
//! group and sweeps token carriers in its recorded scope. This relies on
//! children staying visible and keeping the token if they leave the group.
//! Strict containment would require a delegated cgroup for each generation.

use crate::output::ConsoleSession;
crate::policy::declare! {
    REGISTRY_POLICIES in "src/serve/registry.rs" {
        const TOKEN_PREFIX_BYTES: Bytes(usize) = 8;
        "Displayed serve stop ID prefix length";
    }
}

use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::lockfile::{RunToken, escape_value, unescape_value};
use crate::process::{BootId, HostScope, Pid, ProcIdentity, StartTicks};

use super::Deadline;

const LOCK_EXT: &str = "lock";
const STATE_EXT: &str = "state";
const REGISTRY_LOCK: &str = "registry.lock";

/// The registry directory: `~/.brokkr/serves/`, or one scratch directory per
/// test process under `cfg(test)`, so no test reads or writes the real one.
pub(super) fn dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        Some(
            DIR.get_or_init(|| crate::test_scratch::scratch("serve", "registry"))
                .clone(),
        )
    }
    #[cfg(not(test))]
    {
        crate::user_dirs::serves_dir()
    }
}

/// What a generation was started as, written once before its supervisor
/// exists. Everything a reader needs to name, stop or reconcile it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Intent {
    pub(crate) token: RunToken,
    /// The brokkr project name, or `brokkr` outside a configured project.
    pub(crate) project: String,
    /// Whether a `brokkr.toml` was found, so `project` is its key and not the
    /// unconfigured stand-in, which is also the brokkr project's own key.
    /// `brokkr kill` lists a serve under the caller's scope by it. A record
    /// without the key reads as configured.
    pub(crate) configured: bool,
    /// The state root (the directory holding `brokkr.toml`): with `name`, the
    /// identity a start replaces.
    pub(crate) root: PathBuf,
    pub(crate) name: String,
    /// The cargo target the program was built from.
    pub(crate) target: String,
    /// The generation directory (`.brokkr/serve/<name>.<token>/`).
    pub(crate) generation: PathBuf,
    /// The program, as linked into the generation directory.
    pub(crate) program: PathBuf,
    /// The `--with` executable, as linked into the generation directory.
    pub(crate) with: Option<PathBuf>,
    pub(crate) args: Vec<String>,
    /// The `--commit` worktree slots the server and peer were built in, as
    /// admission chose them. While the generation is outstanding, worktree
    /// removal refuses each one (`super::pinning`), since the server can
    /// still read through them: loader paths, or paths a build embedded from
    /// `CARGO_MANIFEST_DIR`. A record written without the key pins nothing.
    pub(crate) worktrees: Vec<PathBuf>,
    /// The program's working directory: the build root, as for `run`.
    pub(crate) cwd: PathBuf,
    pub(crate) log: PathBuf,
    /// The server's SIGTERM grace before its group is SIGKILLed.
    pub(crate) grace: Duration,
    /// The launcher's boot and PID and time namespaces: where the recorded
    /// identities mean what they say, and the only place a carrier scan can
    /// see the generation's processes.
    pub(crate) boot_id: String,
    pub(crate) pid_ns: String,
    pub(crate) time_ns: String,
    /// Seconds since the epoch at launch; `None` when the clock read before
    /// the epoch, stored as `launched=-`.
    pub(crate) launched: Option<u64>,
}

impl Intent {
    pub(crate) fn short_id(&self) -> &str {
        short_id(&self.token)
    }

    fn render(&self) -> String {
        let mut out = String::new();
        let mut line = |key: &str, value: String| {
            out.push_str(key);
            out.push('=');
            out.push_str(&value);
            out.push('\n');
        };
        line("token", self.token.as_str().to_owned());
        line("project", escape_value(&self.project));
        line("configured", u8::from(self.configured).to_string());
        render_path("root", &self.root, &mut line);
        line("name", escape_value(&self.name));
        line("target", escape_value(&self.target));
        render_path("generation", &self.generation, &mut line);
        render_path("program", &self.program, &mut line);
        if let Some(with) = &self.with {
            render_path("with", with, &mut line);
        }
        render_path("cwd", &self.cwd, &mut line);
        render_path("log", &self.log, &mut line);
        line("grace_ms", self.grace.as_millis().to_string());
        line("boot_id", escape_value(&self.boot_id));
        line("pid_ns", escape_value(&self.pid_ns));
        line("time_ns", escape_value(&self.time_ns));
        line(
            "launched",
            self.launched
                .map_or_else(|| "-".to_owned(), |secs| secs.to_string()),
        );
        for arg in &self.args {
            line("arg", escape_value(arg));
        }
        for slot in &self.worktrees {
            render_path("worktree", slot, &mut line);
        }
        out
    }

    /// Parse a record; `None` for anything incomplete. The first occurrence
    /// of a key wins, except `arg` and `worktree`, which repeat in order. Each
    /// `worktree` or `worktree_bytes` line is one slot of its own, so a list
    /// mixing UTF-8 and native paths keeps every entry.
    fn parse(text: &str) -> Option<Self> {
        let mut fields: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
        let mut args = Vec::new();
        let mut worktrees = Vec::new();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key == "arg" {
                args.push(unescape_value(value));
            } else if key == "worktree" {
                let value = unescape_value(value);
                if value.is_empty() {
                    return None;
                }
                worktrees.push(PathBuf::from(value));
            } else if key == "worktree_bytes" {
                worktrees.push(decode_path(&unescape_value(value))?);
            } else {
                fields.entry(key).or_insert_with(|| unescape_value(value));
            }
        }
        let take = |key: &str| fields.get(key).cloned();
        let path = |key: &str| {
            if let Some(bytes) = take(&format!("{key}_bytes")) {
                return decode_path(&bytes);
            }
            take(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Some(Self {
            token: RunToken::parse(&take("token")?)?,
            project: take("project")?,
            configured: take("configured").as_deref() != Some("0"),
            root: path("root")?,
            name: take("name").filter(|n| !n.is_empty())?,
            target: take("target")?,
            generation: path("generation")?,
            program: path("program")?,
            with: path("with"),
            cwd: path("cwd")?,
            log: path("log")?,
            grace: Duration::from_millis(take("grace_ms")?.parse().ok()?),
            boot_id: take("boot_id")?,
            pid_ns: take("pid_ns")?,
            time_ns: take("time_ns")?,
            launched: match take("launched")?.as_str() {
                "-" => None,
                secs => Some(secs.parse().ok()?),
            },
            args,
            worktrees,
        })
    }
}

// Keep UTF-8 paths in their existing fields. Use a separate field for
// native bytes so a literal name in an existing record is never redecoded.
fn render_path(key: &str, path: &Path, line: &mut impl FnMut(&str, String)) {
    if let Some(path) = path.to_str() {
        line(key, escape_value(path));
    } else {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let raw = path.as_os_str().as_bytes();
        let mut hex = String::with_capacity(raw.len() * 2);
        for &byte in raw {
            hex.push(char::from(HEX[usize::from(byte >> 4)]));
            hex.push(char::from(HEX[usize::from(byte & 15)]));
        }
        line(&format!("{key}_bytes"), hex);
    }
}

fn decode_path(hex: &str) -> Option<PathBuf> {
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return None;
    }
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    let raw = pairs
        .iter()
        .map(|pair| {
            let digits = std::str::from_utf8(pair).ok()?;
            let byte = u8::from_str_radix(digits, 16).ok()?;
            (byte != 0).then_some(byte)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(std::ffi::OsString::from_vec(raw).into())
}

/// The listed short form of a token.
pub(crate) fn short_id(token: &RunToken) -> &str {
    token.as_str().get(..TOKEN_PREFIX_BYTES).unwrap_or(token.as_str())
}

/// Where a generation's supervisor stands, as it last published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// The supervisor is up and its stop handling installed; no server yet.
    Supervising,
    /// The server runs.
    Serving,
    /// The server ended; the supervisor is sweeping what is left.
    Ended,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Supervising => "supervising",
            Self::Serving => "serving",
            Self::Ended => "ended",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "supervising" => Some(Self::Supervising),
            "serving" => Some(Self::Serving),
            "ended" => Some(Self::Ended),
            _ => None,
        }
    }
}

/// What the supervisor publishes about itself and its server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) supervisor: ProcIdentity,
    pub(crate) server: Option<ProcIdentity>,
    pub(crate) phase: Phase,
}

impl State {
    fn render(&self) -> String {
        let pair = |id: Option<&ProcIdentity>| {
            id.map(|id| (id.pid().get().to_string(), id.start().get().to_string()))
                .unwrap_or_default()
        };
        let (sup_pid, sup_start) = pair(Some(&self.supervisor));
        let (srv_pid, srv_start) = pair(self.server.as_ref());
        format!(
            "supervisor_pid={sup_pid}\nsupervisor_start={sup_start}\nserver_pid={srv_pid}\n\
             server_start={srv_start}\nphase={}\n",
            self.phase.as_str()
        )
    }

    fn parse(text: &str) -> Option<Self> {
        let mut fields: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for line in text.lines() {
            if let Some((key, value)) = line.split_once('=') {
                fields.entry(key).or_insert(value);
            }
        }
        let identity = |pid: &str, start: &str| -> Option<ProcIdentity> {
            let pid = Pid::new(fields.get(pid)?.parse().ok()?)?;
            let start = StartTicks::parse(fields.get(start)?)?;
            Some(ProcIdentity::new(pid, start))
        };
        Some(Self {
            supervisor: identity("supervisor_pid", "supervisor_start")?,
            server: identity("server_pid", "server_start"),
            phase: Phase::parse(fields.get("phase")?)?,
        })
    }
}

/// An exclusive hold on `registry.lock`, waited for. Released on drop.
struct RegistryLock {
    _file: std::fs::File,
}

impl RegistryLock {
    fn acquire(dir: &Path, deadline: Option<Deadline>) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(REGISTRY_LOCK))?;
        lock(&file, deadline)?;
        Ok(Self { _file: file })
    }
}

fn lock(file: &std::fs::File, deadline: Option<Deadline>) -> std::io::Result<()> {
    let Some(deadline) = deadline else {
        return lock_blocking(file);
    };
    loop {
        if deadline.remaining().is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for the serve registry lock",
            ));
        }
        if try_lock(file)? {
            return Ok(());
        }
        deadline.sleep(super::POLL);
    }
}

/// An exclusive flock, waited for.
fn lock_blocking(file: &std::fs::File) -> std::io::Result<()> {
    loop {
        // SAFETY: a descriptor the caller owns; no pointers.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// One non-blocking exclusive flock attempt: `Ok(true)` when taken.
fn try_lock(file: &std::fs::File) -> std::io::Result<bool> {
    loop {
        // SAFETY: a descriptor the caller owns; no pointers.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(false),
            Some(libc::EINTR) => {}
            _ => return Err(error),
        }
    }
}

pub(super) fn lock_path(dir: &Path, token: &RunToken) -> PathBuf {
    dir.join(format!("{}.{LOCK_EXT}", token.as_str()))
}

fn state_path(dir: &Path, token: &RunToken) -> PathBuf {
    dir.join(format!("{}.{STATE_EXT}", token.as_str()))
}

/// Publish a new generation: create its entry, take its flock and write the
/// intent, all under `registry.lock`. The returned file holds the flock; the
/// caller hands it to the supervisor and drops its own copy.
#[cfg(test)]
pub(super) fn publish(dir: &Path, intent: &Intent) -> std::io::Result<std::fs::File> {
    publish_before(dir, intent, None)
}

pub(super) fn publish_before(
    dir: &Path,
    intent: &Intent,
    deadline: Option<Deadline>,
) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    if u64::try_from(intent.grace.as_millis()).is_err() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "serve grace exceeds the registry's millisecond range",
        ));
    }
    let _registry = RegistryLock::acquire(dir, deadline)?;
    let path = lock_path(dir, &intent.token);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .read(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(&path)?;
    // Waited for, not tried: a lock-free reader's probe may hold the new
    // file's flock for a moment. It reads the entry as free meanwhile, and
    // any retirement it then attempts waits for `registry.lock` and finds
    // the flock held.
    let published = lock(&file, deadline).and_then(|()| {
        file.write_all(intent.render().as_bytes())?;
        file.sync_data()
    });
    if let Err(error) = published {
        drop(std::fs::remove_file(&path));
        return Err(error);
    }
    Ok(file)
}

/// Publish the supervisor's state, replacing the previous version whole.
pub(super) fn write_state(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    state: &State,
) -> std::io::Result<()> {
    // State is used within this boot. Replace the registry entry itself.
    crate::atomic_write::replace_no_follow(
        console,
        &state_path(dir, token),
        state.render().as_bytes(),
        None,
    )
}

/// One entry as a reader finds it.
#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) token: RunToken,
    /// Its flock is held: a supervisor (or, before the spawn, its launcher)
    /// is executing the protocol.
    pub(crate) held: bool,
    /// `None` when the record could not be read or parsed. Such an entry
    /// stays outstanding: nothing can be proved about it.
    pub(crate) intent: Option<Intent>,
    pub(crate) state: Option<State>,
}

/// The same error, kind kept, naming the registry path it happened at.
#[allow(clippy::needless_pass_by_value)] // Called with the error a `map_err` hands over.
fn at_path(path: &Path, error: std::io::Error) -> std::io::Error {
    std::io::Error::new(
        error.kind(),
        format!("{}: {error}", crate::output::path(path)),
    )
}

/// Every entry in the registry. A missing directory is an empty registry;
/// any other failure to read it is an error, never an empty answer.
pub(crate) fn entries(dir: &Path) -> std::io::Result<Vec<Entry>> {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(at_path(dir, e)),
    };
    let mut out = Vec::new();
    for item in listing {
        let item = item.map_err(|e| at_path(dir, e))?;
        let name = item.file_name();
        let Some((stem, ext)) = name.to_str().and_then(|n| n.split_once('.')) else {
            continue;
        };
        if ext != LOCK_EXT {
            continue;
        }
        let Some(token) = RunToken::parse(stem) else {
            continue;
        };
        if let Some(entry) = read_entry(dir, &token)? {
            out.push(entry);
        }
    }
    out.sort_by_key(|e| e.intent.as_ref().and_then(|i| i.launched));
    Ok(out)
}

/// Read one entry; `None` when it was retired between the listing and here.
pub(crate) fn read_entry(dir: &Path, token: &RunToken) -> std::io::Result<Option<Entry>> {
    let lock = lock_path(dir, token);
    // By name and unbounded: the registry lives under the user's home, which
    // no checked-out tree supplies, and only brokkr writes its records.
    let mut file = match std::fs::File::open(&lock) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(at_path(&lock, e)),
    };
    // The probe's own flock goes with `file` at the end of this function;
    // a free entry stays free, since nothing ever locks an existing entry.
    let held = !try_lock(&file).map_err(|e| at_path(&lock, e))?;
    // A record that cannot be read is an error, never an absent record: only
    // one that reads but does not parse is the incomplete publication of a
    // launcher that died mid-write, before any supervisor existed.
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| at_path(&lock, e))?;
    let intent = Intent::parse(&text);
    let state_file = state_path(dir, token);
    let state = match std::fs::read_to_string(&state_file) {
        Ok(text) => State::parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(at_path(&state_file, e)),
    };
    Ok(Some(Entry {
        token: token.clone(),
        held,
        intent,
        state,
    }))
}

/// Retire an entry whose flock is free: remove its state, its record, and the
/// served executables and environment from its generation directory. Keep the
/// log and try to remove any stages from interrupted writes. Refuses
/// (`Ok(false)`) an entry whose flock is held.
pub(super) fn retire(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    intent: Option<&Intent>,
) -> std::io::Result<bool> {
    retire_before(console, dir, token, intent, None)
}

pub(super) fn retire_before(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    intent: Option<&Intent>,
    deadline: Option<Deadline>,
) -> std::io::Result<bool> {
    let _registry = RegistryLock::acquire(dir, deadline)?;
    let path = lock_path(dir, token);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    if !try_lock(&file)? {
        return Ok(false);
    }
    // Delete inside the generation only through a real chain from the state
    // root: a link on the way, put there by a checkout change since the
    // launch, would aim the removals at another tree.
    let real_generation = intent.and_then(|intent| {
        let generation = &intent.generation;
        let serve = generation.parent()?;
        match crate::clean::layout::ProjectState::existing_store_dir_under(
            serve.parent()?,
            generation,
        ) {
            Ok(true) => Some(intent),
            Ok(false) => None,
            Err(e) => {
                console.warn(&format!(
                    "leaving the retired serve generation's files alone: {e}"
                ));
                None
            }
        }
    });
    if let Some(intent) = real_generation {
        match std::fs::remove_file(intent.generation.join(super::LAUNCH_ENV_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        for slot in [super::PROGRAM_SLOT, super::WITH_SLOT] {
            match std::fs::remove_dir_all(intent.generation.join(slot)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    let state = state_path(dir, token);
    let exit = real_generation.map(|intent| intent.generation.join(super::supervisor::EXIT_FILE));
    // The generation flock excludes the supervisor's writes, and the registry
    // flock prevents a new publication during cleanup. Keep the record until
    // after stage cleanup so a killed retirement can retry.
    for target in std::iter::once(&state).chain(exit.as_ref()) {
        if let Err(e) = crate::atomic_write::clear_per_process_stages(target) {
            console.warn(&format!(
                "cannot remove retired serve stages for {}: {e}",
                crate::output::path(target)
            ));
        }
    }
    let legacy_stage = state.with_extension("state.tmp");
    if let Err(e) = std::fs::remove_file(&legacy_stage)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        console.warn(&format!(
            "cannot remove retired serve stage {}: {e}",
            crate::output::path(&legacy_stage)
        ));
    }
    match std::fs::remove_file(state) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::remove_file(&path)?;
    Ok(true)
}

/// The scope an intent records: this host's boot id and this process's PID
/// and time namespaces, or `None` when any of them cannot be read. A start
/// refuses without it, since an intent with a gap could never be judged.
pub(super) fn local_scope() -> Option<(String, String, String)> {
    let scope = HostScope::current()?;
    Some((
        scope.boot().as_str().to_owned(),
        scope.pid_ns().get().to_string(),
        scope.time_ns().get().to_string(),
    ))
}

/// How a recorded scope relates to this reader's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    /// Same boot and same PID and time namespaces: a scan here sees the
    /// generation's processes.
    Here,
    /// A different boot id counts as historical because the registry is local.
    EarlierBoot,
    /// Another namespace, or a scope that cannot be established; nothing can
    /// be judged from here.
    Unknown,
}

/// Judge an intent's recorded scope from this reader. Every gap - a field
/// recorded empty, a boot id or namespace this reader cannot read - is
/// [`Scope::Unknown`], never a match.
pub(super) fn scope_of(intent: &Intent) -> Scope {
    let (Some(recorded), Some(local)) = (
        BootId::new(&intent.boot_id),
        crate::process::local_boot_id(),
    ) else {
        return Scope::Unknown;
    };
    if recorded != local {
        return Scope::EarlierBoot;
    }
    if intent.pid_ns.is_empty() || intent.time_ns.is_empty() {
        return Scope::Unknown;
    }
    if crate::process::shares_namespace_tokens(&intent.pid_ns, &intent.time_ns) {
        Scope::Here
    } else {
        Scope::Unknown
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn intent(name: &str) -> Intent {
        Intent {
            token: RunToken::parse("0123456789abcdef0123456789abcdef").unwrap(),
            project: "demo".into(),
            configured: false,
            root: "/r".into(),
            name: name.into(),
            target: "srv".into(),
            generation: "/r/state/serve/x".into(),
            program: "/r/state/serve/x/program/srv".into(),
            with: None,
            args: vec!["--port".into(), "a\nb".into(), String::new()],
            worktrees: Vec::new(),
            cwd: "/r".into(),
            log: "/r/state/serve/x/log".into(),
            grace: Duration::from_millis(5000),
            boot_id: "b".into(),
            pid_ns: "1".into(),
            time_ns: "2".into(),
            launched: Some(7),
        }
    }

    #[test]
    fn records_round_trip_and_incomplete_ones_are_refused() {
        let i = intent("srv");
        assert_eq!(Intent::parse(&i.render()), Some(i.clone()));
        let with = Intent {
            with: Some("/w".into()),
            ..i
        };
        assert_eq!(Intent::parse(&with.render()), Some(with));
        assert_eq!(Intent::parse("token=x\n"), None);

        let s = State {
            supervisor: ProcIdentity::new(Pid::new(5).unwrap(), StartTicks::new(9)),
            server: None,
            phase: Phase::Supervising,
        };
        assert_eq!(State::parse(&s.render()), Some(s.clone()));
        let s = State {
            server: Some(ProcIdentity::new(Pid::new(6).unwrap(), StartTicks::new(10))),
            phase: Phase::Serving,
            ..s
        };
        assert_eq!(State::parse(&s.render()), Some(s));
    }

    #[test]
    fn state_replaces_the_entry_without_following_either_link() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::symlink;

        let dir = crate::test_scratch::scratch("serve", "state_publication");
        let i = intent("srv");
        let _held = publish(&dir, &i).unwrap();
        let path = state_path(&dir, &i.token);
        let legacy_stage = path.with_extension("state.tmp");
        let old_state = dir.join("old-state");
        let old = "supervisor_pid=5\nsupervisor_start=9\nserver_pid=\n\
                   server_start=\nphase=supervising\n";
        std::fs::write(&old_state, old).unwrap();
        symlink(&old_state, &path).unwrap();
        symlink(&old_state, &legacy_stage).unwrap();
        let state = read_entry(&dir, &i.token).unwrap().unwrap().state.unwrap();
        assert_eq!(state.phase, Phase::Supervising);

        let serving = State {
            server: Some(ProcIdentity::new(Pid::new(6).unwrap(), StartTicks::new(10))),
            phase: Phase::Serving,
            ..state
        };
        write_state(console, &dir, &i.token, &serving).unwrap();

        assert!(path.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read_link(&legacy_stage).unwrap(), old_state);
        assert_eq!(std::fs::read_to_string(&old_state).unwrap(), old);
        assert_eq!(
            read_entry(&dir, &i.token).unwrap().unwrap().state,
            Some(serving)
        );
    }

    #[test]
    fn a_generation_round_trips_non_utf8_paths() {
        let path = PathBuf::from(std::ffi::OsString::from_vec(b"/root/\xff%0A".to_vec()));
        let i = Intent {
            program: path.join("program/srv"),
            with: Some(path.join("with/peer")),
            log: path.join("log"),
            generation: path.clone(),
            worktrees: vec![
                "/w/a".into(),
                path.join("slot"),
                "/w/b=c".into(),
                path.join("other"),
            ],
            cwd: path,
            ..intent("srv")
        };
        assert_eq!(Intent::parse(&i.render()), Some(i));
    }

    #[test]
    fn retiring_a_generation_removes_its_environment_and_peer_plan() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("serve", "retire-launch-files");
        let generation = dir.join("generation");
        let launch = generation
            .join(super::super::WITH_SLOT)
            .join(".brokkr-launch");
        std::fs::create_dir_all(&launch).unwrap();
        let plan = launch.join("peer.brokkr-plan");
        let env = generation.join(super::super::LAUNCH_ENV_FILE);
        let log = generation.join("log");
        for path in [&env, &plan, &log] {
            std::fs::write(path, b"data").unwrap();
        }
        let i = Intent {
            generation,
            log: log.clone(),
            ..intent("srv")
        };
        drop(publish(&dir, &i).unwrap());
        assert!(retire(console, &dir, &i.token, Some(&i)).unwrap());
        assert!(!env.exists());
        assert!(!plan.exists());
        assert!(log.exists());
    }

    #[test]
    fn publication_refuses_grace_the_reader_cannot_decode() {
        let dir = crate::test_scratch::scratch("serve", "grace_range");
        let mut i = intent("srv");
        i.grace = Duration::from_secs(crate::serve::MAX_GRACE_SECS + 1);
        assert_eq!(
            publish(&dir, &i).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(!lock_path(&dir, &i.token).exists());

        i.grace = Duration::from_secs(crate::serve::MAX_GRACE_SECS);
        let _held = publish(&dir, &i).unwrap();
        assert_eq!(read_entry(&dir, &i.token).unwrap().unwrap().intent, Some(i));
    }

    /// A published entry reads as held while its flock lives, as free once
    /// it is dropped, and retiring refuses a held one.
    #[test]
    fn an_entry_is_held_exactly_while_its_flock_lives() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("serve", "entries");
        let i = intent("srv");
        let held = publish(&dir, &i).unwrap();
        let found = entries(&dir).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].held);
        assert_eq!(found[0].intent.as_ref(), Some(&i));
        assert!(found[0].state.is_none());
        assert!(!retire(console, &dir, &i.token, Some(&i)).unwrap());
        drop(held);
        let found = entries(&dir).unwrap();
        assert!(!found[0].held);
        assert!(retire(console, &dir, &i.token, Some(&i)).unwrap());
        assert!(entries(&dir).unwrap().is_empty());
    }
}
