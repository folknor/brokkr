//! The lease store: per launch a lock file whose flock proves some process
//! can still use the launch's resources, and a durable record naming them.
//!
//! `<id>.lock` is created exclusively and flocked by the launching brokkr;
//! the child inherits that open file description, so the flock lives as long
//! as any process holding it, in whatever PID namespace. `<id>.record` is the
//! versioned JSON naming every resource with its access and disposition. Both
//! are made durable (file and directory fsync) before anything they describe
//! exists, so after a crash, even a power loss, no private directory exists
//! without a record naming it. The private directory's identity is recorded
//! before publication at its reserved path. A lock that an independent open
//! can take exclusively has no holder left. Reclamation then removes the
//! private resources whose ownership the record establishes.
//!
//! Borrows and write claims use `<id>.borrow.lock` and `<id>.borrow.record`.
//! They own no private resources. A borrow pins its owner only while held.
//! Power loss releases every hold, so a scan can clear free transient
//! leases without reading their records. A held transient lease needs a
//! valid record. Legacy borrows under the ordinary names remain readable.

use crate::output::ConsoleSession;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::cargo_config_strip::transaction::rename_noreplace;
use crate::pending_lock::{
    self,
    LockAccess::{ReadOnly, ReadWrite, ReadWriteCreate},
    PENDING_EXT, open_lock, try_exclusive,
};
use crate::removal::{self, Tally};

use super::paths::{Identity, Spelled, wire_path, wire_paths};

const RECORD_VERSION: u32 = 2;
/// Adds the state of a private directory and the identity of its parent.
const DIRECTORY_RECORD_VERSION: u32 = 3;
brokkr_policy::declare! {
    pub(crate) STORE_POLICIES in "src/reservations/store.rs" {
        const MAX_RECORD_BYTES: Bytes(u64) = 64 * 1024 * 1024;
        "Reservation record cap";
        /// How long a critical section waits for another process's to end.
        const SERIAL_WAIT: Seconds = 120;
        "Reservation lock wait";
        /// How long a release waits for the lease to become free after the child was
        /// reaped: an unrelated child forked in that window holds the description
        /// until its own exec closes it.
        const RELEASE_WINDOW: Seconds = 2;
        "Borrow release confirmation window";
        const SERIAL_POLL: Milliseconds = 20;
        "Reservation lock poll";
        const RELEASE_POLL: Milliseconds = 10;
        "Borrow release confirmation poll";
    }
}

const SERIAL_NAME: &str = ".serial";
const LOCK_EXT: &str = "lock";
const RECORD_EXT: &str = "record";
const TMP_EXT: &str = "record.tmp";
const BORROW_LOCK_EXT: &str = "borrow.lock";
const BORROW_RECORD_EXT: &str = "borrow.record";
const BORROW_TMP_EXT: &str = "borrow.record.tmp";

/// The filenames and durability policy for a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Durable,
    Borrow,
}

impl Kind {
    fn of(tie: &Tie) -> Self {
        match tie {
            Tie::Borrow(_) | Tie::Mutation => Self::Borrow,
            Tie::None | Tie::Owner => Self::Durable,
        }
    }

