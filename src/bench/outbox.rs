//! Durable per-user outbox for remote bench run publications. Each entry is
//! private and binds the exact request bytes to the original destination.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::{document_budget, remote::Client};
use crate::atomic_write::Staged;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use brokkr_bench_store as store;

use super::publication::Origin;

pub(super) const FORMAT: &str = "brokkr-bench-outbox-v1";

pub(super) struct Outbox {
    dir: PathBuf,
}

impl Outbox {
    pub(super) fn open() -> Result<Self, DevError> {
        #[cfg(test)]
        let dir = super::evidence::store_path()?.with_file_name("bench-outbox");
        #[cfg(not(test))]
        let dir = crate::user_dirs::bench_outbox().ok_or_else(|| {
            DevError::Config("cannot determine the bench outbox directory".into())
        })?;
        crate::atomic_write::create_dir_all_durable(Path::new("/"), &dir)
            .map_err(|error| outbox_error(&dir, error))?;
        Ok(Self { dir })
    }

    pub(super) fn publish(
        &self,
        console: &ConsoleSession,
        client: &Client,
        document: &store::RunDocument,
    ) -> Result<(), DevError> {
        document.validate().map_err(|error| {
            DevError::Database(format!(
                "run {} was not stored at {}: {error}",
                document.uuid,
                client.shown()
            ))
        })?;
        let path = self.entry(&document.uuid);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Err(outbox_error(&path, "an entry already exists for this UUID")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(outbox_error(&path, error)),
        }
        let body = document_budget::encode(document)?;
        let header = header(client);
        let mut staged =
            Staged::stable_private(console, &path).map_err(|error| outbox_error(&path, error))?;
        staged
            .file()
            .write_all(header.as_bytes())
            .and_then(|()| staged.file().write_all(&body))
            .map_err(|error| outbox_error(&path, error))?;
        staged
            .commit_durable()
            .map_err(|error| outbox_error(&path, error))?;
        self.send(console, client, &document.uuid, &body, Origin::Fresh)
    }

    pub(super) fn replay(
        &self,
        console: &ConsoleSession,
        client: &Client,
        uuid: &str,
        project: &str,
    ) -> Result<(), DevError> {
        let path = self.entry(uuid);
        let mut file = crate::fs_probe::open_regular(&path, crate::fs_probe::LeafSymlinks::Reject)
            .map_err(|error| outbox_error(&path, error))?
            .ok_or_else(|| outbox_error(&path, "expected a regular outbox entry"))?
            .0;
        let expected = header(client);
        let mut prefix = vec![0; expected.len()];
        file.read_exact(&mut prefix)
            .map_err(|error| outbox_error(&path, error))?;
        if prefix != expected.as_bytes() {
            return Err(outbox_error(
                &path,
                "the entry format or configured results server differs",
            ));
        }
        let mut body = Vec::new();
        file.take(store::wire::MAX_REQUEST_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|error| outbox_error(&path, error))?;
        if body.len() as u64 > store::wire::MAX_REQUEST_BYTES {
            return Err(document_budget::too_large(uuid));
        }
        // The v1 entry stores the publish envelope and document format 1.
        // Keep this decode on future protocol upgrades so queued runs can
        // walk forward even if the network protocol changes its envelope.
        match serde_json::from_slice::<store::wire::Request>(&body) {
            Ok(store::wire::Request::Publish { document })
                if document.uuid == uuid && document.project == project => {}
            Ok(_) => return Err(outbox_error(&path, "the entry UUID or project differs")),
            Err(error) => return Err(outbox_error(&path, error)),
        }
        self.send(console, client, uuid, &body, Origin::Replay)
    }

    fn entry(&self, uuid: &str) -> PathBuf {
        self.dir.join(format!("{uuid}.pending"))
    }

    fn send(
        &self,
        console: &ConsoleSession,
        client: &Client,
        uuid: &str,
        body: &[u8],
        origin: Origin,
    ) -> Result<(), DevError> {
        let path = self.entry(uuid);
        if let Err(error) = client.publish_bytes(origin, console, uuid, body) {
            console.warn(&format!(
                "run {uuid} remains in the bench outbox. Replay with `brokkr bench --replay {uuid}`"
            ));
            return Err(error);
        }
        // A lost unlink after a crash only causes an idempotent replay.
        if let Err(error) = std::fs::remove_file(&path) {
            console.warn(&format!(
                "run {uuid} is stored, but its bench outbox entry could not be removed: {error}"
            ));
        }
        Ok(())
    }
}

fn header(client: &Client) -> String {
    // The configuration parser admits a URI without credentials or newlines.
    format!("{FORMAT}\n{}\n", client.shown())
}

fn outbox_error(path: &Path, error: impl std::fmt::Display) -> DevError {
    DevError::Database(format!("bench outbox {}: {error}", output::path(path)))
}
