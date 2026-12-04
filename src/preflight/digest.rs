//! Parsed digest values, streamed xxh3 and cached file/tree hashing.
//!
//! Parsed XXH128 and SHA-256 values, the file and tree digest distinction,
//! and a bounded, mount-scoped hash cache. On a miss a file is read through one
//! descriptor; if its stamp moves during the read, or its path names another
//! file afterwards, the digest is refused and not cached. A FIFO, device or
//! socket is refused, whether it is the path digested or inside a tree.
//! Directory pins select either the legacy fold or the byte-path v1 codec.

use crate::output::ConsoleSession;
mod cache;
mod tree_v1;

use std::collections::HashMap;
use std::fmt;
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use xxhash_rust::xxh3::Xxh3;

use self::cache::HashCache;
use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::launch::protocol::sha256::Sha256State as CoreSha256State;

/// A normalized XXH128 value. The serialized form is always 32 lowercase hex
/// characters; input may use either hex case.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Xxh128([u8; 16]);

impl FromStr for Xxh128 {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_hex::<16>(value, "XXH128").map(Self)
    }
}

impl fmt::Display for Xxh128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(&self.0, f)
    }
}

impl fmt::Debug for Xxh128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Xxh128({self})")
    }
}

impl Serialize for Xxh128 {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Xxh128 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Xxh128Visitor;

        impl<'de> Visitor<'de> for Xxh128Visitor {
            type Value = Xxh128;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a 32-character hexadecimal XXH128 digest")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                value.parse().map_err(E::custom)
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                self.visit_str(&value)
            }
        }

        deserializer.deserialize_str(Xxh128Visitor)
    }
}

/// SHA-256 is kept distinct from brokkr's XXH128 content pins.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256([u8; 32]);

impl FromStr for Sha256 {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_hex::<32>(value, "SHA-256").map(Self)
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(&self.0, f)
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256({self})")
    }
}

/// Incremental SHA-256, for a caller that hashes a framed encoding rather
/// than one stream (the install tree fingerprint).
/// The core state is shared with the static launch helper.
pub(crate) struct Sha256State(CoreSha256State);

impl Sha256State {
    pub(crate) fn new() -> Self {
        Self(CoreSha256State::new())
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub(crate) fn finish(self) -> Sha256 {
        Sha256(self.0.finish())
    }
}

fn parse_hex<const N: usize>(value: &str, algorithm: &str) -> Result<[u8; N], String> {
    if value.len() != N * 2 {
        if algorithm == "XXH128" && value.len() == 64 {
            return Err("expected XXH128 digest (32 hexadecimal characters); got 64, which is SHA-256. brokkr expects the XXH128 algorithm.".to_owned());
        }
        return Err(format!(
            "{algorithm} digest must be exactly {} hexadecimal characters; got {}",
            N * 2,
            value.len()
        ));
    }

    let mut bytes = [0; N];
    let (pairs, _) = value.as_bytes().as_chunks::<2>();
    for (index, pair) in pairs.iter().enumerate() {
        let pair = std::str::from_utf8(pair)
            .map_err(|_| format!("{algorithm} digest must contain only hexadecimal characters"))?;
        bytes[index] = u8::from_str_radix(pair, 16)
            .map_err(|_| format!("{algorithm} digest must contain only hexadecimal characters"))?;
    }
    Ok(bytes)
}

fn write_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for byte in bytes {
        write!(f, "{byte:02x}")?;
    }
    Ok(())
}

/// A digest of one file. The wrapper prevents a tree fold from being used as
/// the pin for a file entry by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileDigest {
    value: Xxh128,
}

impl FileDigest {
    fn new(value: Xxh128) -> Self {
        Self { value }
    }

    pub fn value(&self) -> Xxh128 {
        self.value
    }
}

impl FromStr for FileDigest {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self::new)
    }
}

impl fmt::Display for FileDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl Serialize for FileDigest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FileDigest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Xxh128::deserialize(deserializer).map(Self::new)
    }
}

/// A digest of a directory tree, distinct from a single file's digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TreeDigest(Xxh128);

impl TreeDigest {
    pub fn value(self) -> Xxh128 {
        self.0
    }
}

impl fmt::Display for TreeDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// The tree codec selected for a dataset's plain path. Existing pins use the
/// legacy codec by default. The selection only affects directories.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TreeDigestVersion {
    #[default]
    Legacy,
    V1,
}

/// The shape discovered when hashing a configured path at runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathDigest {
    File(FileDigest),
    Tree(TreeDigest),
}

impl PathDigest {
    pub fn value(&self) -> Xxh128 {
        match self {
            Self::File(digest) => digest.value(),
            Self::Tree(digest) => digest.value(),
        }
    }
}

impl fmt::Display for PathDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value(), f)
    }
}

// XXH128 file verification with a metadata cache
// ---------------------------------------------------------------------------

