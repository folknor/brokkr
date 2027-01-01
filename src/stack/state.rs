//! The per-user stack state in `~/.brokkr/stacks/`.
//!
//! A stack slot is a state root plus a stack name, the identity serve
//! compares by raw path bytes. Its files are named by a [`Slot::key`], the
//! stack name and a digest of that identity, and the record stores the
//! identity itself and is refused when it does not match what was asked for.
//! Three kinds of file per slot:
//!
//! - `KEY.lock`, the operation lock: an OFD write lock on one byte of a
//!   stable file that is never renamed or removed, since a lock on an
//!   atomically replaced file splits into two locks on two inodes. The
//!   owning description lives only in a [`Guard`] and is close-on-exec, so a
//!   once step never inherits it. A reader probes it with `F_OFD_GETLK` and
//!   never acquires it. Whether an operation is running is decided only by
//!   this lock, never by the record, which a killed holder leaves stale.
//! - `KEY.state`, the [`Record`]: replaced whole and durably, only by the
//!   lock holder. It keeps the instance's own projection of membership and
//!   both edge relations, never the plan, so teardown needs no config.
//! - `KEY.cancel.OPID`, a cancel request addressed to one operation, so a
//!   late request for one operation never cancels the next.
//!
//! An acquisition mints a fresh operation id, sweeps every cancel request
//! (none can address an id not yet published), then durably publishes the
//! operation before the guard is handed out. A canceller
//! ([`Store::acquire_cancelling`]) addresses the slot, not an instance: it
//! keeps rereading the record and requesting cancellation of each operation
//! it sees until it acquires, and never cancels another down.
//!
//! Durability: a write the guard could not confirm (the rename happened but
//! the directory sync failed) poisons the guard, and every later write
//! refuses. Every read syncs the directory after reading, so a successor
//! holder, or an identity claim under the global lock, acts on what is
//! durable, absence included, not merely visible ([`Store::read`]). Serve tokens
//! move only through explicit transitions ([`Guard::plan`],
//! [`Guard::commit`], [`Guard::forget`]), so no write silently drops a
//! generation the stack must still account for; the store enforces the shape,
//! the caller supplies the evidence that a generation is accounted for.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use brokkr_lock::{PrivateDir, RunToken};
use serde::{Deserialize, Serialize};

use super::{Plan, PlanDigest};
use crate::atomic_write::DurableError;
use crate::config::MemberKind;
use crate::lockfile::schema::ProcessScope;
use crate::output::ConsoleSession;
use crate::serve::RecordedScope;

pub(crate) const VERSION: u32 = 1;
const LOCK_EXT: &str = "lock";
const STATE_EXT: &str = "state";
const CANCEL_INFIX: &str = "cancel";

/// A stack slot: the state root and stack name that identify it, and the
/// project key shown for it when no config can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Slot {
    pub(crate) root: PathBuf,
    pub(crate) stack: String,
    pub(crate) project: Option<String>,
}

impl Slot {
    /// The slot's file stem: the stack name, for a reader of the directory,
    /// and a versioned digest of the root's bytes and the name. A filename
    /// that encoded a deep root injectively would pass `NAME_MAX`, so the
    /// digest is verified against the identity the record stores.
    pub(crate) fn key(&self) -> String {
        key(&self.root, &self.stack)
    }
}

/// The root is hashed in the spelling its components give, so two roots
/// serve's `Path` equality calls equal (`/a//b`, `/a/b/`) share one slot.
fn key(root: &Path, stack: &str) -> String {
    let root: PathBuf = root.components().collect();
    let mut bytes = Vec::new();
    for part in [
        b"brokkr.stack-slot.v1".as_slice(),
        root.as_os_str().as_bytes(),
        stack.as_bytes(),
    ] {
        bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
        bytes.extend_from_slice(part);
    }
    format!("{stack}-{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes))
}

/// Whether state file key `file_key` is the slot of some stack at `root`:
/// its stack name is everything before the last hyphen, and the key must
/// be exactly what [`key`] derives from `root` and that name. A file name
/// that does not parse implicates no root.
fn key_names_root(file_key: &str, root: &Path) -> bool {
    let Some((stack, digest)) = file_key.rsplit_once('-') else {
        return false;
    };
    digest.len() == 32
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && valid_name(stack)
        && key(root, stack) == file_key
}

/// What an operation does to its slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OpKind {
    Up,
    Restart,
    Down,
    /// A member stop that propagates through the restart closure.
    Stop,
    /// Turning an optional member on.
    Start,
}

impl OpKind {
    /// The operation as a sentence names it.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Restart => "restart",
            Self::Down => "down",
            Self::Stop => "member stop",
            Self::Start => "member start",
        }
    }
}

/// One acquisition of a slot's lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Operation {
    #[serde(with = "token")]
    pub(crate) id: RunToken,
    pub(crate) kind: OpKind,
    /// Seconds since the epoch, when the clock supplies it.
    pub(crate) started: Option<u64>,
}

/// One full startup of a stack and what it still owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Instance {
    #[serde(with = "token")]
    pub(crate) id: RunToken,
    #[serde(with = "digest")]
    pub(crate) digest: PlanDigest,
    /// Set only when the whole startup succeeded.
    pub(crate) completed: bool,
    pub(crate) members: BTreeMap<String, Member>,
}

impl Instance {
    /// The serve identities this instance reserves until it retires,
    /// whether or not a generation is outstanding for them.
    pub(crate) fn reserved(&self) -> impl Iterator<Item = &str> {
        self.members
            .iter()
            .filter(|(_, member)| member.kind == Kind::Serve)
            .map(|(name, _)| name.as_str())
    }

    /// Every member after its recorded prerequisites, ties by name: the
    /// startup order of the recorded graph, reversed for a teardown. The
    /// record is validated acyclic, so every member appears.
    pub(crate) fn order(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(self.members.len());
        while out.len() < self.members.len() {
            let Some(next) = self.members.iter().find(|(name, member)| {
                !out.contains(name) && member.after.iter().all(|p| out.contains(p))
            }) else {
                break;
            };
            out.push(next.0.clone());
        }
        out
    }

    /// `seeds` and every serve member that restarts with one of them,
    /// transitively: what a restart of `seeds` replaces.
    pub(crate) fn restart_closure(&self, seeds: &BTreeSet<String>) -> BTreeSet<String> {
        let mut closure = seeds.clone();
        loop {
            let grown: Vec<String> = self
                .members
                .iter()
                .filter(|(name, member)| {
                    !closure.contains(*name)
                        && member.restarts_with.iter().any(|m| closure.contains(m))
                })
                .map(|(name, _)| name.clone())
                .collect();
            if grown.is_empty() {
                return closure;
            }
            closure.extend(grown);
        }
    }

    /// Every generation token the instance still has to account for.
    pub(crate) fn tokens(&self) -> impl Iterator<Item = (&str, &RunToken)> {
        self.members.iter().flat_map(|(name, member)| {
            member
                .planned
                .iter()
                .chain(&member.published)
                .map(move |token| (name.as_str(), token))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Once,
    Serve,
}

/// A member as the instance recorded it: enough to order a teardown and
/// compute a restart closure without the config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Member {
    pub(crate) kind: Kind,
    /// Direct prerequisites, `restarts_with` included, once members too: a
    /// path through a once step still orders two serves.
    pub(crate) after: BTreeSet<String>,
    /// Serve members whose restart restarts this one.
    pub(crate) restarts_with: BTreeSet<String>,
    /// A serve only `brokkr stack start` launches. Absent in a record
    /// written before optional members existed, which had none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) optional: bool,
    /// A generation recorded before its intent is published, so a killed
    /// controller never leaves a member the stack cannot find.
    #[serde(default, with = "opt_token", skip_serializing_if = "Option::is_none")]
    pub(crate) planned: Option<RunToken>,
    /// The generation whose intent was published, until accounted for.
    #[serde(default, with = "opt_token", skip_serializing_if = "Option::is_none")]
    pub(crate) published: Option<RunToken>,
}

/// The last replacement that failed, kept apart from the last operation.
/// Diagnostic: callers set and clear it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FailedReplacement {
    #[serde(with = "token")]
    pub(crate) operation: RunToken,
    pub(crate) members: BTreeSet<String>,
    pub(crate) error: String,
    pub(crate) at: Option<u64>,
}

/// A slot's state record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    version: u32,
    #[serde(with = "native_path")]
    pub(crate) root: PathBuf,
    pub(crate) stack: String,
    pub(crate) project: Option<String>,
    /// The operation that last held the lock. Stale when the lock is free.
    pub(crate) operation: Option<Operation>,
    pub(crate) instance: Option<Instance>,
    pub(crate) failed_replacement: Option<FailedReplacement>,
    /// Operations that may have left once-step processes, by operation id,
    /// with the process scope they launched in. An entry is written before
    /// a once step spawns and removed only when a census in that scope
    /// finds no carrier of the id, so ownership of an unaccounted process
    /// is never lost with the operation that launched it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) launches: BTreeMap<String, ProcessScope>,
}

