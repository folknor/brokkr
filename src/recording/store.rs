//! Publish one private file after the verdict. Only a detached invocation
//! walks all checkouts, at most once per hour.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fs_probe::{LeafSymlinks::Reject, read_regular};
use crate::output::ConsoleSession;
use crate::process::spawn::{self, ChildPolicy};

pub(crate) const PRUNE: &str = "--prune-recordings";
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

pub(super) fn save(
    console: &ConsoleSession,
    root: &Path,
    id: &str,
    events: &[u8],
) -> io::Result<()> {
    let bytes = zstd::bulk::compress(events, 1)?;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is writable. Avoid SIGXFSZ without changing signal handling.
    if unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &raw mut limit) } != 0
        || bytes.len() as u64 > limit.rlim_cur
    {
        return Ok(());
    }
    let dir = directory(root)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    crate::atomic_write::replace_no_follow(
        console,
        &dir.join(format!("{id}.zst")),
        &bytes,
        Some(0o600),
    )?;
    if fs::create_dir(base()?.join(format!("sweep-{}", hour()))).is_ok() {
        let mut cmd = ChildPolicy::plain_command(std::env::current_exe()?);
        cmd.arg(PRUNE)
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _child = spawn::spawn_detached(console, cmd, libc::STDERR_FILENO);
    }
    Ok(())
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn files(dir: &Path) -> io::Result<impl Iterator<Item = (String, PathBuf)>> {
    Ok(fs::read_dir(dir)?.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?;
        // A kill during publication can leave a private stage. Only the
        // sweeper sees these, and only after the retention period.
        let id = if let Some(stage) = name.strip_prefix('.') {
            let (id, counter) = stage.split_once(".zst.tmp-")?;
            if !crate::atomic_write::is_stage_counter(counter) || !expired(&entry.metadata().ok()?)
            {
                return None;
            }
            id
        } else {
            name.strip_suffix(".zst")
                .or_else(|| name.strip_suffix(".jsonl"))?
        };
        (hex(id, 28) && entry.file_type().ok()?.is_file()).then(|| (id.to_owned(), entry.path()))
    }))
}

pub(super) fn read(root: &Path, id: Option<&str>) -> io::Result<Vec<u8>> {
    let (_, path) = files(&directory(root)?)?
        .filter(|(key, p)| id.is_none_or(|i| i == key) && p.extension().is_some_and(|e| e == "zst"))
        .max()
        .ok_or(io::ErrorKind::NotFound)?;
    let bytes =
        read_regular(&path, Reject, (super::LIMIT * 2) as u64)?.ok_or(io::ErrorKind::NotFound)?;
    zstd::bulk::decompress(&bytes, super::LIMIT + 1024)
}

pub(crate) fn prune() -> io::Result<()> {
    sweep(&base()?, BUDGET)
}

fn expired(meta: &fs::Metadata) -> bool {
    meta.modified()
        .is_ok_and(|m| m.elapsed().unwrap_or_default().as_secs() > 14 * 86400)
}

fn sweep(base: &Path, mut budget: u64) -> io::Result<()> {
    let mut records = Vec::new();
    for entry in fs::read_dir(base)?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if hex(name, 32) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            records.extend(files(&entry.path()).into_iter().flatten());
        } else if name
            .strip_prefix("sweep-")
            .and_then(|h| h.parse::<u64>().ok())
            .is_some_and(|h| h < hour())
        {
            let _ignored = fs::remove_dir(entry.path());
        }
    }
    records.sort_unstable();
    for (_, path) in records.into_iter().rev() {
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if expired(&meta) {
            let _ignored = fs::remove_file(path);
            continue;
        }
        if meta.len() > budget {
            let _ignored = fs::remove_file(path);
        }
        budget = budget.saturating_sub(meta.len());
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
        assert_eq!(files(&dir.join(format!("{:032x}", 1)))?.count(), 0);
        assert_eq!(files(&dir.join(format!("{:032x}", 2)))?.count(), 1);
        Ok(())
    }
}