/// Compute a typed digest for a file or directory, preserving which shape was
/// hashed in the return type, using the hash cache for eligible files.
///
/// A directory uses the dataset's selected tree codec. Some inputs are
/// delivered as a directory (a Databento delivery is two `.csv.zst` archives
/// beside three JSON descriptors). One tree pin can cover the whole delivery.
pub fn cached_path_digest(
    console: &ConsoleSession,
    path: &Path,
    project_root: &Path,
    version: TreeDigestVersion,
) -> Result<PathDigest, DevError> {
    path_digest(console, path, project_root, version, true)
}

/// Look up existing cache entries and hash misses without publishing them.
pub(crate) fn read_only_path_digest(
    console: &ConsoleSession,
    path: &Path,
    project_root: &Path,
    version: TreeDigestVersion,
) -> Result<PathDigest, DevError> {
    path_digest(console, path, project_root, version, false)
}

fn path_digest(
    console: &ConsoleSession,
    path: &Path,
    project_root: &Path,
    version: TreeDigestVersion,
    save_cache: bool,
) -> Result<PathDigest, DevError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| DevError::io_at("cannot inspect digest input", path, e))?;
    if !(meta.is_dir() || meta.is_file()) {
        // A FIFO would block, a device could provide non-ending data.
        return Err(DevError::Preflight(vec![format!(
            "{} is neither a regular file nor a directory: no digest can cover it",
            crate::output::path(path)
        )]));
    }

    let mut work = DigestWork {
        cache: HashCache::load(project_root),
        inventory: None,
    };
    let digest = if meta.is_dir() {
        work.tree(path, version).map(PathDigest::Tree)
    } else {
        work.file(path).map(PathDigest::File)
    };
    // Keep stable file digests even if a later entry refused the tree.
    if save_cache {
        work.cache.save(console);
    }
    digest
}

const INVENTORY_TREE_ENTRIES: usize = 250_000;

/// What an inventory does with a file the hash cache has no digest for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheMiss {
    /// Refuse the digest without reading the file's contents.
    Skip,
    /// Read the file and record its digest.
    Hash,
}

/// State shared by the codecs. Inventory starts one interruptible session
/// for the whole report. Bench verification digests any supported input to
/// completion.
pub(crate) struct DigestWork {
    cache: HashCache,
    inventory: Option<Inventory>,
}

struct Inventory {
    on_miss: CacheMiss,
    /// A digest was refused under [`CacheMiss::Skip`] since the last take.
    skipped: bool,
    remaining_tree_entries: usize,
    files: HashMap<FileStamp, Xxh128>,
    trees: HashMap<(PathBuf, TreeDigestVersion), TreeDigest>,
}

impl DigestWork {
    pub(crate) fn inventory(project_root: &Path, on_miss: CacheMiss) -> Self {
        Self {
            cache: HashCache::load(project_root),
            inventory: Some(Inventory {
                on_miss,
                skipped: false,
                remaining_tree_entries: INVENTORY_TREE_ENTRIES,
                files: HashMap::new(),
                trees: HashMap::new(),
            }),
        }
    }

    /// Whether the last digest failed only because a file was not cached.
    pub(crate) fn take_skipped(&mut self) -> bool {
        self.inventory
            .as_mut()
            .is_some_and(|work| std::mem::take(&mut work.skipped))
    }

    /// Publish the digests this session read.
    pub(crate) fn save(self, console: &ConsoleSession) {
        self.cache.save(console);
    }

    /// An inventory can read for minutes, so it stops when asked to.
    pub(crate) fn check_interrupt(&self) -> Result<(), DevError> {
        if self.inventory.is_some() && crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        Ok(())
    }

    fn visit_tree_entry(&mut self) -> Result<(), DevError> {
        self.check_interrupt()?;
        if let Some(work) = &mut self.inventory {
            work.remaining_tree_entries =
                work.remaining_tree_entries.checked_sub(1).ok_or_else(|| {
                    DevError::Preflight(vec![format!(
                        "dataset inventory reached its {INVENTORY_TREE_ENTRIES} tree entry budget"
                    )])
                })?;
        }
        Ok(())
    }

    pub(crate) fn file(&mut self, path: &Path) -> Result<FileDigest, DevError> {
        self.check_interrupt()?;
        hash_file_cached(path, LeafSymlinks::Follow, self).map(FileDigest::new)
    }

    pub(crate) fn tree(
        &mut self,
        path: &Path,
        version: TreeDigestVersion,
    ) -> Result<TreeDigest, DevError> {
        self.check_interrupt()?;
        // A directory mtime cannot validate its contents across requests.
        // Inside one report, share an exact path and codec only. An alias
        // can reach the same directory through a different mount layout.
        let key = self.inventory.as_ref().map(|_| (path.to_owned(), version));
        if let Some(hit) = self
            .inventory
            .as_ref()
            .zip(key.as_ref())
            .and_then(|(work, key)| work.trees.get(key))
        {
            return Ok(*hit);
        }
        let digest = match version {
            TreeDigestVersion::Legacy => compute_legacy_tree_digest(path, self),
            TreeDigestVersion::V1 => tree_v1::compute(path, self),
        }?;
        self.check_interrupt()?;
        if let Some((work, key)) = self.inventory.as_mut().zip(key) {
            work.trees.insert(key, digest);
        }
        Ok(digest)
    }
}