    fn lock(self) -> &'static str {
        match self {
            Self::Durable => LOCK_EXT,
            Self::Borrow => BORROW_LOCK_EXT,
        }
    }

    fn record(self) -> &'static str {
        match self {
            Self::Durable => RECORD_EXT,
            Self::Borrow => BORROW_RECORD_EXT,
        }
    }

    fn tmp(self) -> &'static str {
        match self {
            Self::Durable => TMP_EXT,
            Self::Borrow => BORROW_TMP_EXT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Access {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Disposition {
    /// Protected while the lease lives; never removed by reclamation.
    Reserve,
    /// A directory or file the launch owns; reclaimed once the lease is free.
    Private,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Resource {
    #[serde(with = "wire_path")]
    pub(crate) lexical: PathBuf,
    #[serde(with = "wire_path")]
    pub(crate) resolved: PathBuf,
    pub(crate) access: Access,
    disposition: Disposition,
    /// `(st_dev, st_ino)` of a private directory, once it exists.
    #[serde(default)]
    identity: Option<(u64, u64)>,
    /// Traversal dependencies, including symlinks and directories exited by ..
    #[serde(default, with = "wire_paths")]
    via: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Identity::is_empty")]
    path_identity: Identity,
    /// Absent in records predating the directory allocation protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directory: Option<DirectoryState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DirectoryState {
    Proposed,
    Created { parent: (u64, u64) },
    Reclaimable { parent: (u64, u64) },
}

impl Resource {
    pub(crate) fn new(path: &Spelled, access: Access, disposition: Disposition) -> Self {
        Self {
            lexical: path.lexical.clone(),
            resolved: path.resolved.clone(),
            access,
            disposition,
            identity: None,
            via: path.via.clone(),
            path_identity: path.identity.clone(),
            directory: None,
        }
    }

    pub(crate) fn private_directory(path: &Spelled) -> Self {
        let mut resource = Self::new(path, Access::Write, Disposition::Private);
        resource.directory = Some(DirectoryState::Proposed);
        resource
    }

    pub(crate) fn spelled(&self) -> Spelled {
        Spelled::recorded(
            self.lexical.clone(),
            self.resolved.clone(),
            self.via.clone(),
            self.path_identity.clone(),
        )
    }

    fn validate(&self) -> io::Result<()> {
        if [&self.lexical, &self.resolved]
            .into_iter()
            .chain(&self.via)
            .any(|path| !absolute_spelling(path))
        {
            return Err(io::Error::other(
                "a resource path is not an absolute spelling",
            ));
        }
        match self.disposition {
            Disposition::Reserve if self.identity.is_some() || self.directory.is_some() => Err(
                io::Error::other("a reserved resource has private ownership"),
            ),
            Disposition::Private
                if self.access != Access::Write || self.resolved.parent().is_none() =>
            {
                Err(io::Error::other(
                    "a private resource must be a write below the filesystem root",
                ))
            }
            Disposition::Private if self.directory.is_some() => {
                let generated = self
                    .resolved
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| {
                        name.strip_prefix(super::iteration::ITERATION_DIR_PREFIX)
                            .or_else(|| name.strip_prefix(super::launch::PRIVATE_DIR_PREFIX))
                    })
                    .and_then(brokkr_lock::RunToken::parse)
                    .is_some();
                if !generated || self.resolved.file_name() != self.lexical.file_name() {
                    return Err(io::Error::other("a private directory has an invalid name"));
                }
                let has_identity = self.directory != Some(DirectoryState::Proposed);
                if has_identity != self.identity.is_some() {
                    return Err(io::Error::other(
                        "a private directory's state and identity disagree",
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn absolute_spelling(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    path.is_absolute()
        && !path.as_os_str().as_bytes().contains(&0)
        && !path.components().any(|part| part == Component::ParentDir)
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    version: u32,
    resources: Vec<Resource>,
    /// An iteration owner: its borrows pin it (`Tie::Owner`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    owner: bool,
    /// The owner a borrow belongs to (`Tie::Borrow`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    borrows_from: Option<String>,
    /// A short-lived write claim with no owner or private resources.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mutation: bool,
}

impl Record {
    fn decode(self, id: &str, kind: Kind) -> io::Result<Recorded> {
        let tie = match (self.version, self.owner, self.borrows_from) {
            (RECORD_VERSION, false, None) if self.mutation && kind == Kind::Borrow => Tie::Mutation,
            (_, _, _) if self.mutation => {
                return Err(io::Error::other("invalid mutation claim record"));
            }
            (1 | RECORD_VERSION | DIRECTORY_RECORD_VERSION, false, None) => Tie::None,
            (RECORD_VERSION | DIRECTORY_RECORD_VERSION, true, None) => Tie::Owner,
            (RECORD_VERSION, false, Some(owner))
                if owner != id && brokkr_lock::RunToken::parse(&owner).is_some() =>
            {
                Tie::Borrow(owner)
            }
            (1 | RECORD_VERSION | DIRECTORY_RECORD_VERSION, _, _) => {
                return Err(io::Error::other(format!(
                    "record version {} with an invalid lease tie",
                    self.version
                )));
            }
            (version, _, _) => return Err(io::Error::other(format!("record version {version}"))),
        };
        if kind == Kind::Borrow && !matches!(tie, Tie::Borrow(_) | Tie::Mutation) {
            return Err(io::Error::other(
                "a borrow-named lease whose record is no borrow",
            ));
        }
        if matches!(tie, Tie::Borrow(_) | Tie::Mutation)
            && self
                .resources
                .iter()
                .any(|r| r.disposition == Disposition::Private)
        {
            return Err(io::Error::other(
                "a transient lease holding a private resource",
            ));
        }
        let has_directory = validate_resources(&self.resources)?;
        if self.version == DIRECTORY_RECORD_VERSION {
            if !has_directory
                || self.resources.iter().any(|r| {
                    r.disposition == Disposition::Private
                        && r.directory.is_none()
                        && r.identity.is_none()
                })
            {
                return Err(io::Error::other(
                    "a directory lease has untracked private resources",
                ));
            }
        } else if has_directory {
            return Err(io::Error::other(
                "a legacy lease has a directory allocation state",
            ));
        }
        Ok(Recorded {
            resources: self.resources,
            tie,
        })
    }
}

/// How a lease relates to others. A launch or a write claim stands alone. An iteration owner lease is held by brokkr alone and never lent; each
/// of its children inherits a borrow naming it instead, and while any borrow
/// is held the owner is kept even when its own lock is free, so a brokkr that
/// died under a running child never has its iteration reclaimed under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tie {
    None,
    Owner,
    Borrow(String),
    Mutation,
}

/// A published lease as its record states it.
#[derive(Debug, PartialEq, Eq)]
struct Recorded {
    resources: Vec<Resource>,
    tie: Tie,
}

/// The caller pins the inventory root for the entire scan. The shared open
/// rejects a final symlink, a FIFO and all other non-regular file types.
fn read_record(root: &Path, id: &str, kind: Kind) -> io::Result<Option<Recorded>> {
    let file = match open_lock(&lease_path(root, id, kind.record()), ReadOnly) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // The read limit also covers growth after opening and checking the size.
    check_record_size(file.metadata()?.len())?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    check_record_size(bytes.len() as u64)?;
    let record: Record = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    record.decode(id, kind).map(Some)
}

fn check_record_size(size: u64) -> io::Result<()> {
    if size > MAX_RECORD_BYTES {
        return Err(io::Error::other("the lease record exceeds 64 MiB"));
    }
    Ok(())
}

fn validate_resources(resources: &[Resource]) -> io::Result<bool> {
    let mut directory = false;
    for resource in resources {
        resource.validate()?;
        if resource.directory.is_some() {
            if directory {
                return Err(io::Error::other(
                    "a lease has more than one private directory",
                ));
            }
            directory = true;
        }
    }
    Ok(directory)
}

/// What a scan found and reclaimed.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    pub(super) reclaimed: usize,
    /// Known resources that must not be touched: a held lease, or a free one
    /// whose reclamation failed (kept with the reason).
    pub(crate) reservations: Vec<Reservation>,
    /// Leases whose resources cannot be established.
    pub(crate) unknown: Vec<(String, Unknown)>,
    /// Free publication residue that could not be removed. Report this
    /// through explicit reclamation, without making admission noisy.
    pub(super) residue: Vec<(String, &'static str, io::Error)>,
}

#[derive(Debug)]
pub(crate) enum Unknown {
    /// A lease that may still be in use. Its missing resources block admission.
    PossiblyHeld(String),
    /// A free lease with an unreadable record. Keep its files for inspection.
    Free(String),
}

impl From<&str> for Unknown {
    fn from(reason: &str) -> Self {
        Self::PossiblyHeld(reason.into())
    }
}

impl From<String> for Unknown {
    fn from(reason: String) -> Self {
        Self::PossiblyHeld(reason)
    }
}

impl Scan {
    pub(crate) fn blocking_unknown(&self) -> Option<(&str, &str)> {
        self.unknown.iter().find_map(|(id, reason)| match reason {
            Unknown::PossiblyHeld(reason) => Some((id.as_str(), reason.as_str())),
            Unknown::Free(_) => None,
        })
    }
}

#[derive(Debug)]
pub(crate) struct Reservation {
    pub(crate) id: String,
    pub(crate) resources: Vec<Resource>,
    /// `None` for a held lease; the reason for one kept after its
    /// reclamation failed.
    pub(crate) retained: Option<String>,
}

/// The store in one directory.
#[derive(Debug, Clone)]
pub(crate) struct Store {
    /// The directory the store's durability is anchored at: one assumed
    /// durably reachable, the user's home for the per-user store.
    anchor: PathBuf,
    root: PathBuf,
    /// The serial lock and all lease files are opened below this directory.
    /// Leases share the pin with the store that admitted them.
    pinned: Arc<OnceLock<File>>,
}

impl Store {
    /// The store in `root`, below `anchor`.
    pub(crate) fn at(anchor: PathBuf, root: PathBuf) -> Self {
        Self {
            anchor,
            root,
            pinned: Arc::new(OnceLock::new()),
        }
    }

    /// The per-user store, beside the global lock and the compile lease.
    /// Unit tests use a scratch store instead (`super::store`).
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn user() -> Option<Self> {
        let home = crate::user_dirs::home()?;
        let root = crate::user_dirs::brokkr_state_dir_at(Some(&home))?.join("launch-leases");
        Some(Self::at(home, root))
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, id: &str, ext: &str) -> PathBuf {
        lease_path(&self.root, id, ext)
    }

    /// Called under the serial lock. Include the other lease kind and
    /// record-only residue, which share this token namespace.
    fn ensure_unused_id(root: &Path, id: &str) -> io::Result<()> {
        for kind in [Kind::Durable, Kind::Borrow] {
            for ext in [kind.lock(), kind.record(), kind.tmp()] {
                match std::fs::symlink_metadata(lease_path(root, id, ext)) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("lease id {id} is already in use"),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// The store's serial lock, flocked exclusively on return: `.serial`, a
    /// name no scan parses as a lease. Waits at most [`SERIAL_WAIT`] for
    /// a competing transaction. Each open has an independent flock, so the
    /// same wait limit applies between threads.
    fn serial_lock(&self, wait: bool) -> io::Result<File> {
        let root = match self.pin_root() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.ensure_root()?;
                self.pin_root()?
            }
            result => result?,
        };
        let lock = descriptor_path(root).join(SERIAL_NAME);
        let file = open_lock(&lock, ReadWriteCreate)?;
        let deadline = Instant::now() + SERIAL_WAIT;
        loop {
            if try_exclusive(&file)? {
                // A new process opens the advertised names. Refuse a split
                // realm if either changed while we waited for exclusion.
                self.verify_root(root)?;
                if identity_of(&std::fs::symlink_metadata(&lock)?) != identity_of(&file.metadata()?)
                {
                    return Err(io::Error::other(
                        "the launch lease store's serial lock changed",
                    ));
                }
                return Ok(file);
            }
            if !wait {
                return Err(super::guard::busy("launch lease store is busy".into()));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "another brokkr process held the launch lease store's serial lock for {}s",
                    SERIAL_WAIT.as_secs()
                )));
            }
            std::thread::sleep(SERIAL_POLL);
        }
    }

    /// Make the store directory exist durably: the whole chain from the
    /// anchor down to it is synced before private allocation. An earlier
    /// creation may have died before syncing the chain. The lease record
    /// must survive a power loss even when its private directory is on a
    /// different filesystem.
    fn ensure_root(&self) -> io::Result<()> {
        if let Some(root) = self.pinned.get() {
            self.verify_root(root)?;
        }
        crate::atomic_write::create_dir_all_durable(&self.anchor, &self.root)
    }

    /// Pin the first successfully opened directory. Keep following a
    /// configured symlink to the store, but refuse when it leads elsewhere.
    fn pin_root(&self) -> io::Result<&File> {
        let root = match self.pinned.get() {
            Some(root) => root,
            None => {
                let root = open_directory(&self.root, 0)?;
                self.pinned.get_or_init(|| root)
            }
        };
        self.verify_root(root)?;
        Ok(root)
    }

    fn verify_root(&self, root: &File) -> io::Result<()> {
        let metadata = std::fs::metadata(&self.root).map_err(|e| {
            io::Error::other(format!(
                "cannot inspect the pinned launch lease store at {}: {e}",
                crate::output::path(&self.root)
            ))
        })?;
        if identity_of(&metadata) != identity_of(&root.metadata()?) {
            return Err(io::Error::other(format!(
                "the pinned launch lease store at {} was replaced",
                crate::output::path(&self.root)
            )));
        }
        Ok(())
    }

    /// A short rename can stay under the serial lock. Count even free
    /// records as reserved instead of reclaiming and reacquiring it.
    pub(super) fn try_inventory(&self, console: &ConsoleSession) -> io::Result<(File, Scan)> {
        let serial = self.serial_lock(false)?;
        let mut scan = Scan::default();
        let inventory = self.classify(console, &descriptor_path(self.pin_root()?), &mut scan);
        for free in inventory.free {
            scan.reservations.push(Reservation {
                id: free.id,
                resources: free.recorded.resources,
                retained: Some("awaiting reclamation".into()),
            });
        }
        Ok((serial, scan))
    }

    pub(super) fn transaction(&self) -> io::Result<Transaction<'_>> {
        Ok(Transaction {
            store: self,
            _serial: self.serial_lock(true)?,
        })
    }
}

/// Authority to inspect and change a single reservation realm. A scan that
/// reclaims releases this flock while its individual claims do that work.
pub(super) struct Transaction<'a> {
    store: &'a Store,
    _serial: File,
}

impl Transaction<'_> {
    /// Create a lease holding `resources`: the lock file, created under a
    /// pending name, flocked, then renamed to its final name, then the
    /// record, all durable on return. The scan and publication share a
    /// transaction so a claimant cannot act on a stale inventory. Durable
    /// record and lock syncs preserve recovery ordering. Moving these out
    /// too would require a persistent intermediate state for the scanner.
    pub(super) fn create(
        &self,
        console: &ConsoleSession,
        resources: Vec<Resource>,
    ) -> io::Result<Lease> {
        self.create_tied(console, resources, Tie::None)
    }

    pub(super) fn create_mutation(
        &self,
        console: &ConsoleSession,
        resources: Vec<Resource>,
    ) -> io::Result<Lease> {
        self.create_tied(console, resources, Tie::Mutation)
    }

    /// [`Self::create`] for a lease tied to others: an iteration owner, or a
    /// borrow of one. A borrow never holds a private resource: what it uses
    /// is its owner's to remove.
    pub(super) fn create_tied(
        &self,
        console: &ConsoleSession,
        resources: Vec<Resource>,
        tie: Tie,
    ) -> io::Result<Lease> {
        if matches!(tie, Tie::Borrow(_) | Tie::Mutation)
            && resources
                .iter()
                .any(|r| r.disposition == Disposition::Private)
        {
            return Err(io::Error::other("a borrow cannot hold a private resource"));
        }
        if let Tie::Borrow(owner) = &tie
            && brokkr_lock::RunToken::parse(owner).is_none()
        {
            return Err(io::Error::other("a borrow must name an owner lease id"));
        }
        validate_resources(&resources)?;
        let kind = Kind::of(&tie);
        let root = self.store.pin_root()?;
        let pinned = descriptor_path(root);
        let id = brokkr_lock::RunToken::mint()
            .ok_or_else(|| io::Error::other("no entropy for a lease id"))?
            .as_str()
            .to_owned();
        let pending = lease_path(&pinned, &id, PENDING_EXT);
        let lock_path = lease_path(&pinned, &id, kind.lock());
        Store::ensure_unused_id(&pinned, &id)?;
        let file = pending_lock::publish(&pending, &lock_path, |pending, lock| {
            publish_lock(console, pending, lock)
        })
        .map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                io::Error::other(format!(
                    "a freshly created lease {} is locked by someone else",
                    crate::output::path(&self.store.path(&id, PENDING_EXT))
                ))
            } else {
                e
            }
        })?;
        if kind == Kind::Durable {
            root.sync_all()?;
        }
        let lease = Lease {
            store: self.store.clone(),
            id,
            file: Some(file),
            resources,
            tie,
            private_pins: None,
        };
        if let Err(mut e) = lease.publish() {
            // Nothing the record would describe exists yet. A record that did
            // reach its name - or may have, when it cannot be inspected - stays
            // with its lock, for the next scan to reclaim; only a lease whose
            // record is certainly absent loses its lock file here. A borrow,
            // which no reader needs, goes whole, its lock last.
            match kind {
                Kind::Durable => {
                    if absent(&lease_path(&pinned, &lease.id, kind.record()))
                        && let Err(cleanup) = remove_if_present(&lock_path)
                    {
                        e = io::Error::new(
                            e.kind(),
                            format!("{e}; cannot remove its lock: {cleanup}"),
                        );
                    }
                }
                Kind::Borrow => self
                    .store
                    .remove_borrow_or_warn(console, &pinned, &lease.id),
            }
            return Err(e);
        }
        Ok(lease)
    }

    pub(super) fn create_borrow(
        &self,
        console: &ConsoleSession,
        resources: Vec<Resource>,
        owner: &Lease,
    ) -> io::Result<Lease> {
        if owner.tie != Tie::Owner
            || owner.file.is_none()
            || !Arc::ptr_eq(&owner.store.pinned, &self.store.pinned)
        {
            return Err(io::Error::other(
                "a borrow needs a held owner in the same lease store",
            ));
        }
        self.create_tied(console, resources, Tie::Borrow(owner.id.clone()))
    }

    /// Claim free leases under the transaction, reclaim their private paths
    /// with only their own flocks, and refresh the inventory before admission.
    pub(super) fn scan(self, console: &ConsoleSession) -> io::Result<(Self, Scan)> {
        let store = self.store;
        // The inventory is needed while deciding admission. Recursive
        // cleanup only needs each free lease's flock after classification.
        let mut transaction = self;
        let mut failures = std::collections::BTreeMap::new();
        let mut residue = Vec::new();
        let mut reclaimed = 0;
        loop {
            let pinned = descriptor_path(store.pin_root()?);
            let mut scan = Scan::default();
            let inventory = store.classify(console, &pinned, &mut scan);
            reclaimed += scan.reclaimed;
            let mut claims = Vec::new();
            let mut retry = false;
            for free in inventory.free {
                let retained = owner_kept(&free.id, &free.recorded.tie, &inventory.pins, &scan)
                    .or_else(|| failures.get(&free.id).map(|why: &String| Some(why.clone())));
                match retained {
                    Some(retained) => scan.reservations.push(Reservation {
                        id: free.id,
                        resources: free.recorded.resources,
                        retained,
                    }),
                    // No new borrow can appear under the serial flock. A
                    // concurrent reclaimer can still hold or retire a lease.
                    None if claims.len() < CLAIM_BATCH => {
                        let path = lease_path(&pinned, &free.id, LOCK_EXT);
                        let lock = match open_lock(&path, ReadWrite) {
                            Ok(lock) => lock,
                            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                            Err(e) => return Err(e),
                        };
                        if try_exclusive(&lock)?
                            && read_record(&pinned, &free.id, Kind::Durable)?.as_ref()
                                == Some(&free.recorded)
                        {
                            claims.push((free, lock));
                        } else {
                            // Refresh even if every candidate changed.
                            retry = true;
                        }
                    }
                    None => break,
                }
            }
            residue.append(&mut scan.residue);
            if claims.is_empty() && !retry {
                scan.residue = residue;
                scan.reclaimed = reclaimed;
                return Ok((transaction, scan));
            }
            drop(transaction);
            for (claim, lock) in claims {
                let reclamation = Reclamation {
                    _lock: lock,
                    id: &claim.id,
                    resources: &claim.recorded.resources,
                };
                if let Err(e) = reclamation.finish(console, store, &pinned, Kind::Durable) {
                    failures.insert(claim.id, e.to_string());
                } else {
                    reclaimed += 1;
                }
            }
            transaction = store.transaction()?;
        }
    }

    fn forget(&self, root: &Path, id: &str, kind: Kind) -> io::Result<()> {
        match kind {
            Kind::Durable => {
                remove_synced(&lease_path(root, id, RECORD_EXT), root)?;
                remove_synced(&lease_path(root, id, LOCK_EXT), root)
            }
            Kind::Borrow => remove_borrow(root, id),
        }
    }

    /// Decide whether a free lease can be reclaimed. Keep the per-lease
    /// flock across removal so another scan sees a live reservation.
    fn claim_release(
        &self,
        console: &ConsoleSession,
        lease: &Lease,
        pinned: &Path,
    ) -> io::Result<Release> {
        let kind = Kind::of(&lease.tie);
        let lock_path = lease_path(pinned, &lease.id, kind.lock());
        let file = match open_lock(&lock_path, ReadWrite) {
            Ok(file) => file,
            // Another transaction already reclaimed it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Release::Gone),
            Err(e) => return Err(e),
        };
        if !try_exclusive(&file)? {
            return Ok(Release::Held);
        }
        if lease.tie == Tie::Owner
            && let Some(why) = self.store.owner_release_blocked(console, pinned, &lease.id)
        {
            return Err(io::Error::other(why));
        }
        Ok(Release::Claimed(file))
    }
}

