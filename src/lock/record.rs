//! Atomic holder metadata beside the permanent flock inode. An immutable
//! owner record keeps the control address available if a child update fails.
//! The mutable snapshot and the owner record are each valid only while their
//! own inode is flocked. Closing a descriptor invalidates it even when the
//! directory has become read-only or the writer is killed.

use std::fs::{self, File};
use std::io::{self, Read as _, Write};
use std::path::PathBuf;
use std::sync::Arc;

use super::{LockInfo, LockState};
use crate::pending_lock::{self, LockAccess, PublishError, open_lock, try_shared};
use brokkr_lock::{AcqId, LockLayout, PrivateDir};

brokkr_policy::declare! {
    pub(crate) RECORD_POLICIES in "src/lock/record.rs" {
        // Allow room for escaped argv and a large child census.
        const MAX_LOCK_RECORD_BYTES: Bytes(usize) = 32 * 1024 * 1024;
        "Holder lock record size cap";
    }
}

/// More than the process tokens written before the acquisition ID.
const OWNER_ID_PREFIX: u64 = 4096;

pub(super) const HOLDER_SUFFIX: &str = ".holder";
pub(super) const SNAPSHOT_SUFFIX: &str = ".snapshot";

pub(super) struct RecordPaths {
    owner: PathBuf,
    snapshot: PathBuf,
    directory: Arc<PrivateDir>,
}

impl RecordPaths {
    pub(super) fn new(layout: &LockLayout, directory: Arc<PrivateDir>) -> Self {
        let path = |suffix: &str| {
            let mut name = layout
                .lock_path()
                .file_name()
                .unwrap_or_default()
                .to_owned();
            name.push(suffix);
            directory.fd_path().join(name)
        };
        Self {
            owner: path(HOLDER_SUFFIX),
            snapshot: path(SNAPSHOT_SUFFIX),
            directory,
        }
    }

    pub(super) fn directory(&self) -> &PrivateDir {
        &self.directory
    }

    /// The owner record alone, without its child census.
    pub(super) fn read_owner(&self) -> Option<LockInfo> {
        read_record(&self.owner)
    }

    /// The live holder's ID. It precedes the invocation in the record, so
    /// this reads a bounded prefix however long the arguments are.
    pub(super) fn read_owner_id(&self) -> Option<AcqId> {
        let file = open_lock(&self.owner, LockAccess::ReadOnly).ok()?;
        if try_shared(&file).ok()? {
            return None;
        }
        let mut prefix = Vec::new();
        file.take(OWNER_ID_PREFIX).read_to_end(&mut prefix).ok()?;
        let line = prefix
            .split(|byte| *byte == b'\n')
            .find_map(|line| line.strip_prefix(b"acq="))?;
        AcqId::parse(std::str::from_utf8(line).ok()?)
    }

    pub(super) fn read(&self) -> Option<LockInfo> {
        let owner = self.read_owner()?;
        let base = read_record(&self.snapshot)
            .filter(|snapshot| snapshot.acq_id == owner.acq_id && !owner.draining)
            .unwrap_or(owner);
        Some(base)
    }
}

pub(super) struct RecordWriter {
    pub(super) paths: Arc<RecordPaths>,
    owner: Option<File>,
    snapshot: Option<File>,
}

impl RecordWriter {
    pub(super) fn new(paths: Arc<RecordPaths>) -> Self {
        Self {
            paths,
            owner: None,
            snapshot: None,
        }
    }

    pub(super) fn publish_owner(&mut self, state: &LockState) -> io::Result<()> {
        self.owner = Some(publish_record(&self.paths.owner, &state.record())?);
        Ok(())
    }

    /// On failure both file and socket readers fall back to the owner
    /// record. The previous child census loses its flock even if the
    /// filesystem won't let us replace or remove the snapshot.
    pub(super) fn publish_snapshot(&mut self, state: &LockState) -> io::Result<()> {
        let result = if state.children.is_empty() && state.progress.is_none() {
            Ok(None)
        } else {
            publish_record(&self.paths.snapshot, &state.record()).map(Some)
        };
        self.snapshot = None;
        self.snapshot = result?;
        Ok(())
    }
}

fn publish_record(path: &std::path::Path, record: &LockInfo) -> io::Result<File> {
    let stage = path.with_extension(format!(
        "{}.pending",
        path.extension()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default()
    ));
    // Only the global exclusive holder writes either slot. A fixed staging
    // name lets its successor reclaim a stage left by a killed writer.
    match fs::remove_file(&stage) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    pending_lock::publish_with(
        &stage,
        path,
        |file| {
            record.write(&mut BoundedRecord {
                file,
                left: MAX_LOCK_RECORD_BYTES,
            })
        },
        |from, to| fs::rename(from, to),
    )
    .map_err(|error| match error {
        PublishError::Raced(error) | PublishError::Failed(error) => error,
    })
}

struct BoundedRecord<'a> {
    file: &'a mut File,
    left: usize,
}

impl Write for BoundedRecord<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.left {
            return Err(io::Error::other("holder record exceeds 32 MiB"));
        }
        let written = self.file.write(buf)?;
        self.left -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn read_record(path: &std::path::Path) -> Option<LockInfo> {
    let file = open_lock(path, LockAccess::ReadOnly).ok()?;
    if try_shared(&file).ok()? || file.metadata().ok()?.len() > MAX_LOCK_RECORD_BYTES as u64 {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_LOCK_RECORD_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() > MAX_LOCK_RECORD_BYTES {
        return None;
    }
    let record = LockInfo::decode(&text)?;
    record.acq_id.as_ref()?;
    Some(record)
}

#[cfg(test)]
pub(super) fn parse_lock_contents(text: &str) -> Option<LockInfo> {
    LockInfo::decode(text)
}