/// One file's digest through the cache: a hit when the file's stamp matches the
/// recorded one, otherwise a full read, recorded for the next caller.
fn hash_file_cached(
    path: &Path,
    symlinks: LeafSymlinks,
    work: &mut DigestWork,
) -> Result<Xxh128, DevError> {
    // Resolve through the regular-file probe for both hits and misses. The
    // descriptor identifies the filesystem and the bytes to read on a miss.
    let Some(opened) = open_regular(path, symlinks)
        .map_err(|e| DevError::io_at("cannot open digest input", path, e))?
    else {
        return Err(DevError::Preflight(vec![format!(
            "{} is no longer a regular file: no digest can cover it",
            crate::output::path(path)
        )]));
    };
    hash_open_file_cached(path, opened, work, || match symlinks {
        LeafSymlinks::Follow => std::fs::metadata(path),
        LeafSymlinks::Reject => std::fs::symlink_metadata(path),
    })
}

/// Hash the opened file. The caller supplies the same traversal policy for
/// rechecking its name that it used when opening it.
fn hash_open_file_cached(
    path: &Path,
    (mut file, meta): (File, Metadata),
    work: &mut DigestWork,
    inspect_name: impl FnOnce() -> std::io::Result<Metadata>,
) -> Result<Xxh128, DevError> {
    let stamp = FileStamp::of(&meta);
    work.check_interrupt()?;
    // The descriptor stamp identifies a hard link, symlink target, or repeat
    // spelling within this report. Persistent hits keep their stricter
    // mount and age checks.
    if let Some(hit) = work
        .inventory
        .as_ref()
        .and_then(|work| work.files.get(&stamp))
    {
        return Ok(*hit);
    }
    let candidate = work.cache.candidate(&file, stamp);
    if let Some(candidate) = candidate
        && let Some(hit) = work.cache.lookup(candidate)
    {
        return Ok(hit);
    }
    if let Some(inventory) = &mut work.inventory
        && inventory.on_miss == CacheMiss::Skip
    {
        inventory.skipped = true;
        return Err(DevError::Preflight(vec![format!(
            "{} has no cached digest",
            crate::output::path(path)
        )]));
    }
    let digest = hash_file_stable(path, &mut file, stamp, inspect_name, work)?;
    if let Some(inventory) = &mut work.inventory {
        inventory.files.insert(stamp, digest);
    }
    if let Some(candidate) = candidate {
        work.cache.record(candidate, digest);
    }
    Ok(digest)
}

/// The default read size for brokkr's streamed XXH128 file digests.
pub(crate) const FILE_HASH_BUFFER_BYTES: usize = 64 * 1024;

/// Hash a byte stream. The callback reads into the buffer and returns zero
/// at EOF. Keeping reads with the caller preserves its limits, byte
/// accounting and error handling. The caller chooses the digest width.
pub(crate) fn hash_stream<E>(
    buffer_bytes: usize,
    mut read: impl FnMut(&mut [u8]) -> Result<usize, E>,
) -> Result<Xxh3, E> {
    let mut hasher = Xxh3::new();
    let mut buf = vec![0_u8; buffer_bytes];
    loop {
        let n = read(&mut buf)?;
        if n == 0 {
            return Ok(hasher);
        }
        hasher.update(&buf[..n]);
    }
}

/// Hash `path` through one open descriptor, refusing a file that changed
/// while it was read: its stamp read from the descriptor before and after
/// must agree, and the path must still name that file. Nothing a refused
/// read saw is returned or cached. This catches a write or a replacement
/// that overlaps the read, not one after it, and is no snapshot.
fn hash_file_stable(
    path: &Path,
    file: &mut File,
    before: FileStamp,
    inspect_name: impl FnOnce() -> std::io::Result<Metadata>,
    work: &DigestWork,
) -> Result<Xxh128, DevError> {
    let hasher = hash_stream(FILE_HASH_BUFFER_BYTES, |buf| {
        work.check_interrupt()?;
        file.read(buf)
            .map_err(|e| DevError::io_at("cannot read digest input", path, e))
    })?;
    work.check_interrupt()?;
    let after = file
        .metadata()
        .map_err(|e| DevError::io_at("cannot recheck the open digest input", path, e))?;
    let named = inspect_name()
        .map_err(|e| DevError::io_at("cannot recheck the digest input path", path, e))?;
    if before != FileStamp::of(&after) || !named.is_file() || before != FileStamp::of(&named) {
        return Err(DevError::Preflight(vec![format!(
            "{} changed while it was hashed: something wrote or replaced it during the read, \
             so no digest describes it; run again once nothing writes it",
            crate::output::path(path)
        )]));
    }
    Ok(Xxh128(hasher.digest128().to_be_bytes()))
}