enum Release {
    Gone,
    Held,
    Claimed(File),
}

impl Store {
    #[cfg(test)]
    fn create(&self, console: &ConsoleSession, resources: Vec<Resource>) -> io::Result<Lease> {
        self.transaction()?.create(console, resources)
    }

    #[cfg(test)]
    fn create_tied(
        &self,
        console: &ConsoleSession,
        resources: Vec<Resource>,
        tie: Tie,
    ) -> io::Result<Lease> {
        self.transaction()?.create_tied(console, resources, tie)
    }

    #[cfg(test)]
    pub(super) fn scan(&self, console: &ConsoleSession) -> Scan {
        self.transaction()
            .and_then(|tx| tx.scan(console))
            .expect("fixture transaction")
            .1
    }

    /// Phase one of a scan: held leases become reservations and their
    /// borrows' owners pins, unestablished ones unknown; the free ones are
    /// returned as snapshots without locks. Pending locks past
    /// their grace, unpublished free leases and orphaned temporary records,
    /// none of which anything can depend on, are removed on the way.
    fn classify(&self, console: &ConsoleSession, root: &Path, scan: &mut Scan) -> Inventory {
        let mut inventory = Inventory::default();
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return inventory,
            Err(e) => {
                scan.unknown.push((
                    "*".into(),
                    format!("the lease store cannot be read: {e}").into(),
                ));
                return inventory;
            }
        };
        let mut ids: Vec<String> = Vec::new();
        let mut stray_records: Vec<String> = Vec::new();
        let mut temps: Vec<String> = Vec::new();
        let mut pendings: Vec<String> = Vec::new();
        let mut borrows: Vec<String> = Vec::new();
        let mut borrow_residue: Vec<String> = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    scan.unknown.push((
                        "*".into(),
                        format!("the lease store cannot be listed: {e}").into(),
                    ));
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some((id, ext)) = name.split_once('.') else {
                continue;
            };
            if brokkr_lock::RunToken::parse(id).is_none() {
                continue;
            }
            match ext {
                LOCK_EXT => ids.push(id.to_owned()),
                RECORD_EXT => stray_records.push(id.to_owned()),
                TMP_EXT => temps.push(id.to_owned()),
                PENDING_EXT => pendings.push(id.to_owned()),
                BORROW_LOCK_EXT => borrows.push(id.to_owned()),
                BORROW_RECORD_EXT | BORROW_TMP_EXT => borrow_residue.push(id.to_owned()),
                _ => {}
            }
        }
        for id in pendings {
            if let Err(e) = pending_lock::try_sweep_pending(
                &lease_path(root, &id, PENDING_EXT),
                ReadWrite,
                SystemTime::now,
            ) {
                scan.residue.push((id, PENDING_EXT, e));
            }
        }
        for id in &ids {
            Self::classify_one(root, id, scan, &mut inventory);
        }
        for id in &borrows {
            Self::classify_borrow(root, id, scan, &mut inventory);
        }
        // A borrow's record or temporary without its lock (nor the pending
        // name it is made under) is what a power loss can leave of a borrow
        // nothing holds: only certain absence removes it.
        for id in borrow_residue {
            if !borrows.contains(&id)
                && absent(&lease_path(root, &id, BORROW_LOCK_EXT))
                && absent(&lease_path(root, &id, PENDING_EXT))
            {
                self.remove_borrow_or_warn(console, root, &id);
            }
        }
        // A record outlives its lock only outside this protocol. A process
        // may still hold an unlinked lock, so absence cannot prove freedom.
        for id in stray_records {
            if !ids.contains(&id) && !absent(&lease_path(root, &id, RECORD_EXT)) {
                scan.unknown
                    .push((id, "a lease record without its lock file".into()));
            }
        }
        // A temporary record is written only while its lock is held, so one
        // without a lock is a crash during publication of a lease that no
        // longer exists; a lock that cannot be inspected keeps it.
        for id in temps {
            if absent(&lease_path(root, &id, LOCK_EXT))
                && absent(&lease_path(root, &id, PENDING_EXT))
                && let Err(e) = remove_if_present(&lease_path(root, &id, TMP_EXT))
            {
                scan.residue.push((id, TMP_EXT, e));
            }
        }
        inventory.resolve_owners(scan);
        inventory
    }

    fn classify_one(root: &Path, id: &str, scan: &mut Scan, inventory: &mut Inventory) {
        let lock_path = lease_path(root, id, LOCK_EXT);
        let file = match open_lock(&lock_path, ReadWrite) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => {
                scan.unknown.push((
                    id.to_owned(),
                    format!("its lock cannot be opened: {e}").into(),
                ));
                return;
            }
        };
        match try_exclusive(&file) {
            Ok(true) => match read_record(root, id, Kind::Durable) {
                Ok(None) => {
                    // Never published: nothing it would name was created.
                    if let Err(e) = remove_if_present(&lease_path(root, id, TMP_EXT)) {
                        scan.residue.push((id.to_owned(), TMP_EXT, e));
                    } else if let Err(e) = remove_synced(&lock_path, root) {
                        scan.unknown.push((
                            id.to_owned(),
                            Unknown::Free(format!("its lock cannot be removed: {e}")),
                        ));
                    }
                }
                Ok(Some(recorded)) => {
                    if recorded.tie == Tie::Owner {
                        inventory.owners.insert(id.to_owned());
                    }
                    inventory.free.push(Free {
                        id: id.to_owned(),
                        recorded,
                    });
                }
                Err(e) => {
                    // We have liveness proof independently of the record.
                    // Keep it for inspection, without trusting its paths.
                    scan.unknown.push((
                        id.to_owned(),
                        Unknown::Free(format!("its record is unreadable: {e}")),
                    ));
                }
            },
            Ok(false) => match read_record(root, id, Kind::Durable) {
                Ok(Some(recorded)) => {
                    inventory.held(id, recorded, scan);
                }
                Ok(None) => scan
                    .unknown
                    .push((id.to_owned(), "a held lease not yet recorded".into())),
                Err(e) => scan.unknown.push((
                    id.to_owned(),
                    format!("its record is unreadable: {e}").into(),
                )),
            },
            Err(e) => scan.unknown.push((
                id.to_owned(),
                format!("its lock cannot be tested: {e}").into(),
            )),
        }
    }

    /// A borrow-named lease. Free: removed whatever its record says, since a
    /// borrow owns nothing and a free one pins nothing; the lock goes last,
    /// so a removal that fails leaves it for the next scan. Held: it must
    /// hold a valid borrow record, else it is unknown.
    fn classify_borrow(root: &Path, id: &str, scan: &mut Scan, inventory: &mut Inventory) {
        let lock_path = lease_path(root, id, BORROW_LOCK_EXT);
        let file = match open_lock(&lock_path, ReadWrite) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => {
                scan.unknown.push((
                    id.to_owned(),
                    format!("its lock cannot be opened: {e}").into(),
                ));
                return;
            }
        };
        match try_exclusive(&file) {
            Ok(true) => {
                match remove_borrow(root, id) {
                    Ok(()) => scan.reclaimed += 1,
                    Err(e) => scan.residue.push((id.to_owned(), BORROW_LOCK_EXT, e)),
                }
                drop(file);
            }
            Ok(false) => match read_record(root, id, Kind::Borrow) {
                Ok(Some(recorded)) => inventory.held(id, recorded, scan),
                Ok(None) => scan
                    .unknown
                    .push((id.to_owned(), "a held lease not yet recorded".into())),
                Err(e) => scan.unknown.push((
                    id.to_owned(),
                    format!("its record is unreadable: {e}").into(),
                )),
            },
            Err(e) => scan.unknown.push((
                id.to_owned(),
                format!("its lock cannot be tested: {e}").into(),
            )),
        }
    }

    /// [`remove_borrow`] where nothing waits on the outcome (a scan, a
    /// failed creation): a failure blocks nothing, since a free borrow owns
    /// and pins nothing, and the next scan retries, so it is a warning that
    /// names what stays.
    fn remove_borrow_or_warn(&self, console: &ConsoleSession, root: &Path, id: &str) {
        if let Err(e) = remove_borrow(root, id) {
            console.warn(&format!(
                "free borrow lease {id} could not be removed from {} ({e}); a later scan retries",
                crate::output::path(&self.root)
            ));
        }
    }

    /// Whether an iteration owner whose own lock is free must be kept, and
    /// why: phase one again, for this one owner, at its release.
    fn owner_release_blocked(
        &self,
        console: &ConsoleSession,
        root: &Path,
        id: &str,
    ) -> Option<String> {
        let mut scan = Scan::default();
        let inventory = self.classify(console, root, &mut scan);
        match owner_kept(id, &Tie::Owner, &inventory.pins, &scan) {
            Some(None) => Some(format!(
                "a borrow of iteration lease {id} is still held: some process that \
                 inherited it still runs, so the iteration is kept until a later scan finds \
                 it free"
            )),
            Some(Some(why)) => Some(format!("iteration lease {id} is kept: {why}")),
            None => None,
        }
    }
}

