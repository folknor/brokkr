//! The per-user registry of `brokkr serve` generations.
//!
//! A token's immutable intent is staged, synced and renamed into `TOKEN.lock`
//! with its ownership lock already held. The launcher hands that open file
//! description to the supervisor. Readers query the lock without acquiring
//! it. `TOKEN.state` is an independent atomic snapshot of supervisor state.
//!
//! Retirement serializes per token on a separate flock. It requires release
//! of ownership and evidence from the lifecycle check that cleanup is safe.
//! The intent stays published until the launch files have been cleaned up.
//! Malformed records stay visible and block decisions that require certainty.

use crate::output::ConsoleSession;
brokkr_policy::declare! {
    pub(crate) REGISTRY_POLICIES in "src/serve/registry.rs" {
        const TOKEN_PREFIX_BYTES: Bytes(usize) = 8;
        "Displayed serve stop ID prefix length";
    }
}

use serde::{Deserialize, Serialize};
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::clean::layout::ProjectState;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::lockfile::schema::{Fields, ProcessScope, Scope as ProjectScope, decode_path};
use crate::lockfile::unescape_value;
use crate::pending_lock::PENDING_EXT;
use crate::process::{HostScope, Pid, ProcIdentity, StartTicks};
use crate::removal;
use brokkr_lock::RunToken;

use super::Deadline;

const LOCK_EXT: &str = "lock";
const STATE_EXT: &str = "state";

/// The registry directory: `~/.brokkr/serves/`, or one scratch directory per
/// test process under `cfg(test)`, so no test reads or writes the real one.
pub(super) fn dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        Some(
            DIR.get_or_init(|| crate::test_scratch::SCRATCH.dir("serve", "registry"))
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Intent {
    #[serde(with = "token_field")]
    pub(crate) token: RunToken,
    /// With the serve name, the state root identifies the generation a
    /// start replaces.
    #[serde(flatten)]
    pub(crate) scope: ProjectScope,
    pub(crate) name: String,
    /// The cargo target the program was built from.
    pub(crate) target: String,
    /// A command program's absolute executable, run in place; absent for a
    /// built target, which runs from the generation's program slot.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "native_opt_path"
    )]
    pub(crate) exec: Option<PathBuf>,
    pub(crate) args: Vec<String>,
    /// The `--commit` worktree slots the server and peer were built in, as
    /// admission chose them. While the generation is outstanding, worktree
    /// removal refuses each one (`super::pinning`), since the server can
    /// still read through them: loader paths, or paths a build embedded from
    /// `CARGO_MANIFEST_DIR`. A record written without the key pins nothing.
    #[serde(default, with = "native_paths")]
    pub(crate) worktrees: Vec<PathBuf>,
    /// The program's working directory: the build root, as for `run`.
    #[serde(with = "native_path")]
    pub(crate) cwd: PathBuf,
    /// The server's SIGTERM grace before its group is SIGKILLed.
    #[serde(with = "grace_millis")]
    pub(crate) grace: Duration,
    /// Where a stop's first SIGTERM goes. A record without the key, legacy
    /// ones included, signals the group, as every serve did before it.
    #[serde(default, skip_serializing_if = "super::KillMode::is_group")]
    pub(crate) kill_mode: super::KillMode,
    /// The launcher's boot and PID and time namespaces: where the recorded
    /// identities mean what they say, and the only place a carrier scan can
    /// see the generation's processes.
    #[serde(flatten)]
    pub(crate) host: ProcessScope,
    /// Seconds since the epoch at launch, when the clock supplies it.
    pub(crate) launched: Option<u64>,
    /// Whether the start gave ready text, so the generation's `ready` mark
    /// is expected (`super::log::ready_recorded`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) awaits_ready: bool,
    /// The stack instance this generation is a member of, when a stack
    /// operation started it. With the state root it names the stack slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stack: Option<StackTag>,
}

/// A stack member generation's affiliation: its stack and instance. The
/// member is the intent's serve name, the slot the intent's root plus
/// `stack`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StackTag {
    pub(crate) stack: String,
    #[serde(with = "token_field")]
    pub(crate) instance: RunToken,
}

impl Intent {
    pub(crate) fn short_id(&self) -> &str {
        short_id(&self.token)
    }

    pub(super) fn project(&self) -> &str {
        self.scope.project.as_deref().unwrap_or("brokkr")
    }

    pub(super) fn generation(&self) -> PathBuf {
        generation_path(&self.scope.root, &self.name, &self.token)
    }

    pub(super) fn log(&self) -> PathBuf {
        self.generation().join(super::log::LOG)
    }

    pub(super) fn program(&self) -> PathBuf {
        if let Some(exe) = &self.exec {
            return exe.clone();
        }
        self.generation()
            .join(super::PROGRAM_SLOT)
            .join(&self.target)
    }