/// Compute XXH128 of a file, reading in 64 KB chunks.
pub fn compute_file_digest(path: &Path) -> Result<FileDigest, DevError> {
    hash_file(path).map(FileDigest::new)
}

/// [`compute_file_digest`] of bytes already read, in the same format.
pub fn bytes_digest(bytes: &[u8]) -> FileDigest {
    let mut hasher = Xxh3::new();
    hasher.update(bytes);
    FileDigest::new(Xxh128(hasher.digest128().to_be_bytes()))
}

fn hash_file(path: &Path) -> Result<Xxh128, DevError> {
    let Some((mut file, _)) = open_regular(path, LeafSymlinks::Follow)
        .map_err(|e| DevError::io_at("cannot open digest input", path, e))?
    else {
        return Err(DevError::Preflight(vec![format!(
            "{} is not a regular file: no digest can cover it",
            crate::output::path(path)
        )]));
    };
    let hasher = hash_stream(FILE_HASH_BUFFER_BYTES, |buf| file.read(buf))
        .map_err(|e| DevError::io_at("cannot read digest input", path, e))?;
    Ok(Xxh128(hasher.digest128().to_be_bytes()))
}

#[cfg(test)]
#[test]
fn missing_digest_input_keeps_its_path_and_os_error() {
    let root = crate::test_scratch::SCRATCH.dir("preflight", "missing_digest_input");
    let missing = root.join("missing");
    assert!(matches!(
        compute_file_digest(&missing),
        Err(DevError::IoContext { action, path: Some(path), source })
            if action == "cannot open digest input"
                && path == missing
                && source.raw_os_error() == Some(libc::ENOENT)
    ));
}

const HISTORICAL_DIGEST_MAX_BYTES: u64 = 256 * 1024 * 1024;
const HISTORICAL_DIGEST_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(crate) enum HistoricalDigestError {
    RelativePath,
    NotRegular,
    TooLarge(u64),
    Changed,
    TimedOut,
    WorkerStopped,
    Io {
        operation: &'static str,
        source: std::io::Error,
    },
}

impl fmt::Display for HistoricalDigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RelativePath => f.write_str("the recorded path is relative"),
            Self::NotRegular => f.write_str("the path does not name a regular file"),
            Self::TooLarge(max) => write!(f, "the file exceeds the {max}-byte limit"),
            Self::Changed => {
                f.write_str("the file changed or its size disagreed with its metadata")
            }
            Self::TimedOut => f.write_str("the verification deadline expired"),
            Self::WorkerStopped => f.write_str("the verification worker stopped without a result"),
            Self::Io { operation, source } => write!(f, "{operation}: {source}"),
        }
    }
}

fn historical_io(operation: &'static str) -> impl FnOnce(std::io::Error) -> HistoricalDigestError {
    move |source| HistoricalDigestError::Io { operation, source }
}

/// Read a current file named by stored provenance, within a byte and wait
/// budget. The worker checks the deadline between filesystem operations.
/// An in-flight syscall can outlast the deadline, but the query can resume
/// as soon as its wait for the worker's reply expires.
pub(crate) fn historical_file_digest(path: &Path) -> Result<FileDigest, HistoricalDigestError> {
    if !path.is_absolute() {
        return Err(HistoricalDigestError::RelativePath);
    }
    let path = path.to_owned();
    let deadline = Instant::now() + HISTORICAL_DIGEST_TIMEOUT;
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    let _worker = std::thread::Builder::new()
        .name("sidecar-binary-digest".into())
        .spawn(move || {
            let digest = read_historical_file_digest(&path, HISTORICAL_DIGEST_MAX_BYTES, || {
                Instant::now() >= deadline
            });
            // A dropped receiver means the caller stopped waiting.
            send.send(digest).is_ok()
        })
        .map_err(historical_io("cannot start the verification worker"))?;
    match recv.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(digest) => digest,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(HistoricalDigestError::TimedOut),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(HistoricalDigestError::WorkerStopped)
        }
    }
}