/// What phase one of a scan leaves to decide.
#[derive(Default)]
struct Inventory {
    free: Vec<Free>,
    owners: BTreeSet<String>,
    borrows: Vec<HeldBorrow>,
    pins: BTreeSet<String>,
}

struct HeldBorrow {
    owner: String,
    reservation: Reservation,
}

impl Inventory {
    fn held(&mut self, id: &str, recorded: Recorded, scan: &mut Scan) {
        let reservation = Reservation {
            id: id.to_owned(),
            resources: recorded.resources,
            retained: None,
        };
        match recorded.tie {
            Tie::Borrow(owner) => self.borrows.push(HeldBorrow { owner, reservation }),
            Tie::Owner => {
                self.owners.insert(id.to_owned());
                scan.reservations.push(reservation);
            }
            Tie::None | Tie::Mutation => scan.reservations.push(reservation),
        }
    }

    fn resolve_owners(&mut self, scan: &mut Scan) {
        for HeldBorrow { owner, reservation } in self.borrows.drain(..) {
            if self.owners.contains(&owner) {
                self.pins.insert(owner);
                scan.reservations.push(reservation);
            } else {
                // The borrow may still use resources declared on its owner.
                // Keep the admission gate closed until its holder exits.
                scan.unknown.push((
                    reservation.id,
                    format!("its owner lease {owner} cannot be established").into(),
                ));
            }
        }
    }
}

// Leave room for record reads, traversal and retirement even on small limits.
const CLAIM_BATCH: usize = 8;

/// A snapshot only. Claiming requires a fresh flock and matching record.
struct Free {
    id: String,
    recorded: Recorded,
}

/// Whether the free lease `id` must be kept rather than reclaimed: only an
/// iteration owner ever is. `Some(None)` while a held borrow pins it (it is
/// in use); `Some(Some(why))` while an unestablished lease exists, which may
/// be a borrow of it. Every other free lease is reclaimed as it always was.
fn owner_kept(id: &str, tie: &Tie, pins: &BTreeSet<String>, scan: &Scan) -> Option<Option<String>> {
    if *tie != Tie::Owner {
        return None;
    }
    if pins.contains(id) {
        return Some(None);
    }
    scan.blocking_unknown().map(|(other, why)| {
        Some(format!(
            "lease {other} cannot be established ({why}) and may be a borrow of it"
        ))
    })
}

/// One lease, held by this process until [`Lease::release`].
#[derive(Debug)]
pub(crate) struct Lease {
    store: Store,
    id: String,
    file: Option<File>,
    resources: Vec<Resource>,
    tie: Tie,
    private_pins: Option<DirectoryPins>,
}

/// Keep the directory and its parent from reusing their inode numbers while
/// this process holds the lease, including through cleanup on release.
#[derive(Debug)]
struct DirectoryPins {
    _parent: File,
    _directory: File,
}

impl Lease {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    #[cfg(test)]
    pub(crate) fn close_own_for_test(&mut self) {
        drop(self.file.take());
    }