impl Record {
    fn empty(slot: &Slot) -> Self {
        Self {
            version: VERSION,
            root: slot.root.clone(),
            stack: slot.stack.clone(),
            project: slot.project.clone(),
            operation: None,
            instance: None,
            failed_replacement: None,
            launches: BTreeMap::new(),
        }
    }

    pub(crate) fn key(&self) -> String {
        key(&self.root, &self.stack)
    }

    /// Whether `id` is this slot's recorded operation or one whose once
    /// steps are still unaccounted for: what a carried mark is matched to.
    fn names_operation(&self, id: &[u8]) -> bool {
        self.operation
            .iter()
            .map(|op| op.id.as_str())
            .chain(self.launches.keys().map(String::as_str))
            .any(|known| known.as_bytes() == id)
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let record: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        record.validate()?;
        Ok(record)
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(format!("unknown stack state version {}", self.version));
        }
        if !self.root.is_absolute() || self.root.as_os_str().as_bytes().contains(&0) {
            return Err("the state root is not an absolute path".into());
        }
        if !valid_name(&self.stack) {
            return Err(format!("invalid stack name '{}'", self.stack));
        }
        if let Some(instance) = &self.instance {
            validate_instance(instance)?;
        }
        if let Some(id) = self
            .launches
            .keys()
            .find(|id| RunToken::parse(id).is_none_or(|token| token.as_str() != id.as_str()))
        {
            return Err(format!("invalid launch operation id '{id}'"));
        }
        Ok(())
    }
}

/// Stack and member names are serve names without a leading hyphen.
fn valid_name(name: &str) -> bool {
    crate::serve::valid_name(name) && !name.starts_with('-')
}

fn validate_instance(instance: &Instance) -> Result<(), String> {
    let members = &instance.members;
    let mut tokens = BTreeSet::new();
    for (name, member) in members {
        if !valid_name(name) {
            return Err(format!("invalid member name '{name}'"));
        }
        for edge in member.after.iter().chain(&member.restarts_with) {
            if !members.contains_key(edge) || edge == name {
                return Err(format!(
                    "member {name} names an unknown prerequisite {edge}"
                ));
            }
        }
        if !member.restarts_with.is_subset(&member.after) {
            return Err(format!(
                "member {name} restarts with a member it does not start after"
            ));
        }
        if member.optional && (member.kind != Kind::Serve || !member.restarts_with.is_empty()) {
            return Err(format!(
                "member {name} is optional, which only a serve without restart edges can be"
            ));
        }
        if let Some(edge) = member.after.iter().find(|edge| members[*edge].optional) {
            return Err(format!(
                "member {name} starts after {edge}, an optional member"
            ));
        }
        let serves =
            |names: &BTreeSet<String>| names.iter().all(|n| members[n].kind == Kind::Serve);
        if (member.kind == Kind::Once
            && (!member.restarts_with.is_empty()
                || member.planned.is_some()
                || member.published.is_some()))
            || !serves(&member.restarts_with)
        {
            return Err(format!(
                "member {name} has restart edges or generations a once step cannot have"
            ));
        }
        for token in member.planned.iter().chain(&member.published) {
            if !tokens.insert(token.as_str()) {
                return Err(format!("generation {} is recorded twice", token.as_str()));
            }
        }
    }
    // Kahn's algorithm over the prerequisite relation: a cycle leaves
    // members whose teardown order is undefined.
    let mut pending: BTreeMap<&str, usize> = members
        .iter()
        .map(|(name, member)| (name.as_str(), member.after.len()))
        .collect();
    let mut ready: Vec<&str> = pending
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(name, _)| *name)
        .collect();
    let mut seen = 0;
    while let Some(done) = ready.pop() {
        seen += 1;
        for (name, member) in members {
            if member.after.contains(done) {
                let left = pending.get_mut(name.as_str()).map_or(0, |n| {
                    *n -= 1;
                    *n
                });
                if left == 0 {
                    ready.push(name);
                }
            }
        }
    }
    if seen != members.len() {
        return Err("the recorded prerequisites form a cycle".into());
    }
    Ok(())
}

/// Why a state operation failed.
#[derive(Debug)]
pub(crate) enum StateError {
    Io(io::Error),
    /// A record that cannot be decoded or validated. Never read as absent,
    /// since absence would release the instance's reservations.
    Corrupt {
        path: PathBuf,
        why: String,
    },
    /// A record at this slot's key that names another slot.
    Collision {
        path: PathBuf,
    },
    /// The rename may be visible but is not confirmed durable. The guard
    /// that saw it is poisoned.
    Unconfirmed(DurableError),
    /// A write through a guard an earlier unconfirmed write poisoned.
    Poisoned,
    /// A transition the record's current shape does not allow.
    Refused(String),
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Corrupt { path, why } => {
                write!(f, "stack state {} is unreadable: {why}", crate::output::path(path))
            }
            Self::Collision { path } => write!(
                f,
                "stack state {} records another stack at the same key",
                crate::output::path(path)
            ),
            Self::Unconfirmed(e) => write!(f, "stack state: {e}"),
            Self::Poisoned => f.write_str(
                "stack state: an earlier write was not confirmed durable; start the operation again",
            ),
            Self::Refused(why) => write!(f, "stack state: {why}"),
        }
    }
}

impl From<io::Error> for StateError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Whether an operation holds a slot's lock at the instant of the probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    Busy,
    Free,
}

/// What one slot claims at a state root, from [`Store::claims_at`].
#[derive(Debug)]
pub(crate) enum Claim {
    /// A live instance of stack `stack` reserves these serve identities.
    Reserves {
        stack: String,
        members: BTreeSet<String>,
    },
    /// A record at this root that cannot be trusted: it may reserve
    /// anything here.
    Unreadable(StateError),
}

/// One slot found by [`Store::list`].
#[derive(Debug)]
pub(crate) struct Listed {
    pub(crate) key: String,
    pub(crate) record: Result<Record, StateError>,
}

/// The stacks directory, held open and validated as private.
pub(crate) struct Store {
    dir: PrivateDir,
}