fn read_historical_file_digest(
    path: &Path,
    max_bytes: u64,
    expired: impl Fn() -> bool,
) -> Result<FileDigest, HistoricalDigestError> {
    use crate::fs_probe::{LeafSymlinks, PathPin, Pinned, ProcCandidate};

    let check_deadline = || {
        if expired() {
            Err(HistoricalDigestError::TimedOut)
        } else {
            Ok(())
        }
    };
    check_deadline()?;
    // fs_regular's staged pin: O_PATH pins the resolved inode without
    // opening a FIFO or invoking a device driver, and only a regular inode is
    // reopened, under a /proc checked to be a procfs root, then checked to be
    // the pinned inode before the first read. The pin's metadata stays the
    // baseline, so a change between pin and reopen is caught.
    let pin = PathPin::open(path, LeafSymlinks::Follow)
        .map_err(historical_io("cannot resolve the recorded path"))?;
    check_deadline()?;
    let regular = match pin
        .inspect()
        .map_err(historical_io("cannot inspect the recorded file"))?
    {
        Pinned::Regular(regular) => regular,
        Pinned::Other(_) => return Err(HistoricalDigestError::NotRegular),
    };
    let opened = regular.meta().clone();
    if opened.len() > max_bytes {
        return Err(HistoricalDigestError::TooLarge(max_bytes));
    }
    check_deadline()?;
    let candidate = ProcCandidate::open().map_err(historical_io("cannot open /proc"))?;
    check_deadline()?;
    let typed = candidate
        .check_type()
        .map_err(historical_io("cannot verify /proc is procfs"))?;
    check_deadline()?;
    let root = typed
        .check_root()
        .map_err(historical_io("cannot verify /proc is a procfs root"))?;
    check_deadline()?;
    let pending = regular.reopen(&root).map_err(historical_io(
        "cannot open the resolved file through procfs",
    ))?;
    check_deadline()?;
    let (file, _) = pending.verify().map_err(|error| {
        if crate::fs_probe::is_not_pinned(&error) {
            HistoricalDigestError::Changed
        } else {
            historical_io("cannot inspect the reopened file")(error)
        }
    })?;
    let before = FileStamp::of(&opened);
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut seen = 0_u64;
    let hasher = hash_stream(FILE_HASH_BUFFER_BYTES, |buf| {
        check_deadline()?;
        let n = reader
            .read(buf)
            .map_err(historical_io("cannot read the file"))?;
        seen += n as u64;
        if seen > max_bytes {
            return Err(HistoricalDigestError::TooLarge(max_bytes));
        }
        Ok(n)
    })?;

    check_deadline()?;
    let after = reader
        .get_ref()
        .metadata()
        .map_err(historical_io("cannot recheck the open file"))?;
    check_deadline()?;
    let named =
        std::fs::metadata(path).map_err(historical_io("cannot recheck the recorded path"))?;
    check_deadline()?;
    if seen != opened.len() || before != FileStamp::of(&after) || before != FileStamp::of(&named) {
        return Err(HistoricalDigestError::Changed);
    }
    Ok(FileDigest::new(Xxh128(hasher.digest128().to_be_bytes())))
}

#[cfg(test)]
mod inventory_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn inventory_shares_aliases_and_bounds_both_tree_codecs() {
        let root = crate::test_scratch::SCRATCH.dir("preflight", "inventory_budget");
        let file = root.join("input");
        let tree = root.join("tree");
        std::fs::write(&file, b"content").unwrap();
        std::fs::create_dir(&tree).unwrap();
        let alias = tree.join("alias");
        std::fs::hard_link(&file, &alias).unwrap();

        let mut cached_only = DigestWork::inventory(&root, CacheMiss::Skip);
        assert!(cached_only.file(&file).is_err());
        assert!(cached_only.take_skipped());
        assert!(!cached_only.take_skipped());

        let mut work = DigestWork::inventory(&root, CacheMiss::Hash);
        assert_eq!(work.file(&file).unwrap(), work.file(&alias).unwrap());
        assert_eq!(work.inventory.as_ref().unwrap().files.len(), 1);

        work.inventory.as_mut().unwrap().remaining_tree_entries = 1;
        let legacy = work.tree(&tree, TreeDigestVersion::Legacy).unwrap();
        assert_eq!(legacy, work.tree(&tree, TreeDigestVersion::Legacy).unwrap());
        assert!(
            work.tree(&tree, TreeDigestVersion::V1)
                .unwrap_err()
                .to_string()
                .contains("tree entry budget")
        );
        assert!(work.file(&file).is_ok());

        work.inventory.as_mut().unwrap().remaining_tree_entries = 1;
        work.tree(&tree, TreeDigestVersion::V1).unwrap();
    }

    #[test]
    fn a_hashing_inventory_saves_digests_for_a_cached_only_one() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("preflight", "inventory_saves");
        // A tracked source file is settled, unlike one written here.
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");

        let mut work = DigestWork::inventory(&root, CacheMiss::Hash);
        let digest = work.file(&file).unwrap();
        // A filesystem outside the cache's allowlist has nothing to save.
        let cacheable = std::fs::File::open(&file).is_ok_and(|open| {
            let stamp = FileStamp::of(&open.metadata().unwrap());
            work.cache.candidate(&open, stamp).is_some()
        });
        work.save(console);

        let mut cached_only = DigestWork::inventory(&root, CacheMiss::Skip);
        assert_eq!(cached_only.file(&file).ok(), cacheable.then_some(digest));
    }
}

