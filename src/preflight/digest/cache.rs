//! Bounded, project-local cache for settled files on known filesystems.
//!
//! Cache identity comes from the opened file. A mount ID is unique within
//! one boot, and the file stamp includes its device and inode. No paths are
//! stored or probed during a save. An unlocked reader sees a complete file
//! because writers merge bounded records under a try-lock and publish by
//! atomic replacement.

use crate::output::ConsoleSession;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{FileStamp, Xxh128};
use crate::clean::layout::ProjectState;
use crate::fs_probe::{LeafSymlinks, read_regular};
use crate::process::{BootId, local_boot_id};

const VERSION: &str = "brokkr-hash-cache-v1";
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const RACY_WINDOW_NS: i128 = 2_000_000_000;

/// The mount and settled stamp observed on one readable descriptor.
#[derive(Clone, Copy)]
pub(super) struct Candidate {
    mount: u64,
    stamp: FileStamp,
}

impl Candidate {
    fn key(self) -> (u64, u64, u64) {
        (self.mount, self.stamp.dev, self.stamp.ino)
    }
}

#[derive(Clone, Copy)]
struct Entry {
    file: Candidate,
    digest: Xxh128,
}

impl Entry {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split('\t');
        let mount = fields.next()?.parse().ok()?;
        let stamp = FileStamp {
            dev: fields.next()?.parse().ok()?,
            ino: fields.next()?.parse().ok()?,
            size: fields.next()?.parse().ok()?,
            mtime_ns: fields.next()?.parse().ok()?,
            ctime_ns: fields.next()?.parse().ok()?,
        };
        let digest = fields.next()?.parse().ok()?;
        if fields.next().is_some() {
            return None;
        }
        Some(Self {
            file: Candidate { mount, stamp },
            digest,
        })
    }

    fn line(self) -> String {
        let Candidate { mount, stamp } = self.file;
        format!(
            "{mount}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            stamp.dev, stamp.ino, stamp.size, stamp.mtime_ns, stamp.ctime_ns, self.digest
        )
    }
}

/// Files on network, userspace or unknown filesystems are read every time.
/// This allowlist uses the kernel's local ext family, XFS and Btrfs magic.
/// Ask for the non-recyclable mount ID, never the older reusable mount ID.
fn eligible_mount(file: &File) -> Option<u64> {
    let fd = file.as_raw_fd();
    // SAFETY: fd is live and both zeroed structures are valid output buffers.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(fd, &raw mut fs) } != 0
        || !matches!(
            fs.f_type,
            libc::EXT4_SUPER_MAGIC | libc::XFS_SUPER_MAGIC | libc::BTRFS_SUPER_MAGIC
        )
    {
        return None;
    }
    let mut stat: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: an empty C string with AT_EMPTY_PATH queries the live fd itself.
    let result = unsafe {
        libc::statx(
            fd,
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID_UNIQUE,
            &raw mut stat,
        )
    };
    (result == 0 && stat.stx_mask & libc::STATX_MNT_ID_UNIQUE != 0).then_some(stat.stx_mnt_id)
}

/// Require both timestamps to have settled before reading or reusing a
/// digest. A write in a coarse timestamp tick can otherwise keep the same
/// stamp, including when a copy restores the original mtime.
fn is_settled(stamp: FileStamp, now: SystemTime) -> bool {
    now.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i128::try_from(elapsed.as_nanos()).ok())
        .is_some_and(|now_ns| stamp.mtime_ns.max(stamp.ctime_ns) < now_ns - RACY_WINDOW_NS)
}

fn read_cache_file(path: &Path, boot: &BootId) -> Vec<Entry> {
    let Ok(Some(bytes)) = read_regular(path, LeafSymlinks::Reject, MAX_BYTES) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    let mut lines = text.lines();
    if lines.next().and_then(|line| line.split_once('\t')) != Some((VERSION, boot.as_str())) {
        return Vec::new();
    }
    lines.take(MAX_ENTRIES).filter_map(Entry::parse).collect()
}

/// One digest request reads a cache once and queues at most one cache's
/// worth of records. On save, newly recorded entries displace older ones.
pub(super) struct HashCache {
    state: ProjectState,
    boot: Option<BootId>,
    entries: HashMap<(u64, u64, u64), Entry>,
    updates: VecDeque<Entry>,
}

impl HashCache {
    pub(super) fn load(project_root: &Path) -> Self {
        Self::load_for_boot(project_root, local_boot_id())
    }

    fn load_for_boot(project_root: &Path, boot: Option<BootId>) -> Self {
        let state = ProjectState::new(project_root);
        let entries = boot
            .as_ref()
            .map(|boot| read_cache_file(&state.hash_cache_file(), boot))
            .unwrap_or_default()
            .into_iter()
            .rev()
            .map(|entry| (entry.file.key(), entry))
            .collect();
        Self {
            state,
            boot,
            entries,
            updates: VecDeque::new(),
        }
    }

    pub(super) fn candidate(&self, file: &File, stamp: FileStamp) -> Option<Candidate> {
        self.boot.as_ref()?;
        if !is_settled(stamp, SystemTime::now()) {
            return None;
        }
        let mount = eligible_mount(file)?;
        Some(Candidate { mount, stamp })
    }

    pub(super) fn lookup(&self, file: Candidate) -> Option<Xxh128> {
        let entry = self.entries.get(&file.key())?;
        (entry.file.stamp == file.stamp).then_some(entry.digest)
    }

    pub(super) fn record(&mut self, file: Candidate, digest: Xxh128) {
        if self.updates.len() == MAX_ENTRIES {
            self.updates.pop_front();
        }
        self.updates.push_back(Entry { file, digest });
    }

