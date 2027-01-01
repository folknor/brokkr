//! Private append-only companions to command history. A killed command
//! has no history row. Its file loses the writer lock but has no trailer.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) const MAX_RUN: u64 = 32 * 1024 * 1024;
const MAX_PROJECT: u64 = 512 * 1024 * 1024;
const AGE: Duration = Duration::from_secs(14 * 86400);

fn directory(root: &Path) -> io::Result<PathBuf> {
    let base = crate::user_dirs::brokkr_state_dir().ok_or(io::ErrorKind::NotFound)?;
    let key = xxhash_rust::xxh3::xxh3_128(root.as_os_str().as_encoded_bytes());
    Ok(base.join("profiling").join(format!("{key:032x}")))
}

fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".jsonl")) else {
            continue;
        };
        if id.len() == 28
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            paths.push(entry.path());
        }
    }
    paths.sort_unstable_by(|a, b| b.cmp(a));
    Ok(paths)
}

fn open(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

pub(super) fn prune(dir: &Path, now: SystemTime) -> io::Result<()> {
    let mut kept = 0_u64;
    for path in files(dir)? {
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        let stale = meta
            .modified()
            .is_ok_and(|m| now.duration_since(m).unwrap_or_default() > AGE);
        if (stale || kept.saturating_add(meta.len()) > MAX_PROJECT)
            && let Ok(file) = open(&path)
            && file.try_lock().is_ok()
            && fs::remove_file(&path).is_ok()
        {
            continue;
        }
        kept = kept.saturating_add(meta.len());
    }
    Ok(())
}

pub(super) fn create(root: &Path) -> io::Result<(File, String, PathBuf)> {
    let dir = directory(root)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let now = SystemTime::now();
    let id = format!(
        "{:020x}{:08x}",
        now.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        std::process::id()
    );
    let file = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dir.join(format!("{id}.jsonl")))?;
    file.try_lock()?;
    Ok((file, id, dir))
}

pub(super) fn find(root: &Path, id: Option<&str>) -> io::Result<File> {
    for path in files(&directory(root)?)? {
        if id.is_none_or(|s| path.file_stem().is_some_and(|name| name == s)) {
            return open(&path);
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::SCRATCH;

    #[test]
    fn prune_old_and_excess_bytes_but_spare_open_files() -> io::Result<()> {
        let dir = SCRATCH.dir("profiling", "retention");
        let old = dir.join(format!("{:028x}.jsonl", 1));
        let new = dir.join(format!("{:028x}.jsonl", 2));
        let other = dir.join("unrelated.jsonl");
        File::create(&old)?.set_len(1)?;
        File::create(&other)?;
        let current = File::create(&new)?;
        current.set_len(MAX_PROJECT)?;
        current.lock()?;
        prune(&dir, SystemTime::now())?;
        assert!(!old.exists());
        let future = SystemTime::now() + AGE + Duration::from_secs(1);
        prune(&dir, future)?;
        assert!(new.exists());
        drop(current);
        prune(&dir, future)?;
        assert!(!new.exists());
        assert!(other.exists());
        Ok(())
    }
}