#[cfg(test)]
mod historical_digest_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::cell::Cell;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    #[test]
    fn historical_file_must_be_absolute_and_regular() {
        let root = crate::test_scratch::SCRATCH.dir("preflight", "historical_file_type");
        let fifo = root.join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a live NUL-terminated string.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let link = root.join("link");
        symlink(&fifo, &link).unwrap();
        for path in [&root, &fifo, &link] {
            assert!(matches!(
                read_historical_file_digest(path, 64, || false),
                Err(HistoricalDigestError::NotRegular)
            ));
        }
        assert!(matches!(
            historical_file_digest(Path::new("relative")),
            Err(HistoricalDigestError::RelativePath)
        ));
    }

    #[test]
    fn historical_file_reports_missing_files_and_expired_checks() {
        let root = crate::test_scratch::SCRATCH.dir("preflight", "historical_file_missing");
        let missing = root.join("missing");
        assert!(matches!(
            read_historical_file_digest(&missing, 64, || false),
            Err(HistoricalDigestError::Io { operation: "cannot resolve the recorded path", source })
                if source.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(matches!(
            read_historical_file_digest(&missing, 64, || true),
            Err(HistoricalDigestError::TimedOut)
        ));
    }

    #[test]
    fn historical_digest_matches_file_digest_and_enforces_byte_limit() {
        let root = crate::test_scratch::SCRATCH.dir("preflight", "historical_file_limit");
        let file = root.join("binary");
        std::fs::write(&file, b"abc").unwrap();
        let link = root.join("binary-link");
        symlink(&file, &link).unwrap();
        assert_eq!(
            read_historical_file_digest(&link, 3, || false).unwrap(),
            compute_file_digest(&file).unwrap()
        );
        assert!(matches!(
            read_historical_file_digest(&file, 2, || false),
            Err(HistoricalDigestError::TooLarge(2))
        ));
        let checks = Cell::new(0);
        assert!(matches!(
            read_historical_file_digest(&file, 3, || {
                // Grow the file after its metadata passed the initial check.
                if checks.get() == 2 {
                    std::fs::write(&file, b"abcd").unwrap();
                }
                checks.set(checks.get() + 1);
                false
            }),
            Err(HistoricalDigestError::TooLarge(3))
        ));
    }

    #[test]
    fn historical_digest_refuses_a_replacement_after_open() {
        let root = crate::test_scratch::SCRATCH.dir("preflight", "historical_file_replaced");
        let file = root.join("binary");
        let replacement = root.join("replacement");
        std::fs::write(&file, b"abc").unwrap();
        std::fs::write(&replacement, b"xyz").unwrap();
        let checks = Cell::new(0);
        assert!(matches!(
            read_historical_file_digest(&file, 3, || {
                if checks.get() == 2 {
                    std::fs::rename(&replacement, &file).unwrap();
                }
                checks.set(checks.get() + 1);
                false
            }),
            Err(HistoricalDigestError::Changed)
        ));
    }
}

/// Compute the legacy XXH128 digest of a directory tree.
///
/// The digest is a fold over every file beneath `root`, sorted by path relative
/// to `root`, of `<relative path>\0<file digest>\n`. Sorting is what makes it
/// reproducible - readdir order is a filesystem detail and varies between two
/// copies of identical data. The relative path is inside the fold so that
/// renaming a file, or two files swapping contents, changes the digest: a
/// delivery is its layout as well as its bytes.
///
/// Per-file digests go through the hash cache, so re-running over an eligible,
/// unchanged multi-gigabyte delivery can skip reading the files again.
///
/// Symlinks are recorded by their TARGET TEXT and never followed. Following
/// them would admit cycles and would silently pull in data from outside the
/// tree being pinned; the target string is what the delivery actually contains.
/// The existing encoding uses lossy path text, omits directory entries, and
/// walks mounted directories. Those rules are part of the configured pins.
///
/// A tree with no files or links is refused. The legacy codec treats a
/// directory with no digestible entries as a likely wrong path.
fn compute_legacy_tree_digest(root: &Path, work: &mut DigestWork) -> Result<TreeDigest, DevError> {
    let mut entries: Vec<(String, Xxh128)> = Vec::new();
    collect_tree_entries(root, work, &mut entries)?;

    if entries.is_empty() {
        return Err(DevError::Preflight(vec![format!(
            "{} is an empty directory - nothing to digest.\n  \
             A directory with no files is a wrong path more often than it is \
             an input, and a digest over nothing would verify forever.",
            crate::output::path(root)
        )]));
    }

    // The existing digest format sorts whole relative path strings and then
    // digest values, including when lossy names compare equal. Keep that
    // ordering and cover every entry so existing dataset pins still verify.
    entries.sort_unstable();

    let mut hasher = Xxh3::new();
    for (rel, digest) in &entries {
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.to_string().as_bytes());
        hasher.update(b"\n");
    }
    let digest = hasher.digest128();
    Ok(TreeDigest(Xxh128(digest.to_be_bytes())))
}