    /// The descriptor a child inherits.
    pub(crate) fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.file.as_ref().map(File::as_fd)
    }

    pub(crate) fn resources(&self) -> &[Resource] {
        &self.resources
    }

    /// Own the proposed directory before publishing it at its advertised
    /// path. The staging name is reserved for this lease, under its parent.
    pub(super) fn create_private_directory(
        &mut self,
        advertised: &Path,
        proposal: &Spelled,
    ) -> io::Result<(u64, u64)> {
        self.store.ensure_root()?;
        let index = self
            .resources
            .iter()
            .position(|r| r.directory == Some(DirectoryState::Proposed))
            .ok_or_else(|| io::Error::other("the lease has no proposed private directory"))?;
        let path = self.resources[index].resolved.clone();
        let parent = open_directory(&descriptor_path(proposal.new_entry_parent()?), 0)?;
        let parent_id = identity_of(&parent.metadata()?);
        let pinned = descriptor_path(&parent);
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("a private directory has no name"))?;
        let advertised_parent = advertised
            .parent()
            .ok_or_else(|| io::Error::other("the advertised private directory has no parent"))?;
        let advertised_parent_id =
            identity_of(&std::fs::metadata(advertised_parent).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "cannot inspect the advertised private directory's parent {}: {error}",
                        crate::output::path(advertised_parent)
                    ),
                )
            })?);
        if advertised.file_name() != Some(name) || advertised_parent_id != parent_id {
            return Err(io::Error::other(
                "the advertised private directory's parent changed",
            ));
        }
        let stage = pinned.join(private_stage_name(&self.id));
        // Before the inode is recorded, a crash can leave only an empty
        // stage. A proposed record deliberately cannot authorize its removal.
        std::fs::DirBuilder::new().mode(0o700).create(&stage)?;
        let made = open_directory(&stage, libc::O_NOFOLLOW)?;
        let identity = identity_of(&made.metadata()?);
        self.resources[index].identity = Some(identity);
        self.resources[index].directory = Some(DirectoryState::Created { parent: parent_id });
        let result = (|| {
            parent.sync_all()?;
            self.publish()?;
            rename_noreplace(&stage, &pinned.join(name)).map_err(|error| {
                // Plain rename would reopen the collision, so refuse with
                // the reason rather than a bare EINVAL.
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
                ) {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "the scratch filesystem does not support no-clobber directory \
                             rename, which private directories need ({error})"
                        ),
                    )
                } else {
                    error
                }
            })?;
            parent.sync_all()?;
            if directory_matches(advertised, identity)? != Some(true) {
                return Err(io::Error::other(
                    "the advertised path no longer names the private directory",
                ));
            }
            self.resources[index].directory =
                Some(DirectoryState::Reclaimable { parent: parent_id });
            self.resources[index].path_identity.created(identity);
            self.publish()?;
            Ok(identity)
        })();
        self.private_pins = Some(DirectoryPins {
            _parent: parent,
            _directory: made,
        });
        result
    }

    /// The launch fixtures still exercise private files, which they now
    /// create exclusively before recording their ownership.
    #[cfg(test)]
    pub(super) fn claim_disposable(&mut self, index: usize) -> io::Result<()> {
        let resource = self
            .resources
            .get_mut(index)
            .filter(|r| r.access == Access::Write && r.disposition == Disposition::Reserve)
            .ok_or_else(|| io::Error::other("no reserved write at that index"))?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&resource.resolved)?;
        resource.identity = Some(identity_of(&file.metadata()?));
        resource.disposition = Disposition::Private;
        file.sync_all()?;
        open_private_parent(&resource.resolved)?.sync_all()?;
        self.publish()
    }

    /// Seed a legacy private resource in store fixtures.
    #[cfg(test)]
    fn set_identity(&mut self, index: usize, identity: (u64, u64)) -> io::Result<()> {
        let resource = self
            .resources
            .get_mut(index)
            .filter(|r| r.disposition == Disposition::Private && r.directory.is_none())
            .ok_or_else(|| io::Error::other("no legacy private resource at that index"))?;
        resource.identity = Some(identity);
        self.publish()
    }

    fn publish(&self) -> io::Result<()> {
        let record = Record {
            version: if self.resources.iter().any(|r| r.directory.is_some()) {
                DIRECTORY_RECORD_VERSION
            } else {
                RECORD_VERSION
            },
            resources: self.resources.clone(),
            owner: self.tie == Tie::Owner,
            borrows_from: match &self.tie {
                Tie::Borrow(owner) => Some(owner.clone()),
                Tie::None | Tie::Owner | Tie::Mutation => None,
            },
            mutation: self.tie == Tie::Mutation,
        };
        let text = serde_json::to_vec(&record).map_err(io::Error::other)?;
        check_record_size(text.len() as u64)?;
        let kind = Kind::of(&self.tie);
        let root = self.store.pin_root()?;
        let pinned = descriptor_path(root);
        let tmp = lease_path(&pinned, &self.id, kind.tmp());
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&tmp)?;
        let written = file.write_all(&text).and_then(|()| {
            if kind == Kind::Durable {
                file.sync_all()
            } else {
                Ok(())
            }
        });
        drop(file);
        // A concurrent reader sees a whole record or none.
        let written = written
            .and_then(|()| std::fs::rename(&tmp, lease_path(&pinned, &self.id, kind.record())));
        if let Err(e) = written {
            return Err(match remove_if_present(&tmp) {
                Ok(()) => e,
                Err(cleanup) => io::Error::new(
                    e.kind(),
                    format!("{e}; cannot remove its temporary record: {cleanup}"),
                ),
            });
        }
        match kind {
            Kind::Durable => root.sync_all(),
            Kind::Borrow => Ok(()),
        }
    }

    /// Give up this process's hold and, once no process holds the lease any
    /// more, remove it with its private directories. A lease still held after
    /// the release window stays recorded, a live reservation, and is the
    /// error. So is an iteration owner that a held borrow pins, or that an
    /// unestablished lease may: its record stays for a later scan to reclaim
    /// once nothing can need it.
    pub(crate) fn release(self, console: &ConsoleSession) -> io::Result<()> {
        self.release_with(console, &mut || {})
    }

    /// [`release`](Self::release), calling `wait` before each pause of the
    /// release window, so a caller can keep serving what a lingering holder
    /// may be blocked on (a script-bench call drains its marker FIFO).
    pub(crate) fn release_with(
        mut self,
        console: &ConsoleSession,
        wait: &mut dyn FnMut(),
    ) -> io::Result<()> {
        let kind = Kind::of(&self.tie);
        let pinned = descriptor_path(self.store.pin_root()?);
        let deadline = Instant::now() + RELEASE_WINDOW;
        // Give up our hold and make the first claim without leaving a gap
        // for another scanner to start reclaiming this lease.
        let mut transaction = self.store.transaction()?;
        drop(self.file.take());
        loop {
            let decision = transaction.claim_release(console, &self, &pinned)?;
            drop(transaction);
            match decision {
                Release::Gone => return Ok(()),
                Release::Claimed(file) => {
                    return Reclamation {
                        _lock: file,
                        id: &self.id,
                        resources: &self.resources,
                    }
                    .finish(console, &self.store, &pinned, kind);
                }
                Release::Held if Instant::now() >= deadline => {
                    let kept = if self
                        .resources
                        .iter()
                        .any(|r| r.disposition == Disposition::Private)
                    {
                        "its private resources are kept"
                    } else {
                        "the reservation stays recorded"
                    };
                    return Err(io::Error::other(format!(
                        "lease {} is still held after its child exited: some process kept its \
                         descriptor, so {kept}",
                        crate::output::path(&self.store.path(&self.id, kind.lock()))
                    )));
                }
                Release::Held => {}
            }
            wait();
            std::thread::sleep(RELEASE_POLL);
            transaction = self.store.transaction()?;
        }
    }
}

fn lease_path(root: &Path, id: &str, ext: &str) -> PathBuf {
    root.join(format!("{id}.{ext}"))
}

pub(super) fn descriptor_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_directory(path: &Path, flags: libc::c_int) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | flags)
        .open(path)
}

fn open_private_parent(path: &Path) -> io::Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("a private resource has no parent"))?;
    open_directory(parent, libc::O_NOFOLLOW)
}

pub(super) fn identity_of(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

/// Use a second atomic publication method on filesystems that support hard
/// links but lack no-clobber rename. A pending name left after linking is
/// swept by the same age and flock checks as any other pending name.
fn publish_lock(console: &ConsoleSession, pending: &Path, final_path: &Path) -> io::Result<()> {
    match rename_noreplace(pending, final_path) {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
            ) =>
        {
            std::fs::hard_link(pending, final_path)?;
            // The final name already holds the flocked inode. A pending
            // unlink failure stays for the age-and-flock sweep, which
            // reports removal failures when reclaiming the store.
            if let Err(e) = remove_if_present(pending) {
                console.detail(&format!("could not remove the published pending lock: {e}"));
            }
            Ok(())
        }
        result => result,
    }
}

