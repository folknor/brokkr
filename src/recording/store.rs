//! Publish after the verdict. The first writer each hour trims old files.

use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fs_probe::{LeafSymlinks::Reject, read_regular};

const BUDGET: u64 = 256_000_000;

fn base() -> io::Result<PathBuf> {
    Ok(crate::user_dirs::brokkr_state_dir()
        .ok_or(io::ErrorKind::NotFound)?
        .join("profiling"))
}

fn directory(root: &Path) -> io::Result<PathBuf> {
    let key = xxhash_rust::xxh3::xxh3_128(root.as_os_str().as_encoded_bytes());
    Ok(base()?.join(format!("{key:032x}")))
}

fn hour() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 3600
}

pub(super) fn save(root: &Path, id: &str, events: &[u8]) -> io::Result<()> {
    let bytes = zstd::bulk::compress(events, 1)?;
    let dir = directory(root)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    // Disposable data. No durability syncs or diagnostics.
    let stage = dir.join(format!(".{id}.part"));
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&stage)?;
    if file
        .write_all(&bytes)
        .and_then(|()| fs::rename(&stage, dir.join(format!("{id}.zst"))))
        .is_err()
    {
        return fs::remove_file(stage);
    }
    let base = base()?;
    if fs::create_dir(base.join(format!("sweep-{}", hour()))).is_ok() {
        sweep(&base, BUDGET)?;
    }
    Ok(())
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn file(entry: &fs::DirEntry) -> Option<(String, PathBuf)> {
    let name = entry.file_name();
    let name = name.to_str()?;
    let id = if let Some(stage) = name.strip_prefix('.') {
        stage.strip_suffix(".part").or_else(|| {
            let (id, counter) = stage.split_once(".zst.tmp-")?;
            crate::atomic_write::is_stage_counter(counter).then_some(id)
        })?
    } else {
        name.strip_suffix(".zst")
            .or_else(|| name.strip_suffix(".jsonl"))?
    };
    (hex(id, 28) && entry.file_type().ok()?.is_file()).then(|| (id.to_owned(), entry.path()))
}

pub(super) fn read(root: &Path, id: Option<&str>) -> io::Result<Vec<u8>> {
    let (_, path) = fs::read_dir(directory(root)?)?
        .flatten()
        .filter_map(|entry| file(&entry))
        .filter(|(key, p)| id.is_none_or(|i| i == key) && p.extension().is_some_and(|e| e == "zst"))
        .max()
        .ok_or(io::ErrorKind::NotFound)?;
    let bytes =
        read_regular(&path, Reject, (super::LIMIT * 2) as u64)?.ok_or(io::ErrorKind::NotFound)?;
    zstd::bulk::decompress(&bytes, super::LIMIT + 1024)
}

fn expired(meta: &fs::Metadata) -> bool {
    meta.modified()
        .is_ok_and(|m| m.elapsed().unwrap_or_default().as_secs() > 14 * 86400)
}

fn sweep(base: &Path, mut budget: u64) -> io::Result<()> {
    const KEEP: usize = 4096;
    let now = hour();
    let mut records: Vec<_> = fs::read_dir(base)?
        .take(512)
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            if hex(name, 32) && entry.file_type().ok()?.is_dir() {
                if expired(&entry.metadata().ok()?) && fs::remove_dir(entry.path()).is_ok() {
                    return None;
                }
                return fs::read_dir(entry.path()).ok();
            }
            if name
                .strip_prefix("sweep-")
                .and_then(|h| h.parse::<u64>().ok())
                .is_some_and(|h| h < now)
            {
                let _ignored = fs::remove_dir(entry.path());
            }
            None
        })
        .flatten()
        .take(KEEP + 256)
        .flatten()
        .filter_map(|entry| file(&entry))
        .collect();
    records.sort_unstable();
    for (index, (_, path)) in records.into_iter().rev().enumerate() {
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if expired(&meta) || index >= KEEP || meta.len() > budget {
            let _ignored = fs::remove_file(path);
            continue;
        }

        budget -= meta.len();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_budget_includes_abandoned_checkouts() -> io::Result<()> {
        let dir = crate::test_scratch::SCRATCH.dir("profiling", "sweep");
        for i in 1..=3 {
            let bucket = dir.join(format!("{i:032x}"));
            fs::create_dir(&bucket)?;
            fs::write(bucket.join(format!("{i:028x}.zst")), b"ab")?;
        }
        let bucket = dir.join(format!("{:032x}", 3));
        for name in [
            format!("{:028x}.jsonl", 4),
            format!(".{:028x}.zst.tmp-1-2", 5),
        ] {
            fs::File::create(bucket.join(name))?.set_modified(UNIX_EPOCH)?;
        }
        sweep(&dir, 4)?;
        assert_eq!(fs::read_dir(bucket)?.count(), 1);
        assert_eq!(fs::read_dir(dir.join(format!("{:032x}", 1)))?.count(), 0);
        assert_eq!(fs::read_dir(dir.join(format!("{:032x}", 2)))?.count(), 1);
        Ok(())
    }
}