/// Walk `dir`, pushing `(path relative to root, digest)` for every entry.
fn collect_tree_entries(
    root: &Path,
    work: &mut DigestWork,
    out: &mut Vec<(String, Xxh128)>,
) -> Result<(), DevError> {
    // The final sort determines the digest order. Visit each directory with
    // one open reader, regardless of depth.
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        work.check_interrupt()?;
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| DevError::io_at("cannot open directory", &dir, e))?;
        for entry in entries {
            work.visit_tree_entry()?;
            let entry =
                entry.map_err(|e| DevError::io_at("cannot read directory entry in", &dir, e))?;
            let path = entry.path();
            // Inspect links as entries, so the digest records their text.
            let meta = entry
                .metadata()
                .map_err(|e| DevError::io_at("cannot inspect", &path, e))?;
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let digest = if meta.is_symlink() {
                let target = std::fs::read_link(&path)
                    .map_err(|e| DevError::io_at("cannot read link", &path, e))?;
                let mut hasher = Xxh3::new();
                hasher.update(b"symlink\0");
                hasher.update(target.as_os_str().as_encoded_bytes());
                Xxh128(hasher.digest128().to_be_bytes())
            } else if meta.is_file() {
                hash_file_cached(&path, LeafSymlinks::Reject, work)?
            } else {
                // Special files have no finite content a pin can describe.
                return Err(DevError::Preflight(vec![format!(
                    "{} is neither a regular file, a directory nor a link: a tree digest cannot \
                     cover it",
                    crate::output::path(&path)
                )]));
            };
            out.push((rel, digest));
        }
    }
    Ok(())
}

/// Metadata used to check a read and to match a cache entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileStamp {
    mtime_ns: i128,
    ctime_ns: i128,
    dev: u64,
    ino: u64,
    size: u64,
}

impl FileStamp {
    fn of(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        let ns = |secs: i64, nsec: i64| i128::from(secs) * 1_000_000_000 + i128::from(nsec);
        Self {
            mtime_ns: ns(meta.mtime(), meta.mtime_nsec()),
            ctime_ns: ns(meta.ctime(), meta.ctime_nsec()),
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
        }
    }
}

#[cfg(test)]
mod sha256_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// Fed in uneven chunks, so a block split across updates is carried over.
    fn digest(bytes: &[u8]) -> String {
        let mut state = Sha256State::new();
        for chunk in bytes.chunks(1_000) {
            state.update(chunk);
        }
        state.finish().to_string()
    }

    /// FIPS 180-2 vectors: the empty message, one block, the two-block
    /// padding case (56 bytes leaves no room for the length), and a message
    /// longer than one update so block carry-over across updates runs.
    #[test]
    fn matches_the_published_vectors() {
        assert_eq!(
            digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            digest(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            digest(&vec![b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }
}

#[cfg(test)]
mod hash_cache_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use TreeDigestVersion::Legacy;

    /// Backdate a file's mtime so it counts as settled. Its ctime stays "now",
    /// which is what makes the settle check interesting: see below.
    fn backdate(path: &Path) {
        let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(an_hour_ago)
            .unwrap();
    }

    #[test]
    fn read_only_digest_matches_file_and_tree_without_creating_cache_state() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("preflight", "read_only");
        let tree = root.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let file = tree.join("input");
        std::fs::write(&file, b"input").unwrap();

        let file_digest = read_only_path_digest(console, &file, &root, Legacy).unwrap();
        let tree_digest = read_only_path_digest(console, &tree, &root, Legacy).unwrap();
        assert!(
            !crate::clean::layout::ProjectState::new(&root)
                .root()
                .exists()
        );
        assert_eq!(
            file_digest,
            cached_path_digest(console, &file, &root, Legacy).unwrap()
        );
        assert_eq!(
            tree_digest,
            cached_path_digest(console, &tree, &root, Legacy).unwrap()
        );
    }

    #[test]
    fn a_just_written_file_is_not_cached() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("preflight", "fresh_not_cached");
        let file = root.join("f.bin");
        std::fs::write(&file, b"fresh").unwrap();
        backdate(&file);
        // mtime is an hour old but ctime is now: a same-tick rewrite could
        // still leave the stamp unchanged, so nothing may be recorded yet.
        let cached = cached_path_digest(console, &file, &root, Legacy).unwrap();
        let PathDigest::File(cached) = cached else {
            panic!("a regular file produced a tree digest");
        };
        assert_eq!(cached, compute_file_digest(&file).unwrap());
        let state = crate::clean::layout::ProjectState::new(&root);
        assert!(!state.hash_cache_file().exists());
    }
}