    pub(super) fn save(self, console: &ConsoleSession) {
        if let Some(boot) = &self.boot
            && !self.updates.is_empty()
            && let Err(error) = self.try_save(console, boot)
        {
            console.warn(&format!(
                "hash cache not saved under {}: {error}",
                crate::output::path(self.state.root())
            ));
        }
    }

    fn try_save(&self, console: &ConsoleSession, boot: &BootId) -> io::Result<()> {
        self.state.store_dir(self.state.root())?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(self.state.hash_cache_lock_file())?;
        if !lock.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hash cache lock is not a regular file",
            ));
        }
        // SAFETY: lock is live and owned until the save ends.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::WouldBlock {
                Ok(())
            } else {
                Err(error)
            };
        }

        let cache_path = self.state.hash_cache_file();
        // Another writer may have saved since load. Keep its newest records
        // after this request's updates, with one record for each file key.
        let existing = read_cache_file(&cache_path, boot);
        let mut text = format!("{VERSION}\t{}\n", boot.as_str());
        let mut seen = HashSet::new();
        for entry in self.updates.iter().rev().copied().chain(existing) {
            if !seen.insert(entry.file.key()) {
                continue;
            }
            let line = entry.line();
            if (text.len() + line.len()) as u64 > MAX_BYTES {
                break;
            }
            text.push_str(&line);
            if seen.len() == MAX_ENTRIES {
                break;
            }
        }
        crate::atomic_write::replace_no_follow_logged(console, &cache_path, text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn file(ino: u64) -> Candidate {
        Candidate {
            mount: 1,
            stamp: FileStamp {
                dev: 2,
                ino,
                size: 3,
                mtime_ns: 4,
                ctime_ns: 5,
            },
        }
    }

    #[test]
    fn both_timestamps_must_be_older_than_the_settle_window() {
        let mut stamp = file(1).stamp;
        let now = UNIX_EPOCH + std::time::Duration::from_secs(10);
        assert!(is_settled(stamp, now));
        stamp.ctime_ns = 8_000_000_000;
        assert!(!is_settled(stamp, now));
        stamp.ctime_ns = 5;
        stamp.mtime_ns = 11_000_000_000;
        assert!(!is_settled(stamp, now));
    }

    #[test]
    fn a_hit_requires_the_same_boot_mount_device_and_stamp() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("preflight-cache", "identity");
        let boot = BootId::new("test-boot");
        let file = file(10);
        let digest = super::super::bytes_digest(b"data").value();
        let mut cache = HashCache::load_for_boot(&root, boot.clone());
        cache.record(file, digest);
        cache.save(console);

        let cache = HashCache::load_for_boot(&root, boot);
        assert_eq!(cache.lookup(file), Some(digest));
        let mut replaced = file;
        replaced.mount += 1;
        assert_eq!(cache.lookup(replaced), None);
        replaced = file;
        replaced.stamp.dev += 1;
        assert_eq!(cache.lookup(replaced), None);
        replaced = file;
        replaced.stamp.ctime_ns += 1;
        assert_eq!(cache.lookup(replaced), None);
        let other_boot = HashCache::load_for_boot(&root, BootId::new("different-boot"));
        assert_eq!(other_boot.lookup(file), None);
    }

    #[test]
    fn bounded_reads_ignore_old_formats_oversized_files_and_symlinks() {
        let root = crate::test_scratch::SCRATCH.dir("preflight-cache", "bounded-read");
        let boot = BootId::new("test-boot").unwrap();
        let path = root.join("cache");
        let digest = super::super::bytes_digest(b"data").value();
        let entry = Entry {
            file: file(10),
            digest,
        };
        std::fs::write(&path, format!("/old/path\t1\t2\t3\t4\t{digest}\n")).unwrap();
        assert!(read_cache_file(&path, &boot).is_empty());

        let record = format!("{VERSION}\t{}\n{}", boot.as_str(), entry.line());
        std::fs::write(&path, &record).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read_cache_file(&link, &boot).is_empty());
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_BYTES + 1).unwrap();
        assert!(read_cache_file(&path, &boot).is_empty());

        let text = format!("{record}{}", entry.line().repeat(MAX_ENTRIES));
        std::fs::write(&path, text).unwrap();
        assert_eq!(read_cache_file(&path, &boot).len(), MAX_ENTRIES);
    }

    #[test]
    fn saves_merge_new_records_evict_oldest_and_skip_contention() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("preflight-cache", "merge");
        let boot = BootId::new("test-boot");
        let mut first = HashCache::load_for_boot(&root, boot.clone());
        let mut second = HashCache::load_for_boot(&root, boot.clone());
        let digest = super::super::bytes_digest(b"data").value();
        let limit = MAX_ENTRIES as u64;
        for ino in 0..limit + 1 {
            first.record(file(ino), digest);
        }
        assert_eq!(first.updates.len(), MAX_ENTRIES);
        first.save(console);
        second.record(file(limit + 1), digest);
        second.save(console);
        let mut merged = HashCache::load_for_boot(&root, boot);
        assert_eq!(merged.entries.len(), MAX_ENTRIES);
        assert_eq!(merged.lookup(file(0)), None);
        assert_eq!(merged.lookup(file(1)), None);
        assert_eq!(merged.lookup(file(2)), Some(digest));
        assert_eq!(merged.lookup(file(limit + 1)), Some(digest));

        let path = merged.state.hash_cache_file();
        let saved = std::fs::read(&path).unwrap();
        assert!(saved.len() as u64 <= MAX_BYTES);
        let lock = OpenOptions::new()
            .write(true)
            .open(merged.state.hash_cache_lock_file())
            .unwrap();
        // SAFETY: lock stays live and owned through the save below.
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        merged.record(file(limit + 2), digest);
        merged.save(console);
        assert_eq!(std::fs::read(path).unwrap(), saved);
    }
}