    pub(super) fn encode(&self) -> io::Result<Vec<u8>> {
        if !self.valid(&self.token) {
            return Err(invalid("invalid serve intent"));
        }
        serde_json::to_vec(self).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
    }

    fn valid(&self, token: &RunToken) -> bool {
        let target = Path::new(&self.target);
        &self.token == token
            && super::valid_name(&self.name)
            && !self.target.as_bytes().contains(&0)
            && target
                .file_name()
                .is_some_and(|name| name == target.as_os_str())
            && valid_absolute(&self.scope.root)
            && valid_absolute(&self.cwd)
            && self.exec.as_deref().is_none_or(valid_external)
            && self.worktrees.iter().all(|path| valid_absolute(path))
            && self
                .stack
                .as_ref()
                .is_none_or(|tag| super::valid_name(&tag.stack) && !tag.stack.starts_with('-'))
    }

    fn decode(bytes: &[u8], token: &RunToken) -> io::Result<Self> {
        let intent = if bytes.starts_with(b"{") {
            serde_json::from_slice::<Self>(bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        } else {
            let text = std::str::from_utf8(bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            Self::parse_legacy(text).ok_or_else(|| invalid("invalid legacy serve intent"))?
        };
        if !intent.valid(token) {
            return Err(invalid(
                "serve intent has an invalid token, name, target or path",
            ));
        }
        Ok(intent)
    }

    /// Decode the line records already on disk. The legacy path fields must
    /// agree with the derived layout before the record can authorize cleanup.
    fn parse_legacy(text: &str) -> Option<Self> {
        let mut fields: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
        let mut args = Vec::new();
        let mut worktrees = Vec::new();
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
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
                if fields.insert(key, unescape_value(value)).is_some() {
                    return None;
                }
            }
        }
        let take = |key: &str| fields.get(key).cloned();
        let path = |key: &str| {
            if let Some(bytes) = take(&format!("{key}_bytes")) {
                return if fields.contains_key(key) {
                    None
                } else {
                    decode_path(&bytes)
                };
            }
            take(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let identity = Fields::new(text)?;
        let intent = Self {
            token: RunToken::parse(&take("token")?)?,
            scope: ProjectScope::read(&identity)?,
            name: take("name").filter(|n| !n.is_empty())?,
            target: take("target")?,
            exec: None,
            cwd: path("cwd")?,
            grace: Duration::from_millis(take("grace_ms")?.parse().ok()?),
            kill_mode: super::KillMode::Group,
            host: ProcessScope::read(&identity)?,
            launched: match take("launched")?.as_str() {
                "-" => None,
                secs => Some(secs.parse().ok()?),
            },
            args,
            worktrees,
            awaits_ready: false,
            stack: None,
        };
        let generation = intent.generation();
        (path("generation")? == generation
            && path("program")? == intent.program()
            && path("log")? == intent.log())
        .then_some(intent)
    }
}

// An in-place command never derives a cleanup directory. Keep symlink/..
// intact so exec resolves it exactly as executable lookup did.
fn valid_external(path: &Path) -> bool {
    path.is_absolute() && !path.as_os_str().as_bytes().contains(&0)
}

fn valid_absolute(path: &Path) -> bool {
    valid_external(path)
        && !path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
}

pub(super) fn generation_path(root: &Path, name: &str, token: &RunToken) -> PathBuf {
    ProjectState::new(root)
        .serve_dir()
        .join(format!("{name}.{}", token.as_str()))
}

mod token_field {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        token: &RunToken,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(token.as_str())
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<RunToken, D::Error> {
        let text = String::deserialize(deserializer)?;
        RunToken::parse(&text).ok_or_else(|| serde::de::Error::custom("invalid serve token"))
    }
}

mod native_path {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        path: &Path,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        path.as_os_str().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        OsString::deserialize(deserializer).map(PathBuf::from)
    }
}

mod native_opt_path {
    use super::*;

    #[allow(clippy::ref_option)]
    pub(super) fn serialize<S: serde::Serializer>(
        path: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        path.as_deref().map(Path::as_os_str).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        Option::<OsString>::deserialize(deserializer).map(|path| path.map(PathBuf::from))
    }
}

mod native_paths {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        paths: &[PathBuf],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        let mut seq = serializer.serialize_seq(Some(paths.len()))?;
        for path in paths {
            seq.serialize_element(path.as_os_str())?;
        }
        seq.end()
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<PathBuf>, D::Error> {
        Vec::<OsString>::deserialize(deserializer)
            .map(|paths| paths.into_iter().map(PathBuf::from).collect())
    }
}

mod grace_millis {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        grace: &Duration,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let value = u64::try_from(grace.as_millis()).map_err(|_| {
            serde::ser::Error::custom("serve grace exceeds the registry's millisecond range")
        })?;
        serializer.serialize_u64(value)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Duration, D::Error> {
        u64::deserialize(deserializer).map(Duration::from_millis)
    }
}

/// The listed short form of a token.
pub(crate) fn short_id(token: &RunToken) -> &str {
    token
        .as_str()
        .get(..TOKEN_PREFIX_BYTES)
        .unwrap_or(token.as_str())
}

/// Where a generation's supervisor stands, as it last published.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    /// The supervisor is up and its stop handling installed, before spawn.
    Supervising,
    /// The server runs.
    Serving,
    /// The server ended and the supervisor is sweeping what is left.
    Ended,
}