impl Store {
    /// The user's store, created durably below HOME.
    #[cfg_attr(test, allow(dead_code, reason = "tests use a scratch store"))]
    pub(crate) fn user() -> Result<Self, StateError> {
        let (Some(home), Some(dir)) = (crate::user_dirs::home(), crate::user_dirs::stacks_dir())
        else {
            return Err(StateError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "no home directory for the stack state",
            )));
        };
        Self::open_at(&home, &dir)
    }

    /// The store at `dir`, made durable from `anchor`, which the caller
    /// vouches is durably reachable.
    fn open_at(anchor: &Path, dir: &Path) -> Result<Self, StateError> {
        let parent = dir.parent().unwrap_or(dir);
        crate::atomic_write::create_dir_all_durable(anchor, parent)?;
        let opened = PrivateDir::create(dir)?;
        crate::atomic_write::create_dir_all_durable(anchor, dir)?;
        Ok(Self { dir: opened })
    }

    fn path(&self, name: impl AsRef<OsStr>) -> PathBuf {
        self.dir.fd_path().join(name.as_ref())
    }

    fn lock_file(&self, key: &str) -> io::Result<File> {
        self.dir
            .file(OsStr::new(&format!("{key}.{LOCK_EXT}")), true)
    }

    fn state_name(key: &str) -> String {
        format!("{key}.{STATE_EXT}")
    }

    fn cancel_prefix(key: &str) -> String {
        format!("{key}.{CANCEL_INFIX}.")
    }

    /// Whether the lock of the slot with file key `key` is held, from a
    /// description that never acquires it, and never creating the lock
    /// file: `None` when no operation ever ran there. A listing and a lookup
    /// must not leave a lock file behind, since lock files are never removed.
    pub(crate) fn probe_existing(&self, key: &str) -> io::Result<Option<Probe>> {
        match self
            .dir
            .file(OsStr::new(&format!("{key}.{LOCK_EXT}")), false)
        {
            Ok(file) => probe_file(&file).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The slot's record as last published, without the lock. A missing
    /// record is `None`; a corrupt or colliding one is an error. The
    /// directory is synced after the read, so a rename or unlink visible
    /// before its writer's sync is durable by the time the caller acts. That
    /// confirms the exact snapshot only for a caller that excludes every
    /// writer which could add to it: the lock holder, or an identity claim
    /// under the global lock, since an unlocked down can only release
    /// reservations, never add them.
    pub(crate) fn read(&self, slot: &Slot) -> Result<Option<Record>, StateError> {
        let record = self.read_key(&slot.key())?;
        self.sync()?;
        if let Some(record) = &record
            && (record.root != slot.root || record.stack != slot.stack)
        {
            return Err(StateError::Collision {
                path: self.label(&Self::state_name(&slot.key())),
            });
        }
        Ok(record)
    }

    fn label(&self, name: &str) -> PathBuf {
        crate::user_dirs::stacks_dir().map_or_else(|| PathBuf::from(name), |dir| dir.join(name))
    }

    fn read_key(&self, key: &str) -> Result<Option<Record>, StateError> {
        let name = Self::state_name(key);
        // Not `PrivateDir::file`: its one-link check fails on a snapshot a
        // concurrent replacement has just detached, which is still whole.
        let opened = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(self.path(&name));
        let mut file = match opened {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(StateError::Corrupt {
                    path: self.label(&name),
                    why: e.to_string(),
                });
            }
        };
        let meta = file.metadata()?;
        // SAFETY: geteuid takes no pointers.
        if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } {
            return Err(StateError::Corrupt {
                path: self.label(&name),
                why: "not a regular file owned by this user".into(),
            });
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Record::decode(&bytes)
            .map(Some)
            .map_err(|why| StateError::Corrupt {
                path: self.label(&name),
                why,
            })
    }

    /// Every slot with a record, for a listing that must work without the
    /// config. A record is listed under its file's key, and one whose
    /// stored identity does not derive that key is a collision.
    pub(crate) fn list(&self) -> io::Result<Vec<Listed>> {
        let out = self
            .scan()?
            .into_iter()
            .map(|(key, read)| {
                let record = match read {
                    Ok(record) if record.key() == key => Ok(record),
                    Ok(_) => Err(self.collision(&key)),
                    Err(e) => Err(e),
                };
                Listed { key, record }
            })
            .collect();
        Ok(out)
    }

    /// Every state file's key and what it decodes to, sorted by key, the
    /// directory synced after reading: as for [`Store::read`], what was seen
    /// survives a crash. A record is not yet checked against its key.
    fn scan(&self) -> io::Result<Vec<(String, Result<Record, StateError>)>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(self.dir.fd_path())? {
            let name = entry?.file_name();
            let Some(key) = name
                .to_str()
                .and_then(|name| name.strip_suffix(&format!(".{STATE_EXT}")))
                .filter(|key| !key.starts_with('.'))
            else {
                continue;
            };
            match self.read_key(key) {
                Ok(None) => {}
                Ok(Some(record)) => out.push((key.to_owned(), Ok(record))),
                Err(e) => out.push((key.to_owned(), Err(e))),
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        self.sync()?;
        Ok(out)
    }

    fn collision(&self, key: &str) -> StateError {
        StateError::Collision {
            path: self.label(&Self::state_name(key)),
        }
    }

    /// The user's store if it exists, without creating it: an identity
    /// claim only reads, and no directory means no stack reserves anything.
    pub(crate) fn existing() -> Result<Option<Self>, StateError> {
        let Some(dir) = crate::user_dirs::stacks_dir() else {
            return Ok(None);
        };
        match PrivateDir::open(&dir) {
            Ok(dir) => Ok(Some(Self { dir })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// What every slot at state root `root` claims, for an identity claim
    /// under the global lock (see [`Store::read`] for why a lock-free read
    /// is enough there). A record that cannot be trusted is reported for
    /// each root it implicates: an unreadable one for the root its file key
    /// derives from, a misplaced one for both its key's root and the root it
    /// records. Records at other roots are not reported.
    pub(crate) fn claims_at(&self, root: &Path) -> Result<Vec<Claim>, StateError> {
        let mut out = Vec::new();
        for (key, read) in self.scan()? {
            let keyed_here = key_names_root(&key, root);
            match read {
                Ok(record) if record.key() == key => {
                    if let Some(instance) = &record.instance
                        && record.root.components().eq(root.components())
                    {
                        out.push(Claim::Reserves {
                            stack: record.stack.clone(),
                            members: instance.reserved().map(str::to_owned).collect(),
                        });
                    }
                }
                Ok(record) => {
                    if keyed_here || record.root.components().eq(root.components()) {
                        out.push(Claim::Unreadable(self.collision(&key)));
                    }
                }
                Err(e) => {
                    if keyed_here {
                        out.push(Claim::Unreadable(e));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Refuse a lifecycle command on `slot` from under one of its own
    /// operations: a once step (or anything it started) carries the
    /// operation id, and a down it ran would cancel the very operation
    /// waiting on it. Called before any acquisition or cancel write.
    pub(crate) fn refuse_descendant(&self, slot: &Slot) -> Result<(), StateError> {
        let Some(carried) = crate::startup::var_os(brokkr_child_env::STACK_OP_ENV) else {
            return Ok(());
        };
        let Some(record) = self.read(slot)? else {
            return Ok(());
        };
        if record.names_operation(carried.as_bytes()) {
            return Err(StateError::Refused(format!(
                "this process runs under an operation on stack {} (it carries {}), so it \
                 cannot change that stack",
                record.stack,
                brokkr_child_env::STACK_OP_ENV
            )));
        }
        Ok(())
    }

    /// Address a cancel request to one operation of the slot. Idempotent.
    pub(crate) fn request_cancel(&self, slot: &Slot, operation: &RunToken) -> io::Result<()> {
        let name = format!("{}{}", Self::cancel_prefix(&slot.key()), operation.as_str());
        // Not `PrivateDir::file`: the holder may unlink an existing marker
        // between this open and a link-count check, which is no failure.
        File::options()
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(self.path(&name))
            .map(drop)
    }

    /// Acquire the slot's lock if it is free.
    pub(crate) fn try_acquire(
        &self,
        console: &ConsoleSession,
        slot: &Slot,
        kind: OpKind,
    ) -> Result<Option<Guard<'_>>, StateError> {
        let lock = self.lock_file(&slot.key())?;
        match crate::ofd_lock::byte_lock(lock.as_raw_fd(), libc::F_OFD_SETLK, 0) {
            Ok(_) => self.establish(console, slot, kind, lock).map(Some),
            Err(e) if crate::ofd_lock::is_contention(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// `brokkr stack forget`: drop the one launch entry `operation` from the
    /// slot with file key `key`, on the operator's word that its once-step
    /// processes are gone. Not an operation: it never waits for the lock,
    /// never creates a lock file, and under the lock it neither publishes an
    /// operation nor recovers launches nor settles, so a refusal changes
    /// nothing, and the interrupted operation stays recorded. The entry must
    /// be established to come from another PID namespace of this boot, and
    /// positive evidence vetoes it: this process carrying the operation id,
    /// or a visible process found carrying it. Instance, tokens and the
    /// failed replacement are left as they are, for the next lifecycle
    /// command to reconcile. A caller that selected by name passes the
    /// `expected` slot, held to the record's root and stack exactly, as
    /// [`Store::read`] does.
    pub(crate) fn forget_launch(
        &self,
        console: &ConsoleSession,
        key: &str,
        expected: Option<&Slot>,
        operation: &RunToken,
    ) -> Result<(), StateError> {
        // Lock files are never removed, so once one is seen, opening it for
        // writing (which a write lock needs) creates nothing.
        if self.probe_existing(key)?.is_none() {
            return Err(StateError::Refused(format!("no stack has key {key}")));
        }
        let lock = self.lock_file(key)?;
        match crate::ofd_lock::byte_lock(lock.as_raw_fd(), libc::F_OFD_SETLK, 0) {
            Ok(_) => {}
            Err(e) if crate::ofd_lock::is_contention(&e) => {
                return Err(StateError::Refused(format!(
                    "stack key:{key} is held by a running operation; forget applies only \
                     between operations"
                )));
            }
            Err(e) => return Err(e.into()),
        }
        let mut record = self
            .read_key(key)?
            .ok_or_else(|| StateError::Refused(format!("stack key:{key} has no record")))?;
        self.sync()?;
        if record.key() != key
            || expected.is_some_and(|slot| record.root != slot.root || record.stack != slot.stack)
        {
            return Err(self.collision(key));
        }
        let id = operation.as_str();
        let Some(scope) = record.launches.get(id) else {
            return Err(StateError::Refused(format!(
                "stack {}: no once steps of operation {id} are outstanding",
                record.stack
            )));
        };
        if !crate::serve::foreign_pid_namespace(scope) {
            return Err(StateError::Refused(format!(
                "stack {}: forget applies only to once steps established to have run in \
                 another PID namespace of this boot, and this command cannot establish that: {}",
                record.stack,
                record.launch_note(id, scope)
            )));
        }
        let marker = brokkr_child_env::STACK_OP_ENV;
        if crate::startup::var_os(marker).is_some_and(|own| own.as_bytes() == id.as_bytes()) {
            return Err(StateError::Refused(format!(
                "this command carries {marker} of operation {id}, so its once steps are not gone"
            )));
        }
        if let Some(left) = crate::serve::carriers::find_one(marker, id) {
            return Err(StateError::Refused(format!(
                "stack {}: a process visible here still carries operation {id} ({})",
                record.stack,
                crate::serve::carriers::describe_sample(std::slice::from_ref(&left))
            )));
        }
        record.launches.remove(id);
        record.validate().map_err(StateError::Refused)?;
        let bytes = serde_json::to_vec(&record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let path = self.path(Self::state_name(key));
        crate::atomic_write::clear_per_process_stages(&path)?;
        let written = crate::atomic_write::replace_durable(console, &path, &bytes);
        drop(lock);
        match written {
            Ok(()) => Ok(()),
            Err(DurableError::Unpublished(e)) => Err(e.into()),
            Err(unconfirmed) => Err(StateError::Unconfirmed(unconfirmed)),
        }
    }

    /// Wait for the slot's lock, for an operation that already holds the
    /// global lock.
    pub(crate) fn acquire(
        &self,
        console: &ConsoleSession,
        slot: &Slot,
        kind: OpKind,
    ) -> Result<Guard<'_>, StateError> {
        let lock = self.lock_file(&slot.key())?;
        crate::ofd_lock::byte_lock(lock.as_raw_fd(), libc::F_OFD_SETLKW, 0)?;
        self.establish(console, slot, kind, lock)
    }

    /// Acquire the slot's lock, requesting cancellation of each operation
    /// seen holding it, other than a down, until it is free. Before a new
    /// holder publishes its id the record names its predecessor, so the
    /// record is reread on every poll. No fairness: a stream of operations
    /// can keep a canceller waiting.
    pub(crate) fn acquire_cancelling(
        &self,
        console: &ConsoleSession,
        slot: &Slot,
        kind: OpKind,
        poll: Duration,
    ) -> Result<Guard<'_>, StateError> {
        let mut requested: BTreeSet<String> = BTreeSet::new();
        loop {
            if let Some(guard) = self.try_acquire(console, slot, kind)? {
                return Ok(guard);
            }
            if let Some(Operation { id, kind, .. }) =
                self.read(slot)?.and_then(|record| record.operation)
                && kind != OpKind::Down
                && !requested.contains(id.as_str())
            {
                self.request_cancel(slot, &id)?;
                requested.insert(id.as_str().to_owned());
            }
            std::thread::sleep(poll);
        }
    }

    /// Under a freshly acquired lock: read and validate the record, made
    /// durable by the read's directory sync, sweep the
    /// cancel requests and publish the new operation.
    fn establish(
        &self,
        console: &ConsoleSession,
        slot: &Slot,
        kind: OpKind,
        lock: File,
    ) -> Result<Guard<'_>, StateError> {
        let key = slot.key();
        let mut record = self.read(slot)?.unwrap_or_else(|| Record::empty(slot));
        // A caller that reads no config knows no project; the stored label
        // stays.
        if slot.project.is_some() {
            record.project.clone_from(&slot.project);
        }
        let interrupted = record.operation.take();
        self.sweep_cancels(&key)?;
        // A writer killed before its rename leaves a per-process stage; the
        // lock excludes every other writer of this record.
        crate::atomic_write::clear_per_process_stages(&self.path(Self::state_name(&key)))?;
        let operation = Operation {
            id: RunToken::try_mint()?,
            kind,
            started: now(),
        };
        record.operation = Some(operation.clone());
        let mut guard = Guard {
            store: self,
            console: console.clone(),
            key,
            _lock: lock,
            operation,
            interrupted,
            record: record.clone(),
            poisoned: false,
        };
        guard.write(record)?;
        guard.recover_launches()?;
        Ok(guard)
    }

    fn sync(&self) -> io::Result<()> {
        let dir = File::open(self.dir.fd_path())?;
        crate::fs_sync::sync_all(&dir)
    }

    fn sweep_cancels(&self, key: &str) -> io::Result<()> {
        let prefix = Self::cancel_prefix(key);
        for entry in std::fs::read_dir(self.dir.fd_path())? {
            let name = entry?.file_name();
            if let Some(id) = name.to_str().and_then(|n| n.strip_prefix(&prefix))
                && RunToken::parse(id).is_some_and(|token| token.as_str() == id)
            {
                remove(&self.path(&name))?;
            }
        }
        Ok(())
    }
}

fn probe_file(file: &File) -> io::Result<Probe> {
    Ok(
        if crate::ofd_lock::byte_lock(file.as_raw_fd(), libc::F_OFD_GETLK, 0)? {
            Probe::Busy
        } else {
            Probe::Free
        },
    )
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn now() -> Option<u64> {
    crate::wall_clock::since_unix_epoch(SystemTime::now())
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

/// A held slot lock and the operation published under it. The only writer
/// of the slot's record. Dropping it releases the lock and leaves the
/// operation recorded, as a kill would; [`Guard::finish`] ends it cleanly.
pub(crate) struct Guard<'s> {
    store: &'s Store,
    console: ConsoleSession,
    key: String,
    _lock: File,
    operation: Operation,
    interrupted: Option<Operation>,
    record: Record,
    poisoned: bool,
}

impl Guard<'_> {
    pub(crate) fn operation(&self) -> &Operation {
        &self.operation
    }

    /// The operation a previous holder recorded and never finished.
    pub(crate) fn interrupted(&self) -> Option<&Operation> {
        self.interrupted.as_ref()
    }

    pub(crate) fn record(&self) -> &Record {
        &self.record
    }

    pub(crate) fn instance(&self) -> Option<&Instance> {
        self.record.instance.as_ref()
    }

    /// Every acquirer's first duty: account for the once-step processes an
    /// earlier operation may have left. The lock is the proof that every
    /// recorded operation has ended, so each entry judged from its own
    /// scope is swept of the carriers of its id: an earlier boot has none,
    /// a census here that ends Known and empty retires it (a carrier spared
    /// as this process's family still counts), and anything else - another
    /// namespace, an unreadable table, a survivor - keeps it.
    fn recover_launches(&mut self) -> Result<(), StateError> {
        let mut settled = Vec::new();
        for (id, scope) in &self.record.launches {
            match crate::serve::scope_of_recorded(scope) {
                RecordedScope::EarlierBoot => settled.push(id.clone()),
                RecordedScope::Here => {
                    let scan = crate::serve::carriers::sweep_marked(
                        &self.console,
                        brokkr_child_env::STACK_OP_ENV,
                        id,
                        crate::serve::carriers::Exempt::Family,
                    );
                    if matches!(scan, crate::serve::carriers::Scan::Known(ref left) if left.is_empty())
                    {
                        settled.push(id.clone());
                    }
                }
                RecordedScope::Unknown => {}
            }
        }
        if settled.is_empty() {
            return Ok(());
        }
        self.update(|record| {
            for id in &settled {
                record.launches.remove(id);
            }
            Ok(())
        })
    }

    /// The operations whose once-step processes are not yet accounted for.
    pub(crate) fn unresolved_launches(&self) -> impl Iterator<Item = &str> {
        self.record.launches.keys().map(String::as_str)
    }

    /// Record, durably, that this operation is about to launch a once step,
    /// in this process's scope. Refused where this process cannot census its
    /// own processes, since nothing could then ever account for the step.
    pub(crate) fn mark_launch(&mut self) -> Result<(), StateError> {
        let id = self.operation.id.as_str().to_owned();
        if self.record.launches.contains_key(&id) {
            return Ok(());
        }
        let scope = ProcessScope::current();
        if crate::serve::scope_of_recorded(&scope) != RecordedScope::Here {
            return Err(StateError::Refused(
                "this process cannot read its own boot id, namespaces or process table, so a \
                 once step launched here could never be accounted for"
                    .into(),
            ));
        }
        self.update(|record| {
            record.launches.insert(id, scope);
            Ok(())
        })
    }

    /// Retire this operation's launch entry once the caller's census found
    /// no carrier of its id.
    pub(crate) fn settle_launch(&mut self) -> Result<(), StateError> {
        let id = self.operation.id.as_str().to_owned();
        if !self.record.launches.contains_key(&id) {
            return Ok(());
        }
        self.update(|record| {
            record.launches.remove(&id);
            Ok(())
        })
    }

    /// Whether a canceller addressed this operation.
    pub(crate) fn cancel_requested(&self) -> io::Result<bool> {
        match std::fs::symlink_metadata(self.store.path(self.cancel_name())) {
            Ok(meta) => Ok(meta.is_file()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn cancel_name(&self) -> String {
        format!(
            "{}{}",
            Store::cancel_prefix(&self.key),
            self.operation.id.as_str()
        )
    }

    /// Replace the record durably. Unpublished leaves disk and guard on the
    /// old record; unconfirmed poisons the guard.
    fn write(&mut self, record: Record) -> Result<(), StateError> {
        if self.poisoned {
            return Err(StateError::Poisoned);
        }
        record.validate().map_err(StateError::Refused)?;
        let bytes = serde_json::to_vec(&record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let path = self.store.path(Store::state_name(&self.key));
        match crate::atomic_write::replace_durable(&self.console, &path, &bytes) {
            Ok(()) => {
                self.record = record;
                Ok(())
            }
            Err(DurableError::Unpublished(e)) => Err(e.into()),
            Err(unconfirmed) => {
                self.poisoned = true;
                Err(StateError::Unconfirmed(unconfirmed))
            }
        }
    }

    fn update(
        &mut self,
        change: impl FnOnce(&mut Record) -> Result<(), String>,
    ) -> Result<(), StateError> {
        let mut record = self.record.clone();
        change(&mut record).map_err(StateError::Refused)?;
        self.write(record)
    }

    /// Commit a fresh, incomplete instance of `plan`. Refused while the
    /// current instance still has a generation to account for.
    /// `id` is minted by the caller, so the generations it prepares before
    /// disrupting the old instance can already carry it.
    pub(crate) fn begin_instance(&mut self, plan: &Plan, id: RunToken) -> Result<(), StateError> {
        let members = plan
            .members
            .iter()
            .map(|(name, member)| {
                let (kind, restarts_with) = match &member.kind {
                    MemberKind::Once => (Kind::Once, BTreeSet::new()),
                    MemberKind::Serve { restarts_with, .. } => (Kind::Serve, restarts_with.clone()),
                };
                let recorded = Member {
                    kind,
                    after: member.prerequisites.clone(),
                    restarts_with,
                    optional: member.kind.is_optional(),
                    planned: None,
                    published: None,
                };
                (name.clone(), recorded)
            })
            .collect();
        let instance = Instance {
            id,
            digest: plan.digest.clone(),
            completed: false,
            members,
        };
        self.update(|record| {
            refuse_outstanding(record.instance.as_ref())?;
            refuse_unresolved(record)?;
            record.instance = Some(instance);
            Ok(())
        })
    }

    /// Record `token` as `member`'s planned generation, before its intent
    /// is published. Refused while one is already planned.
    pub(crate) fn plan(&mut self, member: &str, token: &RunToken) -> Result<(), StateError> {
        self.update(|record| {
            let slot = serve_member(record, member)?;
            if slot.planned.is_some() {
                return Err(format!("member {member} already has a planned generation"));
            }
            slot.planned = Some(token.clone());
            Ok(())
        })
    }

    /// Commit a replacement in one durable update: every member in
    /// `members` gets its planned generation published, and with `complete`
    /// the instance's startup is certified. Until this update the
    /// replacement's generations are planned, so a killed controller's
    /// successor stops them rather than taking them for a working stack.
    pub(crate) fn commit(
        &mut self,
        members: &BTreeSet<String>,
        complete: bool,
    ) -> Result<(), StateError> {
        self.update(|record| {
            for member in members {
                let slot = serve_member(record, member)?;
                if slot.published.is_some() {
                    return Err(format!(
                        "member {member} still has a published generation to account for"
                    ));
                }
                slot.published = Some(
                    slot.planned
                        .take()
                        .ok_or_else(|| format!("member {member} has no planned generation"))?,
                );
            }
            if complete {
                let instance = record.instance.as_mut().ok_or("no instance to complete")?;
                // A startup launches every default serve and no optional
                // one: anything else certifies a startup that never ran.
                for (name, member) in &instance.members {
                    if member.kind != Kind::Serve {
                        continue;
                    }
                    if member.optional {
                        if member.published.is_some() || member.planned.is_some() {
                            return Err(format!(
                                "optional member {name} has a generation, which a startup never \
                                 launches"
                            ));
                        }
                    } else if member.published.is_none() || member.planned.is_some() {
                        return Err(format!(
                            "member {name} has no single published generation, so the startup is \
                             not complete"
                        ));
                    }
                }
                instance.completed = true;
            }
            record.failed_replacement = None;
            Ok(())
        })
    }

    /// Drop `token` from `member` once the caller has accounted for it: its
    /// generation retired, or its intent never published.
    pub(crate) fn forget(&mut self, member: &str, token: &RunToken) -> Result<(), StateError> {
        self.update(|record| {
            let slot = serve_member(record, member)?;
            if slot.planned.as_ref() == Some(token) {
                slot.planned = None;
            } else if slot.published.as_ref() == Some(token) {
                slot.published = None;
            } else {
                return Err(format!(
                    "member {member} records no generation {}",
                    token.as_str()
                ));
            }
            Ok(())
        })
    }

    pub(crate) fn fail_replacement(
        &mut self,
        members: BTreeSet<String>,
        error: String,
    ) -> Result<(), StateError> {
        let failure = FailedReplacement {
            operation: self.operation.id.clone(),
            members,
            error,
            at: now(),
        };
        self.update(|record| {
            record.failed_replacement = Some(failure);
            Ok(())
        })
    }

    /// Retire the instance, releasing its reservations. Refused while it
    /// still has a generation to account for.
    pub(crate) fn retire_instance(&mut self) -> Result<(), StateError> {
        self.update(|record| {
            refuse_outstanding(record.instance.as_ref())?;
            refuse_unresolved(record)?;
            record.instance = None;
            Ok(())
        })
    }

    /// End the operation: clear it from the record, or remove a record that
    /// holds nothing else, durably, then withdraw its cancel request and
    /// release the lock.
    pub(crate) fn finish(mut self) -> Result<(), StateError> {
        if self.poisoned {
            return Err(StateError::Poisoned);
        }
        if self.record.instance.is_none()
            && self.record.failed_replacement.is_none()
            && self.record.launches.is_empty()
        {
            remove(&self.store.path(Store::state_name(&self.key)))?;
            if let Err(e) = self.store.sync() {
                self.poisoned = true;
                return Err(StateError::Unconfirmed(DurableError::Unconfirmed {
                    dir: self.store.label(""),
                    error: e,
                }));
            }
        } else {
            self.update(|record| {
                record.operation = None;
                Ok(())
            })?;
        }
        remove(&self.store.path(self.cancel_name()))?;
        Ok(())
    }
}

fn serve_member<'r>(record: &'r mut Record, member: &str) -> Result<&'r mut Member, String> {
    let slot = record
        .instance
        .as_mut()
        .ok_or("no instance")?
        .members
        .get_mut(member)
        .ok_or_else(|| format!("the instance has no member {member}"))?;
    if slot.kind != Kind::Serve {
        return Err(format!(
            "member {member} is a once step, which has no generation"
        ));
    }
    Ok(slot)
}

fn refuse_unresolved(record: &Record) -> Result<(), String> {
    record.unresolved().map_or(Ok(()), Err)
}

impl Record {
    /// Why the unresolved launch entries block a fresh or retired instance,
    /// one clause per operation.
    pub(crate) fn unresolved(&self) -> Option<String> {
        if self.launches.is_empty() {
            return None;
        }
        let notes: Vec<String> = self
            .launches
            .iter()
            .map(|(id, scope)| self.launch_note(id, scope))
            .collect();
        Some(notes.join("; "))
    }

    /// What resolves one launch entry, by how this reader's recovery would
    /// classify it: a sweep from here, `stack forget` for an established
    /// foreign namespace, or neither, from this reader.
    pub(crate) fn launch_note(&self, id: &str, scope: &ProcessScope) -> String {
        let head = format!("once steps of operation {id} are not yet accounted for");
        match crate::serve::scope_of_recorded(scope) {
            RecordedScope::Here | RecordedScope::EarlierBoot => {
                format!("{head}; the next operation sweeps them")
            }
            RecordedScope::Unknown if crate::serve::foreign_pid_namespace(scope) => format!(
                "{head}: they ran in another PID namespace; if their processes are gone, \
                 `brokkr stack forget key:{} {id}` accounts for them",
                self.key()
            ),
            RecordedScope::Unknown => format!(
                "{head}, and their scope cannot be judged from here; an operation run where \
                 they started can sweep them"
            ),
        }
    }
}

fn refuse_outstanding(instance: Option<&Instance>) -> Result<(), String> {
    match instance.and_then(|instance| instance.tokens().next()) {
        Some((member, token)) => Err(format!(
            "member {member} still has generation {} to account for",
            token.as_str()
        )),
        None => Ok(()),
    }
}

mod token {
    use super::RunToken;
    use serde::Deserialize as _;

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
        RunToken::parse(&text)
            .filter(|token| token.as_str() == text)
            .ok_or_else(|| serde::de::Error::custom("invalid token"))
    }
}

mod opt_token {
    use super::RunToken;
    use serde::{Deserialize as _, Serialize as _};

    #[expect(clippy::ref_option, reason = "serde's with signature")]
    pub(super) fn serialize<S: serde::Serializer>(
        token: &Option<RunToken>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        token.as_ref().map(RunToken::as_str).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<RunToken>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| {
                RunToken::parse(&text)
                    .filter(|token| token.as_str() == text)
                    .ok_or_else(|| serde::de::Error::custom("invalid token"))
            })
            .transpose()
    }
}

mod digest {
    use super::PlanDigest;
    use serde::Deserialize as _;

    pub(super) fn serialize<S: serde::Serializer>(
        digest: &PlanDigest,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(digest.as_str())
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PlanDigest, D::Error> {
        let text = String::deserialize(deserializer)?;
        PlanDigest::parse(&text).ok_or_else(|| serde::de::Error::custom("invalid plan digest"))
    }
}

mod native_path {
    use super::{OsString, Path, PathBuf};
    use serde::{Deserialize as _, Serialize as _};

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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::ffi::OsStringExt as _;

    fn store(name: &str) -> Store {
        let anchor = crate::test_scratch::SCRATCH.dir("stack_state", name);
        Store::open_at(&anchor, &anchor.join("stacks")).unwrap()
    }

    fn slot(root: &str) -> Slot {
        Slot {
            root: PathBuf::from(root),
            stack: "dev".into(),
            project: Some("p".into()),
        }
    }

    fn plan() -> Plan {
        let table: toml::Table = toml::from_str(
            "project = \"p\"\n[program.tool]\ncommand = [\"tool\"]\n\
             [stack.dev.layout]\nprogram = \"tool\"\nkind = \"once\"\n\
             [stack.dev.mock]\nprogram = \"tool\"\nkind = \"serve\"\nafter = [\"layout\"]\n\
             [stack.dev.daemon]\nprogram = \"tool\"\nkind = \"serve\"\nrestarts_with = [\"mock\"]\n",
        )
        .unwrap();
        let config = crate::config::parse_table_for_tests(&table).unwrap();
        super::super::resolve(&config, "dev").unwrap()
    }

    #[test]
    fn keys_separate_roots_and_names_and_keep_non_utf8_bytes() {
        let raw = PathBuf::from(OsString::from_vec(b"/r/\xff".to_vec()));
        let a = Slot {
            root: raw.clone(),
            ..slot("/")
        };
        assert_ne!(a.key(), slot("/r").key());
        assert_ne!(key(Path::new("/a"), "bc"), key(Path::new("/ab"), "c"));
        assert_eq!(slot("/r//s/").key(), slot("/r/s").key());
        assert!(a.key().starts_with("dev-"));
        let record = Record::empty(&a);
        let decoded = Record::decode(&serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(decoded.root, raw);
    }

    #[test]
    fn an_operation_is_published_and_finishing_an_empty_slot_retires_its_record() {
        let console = &ConsoleSession::new();
        let store = store("publish");
        let slot = slot("/r");
        let guard = store
            .try_acquire(console, &slot, OpKind::Up)
            .unwrap()
            .unwrap();
        let id = guard.operation().id.clone();
        assert_eq!(
            store.probe_existing(&slot.key()).unwrap(),
            Some(Probe::Busy)
        );
        let elsewhere = Slot {
            root: "/elsewhere".into(),
            ..slot.clone()
        };
        assert_eq!(store.probe_existing(&elsewhere.key()).unwrap(), None);
        assert!(
            store
                .try_acquire(console, &slot, OpKind::Up)
                .unwrap()
                .is_none()
        );
        let seen = store.read(&slot).unwrap().unwrap();
        assert_eq!(seen.operation.unwrap().id, id);
        guard.finish().unwrap();
        assert_eq!(
            store.probe_existing(&slot.key()).unwrap(),
            Some(Probe::Free)
        );
        assert!(store.read(&slot).unwrap().is_none());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn a_killed_holder_leaves_a_stale_operation_the_next_one_inherits() {
        let console = &ConsoleSession::new();
        let store = store("interrupted");
        let slot = slot("/r");
        let first = store.acquire(console, &slot, OpKind::Up).unwrap();
        let id = first.operation().id.clone();
        drop(first);
        assert_eq!(
            store.probe_existing(&slot.key()).unwrap(),
            Some(Probe::Free)
        );
        let second = store.acquire(console, &slot, OpKind::Down).unwrap();
        assert_eq!(second.interrupted().unwrap().id, id);
        assert_ne!(second.operation().id, id);
    }

    #[test]
    fn cancel_requests_reach_only_their_operation() {
        let console = &ConsoleSession::new();
        let store = store("cancel");
        let slot = slot("/r");
        let first = store.acquire(console, &slot, OpKind::Up).unwrap();
        let old = first.operation().id.clone();
        drop(first);
        // A late request for the finished operation.
        store.request_cancel(&slot, &old).unwrap();
        let second = store.acquire(console, &slot, OpKind::Up).unwrap();
        assert!(!second.cancel_requested().unwrap());
        store.request_cancel(&slot, &second.operation().id).unwrap();
        store.request_cancel(&slot, &second.operation().id).unwrap();
        assert!(second.cancel_requested().unwrap());
        second.finish().unwrap();
        assert_eq!(std::fs::read_dir(store.dir.fd_path()).unwrap().count(), 1);
    }

    #[test]
    fn a_canceller_cancels_the_holder_and_then_acquires() {
        let console = &ConsoleSession::new();
        let store = store("acquire_cancelling");
        let slot = slot("/r");
        let holder = store.acquire(console, &slot, OpKind::Up).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                store
                    .acquire_cancelling(
                        &ConsoleSession::new(),
                        &slot,
                        OpKind::Down,
                        Duration::from_millis(5),
                    )
                    .map(|guard| guard.operation().kind)
            });
            while !holder.cancel_requested().unwrap() {
                std::thread::sleep(Duration::from_millis(5));
            }
            holder.finish().unwrap();
            assert_eq!(waiter.join().unwrap().unwrap(), OpKind::Down);
        });
    }

    /// A launch entry outlives its operation, blocks a new or retired
    /// instance and the record's removal, and is retired by the next
    /// acquirer only where a census in its scope finds no carrier.
    #[test]
    fn a_launch_is_accounted_for_before_anything_forgets_it() {
        let console = &ConsoleSession::new();
        let store = store("launches");
        let slot = slot("/r");
        let mut first = store.acquire(console, &slot, OpKind::Up).unwrap();
        let id = first.operation().id.as_str().to_owned();
        first.mark_launch().unwrap();
        assert_eq!(
            first.unresolved_launches().collect::<Vec<_>>(),
            [id.as_str()]
        );
        assert!(matches!(
            first.begin_instance(&plan(), RunToken::mint().unwrap()),
            Err(StateError::Refused(_))
        ));
        assert!(first.record().names_operation(id.as_bytes()));
        first.finish().unwrap();
        // A finished operation with an entry keeps its record.
        let kept = store.read(&slot).unwrap().unwrap();
        assert!(kept.names_operation(id.as_bytes()));
        assert!(kept.operation.is_none());

        // Another namespace's entry stays; this scope's, with no carrier
        // of its id anywhere, is retired by the next acquisition.
        let mut foreign = ProcessScope::current();
        foreign.pid = None;
        let other = RunToken::try_mint().unwrap().as_str().to_owned();
        let mut second = store.acquire(console, &slot, OpKind::Up).unwrap();
        second
            .update(|record| {
                record.launches.insert(other.clone(), foreign);
                Ok(())
            })
            .unwrap();
        drop(second);
        let mut third = store.acquire(console, &slot, OpKind::Down).unwrap();
        assert_eq!(
            third.unresolved_launches().collect::<Vec<_>>(),
            [other.as_str()]
        );
        third
            .update(|record| {
                record.launches.clear();
                Ok(())
            })
            .unwrap();
        third.mark_launch().unwrap();
        third.settle_launch().unwrap();
        assert!(third.unresolved_launches().next().is_none());
        third.finish().unwrap();
        assert!(store.read(&slot).unwrap().is_none());
    }

    /// Forget drops only an established foreign entry, refuses while the
    /// slot is held, and leaves the interrupted operation recorded.
    #[test]
    fn forget_drops_only_a_foreign_launch_and_keeps_the_interruption() {
        let console = &ConsoleSession::new();
        let store = store("forget");
        let slot = slot("/r");
        let key = slot.key();
        let here = ProcessScope::current();
        let mut foreign = here.clone();
        foreign.pid = Some(crate::process::NsInode::new(
            here.pid.unwrap().get().wrapping_add(1).max(1),
        ));
        let mut unknown = here.clone();
        unknown.pid = None;
        let far = RunToken::try_mint().unwrap();
        let vague = RunToken::try_mint().unwrap();
        let mut guard = store.acquire(console, &slot, OpKind::Up).unwrap();
        let interrupted = guard.operation().id.clone();
        guard
            .update(|record| {
                record.launches.insert(far.as_str().to_owned(), foreign);
                record.launches.insert(vague.as_str().to_owned(), unknown);
                Ok(())
            })
            .unwrap();
        // Held: refused without waiting.
        let held = store.forget_launch(console, &key, None, &far);
        assert!(
            matches!(&held, Err(StateError::Refused(why)) if why.contains("held")),
            "{held:?}"
        );
        drop(guard);
        // An unestablished scope and an unknown id refuse.
        for id in [&vague, &RunToken::try_mint().unwrap()] {
            assert!(matches!(
                store.forget_launch(console, &key, None, id),
                Err(StateError::Refused(_))
            ));
        }
        // A name selector is held to the record's identity exactly.
        let elsewhere = super::Slot {
            stack: "other".into(),
            ..slot.clone()
        };
        assert!(matches!(
            store.forget_launch(console, &key, Some(&elsewhere), &far),
            Err(StateError::Collision { .. })
        ));
        store
            .forget_launch(console, &key, Some(&slot), &far)
            .unwrap();
        let after = store.read(&slot).unwrap().unwrap();
        assert!(!after.launches.contains_key(far.as_str()));
        assert!(after.launches.contains_key(vague.as_str()));
        assert_eq!(after.operation.map(|op| op.id), Some(interrupted));
    }

    #[test]
    fn tokens_move_only_through_accounted_transitions() {
        let console = &ConsoleSession::new();
        let store = store("transitions");
        let slot = slot("/r");
        let plan = plan();
        let mut guard = store.acquire(console, &slot, OpKind::Up).unwrap();
        guard
            .begin_instance(&plan, RunToken::mint().unwrap())
            .unwrap();
        let instance = guard.instance().unwrap();
        assert!(!instance.completed);
        assert_eq!(instance.order(), ["layout", "mock", "daemon"]);
        assert_eq!(
            instance.restart_closure(&BTreeSet::from(["mock".to_owned()])),
            BTreeSet::from(["daemon".to_owned(), "mock".to_owned()])
        );
        assert_eq!(
            instance.restart_closure(&BTreeSet::from(["daemon".to_owned()])),
            BTreeSet::from(["daemon".to_owned()])
        );
        assert_eq!(instance.reserved().collect::<Vec<_>>(), ["daemon", "mock"]);
        assert_eq!(
            instance.members["daemon"].after,
            BTreeSet::from(["mock".to_owned()])
        );

        let t1 = RunToken::mint().unwrap();
        let t2 = RunToken::mint().unwrap();
        assert!(matches!(
            guard.plan("layout", &t1),
            Err(StateError::Refused(_))
        ));
        guard.plan("mock", &t1).unwrap();
        assert!(guard.plan("mock", &t2).is_err());
        assert!(guard.plan("daemon", &t1).is_err(), "one token, one slot");
        let set = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<BTreeSet<_>>();
        assert!(
            guard.commit(&set(&["mock"]), true).is_err(),
            "daemon has no generation"
        );
        assert!(
            guard.instance().unwrap().members["mock"]
                .published
                .is_none()
        );
        guard.commit(&set(&["mock"]), false).unwrap();
        let t3 = RunToken::mint().unwrap();
        guard.plan("daemon", &t3).unwrap();
        guard.commit(&set(&["daemon"]), true).unwrap();
        assert!(guard.instance().unwrap().completed);
        guard.plan("mock", &t2).unwrap();
        assert!(guard.commit(&set(&["mock"]), false).is_err());
        assert!(
            guard
                .begin_instance(&plan, RunToken::mint().unwrap())
                .is_err()
        );
        assert!(guard.retire_instance().is_err());
        guard
            .fail_replacement(BTreeSet::from(["mock".to_owned()]), "boom".into())
            .unwrap();
        let failure = guard.record().failed_replacement.clone().unwrap();
        assert_eq!(failure.operation, guard.operation().id);
        guard.forget("mock", &t1).unwrap();
        guard.commit(&set(&["mock"]), false).unwrap();
        let committed = store.read(&slot).unwrap().unwrap();
        assert!(committed.failed_replacement.is_none());
        assert_eq!(
            committed.instance.as_ref().unwrap().members["mock"]
                .published
                .as_ref(),
            Some(&t2)
        );
        guard.finish().unwrap();

        // The record survives the operation and a fresh read sees it whole.
        let record = store.read(&slot).unwrap().unwrap();
        assert!(record.operation.is_none());
        let mock = &record.instance.as_ref().unwrap().members["mock"];
        assert_eq!(
            (mock.published.as_ref(), mock.planned.as_ref()),
            (Some(&t2), None)
        );

        let mut guard = store.acquire(console, &slot, OpKind::Down).unwrap();
        guard.forget("mock", &t2).unwrap();
        guard.forget("daemon", &t3).unwrap();
        guard.retire_instance().unwrap();
        guard.finish().unwrap();
        assert!(store.read(&slot).unwrap().is_none());
    }

    #[test]
    fn a_corrupt_or_colliding_record_is_never_absent() {
        let console = &ConsoleSession::new();
        let store = store("corrupt");
        let slot = slot("/r");
        let path = store.path(Store::state_name(&slot.key()));
        std::fs::write(&path, b"{").unwrap();
        assert!(matches!(store.read(&slot), Err(StateError::Corrupt { .. })));
        assert!(store.try_acquire(console, &slot, OpKind::Up).is_err());

        let other = Record::empty(&Slot {
            root: "/elsewhere".into(),
            ..slot.clone()
        });
        std::fs::write(&path, serde_json::to_vec(&other).unwrap()).unwrap();
        assert!(matches!(
            store.read(&slot),
            Err(StateError::Collision { .. })
        ));
        let listed = store.list().unwrap();
        assert_eq!(listed[0].key, slot.key());
        assert!(matches!(
            listed[0].record,
            Err(StateError::Collision { .. })
        ));
    }

    #[test]
    fn claims_are_scoped_to_the_roots_a_record_implicates() {
        let console = &ConsoleSession::new();
        let store = store("claims");
        let here = slot("/r");
        let mut guard = store
            .try_acquire(console, &here, OpKind::Up)
            .unwrap()
            .unwrap();
        guard
            .begin_instance(&plan(), RunToken::mint().unwrap())
            .unwrap();
        guard.finish().unwrap();
        let claims = store.claims_at(Path::new("/r/")).unwrap();
        assert!(matches!(
            claims.as_slice(),
            [Claim::Reserves { stack, members }]
                if stack == "dev" && members.iter().eq(["daemon", "mock"])
        ));
        assert!(store.claims_at(Path::new("/q")).unwrap().is_empty());

        // An unreadable record implicates the root its key derives from.
        let elsewhere = Slot {
            stack: "a-b".into(),
            ..slot("/e")
        };
        std::fs::write(store.path(Store::state_name(&elsewhere.key())), b"{").unwrap();
        assert!(key_names_root(&elsewhere.key(), Path::new("/e")));
        assert!(!key_names_root(&elsewhere.key(), Path::new("/r")));
        assert!(!key_names_root("dev-XYZ", Path::new("/e")));
        assert_eq!(store.claims_at(Path::new("/r")).unwrap().len(), 1);
        assert!(matches!(
            store.claims_at(Path::new("/e")).unwrap().as_slice(),
            [Claim::Unreadable(StateError::Corrupt { .. })]
        ));

        // A misplaced record implicates its key's root and its own.
        let misplaced = Record::empty(&slot("/m"));
        std::fs::write(
            store.path(Store::state_name(&elsewhere.key())),
            serde_json::to_vec(&misplaced).unwrap(),
        )
        .unwrap();
        for root in ["/e", "/m"] {
            assert!(matches!(
                store.claims_at(Path::new(root)).unwrap().as_slice(),
                [Claim::Unreadable(StateError::Collision { .. })]
            ));
        }
    }

    #[test]
    fn validation_refuses_cycles_and_shared_tokens() {
        let member = |after: &[&str]| Member {
            kind: Kind::Serve,
            after: after.iter().map(|s| (*s).to_owned()).collect(),
            restarts_with: BTreeSet::new(),
            optional: false,
            planned: None,
            published: None,
        };
        let mut instance = Instance {
            id: RunToken::mint().unwrap(),
            digest: PlanDigest::parse(&"0".repeat(32)).unwrap(),
            completed: true,
            members: BTreeMap::from([("a".into(), member(&["b"])), ("b".into(), member(&[]))]),
        };
        validate_instance(&instance).unwrap();
        instance
            .members
            .get_mut("b")
            .unwrap()
            .after
            .insert("a".into());
        assert!(validate_instance(&instance).unwrap_err().contains("cycle"));
        instance.members.get_mut("b").unwrap().after.clear();
        let token = RunToken::mint().unwrap();
        instance.members.get_mut("a").unwrap().published = Some(token.clone());
        instance.members.get_mut("b").unwrap().planned = Some(token);
        assert!(validate_instance(&instance).unwrap_err().contains("twice"));

        // Nothing starts after an optional member, and only a serve
        // without restart edges is one.
        instance.members.get_mut("a").unwrap().published = None;
        instance.members.get_mut("b").unwrap().planned = None;
        instance.members.get_mut("b").unwrap().optional = true;
        assert!(
            validate_instance(&instance)
                .unwrap_err()
                .contains("optional")
        );
        instance.members.get_mut("a").unwrap().after.clear();
        validate_instance(&instance).unwrap();
        instance.members.get_mut("b").unwrap().kind = Kind::Once;
        assert!(
            validate_instance(&instance)
                .unwrap_err()
                .contains("optional")
        );
    }

    fn optional_plan() -> Plan {
        let table: toml::Table = toml::from_str(
            "project = \"p\"\n[program.tool]\ncommand = [\"tool\"]\n\
             [stack.dev.daemon]\nprogram = \"tool\"\nkind = \"serve\"\n\
             [stack.dev.watcher]\nprogram = \"tool\"\nkind = \"serve\"\n\
             after = [\"daemon\"]\noptional = true\n",
        )
        .unwrap();
        let config = crate::config::parse_table_for_tests(&table).unwrap();
        super::super::resolve(&config, "dev").unwrap()
    }

    /// An optional member is recorded and reserved, a startup completes
    /// without it and refuses to complete with it, and a member start
    /// later commits it without touching completion.
    #[test]
    fn an_optional_member_is_reserved_but_outside_the_startup() {
        let console = &ConsoleSession::new();
        let store = store("optional");
        let slot = slot("/r");
        let set = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<BTreeSet<_>>();
        let mut guard = store.acquire(console, &slot, OpKind::Up).unwrap();
        guard
            .begin_instance(&optional_plan(), RunToken::mint().unwrap())
            .unwrap();
        let instance = guard.instance().unwrap();
        assert!(instance.members["watcher"].optional);
        assert_eq!(
            instance.reserved().collect::<Vec<_>>(),
            ["daemon", "watcher"]
        );
        let daemon = RunToken::mint().unwrap();
        let early = RunToken::mint().unwrap();
        guard.plan("daemon", &daemon).unwrap();
        guard.plan("watcher", &early).unwrap();
        assert!(
            guard.commit(&set(&["daemon", "watcher"]), true).is_err(),
            "a startup never launches an optional member"
        );
        guard.forget("watcher", &early).unwrap();
        guard.commit(&set(&["daemon"]), true).unwrap();
        assert!(guard.instance().unwrap().completed);
        let watcher = RunToken::mint().unwrap();
        guard.plan("watcher", &watcher).unwrap();
        guard.commit(&set(&["watcher"]), false).unwrap();
        guard.finish().unwrap();

        // The flag survives a round trip and is omitted when false.
        let record = store.read(&slot).unwrap().unwrap();
        let members = &record.instance.as_ref().unwrap().members;
        assert!(members["watcher"].optional);
        assert_eq!(members["watcher"].published.as_ref(), Some(&watcher));
        let json = String::from_utf8(serde_json::to_vec(&members["daemon"]).unwrap()).unwrap();
        assert!(!json.contains("optional"), "{json}");
    }

    /// A start killed before its commit leaves the watcher planned, which
    /// the next acquirer's settle stops; one killed after it leaves the
    /// watcher published, the operator's start having taken effect.
    #[test]
    fn an_interrupted_start_is_planned_before_its_commit_and_published_after() {
        let console = &ConsoleSession::new();
        let store = store("interrupted_start");
        let slot = slot("/r");
        let set = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<BTreeSet<_>>();
        let mut guard = store.acquire(console, &slot, OpKind::Up).unwrap();
        guard
            .begin_instance(&optional_plan(), RunToken::mint().unwrap())
            .unwrap();
        guard.plan("daemon", &RunToken::mint().unwrap()).unwrap();
        guard.commit(&set(&["daemon"]), true).unwrap();
        guard.finish().unwrap();

        let first = RunToken::mint().unwrap();
        let mut start = store.acquire(console, &slot, OpKind::Start).unwrap();
        start.plan("watcher", &first).unwrap();
        drop(start);
        let next = store.acquire(console, &slot, OpKind::Up).unwrap();
        assert_eq!(next.interrupted().unwrap().kind, OpKind::Start);
        let watcher = &next.instance().unwrap().members["watcher"];
        assert_eq!(
            (watcher.planned.as_ref(), watcher.published.as_ref()),
            (Some(&first), None)
        );
        drop(next);

        let mut start = store.acquire(console, &slot, OpKind::Start).unwrap();
        start.forget("watcher", &first).unwrap();
        let second = RunToken::mint().unwrap();
        start.plan("watcher", &second).unwrap();
        start.commit(&set(&["watcher"]), false).unwrap();
        drop(start);
        let next = store.acquire(console, &slot, OpKind::Up).unwrap();
        let instance = next.instance().unwrap();
        assert!(instance.completed);
        let watcher = &instance.members["watcher"];
        assert_eq!(
            (watcher.planned.as_ref(), watcher.published.as_ref()),
            (None, Some(&second))
        );
    }
}