/// Remove a free borrow's files, unsynced, with the lock last.
fn remove_borrow(root: &Path, id: &str) -> io::Result<()> {
    for ext in [BORROW_TMP_EXT, BORROW_RECORD_EXT, BORROW_LOCK_EXT] {
        remove_if_present(&lease_path(root, id, ext))?;
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Exclusive claim on a free lease. Keep its record visible during cleanup.
struct Reclamation<'a> {
    _lock: File,
    id: &'a str,
    resources: &'a [Resource],
}

impl Reclamation<'_> {
    fn finish(
        self,
        console: &ConsoleSession,
        store: &Store,
        pinned: &Path,
        kind: Kind,
    ) -> io::Result<()> {
        self.remove_private(console.reclaimed())?;
        store.transaction()?.forget(pinned, self.id, kind)
    }

    /// Only the private resources are counted. The lease's own files are
    /// bookkeeping every mutation makes and drops.
    fn remove_private(&self, tally: &Tally) -> io::Result<()> {
        for resource in self
            .resources
            .iter()
            .filter(|r| r.disposition == Disposition::Private)
        {
            match resource.directory {
                Some(DirectoryState::Proposed) => {}
                Some(DirectoryState::Created { parent }) => {
                    reclaim_directory(tally, self.id, resource, parent, false)?;
                }
                Some(DirectoryState::Reclaimable { parent }) => {
                    reclaim_directory(tally, self.id, resource, parent, true)?;
                }
                None => remove_legacy_private(tally, resource)?,
            }
        }
        Ok(())
    }
}

const PRIVATE_STAGE_PREFIX: &str = ".brokkr-private-";

pub(super) fn private_stage_name(id: &str) -> String {
    format!("{PRIVATE_STAGE_PREFIX}{id}")
}

/// Reclamation can rename a live tree while trim admission lists the
/// container. Finish looking for live names before looking for stages so
/// a move to an earlier directory offset cannot hide the tree.
pub(crate) fn retained_iteration(
    container: &std::os::fd::OwnedFd,
    own: &std::ffi::OsStr,
) -> Result<Option<std::ffi::OsString>, String> {
    use std::os::unix::ffi::OsStrExt as _;
    let at = PathBuf::from(format!("/proc/self/fd/{}", container.as_raw_fd()));
    let inspect = || -> io::Result<_> {
        for entry in std::fs::read_dir(&at)? {
            let name = entry?.file_name();
            if name != own
                && name
                    .as_bytes()
                    .starts_with(super::iteration::ITERATION_DIR_PREFIX.as_bytes())
            {
                return Ok(Some(name));
            }
        }
        for entry in std::fs::read_dir(&at)? {
            let entry = entry?;
            let name = entry.file_name();
            if !name.as_bytes().starts_with(PRIVATE_STAGE_PREFIX.as_bytes()) {
                continue;
            }
            // An allocation interrupted before identity publication can
            // leave an empty stage forever. Never follow a replacement link.
            let stage = match open_directory(&entry.path(), libc::O_NOFOLLOW) {
                Ok(stage) => stage,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let mut contents = std::fs::read_dir(descriptor_path(&stage))?;
            if contents.next().transpose()?.is_some() {
                return Ok(Some(name));
            }
        }
        Ok(None)
    };
    inspect().map_err(|e| format!("cannot inspect the iteration container: {e}"))
}

fn directory_matches(path: &Path, identity: (u64, u64)) -> io::Result<Option<bool>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.is_dir() && identity_of(&meta) == identity)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn reclaim_directory(
    tally: &Tally,
    id: &str,
    resource: &Resource,
    parent_id: (u64, u64),
    advertised: bool,
) -> io::Result<()> {
    let path = &resource.resolved;
    let identity = resource
        .identity
        .ok_or_else(|| io::Error::other("missing private directory identity"))?;
    let parent = match open_private_parent(path) {
        Ok(parent) => parent,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if identity_of(&parent.metadata()?) != parent_id {
        return Err(io::Error::other(format!(
            "the parent of {} is no longer the one the lease used",
            crate::output::path(path)
        )));
    }
    let pinned = descriptor_path(&parent);
    let staged_name = private_stage_name(id);
    let stage = pinned.join(&staged_name);
    let stage_mismatch = || {
        io::Error::other(format!(
            "{} is not the directory the lease created",
            crate::output::path(&path.with_file_name(&staged_name))
        ))
    };
    match directory_matches(&stage, identity)? {
        Some(true) => {}
        Some(false) => return Err(stage_mismatch()),
        None => {
            let name = path
                .file_name()
                .ok_or_else(|| io::Error::other("a private directory has no name"))?;
            let live = pinned.join(name);
            match directory_matches(&live, identity)? {
                Some(true) => {}
                None => return parent.sync_all(),
                // The final no-clobber rename may have found a foreign entry.
                Some(false) if !advertised => return parent.sync_all(),
                Some(false) => {
                    return Err(io::Error::other(format!(
                        "{} is not the one the lease created",
                        crate::output::path(path)
                    )));
                }
            }
            match rename_noreplace(&live, &stage) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => return parent.sync_all(),
                Err(e) => return Err(e),
            }
            // Rename can move a replacement from the public name. Verify
            // what moved before deleting anything. The staging name is used
            // only by the holder of this lease's reclamation claim.
            if directory_matches(&stage, identity)? != Some(true) {
                rename_noreplace(&stage, &live).map_err(|e| {
                    io::Error::other(format!(
                        "{}; restoring that entry to {} failed: {e}",
                        stage_mismatch(),
                        crate::output::path(path)
                    ))
                })?;
                parent.sync_all()?;
                return Err(stage_mismatch());
            }
            parent.sync_all()?;
        }
    }
    removal::remove_tree(
        tally,
        &parent,
        std::ffi::OsStr::new(&staged_name),
        removal::Accept::Directory,
        Some(identity),
        &path.with_file_name(&staged_name),
    )?;
    parent.sync_all()
}