/// What the supervisor publishes about itself and its server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct State {
    pub(super) supervisor: ProcIdentity,
    pub(super) server: Option<ProcIdentity>,
    pub(super) phase: Phase,
}

#[derive(Serialize, Deserialize)]
struct StateRecord {
    supervisor: (u32, u64),
    server: Option<(u32, u64)>,
    phase: Phase,
}

impl State {
    fn encode(&self) -> io::Result<Vec<u8>> {
        let pair = |id: ProcIdentity| (id.pid().get(), id.start().get());
        Ok(serde_json::to_vec(&StateRecord {
            supervisor: pair(self.supervisor),
            server: self.server.map(pair),
            phase: self.phase,
        })?)
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let record: StateRecord = serde_json::from_slice(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let identity = |(pid, start): (u32, u64)| {
            let pid = Pid::new(pid).ok_or_else(|| invalid("invalid supervisor or server PID"))?;
            Ok::<_, io::Error>(ProcIdentity::new(pid, StartTicks::new(start)))
        };
        if record.phase == Phase::Supervising && record.server.is_some() {
            return Err(invalid("starting supervisor recorded a server identity"));
        }
        Ok(Self {
            supervisor: identity(record.supervisor)?,
            server: record.server.map(identity).transpose()?,
            phase: record.phase,
        })
    }
}

/// The only capability that establishes live ownership. It follows the open
/// file description through the supervisor's exec and ends with its last
/// close. An independent reader never acquires this range lock.
#[derive(Debug)]
pub(super) struct Owner(File);

impl AsRawFd for Owner {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

fn ownership_lock(fd: RawFd, op: libc::c_int) -> io::Result<bool> {
    crate::ofd_lock::byte_lock(fd, op, 0)
}

pub(super) fn lock_path(dir: &Path, token: &RunToken) -> PathBuf {
    token_path(dir, token, LOCK_EXT)
}

fn state_path(dir: &Path, token: &RunToken) -> PathBuf {
    token_path(dir, token, STATE_EXT)
}

fn token_path(dir: &Path, token: &RunToken, ext: &str) -> PathBuf {
    dir.join(format!("{}.{ext}", token.as_str()))
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn remove_file(path: &Path) -> io::Result<()> {
    ignore_absent(fs::remove_file(path))
}

fn ignore_absent(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Publish the complete, already owned intent in one rename. A failed
/// publication leaves no visible generation. No registry-wide lock covers
/// the write, sync or cleanup.
pub(super) fn publish(
    console: &ConsoleSession,
    dir: &Path,
    intent: &Intent,
    deadline: Option<Deadline>,
) -> io::Result<Owner> {
    let bytes = intent.encode()?;
    fs::create_dir_all(dir)?;
    let stage = token_path(dir, &intent.token, PENDING_EXT);
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&stage)?;
    let result = (|| {
        ownership_lock(file.as_raw_fd(), libc::F_OFD_SETLK)?;
        file.write_all(&bytes)?;
        file.sync_data()?;
        if deadline.is_some_and(|deadline| deadline.remaining().is_zero()) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "serve intent publication timed out",
            ));
        }
        let from = CString::new(stage.as_os_str().as_bytes())?;
        let dest = lock_path(dir, &intent.token);
        let to = CString::new(dest.as_os_str().as_bytes())?;
        // SAFETY: both paths are NUL-terminated and live through the call.
        if unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if let Err(error) = result {
        if let Err(cleanup) = remove_file(&stage) {
            console.warn(&format!(
                "cannot remove unpublished serve intent {}: {cleanup}",
                crate::output::path(&stage)
            ));
        }
        return Err(error);
    }
    Ok(Owner(file))
}

/// Make the registry directory's entries durable: after an observed
/// absence, so an unlink some other retirement made cannot come back after
/// a crash once the caller has acted on it.
/// A registry that does not exist yet holds nothing, so there is nothing
/// to make durable: a scan of it reads as empty, and so does its sync.
pub(super) fn sync_dir(dir: &Path) -> io::Result<()> {
    match File::open(dir) {
        Ok(file) => crate::fs_sync::sync_all(&file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Publish the supervisor's state, replacing the previous version whole.
pub(super) fn write_state(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    state: &State,
) -> io::Result<()> {
    crate::atomic_write::replace_no_follow(console, &state_path(dir, token), &state.encode()?, None)
}

#[derive(Debug)]
pub(super) enum Status {
    Owned(Option<State>),
    Released,
    Corrupt(String),
}

/// One committed generation. Only a valid intent can name files or scope.
#[derive(Debug)]
pub(super) struct Entry {
    pub(super) token: RunToken,
    pub(super) intent: Option<Intent>,
    pub(super) status: Status,
}

fn open_record(path: &Path) -> io::Result<Option<File>> {
    match open_regular(path, LeafSymlinks::Reject) {
        Ok(Some((file, _))) => Ok(Some(file)),
        Ok(None) => Err(invalid("serve registry entry is not a regular file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_bytes(mut file: &File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn token_entries(dir: &Path, extension: &str) -> io::Result<Vec<RunToken>> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for item in listing {
        let name = item?.file_name();
        if let Some((stem, ext)) = name.to_str().and_then(|name| name.split_once('.'))
            && ext == extension
            && let Some(token) = RunToken::parse(stem)
            && token.as_str() == stem
        {
            out.push(token);
        }
    }
    Ok(out)
}

/// Sweep scratch intents from interrupted publications. The dispatch hold
/// excludes every publisher while measurement or clean runs.
pub(super) fn clear_pending(console: &ConsoleSession, dir: &Path) {
    let result = token_entries(dir, PENDING_EXT).map(|tokens| {
        for token in tokens {
            let path = token_path(dir, &token, PENDING_EXT);
            if let Err(e) = remove_file(&path) {
                console.warn(&format!(
                    "cannot clear serve intent stage {}: {e}",
                    crate::output::path(&path)
                ));
            }
        }
    });
    if let Err(e) = result {
        console.warn(&format!(
            "cannot list serve intent stages in {}: {e}",
            crate::output::path(dir)
        ));
    }
}

/// A missing directory is empty. An unreadable directory is a failure,
/// and each unreadable or invalid record is an outstanding corrupt entry.
pub(super) fn entries(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for token in token_entries(dir, LOCK_EXT)? {
        if let Some(entry) = read_entry(dir, &token)? {
            out.push(entry);
        }
    }
    out.sort_by_key(|entry| entry.intent.as_ref().and_then(|intent| intent.launched));
    Ok(out)
}

pub(super) fn read_entry(dir: &Path, token: &RunToken) -> io::Result<Option<Entry>> {
    let path = lock_path(dir, token);
    let (intent, status) = match open_record(&path) {
        Ok(Some(file)) => inspect(dir, token, &file)?,
        Ok(None) => return Ok(None),
        Err(e) => (
            None,
            Status::Corrupt(format!("{}: {e}", crate::output::path(&path))),
        ),
    };
    Ok(Some(Entry {
        token: token.clone(),
        intent,
        status,
    }))
}

fn inspect(dir: &Path, token: &RunToken, file: &File) -> io::Result<(Option<Intent>, Status)> {
    let intent = match read_bytes(file).and_then(|bytes| Intent::decode(&bytes, token)) {
        Ok(intent) => intent,
        Err(e) => return Ok((None, Status::Corrupt(e.to_string()))),
    };
    // An ownership query never takes a lock. In particular, a reader or
    // retiring process cannot briefly appear to own a generation.
    let status = if ownership_lock(file.as_raw_fd(), libc::F_OFD_GETLK)? {
        let state = state_path(dir, token);
        match open_record(&state).and_then(|file| {
            file.map(|file| read_bytes(&file).and_then(|bytes| State::decode(&bytes)))
                .transpose()
        }) {
            Ok(state) => Status::Owned(state),
            Err(e) => Status::Corrupt(format!("{}: {e}", crate::output::path(&state))),
        }
    } else {
        // Once the owner has released, only scope and the carrier census
        // decide retirement. An obsolete supervisor snapshot has no role.
        Status::Released
    };
    Ok((Some(intent), status))
}

/// Check the handoff before using the intent. The well-known path, inherited
/// descriptor and registered owner must all refer to the committed record.
pub(super) fn supervised_intent(path: &Path, fd: RawFd) -> io::Result<Intent> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid("the serve entry has no directory"))?;
    let token = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(RunToken::parse)
        .ok_or_else(|| invalid("the serve entry is not named by a token"))?;
    if path != lock_path(dir, &token) {
        return Err(invalid("invalid serve entry path"));
    }
    let file = open_record(path)?.ok_or_else(|| invalid("the serve entry is gone"))?;
    let disk = file.metadata()?;
    let inherited = fs::metadata(format!("/proc/self/fd/{fd}"))?;
    if (disk.dev(), disk.ino()) != (inherited.dev(), inherited.ino()) {
        return Err(invalid(
            "the serve ownership descriptor names a different file",
        ));
    }
    match inspect(dir, &token, &file)? {
        // The independent descriptor saw an owner. The inherited
        // description sees no conflict only if it is that owner.
        (Some(intent), Status::Owned(None)) if !ownership_lock(fd, libc::F_OFD_GETLK)? => {
            Ok(intent)
        }
        (_, Status::Corrupt(why)) => Err(io::Error::new(io::ErrorKind::InvalidData, why)),
        _ => Err(invalid("the serve entry has no starting owner")),
    }
}

/// Claim retirement for this token only. The flock is separate from the
/// owner lock and reads can proceed throughout recursive cleanup.
fn claim_retirement(file: &File, deadline: Option<Deadline>) -> io::Result<()> {
    let operation = if deadline.is_some() {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_EX
    };
    loop {
        // SAFETY: a live file descriptor and no pointers.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match (error.kind(), deadline) {
            (io::ErrorKind::Interrupted, _) => {}
            (io::ErrorKind::WouldBlock, Some(deadline)) if deadline.sleep(super::POLL) => {}
            (io::ErrorKind::WouldBlock, Some(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "serve retirement is busy",
                ));
            }
            _ => return Err(error),
        }
    }
}

/// After the lifecycle check judges the generation quiescent, serialize its
/// retirement, recheck the published intent and release, and clean up.
pub(super) fn retire(
    console: &ConsoleSession,
    dir: &Path,
    intent: &Intent,
    deadline: Option<Deadline>,
) -> io::Result<()> {
    let tally = console.reclaimed();
    let path = lock_path(dir, &intent.token);
    let Some(file) = open_record(&path)? else {
        return Ok(());
    };
    claim_retirement(&file, deadline)?;
    if file.metadata()?.nlink() == 0 {
        return Ok(());
    }
    let (current, status) = inspect(dir, &intent.token, &file)?;
    if current.as_ref() != Some(intent) || !matches!(status, Status::Released) {
        return Err(invalid(
            "serve intent or ownership changed during retirement",
        ));
    }
    let generation = match open_generation(intent) {
        Ok(generation) => generation,
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            console.warn(&format!(
                "leaving retired serve files at {}: {e}",
                crate::output::path(&intent.generation())
            ));
            None
        }
    };
    // The pinned directory keeps cleanup in the verified layout even if the
    // project is moved after the open. Leave the log and exit record.
    if let Some(generation) = &generation {
        let pinned = pinned_dir(generation);
        ignore_absent(removal::unlink(tally, &pinned.join(super::LAUNCH_ENV_FILE)))?;
        for slot in [super::PROGRAM_SLOT, super::WITH_SLOT, super::LIBRARY_SLOT] {
            // The slots can hold the last links to a cleaned snapshot.
            match removal::remove_tree(
                tally,
                generation,
                std::ffi::OsStr::new(slot),
                removal::Accept::DirectoryOrLink,
                None,
                &intent.generation().join(slot),
            ) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        clear_stages(console, &pinned.join(super::supervisor::EXIT_FILE));
    }
    let state = state_path(dir, &intent.token);
    clear_stages(console, &state);
    if let Err(e) = remove_file(&state.with_extension("state.tmp")) {
        console.warn(&format!("cannot remove retired serve state stage: {e}"));
    }
    ignore_absent(removal::unlink(tally, &state))?;
    ignore_absent(removal::unlink(tally, &path))
}

fn clear_stages(console: &ConsoleSession, path: &Path) {
    if let Err(e) = crate::atomic_write::clear_per_process_stages(path) {
        console.warn(&format!(
            "cannot remove retired serve stages for {}: {e}",
            crate::output::path(path)
        ));
    }
}

pub(super) fn pinned_dir(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

pub(super) fn open_generation(intent: &Intent) -> io::Result<Option<File>> {
    let open_dir = |path: &Path| {
        File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let root = match open_dir(&intent.scope.root) {
        Ok(root) => root,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let generation = intent.generation();
    let relative = generation
        .strip_prefix(&intent.scope.root)
        .map_err(|_| invalid("serve generation is outside its project root"))?;
    let mut dir = root;
    for component in relative.components() {
        match open_dir(&pinned_dir(&dir).join(component.as_os_str())) {
            Ok(next) => dir = next,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(Some(dir))
}

/// How a recorded scope relates to this reader's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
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
    scope_of_recorded(&intent.host)
}

/// Whether the record is established to come from another PID namespace of
/// this boot: both boot ids read and equal, this reader's procfs numbers its
/// own namespace, and the recorded PID namespace inode differs from ours. A
/// gap in any reading is not evidence, so it answers false. The time
/// namespace plays no part: it changes how saved start ticks read, not
/// whether a scan here can see the namespace. A freed namespace's inode can
/// be reused, so a reader in the recycled one gets false; one outside it
/// still qualifies. Only the forget commands (`serve --stop --forget`,
/// `stack forget`) ask; every other reader treats such a record as
/// [`Scope::Unknown`]. [`ProcessScope::foreign_pid_namespace`] is the bare
/// inode comparison a lock diagnostic uses; this adds the evidence a
/// retirement needs.
pub(crate) fn foreign_pid_namespace(host: &ProcessScope) -> bool {
    let (Some(local_boot), Some(boot)) = (crate::process::local_boot_id(), &host.boot) else {
        return false;
    };
    // The local reading has the kernel's UUID shape, so equality means the
    // recorded one does too. Zero names no namespace, so it is no evidence
    // of a different one.
    boot.as_str().eq_ignore_ascii_case(local_boot.as_str())
        && crate::process::procfs_is_own_namespace()
        && host
            .foreign_pid_namespace()
            .is_some_and(|recorded| recorded.get() != 0)
}

/// [`scope_of`] for any recorded process scope, such as the one a stack
/// records before it launches a once step.
pub(crate) fn scope_of_recorded(host: &ProcessScope) -> Scope {
    let Some(local_boot) = crate::process::local_boot_id() else {
        return Scope::Unknown;
    };
    let Some(boot) = &host.boot else {
        return Scope::Unknown;
    };
    let boot = boot.as_str().as_bytes();
    let local_boot = local_boot.as_str().as_bytes();
    // A malformed value is not evidence that this record predates the boot.
    if boot.len() != local_boot.len()
        || !boot.iter().zip(local_boot).all(|(&recorded, &local)| {
            if local == b'-' {
                recorded == local
            } else {
                recorded.is_ascii_hexdigit()
            }
        })
    {
        return Scope::Unknown;
    }
    if !boot.eq_ignore_ascii_case(local_boot) {
        return Scope::EarlierBoot;
    }
    let Some(local) = HostScope::current() else {
        return Scope::Unknown;
    };
    if crate::process::procfs_is_own_namespace()
        && host.pid == Some(local.pid_ns())
        && host.time == Some(local.time_ns())
    {
        Scope::Here
    } else {
        Scope::Unknown
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::ffi::OsStringExt as _;

    fn intent(root: &Path) -> Intent {
        Intent {
            token: RunToken::mint().unwrap(),
            scope: ProjectScope::new(None, root),
            name: "srv".into(),
            target: "srv".into(),
            exec: None,
            args: vec!["--port".into(), "a\nb".into(), String::new()],
            worktrees: Vec::new(),
            cwd: "/r".into(),
            grace: Duration::from_millis(5000),
            kill_mode: crate::serve::KillMode::Group,
            host: HostScope::new(
                crate::process::BootId::new("b").unwrap(),
                crate::process::NsInode::new(1),
                crate::process::NsInode::new(2),
            )
            .into(),
            launched: Some(7),
            awaits_ready: false,
            stack: None,
        }
    }

    // These records have no version field. Keep examples beside the fixture.
    #[test]
    fn serve_coexistence() {
        const DECIDE: &str = "Can old commands still read and stop new serves and vice versa? If not, advance coexistence.generation in compatibility.toml before updating the examples.";
        assert_eq!((LOCK_EXT, STATE_EXT), ("lock", "state"), "{DECIDE}");
        let mut i = intent(Path::new("/r"));
        let json = |bytes: &[u8]| serde_json::from_slice::<serde_json::Value>(bytes).unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        i.token = RunToken::parse(token).unwrap();
        i.exec = Some("/x".into());
        i.kill_mode = crate::serve::KillMode::Mixed;
        i.awaits_ready = true;
        i.stack = Some(StackTag {
            stack: "dev".into(),
            instance: i.token.clone(),
        });
        assert_eq!(
            json(&i.encode().unwrap()),
            serde_json::json!({
                "token":token, "configured":false, "project":"brokkr", "root":{"Unix":[47,114]},
                "name":"srv", "target":"srv", "exec":{"Unix":[47,120]}, "args":["--port","a\nb",""],
                "worktrees":[], "cwd":{"Unix":[47,114]}, "grace":5000, "kill_mode":"mixed",
                "boot_id":"b", "pid_ns":"1", "time_ns":"2", "launched":7, "awaits_ready":true,
                "stack":{"stack":"dev","instance":token}
            }),
            "{DECIDE}"
        );
        let example = br#"{"supervisor":[1,2],"server":[3,4],"phase":"serving"}"#;
        let state = State::decode(example).unwrap();
        assert_eq!(json(&state.encode().unwrap()), json(example), "{DECIDE}");
    }

    #[test]
    fn a_stack_tag_round_trips_and_an_untagged_intent_omits_it() {
        let plain = intent(Path::new("/r"));
        let bytes = serde_json::to_vec(&plain).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("\"stack\""));
        let tagged = Intent {
            stack: Some(StackTag {
                stack: "dev".into(),
                instance: RunToken::mint().unwrap(),
            }),
            ..plain
        };
        let decoded = Intent::decode(&serde_json::to_vec(&tagged).unwrap(), &tagged.token).unwrap();
        assert_eq!(decoded, tagged);
    }

    /// A group stop is written as no key, so a record from before the key
    /// decodes as one, and mixed round-trips.
    #[test]
    fn kill_mode_is_omitted_for_group_and_round_trips_mixed() {
        let plain = intent(Path::new("/r"));
        let bytes = serde_json::to_vec(&plain).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("kill_mode"));
        assert_eq!(
            Intent::decode(&bytes, &plain.token).unwrap().kill_mode,
            crate::serve::KillMode::Group
        );
        let mixed = Intent {
            kill_mode: crate::serve::KillMode::Mixed,
            ..plain
        };
        let bytes = serde_json::to_vec(&mixed).unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("\"kill_mode\":\"mixed\""));
        assert_eq!(Intent::decode(&bytes, &mixed.token).unwrap(), mixed);
    }

    #[test]
    fn state_replaces_the_entry_without_following_either_link() {
        let console = &ConsoleSession::new();
        use std::os::unix::fs::symlink;

        let dir = crate::test_scratch::SCRATCH.dir("serve", "state_publication");
        let i = intent(&dir);
        let _owner = publish(console, &dir, &i, None).unwrap();
        let path = state_path(&dir, &i.token);
        let legacy_stage = path.with_extension("state.tmp");
        let old_state = dir.join("old-state");
        let old = State {
            supervisor: ProcIdentity::new(Pid::new(5).unwrap(), StartTicks::new(9)),
            server: None,
            phase: Phase::Supervising,
        };
        let old_bytes = old.encode().unwrap();
        fs::write(&old_state, &old_bytes).unwrap();
        symlink(&old_state, &path).unwrap();
        symlink(&old_state, &legacy_stage).unwrap();
        assert!(matches!(
            read_entry(&dir, &i.token).unwrap().unwrap().status,
            Status::Corrupt(_)
        ));

        let serving = State {
            server: Some(ProcIdentity::new(Pid::new(6).unwrap(), StartTicks::new(10))),
            phase: Phase::Serving,
            ..old
        };
        write_state(console, &dir, &i.token, &serving).unwrap();

        assert!(path.symlink_metadata().unwrap().is_file());
        assert_eq!(fs::read_link(&legacy_stage).unwrap(), old_state);
        assert_eq!(fs::read(&old_state).unwrap(), old_bytes);
        assert!(matches!(
            read_entry(&dir, &i.token).unwrap().unwrap().status,
            Status::Owned(Some(state)) if state == serving
        ));
    }

    #[test]
    fn a_generation_round_trips_non_utf8_paths() {
        let path = PathBuf::from(OsString::from_vec(b"/root/\xff%0A".to_vec()));
        let i = Intent {
            scope: ProjectScope::new(None, &path),
            worktrees: vec![
                "/w/a".into(),
                path.join("slot"),
                "/w/b=c".into(),
                path.join("other"),
            ],
            cwd: path,
            ..intent(Path::new("/r"))
        };
        assert_eq!(
            Intent::decode(&serde_json::to_vec(&i).unwrap(), &i.token).unwrap(),
            i
        );
    }

    /// A command program runs its executable in place; a built target runs
    /// from the slot, and a record without the key is a built target.
    #[test]
    fn a_command_generation_runs_its_absolute_executable_in_place() {
        let built = intent(Path::new("/r"));
        let encoded = serde_json::to_string(&built).unwrap();
        assert!(!encoded.contains("\"exec\""));
        assert_eq!(
            Intent::decode(encoded.as_bytes(), &built.token).unwrap(),
            built
        );
        let exe = PathBuf::from(OsString::from_vec(b"/opt/\xff/mail".to_vec()));
        let command = Intent {
            exec: Some(exe.clone()),
            ..intent(Path::new("/r"))
        };
        assert_eq!(command.program(), exe);
        let decoded =
            Intent::decode(&serde_json::to_vec(&command).unwrap(), &command.token).unwrap();
        assert_eq!(decoded, command);
        let relative = Intent {
            exec: Some("bin/mail".into()),
            ..intent(Path::new("/r"))
        };
        assert!(Intent::decode(&serde_json::to_vec(&relative).unwrap(), &relative.token).is_err());
    }

    #[test]
    fn legacy_paths_and_tokens_must_match_the_registry_layout() {
        let i = intent(Path::new("/r"));
        let bytes = format!(
            "token={}\nproject=demo\nroot=/r\nname=srv\ntarget=srv\n\
             generation={}\nprogram={}\ncwd=/r\nlog={}\n\
             grace_ms=5000\nboot_id=b\npid_ns=1\ntime_ns=2\nlaunched=7\nwith=/unused\n",
            i.token.as_str(),
            crate::output::path(&i.generation()),
            crate::output::path(&i.generation().join(super::super::PROGRAM_SLOT).join("srv")),
            crate::output::path(&i.log()),
        );
        assert_eq!(
            Intent::decode(bytes.as_bytes(), &i.token)
                .unwrap()
                .project(),
            "demo"
        );
        assert!(Intent::decode(bytes.as_bytes(), &RunToken::mint().unwrap()).is_err());
        let invalid = format!("{bytes}configured=maybe\n");
        assert!(Intent::decode(invalid.as_bytes(), &i.token).is_err());
        let invalid = bytes.replace("generation=/r/", "generation=/wrong/");
        assert!(Intent::decode(invalid.as_bytes(), &i.token).is_err());
    }

    #[test]
    fn retiring_a_generation_removes_its_environment_and_peer_plan() {
        let console = &ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("serve", "retire-launch-files");
        let i = intent(&dir);
        let generation = i.generation();
        let launch = generation
            .join(super::super::WITH_SLOT)
            .join(".brokkr-launch");
        fs::create_dir_all(&launch).unwrap();
        let plan = launch.join("peer.brokkr-plan");
        let env = generation.join(super::super::LAUNCH_ENV_FILE);
        let log = i.log();
        let library = generation
            .join(super::super::LIBRARY_SLOT)
            .join("0/libx.so");
        fs::create_dir_all(library.parent().unwrap()).unwrap();
        for path in [&env, &plan, &log, &library] {
            fs::write(path, b"data").unwrap();
        }
        drop(publish(console, &dir, &i, None).unwrap());
        retire(console, &dir, &i, None).unwrap();
        assert!(!library.exists());
        assert!(!env.exists());
        assert!(!plan.exists());
        assert!(log.exists());
    }

    #[test]
    fn command_lookup_preserves_parents_across_symlinks() {
        let root = crate::test_scratch::SCRATCH.dir("serve", "command_parents");
        fs::create_dir_all(root.join("real/project")).unwrap();
        fs::create_dir_all(root.join("real/tools")).unwrap();
        std::os::unix::fs::symlink("real/project", root.join("project")).unwrap();
        let server = root.join("real/tools/server");
        std::os::unix::fs::symlink("/bin/sh", &server).unwrap();
        let cwd = root.join("project");
        for name in ["../tools/server", "server"] {
            let exe = crate::process::spawn::lookup_executable(
                name,
                &cwd,
                Some(std::ffi::OsStr::new("../tools")),
            )
            .unwrap();
            let mut record = intent(&root);
            record.exec = Some(std::path::absolute(exe).unwrap());
            let decoded = Intent::decode(&record.encode().unwrap(), &record.token).unwrap();
            assert_eq!(decoded.exec, Some(cwd.join("../tools/server")));
            record.scope.root = cwd.join("../tools");
            assert!(record.encode().is_err());
        }
    }

    #[test]
    fn publication_refuses_grace_the_reader_cannot_decode() {
        let console = &ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("serve", "grace_range");
        let mut i = intent(&dir);
        i.grace = Duration::from_secs(crate::serve::MAX_GRACE_SECS + 1);
        assert_eq!(
            publish(console, &dir, &i, None).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!lock_path(&dir, &i.token).exists());

        i.grace = Duration::from_secs(crate::serve::MAX_GRACE_SECS);
        let _owner = publish(console, &dir, &i, None).unwrap();
        assert_eq!(read_entry(&dir, &i.token).unwrap().unwrap().intent, Some(i));
    }

    #[test]
    fn ownership_publication_and_retirement_are_independent_of_readers() {
        let console = &ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("serve", "entries");
        let i = intent(&dir);
        let stage = token_path(&dir, &i.token, PENDING_EXT);
        fs::write(&stage, b"partial intent").unwrap();
        assert!(entries(&dir).unwrap().is_empty());
        clear_pending(console, &dir);
        assert!(!stage.exists());

        let owner = publish(console, &dir, &i, None).unwrap();
        let file = open_record(&lock_path(&dir, &i.token)).unwrap().unwrap();
        assert!(matches!(
            entries(&dir).unwrap()[0].status,
            Status::Owned(None)
        ));
        assert_eq!(
            supervised_intent(&lock_path(&dir, &i.token), owner.as_raw_fd()).unwrap(),
            i
        );
        assert!(supervised_intent(&lock_path(&dir, &i.token), file.as_raw_fd()).is_err());
        assert!(retire(console, &dir, &i, None).is_err());
        assert!(publish(console, &dir, &i, None).is_err());
        assert!(!stage.exists());
        drop(owner);
        claim_retirement(&file, None).unwrap();
        assert!(matches!(entries(&dir).unwrap()[0].status, Status::Released));

        drop(file);
        retire(console, &dir, &i, None).unwrap();
        assert!(entries(&dir).unwrap().is_empty());
    }
}