#[cfg(test)]
mod tree_hash_tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use TreeDigestVersion::Legacy;
    use std::path::PathBuf;

    /// Through the shared allocator, whose fixed per-test path is cleared on
    /// reuse - a pid-and-time-stamped name never repeats, so it is never
    /// cleared, and every run used to leave six more dirs in `target/`.
    fn tmpdir(name: &str) -> PathBuf {
        crate::test_scratch::SCRATCH.dir("preflight-tree", name)
    }

    /// Build a delivery-shaped tree: two archives beside their descriptors.
    fn delivery(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("mnq-0.csv.zst"), b"first archive").unwrap();
        std::fs::write(root.join("mnq-1.csv.zst"), b"second archive").unwrap();
        std::fs::write(root.join("manifest.json"), b"{\"files\":[]}").unwrap();
        std::fs::write(root.join("metadata.json"), b"{}").unwrap();
    }

    #[test]
    fn identical_trees_digest_identically() {
        let console = &crate::output::ConsoleSession::new();
        let base = tmpdir("identical");
        let a = base.join("a");
        let b = base.join("b");
        delivery(&a);
        delivery(&b);
        // Two copies of the same delivery must agree despite living at
        // different paths and being read in whatever order readdir gives -
        // which is a filesystem detail, and is why the fold sorts.
        assert_eq!(
            cached_path_digest(console, &a, &base, Legacy).unwrap(),
            cached_path_digest(console, &b, &base, Legacy).unwrap()
        );
    }

    #[test]
    fn legacy_tree_pin_covers_lossy_names_and_link_text() {
        let console = &crate::output::ConsoleSession::new();
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let base = tmpdir("legacy-pin");
        let root = base.join("d");
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join(OsStr::from_bytes(b"\x80")), b"a").unwrap();
        std::fs::write(root.join(OsStr::from_bytes(b"\x81")), b"b").unwrap();
        std::os::unix::fs::symlink("missing", root.join("link")).unwrap();

        let pin = "0e39edb14a5361e2ae85418ef219d417".parse().unwrap();
        assert_eq!(
            read_only_path_digest(console, &root, &base, Legacy)
                .unwrap()
                .value(),
            pin
        );
    }

    #[test]
    fn a_changed_file_changes_the_tree_digest() {
        let console = &crate::output::ConsoleSession::new();
        let base = tmpdir("changed");
        let root = base.join("d");
        delivery(&root);
        let before = cached_path_digest(console, &root, &base, Legacy).unwrap();
        std::fs::write(root.join("mnq-0.csv.zst"), b"different archive").unwrap();
        assert_ne!(
            before,
            cached_path_digest(console, &root, &base, Legacy).unwrap()
        );
    }

    #[test]
    fn a_renamed_file_changes_the_tree_digest() {
        let console = &crate::output::ConsoleSession::new();
        let base = tmpdir("renamed");
        let root = base.join("d");
        delivery(&root);
        let before = cached_path_digest(console, &root, &base, Legacy).unwrap();
        std::fs::rename(root.join("mnq-0.csv.zst"), root.join("mnq-2.csv.zst")).unwrap();
        // Same bytes, different layout. A delivery is its layout too - the
        // consuming CLI resolves files inside it by name.
        assert_ne!(
            before,
            cached_path_digest(console, &root, &base, Legacy).unwrap()
        );
    }

    #[test]
    fn nested_directories_are_included() {
        let console = &crate::output::ConsoleSession::new();
        let base = tmpdir("nested");
        let root = base.join("d");
        delivery(&root);
        let before = cached_path_digest(console, &root, &base, Legacy).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/extra.json"), b"{}").unwrap();
        assert_ne!(
            before,
            cached_path_digest(console, &root, &base, Legacy).unwrap()
        );
    }

    #[test]
    fn an_empty_tree_is_refused() {
        let console = &crate::output::ConsoleSession::new();
        let base = tmpdir("empty");
        let root = base.join("d");
        std::fs::create_dir_all(&root).unwrap();
        let err = cached_path_digest(console, &root, &base, Legacy).unwrap_err();
        let DevError::Preflight(msgs) = err else {
            panic!("expected a preflight refusal, got {err:?}");
        };
        assert!(msgs.join(" ").contains("empty directory"), "{msgs:?}");
    }

    #[test]
    fn cached_path_digest_dispatches_on_file_versus_directory() {
        let console = &crate::output::ConsoleSession::new();
        let base = tmpdir("dispatch");
        let root = base.join("d");
        delivery(&root);
        // The writable entry point used by bench preflight.
        let tree = cached_path_digest(console, &root, &base, Legacy).unwrap();
        assert!(matches!(tree, PathDigest::Tree(_)));
        // A directory's digest is not any one file's digest - which is exactly
        // the failure mode of pinning `manifest.json` and calling the delivery
        // pinned.
        let manifest =
            cached_path_digest(console, &root.join("manifest.json"), &base, Legacy).unwrap();
        assert!(matches!(manifest, PathDigest::File(_)));
        assert_ne!(tree.value(), manifest.value());
    }
}