/// Whether `path` is certainly absent: only `NotFound` says so, any other
/// inspection error reads as present.
fn absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn remove_synced(path: &Path, dir: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => sync_dir(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Remove one recorded private resource - the launch's private directory,
/// or a disposable file its launcher named (a profiler's report) - where the
/// kernel put it (the resolved spelling): gone already is fine; one whose
/// identity differs from the recorded one, or that is neither a plain
/// directory nor a regular file, is not this lease's and is refused. The
/// parent is synced in both cases, so a retry after a failed sync completes
/// it rather than taking the absence as durable.
///
/// Versions 1 and 2 lack an allocation state and may also lack an identity.
/// Older launches used that format for disposable files and directories
/// whose creation was interrupted. Preserve their original reclamation
/// contract. A record in that format cannot prove ownership by itself.
fn remove_legacy_private(tally: &Tally, resource: &Resource) -> io::Result<()> {
    let path = &resource.resolved;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if let Some(identity) = resource.identity
                && identity != (meta.dev(), meta.ino())
            {
                return Err(io::Error::other(format!(
                    "{} is not the one the lease created",
                    crate::output::path(path)
                )));
            }
            if meta.is_dir() {
                let parent = open_private_parent(path)?;
                let name = path
                    .file_name()
                    .ok_or_else(|| io::Error::other("a private directory has no name"))?;
                removal::remove_tree(
                    tally,
                    &parent,
                    name,
                    removal::Accept::Directory,
                    Some(identity_of(&meta)),
                    path,
                )?;
            } else if meta.is_file() {
                removal::unlink(tally, path)?;
            } else {
                return Err(io::Error::other(format!(
                    "{} is neither a directory nor a file",
                    crate::output::path(path)
                )));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    match path.parent() {
        Some(parent) => match sync_dir(parent) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn private(path: &Path) -> Resource {
        Resource::new(
            &Spelled::of(path, Path::new("/")).unwrap(),
            Access::Write,
            Disposition::Private,
        )
    }

    fn assert_no_lease_files(store: &Store) {
        let names: Vec<_> = std::fs::read_dir(store.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [SERIAL_NAME]);
    }

    #[test]
    fn a_held_lease_is_a_reservation_and_a_released_one_is_reclaimed() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-cycle");
        let store = Store::at(root.clone(), root.join("leases"));
        let dir = root.join("out").join(".brokkr-pbfhogg-x");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("staging"), b"").unwrap();
        let output = Resource::new(
            &Spelled::of(&root.join("out/o.pbf"), &root).unwrap(),
            Access::Write,
            Disposition::Reserve,
        );
        let mut lease = store.create(console, vec![output, private(&dir)]).unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        lease.set_identity(1, (meta.dev(), meta.ino())).unwrap();

        let scan = store.scan(console);
        assert_eq!(scan.reservations.len(), 1, "{scan:?}");
        assert!(scan.reservations[0].retained.is_none());
        assert!(dir.exists());

        lease.release(console).unwrap();
        assert!(!dir.exists(), "the private directory goes with the lease");
        assert!(
            root.join("out").exists(),
            "a reserved output's directory is never removed"
        );
        assert_no_lease_files(&store);
    }

    /// A lease whose holder died without releasing is reclaimed by the next
    /// scan; a forged directory with the recorded name but another identity
    /// is refused and the lease kept.
    #[test]
    fn a_dead_lease_is_reclaimed_unless_its_directory_was_replaced() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-dead");
        let store = Store::at(root.clone(), root.join("leases"));
        let dir = root.join(".brokkr-pbfhogg-y");
        std::fs::create_dir_all(&dir).unwrap();
        let mut lease = store.create(console, vec![private(&dir)]).unwrap();
        lease.set_identity(0, (0, 0)).unwrap();
        // The holder dies: its descriptor closes without a release.
        drop(lease.file.take());
        drop(lease);
        let scan = store.scan(console);
        assert_eq!(scan.reservations.len(), 1);
        assert!(
            scan.reservations[0].retained.is_some(),
            "identity mismatch keeps it"
        );
        assert!(dir.exists());

        // The same death with the directory's real identity recorded: the
        // next scan reclaims the directory and the lease.
        let real = root.join(".brokkr-pbfhogg-z");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("staging"), b"").unwrap();
        let mut lease = store.create(console, vec![private(&real)]).unwrap();
        let meta = std::fs::metadata(&real).unwrap();
        lease.set_identity(0, (meta.dev(), meta.ino())).unwrap();
        let id = lease.id().to_owned();
        drop(lease.file.take());
        drop(lease);
        let scan = store.scan(console);
        assert!(scan.reservations.iter().all(|r| r.id != id), "{scan:?}");
        assert!(!real.exists(), "a dead lease's own directory is reclaimed");
        assert!(absent(&store.path(&id, LOCK_EXT)) && absent(&store.path(&id, RECORD_EXT)));
    }

    #[test]
    fn an_unreadable_record_is_unknown_and_a_missing_one_is_unpublished() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-unknown");
        let store = Store::at(root.clone(), root.join("leases"));
        let lease = store.create(console, Vec::new()).unwrap();
        let id = lease.id().to_owned();
        drop(lease);
        std::fs::write(store.path(&id, RECORD_EXT), b"{garbage").unwrap();
        let scan = store.scan(console);
        assert_eq!(scan.unknown.len(), 1, "{scan:?}");
        assert!(
            store.path(&id, LOCK_EXT).exists(),
            "an unreadable record keeps its lock"
        );

        std::fs::remove_file(store.path(&id, RECORD_EXT)).unwrap();
        let scan = store.scan(console);
        assert!(
            scan.unknown.is_empty() && scan.reservations.is_empty(),
            "{scan:?}"
        );
        assert!(
            !store.path(&id, LOCK_EXT).exists(),
            "an unpublished lease is removed"
        );
    }

    /// An owner lease holding a fresh private directory, and one borrow of it
    /// whose description a "child" (a duplicate) keeps; both of this
    /// process's own descriptors are gone, as when brokkr dies mid-borrow.
    fn abandoned_pair(
        console: &crate::output::ConsoleSession,
        store: &Store,
        root: &Path,
        n: usize,
    ) -> (PathBuf, File) {
        let dir = root.join(format!("iteration-{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("out"), b"").unwrap();
        let mut owner = store
            .create_tied(console, vec![private(&dir)], Tie::Owner)
            .unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        owner.set_identity(0, (meta.dev(), meta.ino())).unwrap();
        let borrow = store
            .create_tied(console, Vec::new(), Tie::Borrow(owner.id().to_owned()))
            .unwrap();
        let child = borrow.file.as_ref().unwrap().try_clone().unwrap();
        drop(owner.file.take());
        drop(owner);
        let mut borrow = borrow;
        drop(borrow.file.take());
        drop(borrow);
        (dir, child)
    }

    /// Crash mid-borrow at the store: whatever order the directory lists the
    /// leases in, a free owner a held borrow names is kept, and once the
    /// borrow's last holder is gone the next scan reclaims both.
    #[test]
    fn a_held_borrow_pins_its_free_owner_in_any_listing_order() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-pin");
        let store = Store::at(root.clone(), root.join("leases"));
        let pairs: Vec<(PathBuf, File)> = (0..8)
            .map(|n| abandoned_pair(console, &store, &root, n))
            .collect();
        let scan = store.scan(console);
        assert!(scan.unknown.is_empty(), "{scan:?}");
        assert_eq!(scan.reservations.len(), 16, "{scan:?}");
        assert!(scan.reservations.iter().all(|r| r.retained.is_none()));
        for (dir, _) in &pairs {
            assert!(dir.exists(), "a pinned owner keeps {}", dir.display());
        }
        let dirs: Vec<PathBuf> = pairs
            .into_iter()
            .map(|(dir, child)| {
                drop(child);
                dir
            })
            .collect();
        let scan = store.scan(console);
        assert!(
            scan.reservations.is_empty() && scan.unknown.is_empty(),
            "{scan:?}"
        );
        for dir in &dirs {
            assert!(!dir.exists(), "reclaimed with its owner: {}", dir.display());
        }
        assert_no_lease_files(&store);
    }

    #[test]
    fn cleanup_under_small_descriptor_limit() {
        // Limit only this test's subprocess. Both depth and owner count
        // exceed the entire descriptor budget independently.
        if std::env::var_os("BROKKR_TEST_LIMITED_CLEANUP").is_none() {
            let status = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(r#"ulimit -n 32 && exec "$0" cleanup_under_small_descriptor_limit"#)
                .arg(std::env::current_exe().unwrap())
                .env("BROKKR_TEST_LIMITED_CLEANUP", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-budget");
        let store = Store::at(root.clone(), root.join("leases"));
        for n in 0..48 {
            let dir = root.join(n.to_string());
            let deep = dir.join("d/".repeat(64));
            std::fs::create_dir_all(&deep).unwrap();
            std::fs::write(deep.join("leaf"), b"x").unwrap();
            let mut owner = store
                .create_tied(console, vec![private(&dir)], Tie::Owner)
                .unwrap();
            let meta = std::fs::metadata(&dir).unwrap();
            owner.set_identity(0, identity_of(&meta)).unwrap();
            drop(owner.file.take());
        }
        let scan = store.scan(console);
        assert!(scan.unknown.is_empty(), "{scan:?}");
        assert_eq!(scan.reclaimed, 48);
        assert_no_lease_files(&store);
        assert!(!root.join("0").exists());
    }

    /// Crash after the child exited: neither lease was released, neither is
    /// held, and one scan reclaims both with the owner's directory.
    #[test]
    fn a_crash_after_the_child_exited_is_reclaimed_by_one_scan() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-exited");
        let store = Store::at(root.clone(), root.join("leases"));
        let (dir, child) = abandoned_pair(console, &store, &root, 0);
        drop(child);
        let scan = store.scan(console);
        assert!(
            scan.reservations.is_empty() && scan.unknown.is_empty(),
            "{scan:?}"
        );
        assert!(!dir.exists());
        assert_no_lease_files(&store);
    }

    /// An owner's release while a borrow of it is still held is refused and
    /// keeps the record; the scan after the borrow's holder is gone reclaims.
    #[test]
    fn an_owner_release_under_a_held_borrow_keeps_the_iteration() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-owner-release");
        let store = Store::at(root.clone(), root.join("leases"));
        let dir = root.join("iteration");
        std::fs::create_dir_all(&dir).unwrap();
        let mut owner = store
            .create_tied(console, vec![private(&dir)], Tie::Owner)
            .unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        owner.set_identity(0, (meta.dev(), meta.ino())).unwrap();
        let borrow = store
            .create_tied(console, Vec::new(), Tie::Borrow(owner.id().to_owned()))
            .unwrap();
        let child = borrow.file.as_ref().unwrap().try_clone().unwrap();
        let err = borrow.release(console).unwrap_err();
        assert!(err.to_string().contains("still held"), "{err}");
        let err = owner.release(console).unwrap_err();
        assert!(err.to_string().contains("borrow"), "{err}");
        assert!(dir.exists(), "kept while the borrow is held");
        assert_eq!(store.scan(console).reservations.len(), 2);
        drop(child);
        let scan = store.scan(console);
        assert!(
            scan.reservations.is_empty() && scan.unknown.is_empty(),
            "{scan:?}"
        );
        assert!(!dir.exists());
    }

    /// A lease whose record cannot be read may be a borrow of any owner, so
    /// a free owner is kept while it exists; an untied free lease is still
    /// reclaimed, as before ties existed.
    #[test]
    fn an_unknown_lease_keeps_free_owners_but_not_plain_leases() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-unknown-owner");
        let store = Store::at(root.clone(), root.join("leases"));
        let owned = root.join("owned");
        let plain = root.join("plain");
        std::fs::create_dir_all(&owned).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        let mut owner = store
            .create_tied(console, vec![private(&owned)], Tie::Owner)
            .unwrap();
        drop(owner.file.take());
        drop(owner);
        let mut launch = store.create(console, vec![private(&plain)]).unwrap();
        drop(launch.file.take());
        drop(launch);
        let unknown = store.create(console, Vec::new()).unwrap();
        std::fs::write(store.path(unknown.id(), RECORD_EXT), b"{garbage").unwrap();
        let scan = store.scan(console);
        assert_eq!(scan.unknown.len(), 1, "{scan:?}");
        assert_eq!(scan.reservations.len(), 1, "{scan:?}");
        assert!(scan.reservations[0].retained.is_some());
        assert!(owned.exists(), "an owner is kept while a borrow may exist");
        assert!(!plain.exists(), "a plain lease is reclaimed as always");
        let id = unknown.id().to_owned();
        std::fs::remove_file(store.path(&id, RECORD_EXT)).unwrap();
        drop(unknown);
        let scan = store.scan(console);
        assert!(
            scan.reservations.is_empty() && scan.unknown.is_empty(),
            "{scan:?}"
        );
        assert!(!owned.exists());
    }

    /// A version 1 record still reads, untied; a tie outside the protocol's
    /// shape is unreadable.
    #[test]
    fn a_version_one_record_reads_untied_and_a_bad_tie_is_unknown() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-versions");
        let store = Store::at(root.clone(), root.join("leases"));
        let dir = root.join("old");
        std::fs::create_dir_all(&dir).unwrap();
        let mut old = store.create(console, Vec::new()).unwrap();
        let v1 = serde_json::json!({ "version": 1, "resources": [private(&dir)] });
        std::fs::write(store.path(old.id(), RECORD_EXT), v1.to_string()).unwrap();
        drop(old.file.take());
        drop(old);
        let scan = store.scan(console);
        assert!(
            scan.reservations.is_empty() && scan.unknown.is_empty(),
            "{scan:?}"
        );
        assert!(!dir.exists(), "a version 1 lease is reclaimed as before");

        for bad in [
            serde_json::json!({ "version": 2, "resources": [], "owner": true,
                                "borrows_from": "x" }),
            serde_json::json!({ "version": 2, "resources": [], "borrows_from": "not a token" }),
            serde_json::json!({ "version": 1, "resources": [], "owner": true }),
            serde_json::json!({ "version": 3, "resources": [] }),
        ] {
            let lease = store.create(console, Vec::new()).unwrap();
            std::fs::write(store.path(lease.id(), RECORD_EXT), bad.to_string()).unwrap();
            let scan = store.scan(console);
            assert_eq!(scan.unknown.len(), 1, "{bad}: {scan:?}");
            let id = lease.id().to_owned();
            std::fs::remove_file(store.path(&id, RECORD_EXT)).unwrap();
            drop(lease);
            assert!(store.scan(console).unknown.is_empty());
        }
        let borrow = store
            .create_tied(console, vec![private(&dir)], Tie::Borrow("x".into()))
            .unwrap_err();
        assert!(borrow.to_string().contains("private"), "{borrow}");
    }

    /// Every recorded path field keeps its native bytes: the two spellings,
    /// a traversed link, and the missing suffix. A UTF-8 path stays the plain
    /// string every existing record holds.
    #[test]
    fn a_record_keeps_non_utf8_paths_and_writes_utf8_ones_as_strings() {
        use std::os::unix::ffi::OsStrExt as _;
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-native-paths");
        let store = Store::at(root.clone(), root.join("leases"));
        let real = root.join(std::ffi::OsStr::from_bytes(b"real-\xff"));
        std::fs::create_dir(&real).unwrap();
        let link = root.join(std::ffi::OsStr::from_bytes(b"link-\xfe"));
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::os::unix::fs::symlink(&link, &alias).unwrap();
        let reserve = |path: &Path| {
            Resource::new(
                &Spelled::of(path, &root).unwrap(),
                Access::Write,
                Disposition::Reserve,
            )
        };
        let missing = std::ffi::OsStr::from_bytes(b"out-\xfd");
        let resources = vec![
            reserve(&alias),
            reserve(&real.join(missing)),
            reserve(&root.join("plain")),
        ];
        assert!(resources[0].lexical.to_str().is_some());
        assert!(resources[0].resolved.to_str().is_none());
        assert!(resources[0].via.contains(&link));

        let lease = store.create(console, resources.clone()).unwrap();
        let scan = store.scan(console);
        assert!(scan.unknown.is_empty(), "{scan:?}");
        assert_eq!(scan.reservations[0].resources, resources);

        let text = std::fs::read(store.path(lease.id(), RECORD_EXT)).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&text).unwrap();
        let plain = &record["resources"][2];
        assert_eq!(plain["lexical"], root.join("plain").to_str().unwrap());
        assert_eq!(plain["path_identity"]["missing"], "plain");
        lease.release(console).unwrap();
        assert_no_lease_files(&store);
    }

    /// A borrow is written under its own names, and what a power loss can
    /// leave of a free one (a torn record, a record or temporary without its
    /// lock) is cleared by the next scan without blocking anything or
    /// keeping its owner.
    #[test]
    fn a_free_borrows_residue_is_cleared_and_never_blocks() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-borrow-residue");
        let store = Store::at(root.clone(), root.join("leases"));
        let dir = root.join("iteration");
        std::fs::create_dir_all(&dir).unwrap();
        let mut owner = store
            .create_tied(console, vec![private(&dir)], Tie::Owner)
            .unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        owner.set_identity(0, (meta.dev(), meta.ino())).unwrap();
        let mut borrow = store
            .create_tied(console, Vec::new(), Tie::Borrow(owner.id().to_owned()))
            .unwrap();
        let id = borrow.id().to_owned();
        assert!(store.path(&id, BORROW_LOCK_EXT).exists());
        assert!(store.path(&id, BORROW_RECORD_EXT).exists());
        assert!(absent(&store.path(&id, LOCK_EXT)) && absent(&store.path(&id, RECORD_EXT)));
        // Torn by a power loss, and nothing holds it any more.
        std::fs::write(store.path(&id, BORROW_RECORD_EXT), b"").unwrap();
        borrow.close_own_for_test();
        drop(borrow);
        // Residue of other borrows: a record and a temporary without a lock.
        let stray = brokkr_lock::RunToken::mint().unwrap().as_str().to_owned();
        std::fs::write(store.path(&stray, BORROW_RECORD_EXT), b"{torn").unwrap();
        std::fs::write(store.path(&stray, BORROW_TMP_EXT), b"").unwrap();
        let scan = store.scan(console);
        assert!(scan.unknown.is_empty(), "{scan:?}");
        assert_eq!(scan.reservations.len(), 1, "only the owner: {scan:?}");
        for ext in [BORROW_LOCK_EXT, BORROW_RECORD_EXT, BORROW_TMP_EXT] {
            assert!(absent(&store.path(&id, ext)), "{ext}");
            assert!(absent(&store.path(&stray, ext)), "{ext}");
        }
        owner.release(console).unwrap();
        assert!(!dir.exists());
        assert_no_lease_files(&store);
    }

    /// Residue that cannot be removed (a directory where a borrow's record
    /// would be) stays for a later scan and blocks nothing.
    #[test]
    fn unremovable_borrow_residue_blocks_nothing() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-borrow-stuck");
        let store = Store::at(root.clone(), root.join("leases"));
        std::fs::create_dir_all(store.root()).unwrap();
        let stray = brokkr_lock::RunToken::mint().unwrap().as_str().to_owned();
        std::fs::create_dir(store.path(&stray, BORROW_RECORD_EXT)).unwrap();
        let scan = store.scan(console);
        assert!(
            scan.unknown.is_empty() && scan.reservations.is_empty(),
            "{scan:?}"
        );
        assert!(store.path(&stray, BORROW_RECORD_EXT).is_dir());
    }

    /// A held borrow-named lease must hold a borrow record; anything else
    /// there is unknown. A borrow under the ordinary names, as a brokkr
    /// before the split wrote one, still pins its owner while held and is
    /// reclaimed when free.
    #[test]
    fn a_held_borrow_needs_a_borrow_record_and_a_legacy_one_still_pins() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-borrow-kinds");
        let store = Store::at(root.clone(), root.join("leases"));
        let borrow = store
            .create_tied(
                console,
                Vec::new(),
                Tie::Borrow(brokkr_lock::RunToken::mint().unwrap().as_str().to_owned()),
            )
            .unwrap();
        let plain = serde_json::json!({ "version": 2, "resources": [] });
        std::fs::write(
            store.path(borrow.id(), BORROW_RECORD_EXT),
            plain.to_string(),
        )
        .unwrap();
        let scan = store.scan(console);
        assert_eq!(scan.unknown.len(), 1, "{scan:?}");
        borrow.release(console).unwrap();
        assert!(store.scan(console).unknown.is_empty());

        let dir = root.join("legacy-iteration");
        std::fs::create_dir_all(&dir).unwrap();
        let mut owner = store
            .create_tied(console, vec![private(&dir)], Tie::Owner)
            .unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        owner.set_identity(0, (meta.dev(), meta.ino())).unwrap();
        // A legacy borrow: an ordinary lease whose record names the owner.
        let mut legacy = store.create(console, Vec::new()).unwrap();
        let record = serde_json::json!({
            "version": 2, "resources": [], "borrows_from": owner.id(),
        });
        std::fs::write(store.path(legacy.id(), RECORD_EXT), record.to_string()).unwrap();
        let child = legacy.file.as_ref().unwrap().try_clone().unwrap();
        legacy.close_own_for_test();
        let legacy_id = legacy.id().to_owned();
        drop(legacy);
        drop(owner.file.take());
        drop(owner);
        let scan = store.scan(console);
        assert!(scan.unknown.is_empty(), "{scan:?}");
        assert!(dir.exists(), "the held legacy borrow pins its owner");
        drop(child);
        let scan = store.scan(console);
        assert!(
            scan.reservations.is_empty() && scan.unknown.is_empty(),
            "{scan:?}"
        );
        assert!(!dir.exists());
        assert!(absent(&store.path(&legacy_id, LOCK_EXT)));
    }

    /// A forked child that inherits the description keeps the lease held
    /// after the parent's own descriptor is gone.
    #[test]
    fn an_inherited_description_keeps_the_lease_held() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "store-inherit");
        let store = Store::at(root.clone(), root.join("leases"));
        let lease = store.create(console, Vec::new()).unwrap();
        let dup = lease.file.as_ref().unwrap().try_clone().unwrap();
        let err = lease.release(console).unwrap_err();
        assert!(err.to_string().contains("still held"), "{err}");
        let scan = store.scan(console);
        assert_eq!(scan.reservations.len(), 1);
        drop(dup);
        let scan = store.scan(console);
        assert!(scan.reservations.is_empty(), "{scan:?}");
    }
}
