//! Artifact identities carried by a prepared test plan. Every plan hash goes
//! through `hash_file_at`, named by its `HashSite`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::budget::Budget;
use crate::preflight::digest::hash_stream;

brokkr_policy::declare! {
    pub(crate) PLAN_POLICIES in "src/test_runner/plan.rs" {
        const MAX_HASH_READERS: Count(u32) = 8;
        "Artifact hash worker cap";
    }
}

pub(crate) fn hash_reader_count() -> u32 {
    let logical = crate::cpu_topology::current().os_logical_parallelism();
    u32::try_from(logical)
        .unwrap_or(u32::MAX)
        .min(MAX_HASH_READERS)
}

/// xxh3-64 of a file's contents, hex, streamed: the identity a plan records
/// for an executable, and checks again before it runs. Counted under
/// [`HashSite::Other`]; production callers name their site through
/// [`hash_file_at`].
pub(crate) fn hash_file(path: &Path) -> std::io::Result<String> {
    hash_file_at(HashSite::Other, path)
}

/// [`hash_file`], its read counted under `site` for [`hash_report`].
///
/// Every call reads the whole file. A digest is never served from a stamp
/// (inode, size, mtime, ctime): a settled stamp is evidence that an ordinary
/// write would have been noticed, not that the bytes are the same - a store
/// through a live writable shared mapping changes them with no timestamp
/// update - and every check a plan makes is a content check by contract.
/// What is cut instead is rereading within one observation: a caller that
/// already holds a digest the same check covers forwards it.
pub(crate) fn hash_file_at(site: HashSite, path: &Path) -> std::io::Result<String> {
    hash_file_until(site, path, || false)
}

pub(crate) fn hash_file_until(
    site: HashSite,
    path: &Path,
    cancelled: impl Fn() -> bool,
) -> std::io::Result<String> {
    FileHash::read(path, cancelled).record(site)
}

/// The read and its cost, held together so a cancelled admission read can
/// finish without changing the counters after the lane reports them.
pub(super) struct FileHash {
    result: std::io::Result<String>,
    bytes: u64,
    elapsed: Duration,
}

impl FileHash {
    pub(super) fn read(path: &Path, cancelled: impl Fn() -> bool) -> Self {
        let check = || -> std::io::Result<()> {
            if cancelled() {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            Ok(())
        };
        // One pool covers batches, and individual reads.
        // Check the caller's stop while waiting and between read chunks.
        static READERS: OnceLock<Budget> = OnceLock::new();
        let budget = READERS.get_or_init(|| Budget::new(hash_reader_count()));
        let Ok(_permit) = budget.acquire_until(1, || {
            (crate::shutdown::should_unwind() || cancelled()).then_some(())
        }) else {
            return Self {
                result: Err(std::io::ErrorKind::Interrupted.into()),
                bytes: 0,
                elapsed: Duration::ZERO,
            };
        };
        let started = Instant::now();
        let mut bytes = 0_u64;
        let result = (|| {
            check()?;
            // Never wait on a FIFO, and hash exactly the length observed at
            // open: a file that grows or shrinks meanwhile has no digest, so
            // an endless append cannot hold the read open.
            let changed = || {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "file changed while hashing",
                )
            };
            let (file, meta) =
                crate::fs_probe::open_regular(path, crate::fs_probe::LeafSymlinks::Follow)?
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "expected a regular file",
                        )
                    })?;
            let len = meta.len();
            let mut file = file.take(len.saturating_add(1));
            let hasher = hash_stream(1 << 20, |buf| {
                check()?;
                file.read(buf).inspect(|&n| bytes += n as u64)
            })?;
            if bytes != len {
                return Err(changed());
            }
            Ok(format!("{:016x}", hasher.digest()))
        })();
        Self {
            result,
            bytes,
            elapsed: started.elapsed(),
        }
    }

    pub(super) fn record(self, site: HashSite) -> std::io::Result<String> {
        HASH_STATS[site as usize].add(self.bytes, self.elapsed);
        self.result
    }
}

macro_rules! hash_sites {
    ($($(#[$doc:meta])* $site:ident => $label:literal),+ $(,)?) => {
        /// Where a plan's content hash was taken, for the run log's per-site
        /// account of what preparing and verifying read.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum HashSite {
            $($(#[$doc])* $site),+
        }

        impl HashSite {
            const ALL: &'static [Self] = &[$(Self::$site),+];

            fn label(self) -> &'static str {
                match self {
                    $(Self::$site => $label),+
                }
            }
        }
    };
}

hash_sites! {
    /// A lane's (or universe's) snapshot, straight after its build.
    Snapshot => "snapshot",
    /// A snapshot checked again: before listing, after listing, at lane entry.
    Recheck => "recheck",
    /// A test executable's identity read where no snapshot covers it.
    Listing => "listing",
    /// The runtime index's `CARGO_BIN_EXE_*` bins, where no snapshot covers them.
    RuntimeIndex => "runtime index",
    /// The support executables' fingerprint.
    Support => "support",
    /// A lane's build compared with its plan (rebuild at lane entry).
    Compare => "compare",
    /// The nextest lane's binaries.
    Nextest => "nextest",
    /// Anything else (`brokkr test`'s plan, tests).
    Other => "other",
}

/// One site's running totals: files, bytes read, nanoseconds spent reading
/// (summed over threads, so it can exceed wall time when reads overlap).
struct SiteStats {
    files: std::sync::atomic::AtomicU64,
    bytes: std::sync::atomic::AtomicU64,
    nanos: std::sync::atomic::AtomicU64,
}

impl SiteStats {
    const fn new() -> Self {
        use std::sync::atomic::AtomicU64;
        Self {
            files: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            nanos: AtomicU64::new(0),
        }
    }

    fn add(&self, bytes: u64, took: Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        self.files.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes, Relaxed);
        self.nanos
            .fetch_add(u64::try_from(took.as_nanos()).unwrap_or(u64::MAX), Relaxed);
    }

    fn take(&self) -> (u64, u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.files.swap(0, Relaxed),
            self.bytes.swap(0, Relaxed),
            self.nanos.swap(0, Relaxed),
        )
    }
}

static HASH_STATS: [SiteStats; HashSite::ALL.len()] =
    [const { SiteStats::new() }; HashSite::ALL.len()];

/// What every site hashed since the last report, one line per site that read
/// anything, and the counters reset. `phase` names the span in each line.
/// The time is read time summed over threads, not wall.
pub(crate) fn hash_report(phase: &str) -> Vec<String> {
    HashSite::ALL
        .iter()
        .filter_map(|&site| {
            let (files, bytes, nanos) = HASH_STATS[site as usize].take();
            (files > 0).then(|| {
                format!(
                    "{phase}: hashed {} at {}, {} read in {}",
                    crate::output::count(usize::try_from(files).unwrap_or(usize::MAX), "file"),
                    site.label(),
                    crate::output::format_bytes(bytes),
                    crate::output::format_duration(Duration::from_nanos(nanos))
                )
            })
        })
        .collect()
}

/// One member library rustdoc can test, as a derived carrier admits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LibraryDoctest {
    pub(crate) package: String,
    /// The manifest leaves `doctest` on.
    pub(crate) doctested: bool,
}

/// A package directory as the admission table keys it: canonical where the
/// path resolves, as given otherwise - cargo's `CARGO_MANIFEST_DIR` and the
/// metadata's manifest path must meet on one spelling.
pub(crate) fn canonical_package_dir(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}
