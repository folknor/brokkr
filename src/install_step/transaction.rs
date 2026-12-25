//! Publishing a copy step's payload, and recovering an interrupted one.
//!
//! A payload is staged in a private container beside the destination,
//! `.brokkr-install-<token>`, created exclusively with mode 0700, and swapped
//! in with one `renameat2`: `RENAME_EXCHANGE` over an existing destination,
//! `RENAME_NOREPLACE` onto an absent one. The container shares the
//! destination's directory, so the rename never crosses a mount, and the
//! payload sits one level inside it, so a consumer that lists the parent's
//! children for a manifest finds nothing there.
//!
//! Every operation goes through the destination parent admission opened
//! ([`super::fs::Dir`]) and the container opened from it, never through a
//! path looked up again; the parent's path is checked to still name that
//! directory just before the rename and after it, since the contract is the
//! destination path, not the directory object.
//!
//! The journal (see [`super::registry::Pending`]) runs
//! allocated -> preparing -> prepared -> retiring | aborting -> done, and each
//! phase is durable before the step it authorizes. Recovery reads the phase
//! and what is on disk, never the current config, so an install interrupted
//! under a step since removed is still finished. A record that breaks the
//! writer's invariants is never recovered ([`super::registry`]).
//!
//! Refused here, with the reasons:
//!
//! - Probing `renameat2` flags or directory fsync before the first `cargo
//!   install`. A filesystem that rejects the exchange fails the rename, which
//!   aborts cleanly and restores the prior owner (a test fails every rename
//!   with `EINVAL` to hold it to that); the probe would have to write into
//!   the destination parent before admission has passed.
//! - An identity for the allocated phase. Nothing exists to identify before
//!   `mkdirat`; recovery only removes an empty directory of the recorded,
//!   128-bit token name, from the verified parent, and keeps a non-empty one.
//!
//! The assumptions, stated in `docs/commands/run.md`: the destination is
//! quiescent while it is replaced (a write through a descriptor already open
//! on the displaced object can escape the check that preserves it), and
//! nobody else creates or replaces a `.brokkr-install-*` name.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::fs::{self, Dir};
use super::registry::{CONTAINER_PREFIX, DirId, Owner, Pending, Record, Registry};
use super::tree::{self, Observed};
use crate::error::DevError;

const PAYLOAD: &str = "payload";

fn payload() -> &'static OsStr {
    OsStr::new(PAYLOAD)
}

/// A resolved destination: its canonical parent, opened at admission, and
/// final name.
pub(super) struct Target<'a> {
    pub path: &'a Path,
    pub key: &'a str,
    pub parent: &'a Path,
    pub parent_dir: &'a Dir,
    pub name: &'a OsStr,
}

/// The payload's source: the entry `name` of a directory opened beneath the
/// project root.
pub(super) struct Source<'a> {
    pub dir: &'a Dir,
    pub name: &'a OsStr,
}

/// What a completed install did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Installed {
    Published,
    /// The staged copy equalled the live destination, so nothing was swapped.
    UpToDate,
}

fn random_name() -> std::io::Result<String> {
    let id = brokkr_lock::RunToken::try_mint()?;
    Ok(format!("{CONTAINER_PREFIX}{}", id.as_str()))
}

fn dir_id(object: (u64, u64)) -> DirId {
    DirId {
        dev: object.0,
        ino: object.1,
    }
}

fn failed(step: &str, msg: &str) -> DevError {
    DevError::Refused(format!("install step '{step}': {msg}"))
}

fn io(step: &str, what: &str, path: &Path, e: &std::io::Error) -> DevError {
    failed(step, &format!("{what} {}: {e}", crate::output::path(path)))
}

/// The state of a transaction's container.
enum Container {
    Absent,
    /// The recorded directory, holding nothing but (at most) the payload.
    Ours(Dir),
    /// Something else: another object, or unexpected entries.
    Foreign(String),
}

fn inspect(parent: &Dir, name: &str, id: DirId) -> std::io::Result<Container> {
    let path = parent.join(OsStr::new(name));
    let Some(stat) = parent.stat_at(OsStr::new(name))? else {
        return Ok(Container::Absent);
    };
    let foreign = || {
        Container::Foreign(format!(
            "{} is not the container brokkr created",
            crate::output::path(&path)
        ))
    };
    if !stat.is_dir() || dir_id(stat.object()) != id {
        return Ok(foreign());
    }
    let dir = match parent.child(OsStr::new(name)) {
        Ok(dir) => dir,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => {
            return Ok(foreign());
        }
        Err(e) => return Err(e),
    };
    let ident = dir.ident()?;
    if dir_id(ident.object()) != id || ident.mnt != parent.ident()?.mnt {
        return Ok(foreign());
    }
    for entry in dir.entries()? {
        if entry != PAYLOAD {
            return Ok(Container::Foreign(format!(
                "{} holds {:?}, which brokkr did not put there",
                crate::output::path(&path),
                entry
            )));
        }
    }
    Ok(Container::Ours(dir))
}

/// Confirm the parent path still names the directory the install runs in.
/// An I/O error is reported as itself, never as a replacement.
fn reachable(step: &str, target: &Target<'_>) -> Result<(), DevError> {
    match target.parent_dir.named_by(target.parent) {
        Ok(true) => Ok(()),
        Ok(false) => Err(failed(
            step,
            &format!(
                "{} no longer names the directory the install runs in",
                crate::output::path(target.parent)
            ),
        )),
        Err(e) => Err(io(step, "cannot check", target.parent, &e)),
    }
}

/// Publish `source` at `target` for `owner`. `prior` is the record's owner
/// before this transaction and `displaced` the admitted fingerprint of the
/// live destination (`None` when absent); admission has already established
/// that replacing it is allowed.
#[allow(
    clippy::too_many_arguments,
    reason = "The caller supplies the install source and ownership decisions."
)]
pub(super) fn install(
    console: &ConsoleSession,
    registry: &Registry,
    step: &str,
    target: &Target<'_>,
    source: &Source<'_>,
    owner_of: impl Fn(String) -> Owner,
    prior: Option<&Owner>,
    displaced: Option<&str>,
) -> Result<Installed, DevError> {
    let parent = target.parent_dir;
    let mut record = Record::new(target.key, prior.cloned());
    let store = |record: &Record| {
        registry
            .store(console, record)
            .map_err(|e| failed(step, &e.to_string()))
    };
    let (container, id) = allocate(&store, &mut record, step, target, prior)?;
    let txn = Txn {
        registry,
        step,
        target,
        container,
        id,
        prior,
    };

    // Prepare.
    let staged = stage_payload(step, source, parent, &txn.container, id, owner_of)
        .map_err(|err| txn.abort(console, &mut record, err))?;
    let expected = Observed::expected(displaced);
    if displaced == Some(staged.fingerprint.as_str()) {
        // The source changed back to what is installed after admission: the
        // live copy already is the new one, so it is kept and the stage
        // discarded, and no prepared record is ever ambiguous about whether
        // the exchange ran.
        recheck_destination(step, target, &expected)
            .map_err(|err| txn.abort(console, &mut record, err))?;
        txn.cleanup(console, &mut record, prior.cloned(), false)
            .map_err(|e| failed(step, &format!("cleanup failed: {e}")))?;
        return Ok(Installed::UpToDate);
    }
    record.pending = Some(Pending::Prepared {
        container: txn.container.clone(),
        id,
        prior: prior.cloned(),
        staged: staged.clone(),
        displaced: displaced.map(str::to_owned),
    });
    store(&record)?;
    publish(console, &txn, &mut record, staged, &expected)
}

/// One transaction's fixed context, for its abort and cleanup.
struct Txn<'a> {
    registry: &'a Registry,
    step: &'a str,
    target: &'a Target<'a>,
    container: String,
    id: DirId,
    prior: Option<&'a Owner>,
}

impl Txn<'_> {
    fn cleanup(
        &self,
        console: &ConsoleSession,
        record: &mut Record,
        owner: Option<Owner>,
        retiring: bool,
    ) -> Result<(), DevError> {
        finish_cleanup(
            console,
            self.registry,
            record,
            self.target.parent_dir,
            &self.container,
            self.id,
            owner,
            retiring,
        )
    }

    /// Undo an unpublished transaction - unless the parent path no longer
    /// names the directory the container was made in, when the operator
    /// could not find what is left; the journal is then left for recovery,
    /// which refuses what it cannot prove.
    fn abort(&self, console: &ConsoleSession, record: &mut Record, err: DevError) -> DevError {
        if let Err(lost) = reachable(self.step, self.target) {
            return failed(
                self.step,
                &format!("{err}; {lost}, so the staging directory is left for recovery"),
            );
        }
        match self.cleanup(console, record, self.prior.cloned(), false) {
            Ok(()) => err,
            Err(cleanup) => failed(
                self.step,
                &format!("{err}; and the staging directory was not removed: {cleanup}"),
            ),
        }
    }
}

/// Swap the prepared payload in, verify what it displaced and retire the
/// container. The destination is checked again first; the exchange itself
/// cannot be made conditional on it, which is why the displaced object is
/// verified before anything deletes it.
fn publish(
    console: &ConsoleSession,
    txn: &Txn<'_>,
    record: &mut Record,
    staged: Owner,
    expected: &Observed,
) -> Result<Installed, DevError> {
    let (step, target, parent, id) = (txn.step, txn.target, txn.target.parent_dir, txn.id);
    let container = &txn.container;
    let container_path = parent.join(OsStr::new(container));
    recheck_destination(step, target, expected).map_err(|err| txn.abort(console, record, err))?;
    let container_dir = match inspect(parent, container, id) {
        Ok(Container::Ours(dir)) => dir,
        Ok(_) => {
            return Err(failed(
                step,
                &format!(
                    "{} was replaced while staging; the install is left for recovery",
                    crate::output::path(&container_path)
                ),
            ));
        }
        Err(e) => {
            return Err(txn.abort(
                console,
                record,
                io(step, "cannot open", &container_path, &e),
            ));
        }
    };
    // Last check before the commit point; it cannot be atomic with the
    // rename, so the check after it keeps the journal if the path moved.
    reachable(step, target).map_err(|err| txn.abort(console, record, err))?;
    let flags = if *expected == Observed::Absent {
        libc::RENAME_NOREPLACE
    } else {
        libc::RENAME_EXCHANGE
    };
    if let Err(e) = fs::rename(&container_dir, payload(), parent, target.name, flags) {
        return Err(txn.abort(
            console,
            record,
            io(step, "cannot publish at", target.path, &e),
        ));
    }
    // From here on the destination may hold the new payload; a failure leaves
    // the prepared record for recovery rather than guessing.
    container_dir
        .sync()
        .map_err(|e| io(step, "cannot fsync", &container_path, &e))?;
    parent
        .sync()
        .map_err(|e| io(step, "cannot fsync", target.parent, &e))?;
    reachable(step, target).map_err(|lost| {
        failed(
            step,
            &format!("{lost} after publication; the install is left for recovery"),
        )
    })?;

    verify_displaced(
        txn.registry,
        step,
        target,
        &container_dir,
        &container_path,
        expected,
    )?;
    finish_cleanup(
        console,
        txn.registry,
        record,
        parent,
        container,
        id,
        Some(staged),
        true,
    )
    .map_err(|e| failed(step, &format!("published, but cleanup failed: {e}")))?;
    Ok(Installed::Published)
}

/// Copy `source` into the container as `payload`, make it durable and
/// fingerprint it. Neither updates the record nor cleans up on failure; the
/// caller aborts.
fn stage_payload(
    step: &str,
    source: &Source<'_>,
    parent: &Dir,
    container: &str,
    id: DirId,
    owner_of: impl Fn(String) -> Owner,
) -> Result<Owner, DevError> {
    let container_path = parent.join(OsStr::new(container));
    let dir = match inspect(parent, container, id) {
        Ok(Container::Ours(dir)) => dir,
        Ok(_) => {
            return Err(failed(
                step,
                &format!(
                    "{} was replaced before staging",
                    crate::output::path(&container_path)
                ),
            ));
        }
        Err(e) => return Err(io(step, "cannot open", &container_path, &e)),
    };
    tree::stage(source.dir, source.name, &dir, payload(), (id.dev, id.ino))
        .map_err(|e| failed(step, &e.to_string()))?;
    dir.sync()
        .map_err(|e| io(step, "cannot fsync", &container_path, &e))?;
    match tree::observe(&dir, payload()) {
        Ok(Observed::Tree(fingerprint)) => Ok(owner_of(fingerprint)),
        Ok(other) => Err(failed(
            step,
            &format!("the staged copy is not a tree: {other:?}"),
        )),
        Err(e) => Err(failed(
            step,
            &format!("cannot fingerprint the staged copy: {e}"),
        )),
    }
}

/// Before publication, confirm the parent is still the directory the
/// container was made in and the destination is still what admission saw.
/// The caller aborts on failure.
fn recheck_destination(
    step: &str,
    target: &Target<'_>,
    expected: &Observed,
) -> Result<(), DevError> {
    // The path is checked after the walk, which can take a while.
    match tree::observe(target.parent_dir, target.name) {
        Ok(live) if live == *expected => reachable(step, target),
        Ok(_) => Err(failed(
            step,
            &format!(
                "{} changed while the payload was staged",
                crate::output::path(target.path)
            ),
        )),
        Err(e) => Err(failed(step, &format!("cannot fingerprint: {e}"))),
    }
}

/// After publication, confirm the object the exchange moved into the
/// container is the one admission expected. A mismatch is never aborted:
/// the displaced object is preserved for the operator to inspect.
fn verify_displaced(
    registry: &Registry,
    step: &str,
    target: &Target<'_>,
    container: &Dir,
    container_path: &Path,
    expected: &Observed,
) -> Result<(), DevError> {
    let displaced_now = tree::observe(container, payload())
        .map_err(|e| failed(step, &format!("cannot fingerprint: {e}")))?;
    if displaced_now == *expected {
        return Ok(());
    }
    let preserved = container_path.join(PAYLOAD);
    Err(failed(
        step,
        &format!(
            "the object displaced from {} is not the one brokkr installed - something changed it \
             during the install. It is preserved at {}; inspect it, then remove {}, that directory \
             and the record {} to install afresh",
            crate::output::path(target.path),
            crate::output::path(&preserved),
            crate::output::path(target.path),
            crate::output::path(&registry.file_for(target.key))
        ),
    ))
}

/// Create the private container: the intent is durable before the directory
/// exists, a name that already exists is never treated as ours, and the
/// container's entry is durable before its identity is journaled. Leaves the
/// record in the preparing phase.
fn allocate(
    store: &impl Fn(&Record) -> Result<(), DevError>,
    record: &mut Record,
    step: &str,
    target: &Target<'_>,
    prior: Option<&Owner>,
) -> Result<(String, DirId), DevError> {
    let parent = target.parent_dir;
    let parent_id = dir_id(
        parent
            .stat()
            .map_err(|e| io(step, "cannot inspect", target.parent, &e))?
            .object(),
    );
    record.parent = Some(parent_id);
    let mut container = None;
    for _ in 0..4 {
        let name = random_name().map_err(|e| failed(step, &format!("no random bytes: {e}")))?;
        record.pending = Some(Pending::Allocated {
            container: name.clone(),
            prior: prior.cloned(),
        });
        store(record)?;
        match parent.mkdir(OsStr::new(&name), 0o700) {
            Ok(()) => {
                container = Some(name);
                break;
            }
            Err(e) => {
                record.settle(prior.cloned());
                store(record)?;
                record.parent = Some(parent_id);
                if e.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(io(
                        step,
                        "cannot create a staging directory in",
                        target.parent,
                        &e,
                    ));
                }
            }
        }
    }
    let Some(container) = container else {
        return Err(failed(step, "four random staging names were all taken"));
    };
    let container_path = parent.join(OsStr::new(&container));
    parent
        .sync()
        .map_err(|e| io(step, "cannot fsync", target.parent, &e))?;
    reachable(step, target)?;
    let stat = parent
        .stat_at(OsStr::new(&container))
        .map_err(|e| io(step, "cannot inspect", &container_path, &e))?
        .ok_or_else(|| {
            failed(
                step,
                &format!("{} vanished", crate::output::path(&container_path)),
            )
        })?;
    let id = dir_id(stat.object());
    record.pending = Some(Pending::Preparing {
        container: container.clone(),
        id,
        prior: prior.cloned(),
    });
    store(record)?;
    Ok((container, id))
}

/// Enter (or continue) a cleanup phase: remove the container, make that
/// durable, then commit `owner` (retiring) or restore it (aborting).
///
/// The container's identity and layout are checked before the phase is
/// written, so a durable cleanup phase always rests on a container brokkr
/// verified; once durable, the phase alone authorizes resuming a removal
/// that a crash cut short, and a container already gone counts as removed.
/// The removal never crosses a mount, so one that appeared inside the
/// container since stops it and keeps the journal.
#[allow(
    clippy::too_many_arguments,
    reason = "Cleanup checks the directory identity and ownership before publishing its verdict."
)]
fn finish_cleanup(
    console: &ConsoleSession,
    registry: &Registry,
    record: &mut Record,
    parent: &Dir,
    container: &str,
    id: DirId,
    owner: Option<Owner>,
    retiring: bool,
) -> Result<(), DevError> {
    let phase = match (retiring, owner.clone()) {
        (true, Some(owner)) => Pending::Retiring {
            container: container.to_owned(),
            id,
            owner,
        },
        (true, None) => {
            return Err(DevError::Internal(
                "a retiring install has no owner to commit".into(),
            ));
        }
        (false, prior) => Pending::Aborting {
            container: container.to_owned(),
            id,
            prior,
        },
    };
    let container_path = parent.join(OsStr::new(container));
    let state = inspect(parent, container, id).map_err(|e| {
        DevError::Refused(format!(
            "cannot inspect {}: {e}",
            crate::output::path(&container_path)
        ))
    })?;
    if let Container::Foreign(why) = state {
        return Err(DevError::Refused(why));
    }
    // Recovery can see a phase whose rename survived a failed directory
    // sync. Recommit even a matching phase before destroying the evidence
    // a durable prepared record would need.
    record.pending = Some(phase);
    registry.store(console, record)?;
    if let Container::Ours(dir) = &state {
        // Emptied through the verified descriptor; the name is unlinked only
        // while it still binds that directory.
        tree::clear(dir).map_err(|e| DevError::Refused(e.to_string()))?;
        let bound = parent
            .stat_at(OsStr::new(container))
            .map_err(|e| {
                DevError::Refused(format!(
                    "cannot inspect {}: {e}",
                    crate::output::path(&container_path)
                ))
            })?
            .map(|s| dir_id(s.object()));
        if bound == Some(id) {
            match parent.rmdir(OsStr::new(container)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(DevError::Refused(format!(
                        "cannot remove {}: {e}",
                        crate::output::path(&container_path)
                    )));
                }
                _ => {}
            }
        } else if bound.is_some() {
            return Err(DevError::Refused(format!(
                "{} was replaced during cleanup",
                crate::output::path(&container_path)
            )));
        }
    }
    parent.sync().map_err(|e| {
        DevError::Refused(format!(
            "cannot fsync {}: {e}",
            crate::output::path(parent.path())
        ))
    })?;
    record.settle(owner);
    registry.store(console, record)
}

/// How recovery settled one interrupted install.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Published before the interruption; the new copy is committed.
    Published,
    /// Not published; the prior owner is restored.
    Undone,
    /// The staged copy equalled the displaced one, so whether the exchange
    /// ran cannot be told and does not matter.
    Reconciled,
    /// Interrupted before anything was staged.
    Cleared,
    /// As `Cleared`, but a non-empty directory of the container's name was
    /// left in place.
    ClearedLeavingDir(PathBuf),
}

/// Finish or undo every interrupted install in the registry. A transaction
/// that cannot be resolved stays journaled and is reported; admission refuses
/// its destination until someone resolves it by hand. Unresolved and broken
/// records are warnings, not failures: an install with no copy step, or
/// whose copy steps touch other destinations, still runs, and admission
/// re-reads the registry to refuse what they block.
///
/// A settled record is never pruned here, even when its destination is gone.
/// Ownership is content-based, so an unchanged artifact moved away and back
/// (a renamed parent, an unmounted filesystem, a restore) is still this
/// step's to replace; absence observed by some install cannot tell that from
/// abandonment, and the record costs a few hundred bytes per destination ever
/// used. Records are removed only by `Registry::store` when nothing is owned.
pub(super) fn recover_all(console: &ConsoleSession, registry: &Registry) -> Result<(), DevError> {
    let scan = registry.all()?;
    for broken in &scan.broken {
        console.warn(&format!(
            "{broken}; copy steps refuse until it is repaired or removed"
        ));
    }
    for (file, mut record) in scan.records {
        if record.pending.is_none() {
            continue;
        }
        let dest = crate::output::path(Path::new(&record.destination)).to_string();
        match recover(console, registry, &mut record) {
            Ok(outcome) => console.install_msg(&match outcome {
                Outcome::Published => {
                    format!(
                        "finished the interrupted install of {dest}: cleaned up and recorded the new copy's owner"
                    )
                }
                Outcome::Undone => format!("undid the interrupted install of {dest}"),
                Outcome::Reconciled => format!(
                    "settled the interrupted install of {dest}; the new and old copies were identical"
                ),
                Outcome::Cleared => {
                    format!("cleared the interrupted install of {dest}, which had staged nothing")
                }
                Outcome::ClearedLeavingDir(left) => format!(
                    "cleared the interrupted install of {dest}, which had staged nothing; left {} in place: \
                     it is not empty, so brokkr did not create it as it stands",
                    crate::output::path(&left)
                ),
            }),
            Err(why) => console.warn(&format!(
                "interrupted install of {dest} left unresolved: {why} (record {})",
                crate::output::path(&file)
            )),
        }
    }
    Ok(())
}

/// Open the parent a journal ran in and check it is that directory, and
/// that its container is not the destination. Every absence after this
/// means "gone" only while the parent path still names the directory the
/// transaction ran in; a container missing from a replaced parent is
/// elsewhere, so the journal is kept. Recovery then acts only through the
/// descriptor returned.
fn recorded_parent(
    record: &Record,
    parent: &Path,
    container: &str,
    dest_name: &OsStr,
) -> Result<Dir, String> {
    let moved = || {
        format!(
            "{} is missing or is not the directory the install ran in, so its staging directory cannot be found",
            crate::output::path(parent)
        )
    };
    let parent_dir = match Dir::open(parent) {
        Ok(dir) => dir,
        Err(e)
            if matches!(e.kind(), std::io::ErrorKind::NotFound)
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return Err(moved());
        }
        Err(e) => return Err(format!("cannot open {}: {e}", crate::output::path(parent))),
    };
    let parent_id = parent_dir
        .stat()
        .map_err(|e| format!("cannot inspect {}: {e}", crate::output::path(parent)))?;
    if Some(dir_id(parent_id.object())) != record.parent {
        return Err(moved());
    }
    // The container must not be the destination under another spelling (a
    // case-folding filesystem), or cleanup would remove the artifact.
    let object = |name: &OsStr| {
        parent_dir
            .stat_at(name)
            .map(|s| s.map(|s| s.object()))
            .map_err(|e| {
                format!(
                    "cannot inspect {}: {e}",
                    crate::output::path(&parent_dir.join(name))
                )
            })
    };
    let container_obj = object(OsStr::new(container))?;
    let dest_obj = object(dest_name)?;
    if OsStr::new(container) == dest_name || (container_obj.is_some() && container_obj == dest_obj)
    {
        return Err(format!(
            "the staging directory {} is the destination itself",
            crate::output::path(&parent_dir.join(OsStr::new(container)))
        ));
    }
    Ok(parent_dir)
}

fn recover(
    console: &ConsoleSession,
    registry: &Registry,
    record: &mut Record,
) -> Result<Outcome, String> {
    let Some(pending) = record.pending.clone() else {
        return Err("nothing is journaled".into());
    };
    let destination = PathBuf::from(&record.destination);
    let (Some(parent), Some(dest_name)) = (destination.parent(), destination.file_name()) else {
        return Err("the destination has no parent".into());
    };
    let container = pending.container().to_owned();
    let parent_dir = recorded_parent(record, parent, &container, dest_name)?;
    let container_path = parent_dir.join(OsStr::new(&container));
    let finish = |record: &mut Record, id, owner, retiring| {
        finish_cleanup(
            console,
            registry,
            record,
            &parent_dir,
            &container,
            id,
            owner,
            retiring,
        )
        .map_err(|e| e.to_string())
    };
    let sync_parent = || {
        parent_dir
            .sync()
            .map_err(|e| format!("cannot fsync {}: {e}", crate::output::path(parent)))
    };
    match pending {
        Pending::Allocated { prior, .. } => {
            // Only an empty directory can be ours here: nothing is copied in
            // before the preparing phase is durable. Its removal - or its
            // absence - is made durable before the intent is cleared.
            let outcome = match parent_dir.rmdir(OsStr::new(&container)) {
                Ok(()) => Outcome::Cleared,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Outcome::Cleared,
                Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                    Outcome::ClearedLeavingDir(container_path.clone())
                }
                Err(e) => {
                    return Err(format!(
                        "cannot remove {}: {e}",
                        crate::output::path(&container_path)
                    ));
                }
            };
            sync_parent()?;
            record.settle(prior);
            registry.store(console, record).map_err(|e| e.to_string())?;
            Ok(outcome)
        }
        // Nothing is published before the prepared phase, so the destination
        // is untouched and undoing is right; a container that is gone (from
        // the verified parent) leaves nothing to remove, which the cleanup
        // makes durable before restoring the prior owner.
        Pending::Preparing { id, prior, .. } | Pending::Aborting { id, prior, .. } => {
            finish(record, id, prior, false).map(|()| Outcome::Undone)
        }
        Pending::Retiring { id, owner, .. } => {
            finish(record, id, Some(owner), true).map(|()| Outcome::Published)
        }
        Pending::Prepared {
            id,
            prior,
            staged,
            displaced,
            ..
        } => {
            sync_parent()?;
            let new = Observed::Tree(staged.fingerprint.clone());
            let old = Observed::expected(displaced.as_deref());
            if prepared_side(&parent_dir, &container, id, dest_name, &new, &old)? {
                let outcome = if new == old {
                    Outcome::Reconciled
                } else {
                    Outcome::Published
                };
                finish(record, id, Some(staged), true).map(|()| outcome)
            } else {
                finish(record, id, prior, false).map(|()| Outcome::Undone)
            }
        }
    }
}

/// Which side of a prepared exchange is on disk: `true` when published
/// (`new` live, `old` in the container), `false` when not. Both outcomes
/// need their full evidence: the container with the object the other side
/// of the rename left in it, made durable before a cleanup phase acts on it.
fn prepared_side(
    parent: &Dir,
    container: &str,
    id: DirId,
    dest_name: &OsStr,
    new: &Observed,
    old: &Observed,
) -> Result<bool, String> {
    let container_path = parent.join(OsStr::new(container));
    let container_dir = match inspect(parent, container, id).map_err(|e| e.to_string())? {
        Container::Ours(dir) => dir,
        Container::Foreign(why) => return Err(why),
        Container::Absent => {
            return Err(format!(
                "{} is gone, so neither outcome can be proven",
                crate::output::path(&container_path)
            ));
        }
    };
    container_dir
        .sync()
        .map_err(|e| format!("cannot fsync {}: {e}", crate::output::path(&container_path)))?;
    let live = tree::observe(parent, dest_name).map_err(|e| e.to_string())?;
    let in_container = tree::observe(&container_dir, payload()).map_err(|e| e.to_string())?;
    if live == *new && in_container == *old {
        Ok(true)
    } else if live == *old && in_container == *new {
        Ok(false)
    } else {
        Err(format!(
            "neither the published nor the original state is on disk at {} and {}",
            crate::output::path(&parent.join(dest_name)),
            crate::output::path(&container_path)
        ))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    struct Fixture {
        registry: Registry,
        root: Dir,
        source: PathBuf,
        parent: PathBuf,
        parent_dir: Dir,
        dest: PathBuf,
        key: String,
    }

    fn container_name(c: char) -> String {
        format!("{CONTAINER_PREFIX}{}", c.to_string().repeat(32))
    }

    fn fixture(name: &str) -> Fixture {
        let root = std::fs::canonicalize(
            crate::test_scratch::SCRATCH.dir("install_step_transaction", name),
        )
        .unwrap();
        let source = root.join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("SKILL.md"), "v1").unwrap();
        let parent = root.join("skills");
        std::fs::create_dir_all(&parent).unwrap();
        let dest = parent.join("mod");
        let key = dest.to_str().unwrap().to_owned();
        Fixture {
            registry: Registry::at(root.clone(), root.join("state/install")),
            root: Dir::open(&root).unwrap(),
            source,
            parent_dir: Dir::open(&parent).unwrap(),
            parent,
            dest,
            key,
        }
    }

    fn owner(fingerprint: String) -> Owner {
        Owner {
            project: "p".into(),
            step: "s".into(),
            fingerprint,
        }
    }

    fn run(
        console: &crate::output::ConsoleSession,
        f: &Fixture,
        prior: Option<&Owner>,
        displaced: Option<&str>,
    ) -> Result<Installed, DevError> {
        let target = Target {
            path: &f.dest,
            key: &f.key,
            parent: &f.parent,
            parent_dir: &f.parent_dir,
            name: f.dest.file_name().unwrap(),
        };
        let source = Source {
            dir: &f.root,
            name: OsStr::new("src"),
        };
        install(
            console,
            &f.registry,
            "s",
            &target,
            &source,
            owner,
            prior,
            displaced,
        )
    }

    fn fingerprint(dir: &Dir, name: &str) -> String {
        match tree::observe(dir, OsStr::new(name)).unwrap() {
            Observed::Tree(f) => f,
            other => panic!("{other:?}"),
        }
    }

    fn siblings(f: &Fixture) -> Vec<String> {
        std::fs::read_dir(&f.parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_fresh_install_then_a_replacement_leave_only_the_destination() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("fresh_then_replace");
        assert_eq!(run(console, &f, None, None).unwrap(), Installed::Published);
        assert_eq!(
            std::fs::read_to_string(f.dest.join("SKILL.md")).unwrap(),
            "v1"
        );
        let first = f.registry.load(&f.key).unwrap().unwrap();
        assert_eq!(first.pending, None);
        let p = first.owner.clone().unwrap();
        assert_eq!(p.fingerprint, fingerprint(&f.parent_dir, "mod"));

        std::fs::remove_file(f.source.join("SKILL.md")).unwrap();
        std::fs::write(f.source.join("NEW.md"), "v2").unwrap();
        run(console, &f, Some(&p), Some(&p.fingerprint)).unwrap();
        assert!(
            !f.dest.join("SKILL.md").exists(),
            "a file removed from the source is gone"
        );
        assert_eq!(
            std::fs::read_to_string(f.dest.join("NEW.md")).unwrap(),
            "v2"
        );
        assert_eq!(siblings(&f), vec!["mod".to_owned()]);
        let second = f.registry.load(&f.key).unwrap().unwrap();
        assert_eq!(
            second.owner.unwrap().fingerprint,
            fingerprint(&f.parent_dir, "mod")
        );
    }

    #[test]
    fn a_stage_equal_to_the_live_copy_swaps_nothing() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("equal_stage");
        run(console, &f, None, None).unwrap();
        let p = f.registry.load(&f.key).unwrap().unwrap().owner.unwrap();
        assert_eq!(
            run(console, &f, Some(&p), Some(&p.fingerprint)).unwrap(),
            Installed::UpToDate
        );
        assert_eq!(siblings(&f), vec!["mod".to_owned()]);
        let record = f.registry.load(&f.key).unwrap().unwrap();
        assert_eq!(record.owner, Some(p));
        assert_eq!(record.pending, None);
    }

    #[test]
    fn a_destination_changed_after_admission_is_not_replaced() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("changed_after_admission");
        run(console, &f, None, None).unwrap();
        let p = f.registry.load(&f.key).unwrap().unwrap().owner.unwrap();
        std::fs::write(f.dest.join("mine.txt"), "user edit").unwrap();
        std::fs::write(f.source.join("SKILL.md"), "v2").unwrap();
        assert!(run(console, &f, Some(&p), Some(&p.fingerprint)).is_err());
        assert_eq!(
            std::fs::read_to_string(f.dest.join("mine.txt")).unwrap(),
            "user edit"
        );
        assert_eq!(
            siblings(&f),
            vec!["mod".to_owned()],
            "the aborted container is cleaned up"
        );
        let record = f.registry.load(&f.key).unwrap().unwrap();
        assert_eq!(record.owner, Some(p), "the prior owner is restored");
        assert_eq!(record.pending, None);
    }

    #[test]
    fn recovery_completes_a_published_install_whose_cleanup_was_cut_short() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("recover_retiring");
        run(console, &f, None, None).unwrap();
        let p = f.registry.load(&f.key).unwrap().unwrap().owner.unwrap();
        // Simulate a crash after the exchange: the old tree sits in a
        // container and the record still says prepared.
        let name = container_name('f');
        f.parent_dir.mkdir(OsStr::new(&name), 0o700).unwrap();
        let container = f.parent_dir.child(OsStr::new(&name)).unwrap();
        tree::stage(&f.root, OsStr::new("src"), &container, payload(), (0, 0)).unwrap();
        std::fs::write(f.source.join("SKILL.md"), "v2").unwrap();
        tree::stage(
            &f.root,
            OsStr::new("src"),
            &f.parent_dir,
            OsStr::new("v2"),
            (0, 0),
        )
        .unwrap();
        let s = fingerprint(&f.parent_dir, "v2");
        tree::remove(&f.parent_dir, OsStr::new("mod")).unwrap();
        std::fs::rename(f.parent.join("v2"), &f.dest).unwrap();
        let id = dir_id(container.stat().unwrap().object());
        journal(
            console,
            &f,
            Some(p.clone()),
            Pending::Prepared {
                container: name,
                id,
                prior: Some(p.clone()),
                staged: owner(s.clone()),
                displaced: Some(p.fingerprint.clone()),
            },
        );

        recover_all(console, &f.registry).unwrap();
        let done = f.registry.load(&f.key).unwrap().unwrap();
        assert_eq!(done.pending, None);
        assert_eq!(done.owner.unwrap().fingerprint, s);
        assert_eq!(siblings(&f), vec!["mod".to_owned()]);
    }

    #[test]
    fn cleanup_survives_a_visible_only_decision_then_a_second_interruption() {
        let console = &crate::output::ConsoleSession::new();
        for published in [false, true] {
            let f = fixture(if published {
                "retry_retire"
            } else {
                "retry_abort"
            });
            let name = container_name('e');
            let container = f.parent.join(&name);
            std::fs::create_dir(&container).unwrap();
            std::fs::write(&f.dest, "old").unwrap();
            let prior = owner(fingerprint(&f.parent_dir, "mod"));
            let payload_path = container.join(PAYLOAD);
            std::fs::write(&payload_path, "new").unwrap();
            let dir = Dir::open(&container).unwrap();
            let id = dir_id(dir.stat().unwrap().object());
            let staged = owner(fingerprint(&dir, "payload"));
            journal(
                console,
                &f,
                Some(prior.clone()),
                Pending::Prepared {
                    container: name.clone(),
                    id,
                    prior: Some(prior.clone()),
                    staged: staged.clone(),
                    displaced: Some(prior.fingerprint.clone()),
                },
            );
            let path = f.registry.file_for(&f.key);
            let mut durable = std::fs::read(&path).unwrap();
            let mut visible = f.registry.load(&f.key).unwrap().unwrap();
            visible.pending = Some(if published {
                std::fs::write(&f.dest, "new").unwrap();
                std::fs::write(&payload_path, "old").unwrap();
                Pending::Retiring {
                    container: name,
                    id,
                    owner: staged.clone(),
                }
            } else {
                Pending::Aborting {
                    container: name,
                    id,
                    prior: Some(prior.clone()),
                }
            });
            // Model the first rename without its directory sync. Pin that
            // inode to distinguish a durable rewrite of identical bytes.
            std::fs::write(&path, serde_json::to_vec(&visible).unwrap()).unwrap();
            let pin = f.parent.join("visible");
            std::fs::hard_link(&path, &pin).unwrap();
            {
                let _armed = fs::fault::arm(fs::Op::Rmdir, 0, 1, libc::EIO);
                recover_all(console, &f.registry).unwrap();
            }
            assert!(!payload_path.exists());
            assert!(container.exists());
            // Only a completed registry replacement advances the snapshot.
            // Crash with the payload deletion persisted independently.
            use std::os::unix::fs::MetadataExt;
            if path.metadata().unwrap().ino() != pin.metadata().unwrap().ino() {
                durable = std::fs::read(&path).unwrap();
            }
            std::fs::write(&path, durable).unwrap();
            recover_all(console, &f.registry).unwrap();
            assert!(!container.exists());
            let expected = if published { staged } else { prior };
            assert_eq!(fingerprint(&f.parent_dir, "mod"), expected.fingerprint);
            assert_eq!(
                f.registry.load(&f.key).unwrap(),
                Some(Record::new(&f.key, Some(expected)))
            );
        }
    }

    #[test]
    fn damaged_exchange_bytes_never_authorize_cleanup() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("damaged_exchange");
        let name = container_name('a');
        let container = f.parent.join(&name);
        std::fs::create_dir(&container).unwrap();
        let dir = Dir::open(&container).unwrap();
        let old = container.join(PAYLOAD);
        std::fs::write(&old, "old").unwrap();
        std::fs::write(&f.dest, "new").unwrap();
        let prior = owner(fingerprint(&dir, "payload"));
        journal(
            console,
            &f,
            Some(prior.clone()),
            Pending::Prepared {
                container: name,
                id: dir_id(dir.stat().unwrap().object()),
                prior: Some(prior.clone()),
                staged: owner(fingerprint(&f.parent_dir, "mod")),
                displaced: Some(prior.fingerprint),
            },
        );
        let path = f.registry.file_for(&f.key);
        let valid: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut wrong_phase = valid.clone();
        wrong_phase["pending"]["phase"] = "preparing".into();
        let mut blank_step = valid;
        blank_step["pending"]["staged"]["step"] = "  ".into();
        for damaged in [wrong_phase, blank_step] {
            let bytes = serde_json::to_vec(&damaged).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            let scan = f.registry.all().unwrap();
            assert!(scan.records.is_empty());
            assert_eq!(scan.broken.len(), 1);
            assert!(f.registry.load(&f.key).is_err());
            recover_all(console, &f.registry).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(std::fs::read_to_string(&old).unwrap(), "old");
            assert_eq!(std::fs::read_to_string(&f.dest).unwrap(), "new");
        }
    }

    #[test]
    fn recovery_preserves_a_container_that_is_not_ours() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("recover_foreign");
        let name = container_name('b');
        let container = f.parent.join(&name);
        std::fs::create_dir(&container).unwrap();
        std::fs::write(container.join("notes.txt"), "keep").unwrap();
        journal(
            console,
            &f,
            None,
            Pending::Retiring {
                container: name,
                id: DirId { dev: 0, ino: 0 },
                owner: owner("0".repeat(64)),
            },
        );
        recover_all(console, &f.registry).unwrap();
        assert!(container.join("notes.txt").exists());
        assert!(f.registry.load(&f.key).unwrap().unwrap().pending.is_some());
    }

    #[test]
    fn an_allocated_container_is_removed_only_when_empty() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("recover_allocated");
        let name = container_name('c');
        let container = f.parent.join(&name);
        std::fs::create_dir(&container).unwrap();
        std::fs::write(container.join("x"), "").unwrap();
        journal(
            console,
            &f,
            None,
            Pending::Allocated {
                container: name,
                prior: None,
            },
        );
        recover_all(console, &f.registry).unwrap();
        assert!(
            container.join("x").exists(),
            "a non-empty directory is left alone"
        );
        assert_eq!(f.registry.load(&f.key).unwrap(), None);
    }

    #[test]
    fn a_replaced_parent_keeps_the_journal() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("recover_moved_parent");
        let name = container_name('d');
        let container = f.parent.join(&name);
        std::fs::create_dir(&container).unwrap();
        let id = dir_id(
            f.parent_dir
                .stat_at(OsStr::new(&name))
                .unwrap()
                .unwrap()
                .object(),
        );
        journal(
            console,
            &f,
            None,
            Pending::Preparing {
                container: name.clone(),
                id,
                prior: None,
            },
        );
        // The parent moves away and a new one takes its path: the container
        // is missing from the path, not gone.
        let moved = f.parent.with_file_name("skills.old");
        std::fs::rename(&f.parent, &moved).unwrap();
        std::fs::create_dir(&f.parent).unwrap();
        recover_all(console, &f.registry).unwrap();
        assert!(f.registry.load(&f.key).unwrap().unwrap().pending.is_some());
        assert!(moved.join(&name).is_dir());
    }

    #[test]
    fn a_rejected_exchange_aborts_and_keeps_the_prior_install() {
        let console = &crate::output::ConsoleSession::new();
        let f = fixture("rejected_exchange");
        run(console, &f, None, None).unwrap();
        let p = f.registry.load(&f.key).unwrap().unwrap().owner.unwrap();
        std::fs::write(f.source.join("SKILL.md"), "v2").unwrap();
        // A filesystem without RENAME_EXCHANGE answers EINVAL every time.
        let msg = {
            let _armed = fs::fault::arm(fs::Op::Rename, 0, usize::MAX, libc::EINVAL);
            run(console, &f, Some(&p), Some(&p.fingerprint))
                .unwrap_err()
                .to_string()
        };
        assert!(msg.contains("cannot publish"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(f.dest.join("SKILL.md")).unwrap(),
            "v1"
        );
        assert_eq!(siblings(&f), vec!["mod".to_owned()], "no stage is left");
        let record = f.registry.load(&f.key).unwrap().unwrap();
        assert_eq!(record.owner, Some(p));
        assert_eq!(record.pending, None, "settled without recovery");
    }

    /// Fail each call of each kind once, in turn, during an install, then
    /// recover with nothing failing: the side the rename decided is the one
    /// left, whole, with its owner recorded and nothing beside it. One fault
    /// per install, so the error handling a fault starts never meets a
    /// second; `openat2` is admission's, before `install`, and never fires.
    /// The callers simulate successful syncs on this thread. Fsync faults
    /// still fire before that simulation, and publication and recovery still
    /// operate on the real journal and filesystem.
    fn sweep(console: &crate::output::ConsoleSession, replace: bool) {
        let kind = if replace { "replace" } else { "fresh" };
        for op in fs::Op::ALL {
            for skip in 0.. {
                assert!(skip < 10_000, "{op:?}: the sweep does not end");
                let f = fixture(&format!("sweep_{kind}_{op:?}_{skip}"));
                let prior = replace.then(|| {
                    run(console, &f, None, None).unwrap();
                    f.registry.load(&f.key).unwrap().unwrap().owner.unwrap()
                });
                std::fs::write(f.source.join("SKILL.md"), "v2").unwrap();
                // What the new side must be, taken from the source before
                // anything fails: a staged copy fingerprints like its source.
                let new = owner(fingerprint(&f.root, "src"));
                let (result, fired, renamed) = {
                    let armed = fs::fault::arm(op, skip, 1, libc::EIO);
                    let result = run(
                        console,
                        &f,
                        prior.as_ref(),
                        prior.as_ref().map(|p| p.fingerprint.as_str()),
                    );
                    (result, armed.fired(), armed.renamed())
                };
                let at = format!("{kind}, {op:?} call {skip}");
                if fired == 0 {
                    result.unwrap();
                    break;
                }
                assert!(result.is_err(), "{at}: the failure was not reported");
                recover_all(console, &f.registry).unwrap();
                let record = f.registry.load(&f.key).unwrap();
                let side = if renamed > 0 {
                    Some(&new)
                } else {
                    prior.as_ref()
                };
                if let Some(side) = side {
                    assert_eq!(fingerprint(&f.parent_dir, "mod"), side.fingerprint, "{at}");
                    let record = record.unwrap();
                    assert_eq!(record.pending, None, "{at}");
                    assert_eq!(record.owner.as_ref(), Some(side), "{at}");
                    assert_eq!(siblings(&f), vec!["mod".to_owned()], "{at}");
                } else {
                    assert_eq!(record, None, "{at}");
                    assert_eq!(siblings(&f), Vec::<String>::new(), "{at}");
                }
            }
        }
    }

    #[test]
    fn a_fresh_install_failing_at_any_call_recovers_to_one_side() {
        let console = &crate::output::ConsoleSession::new();
        crate::fs_sync::with_simulated_syncs(|| sweep(console, false));
    }

    #[test]
    fn a_replacement_failing_at_any_call_recovers_to_one_side() {
        let console = &crate::output::ConsoleSession::new();
        crate::fs_sync::with_simulated_syncs(|| sweep(console, true));
    }

    #[test]
    fn recovery_never_removes_through_a_mount_in_the_container() {
        let console = &crate::output::ConsoleSession::new();
        use crate::install_step::userns;
        if !userns::inside(
            module_path!(),
            "recovery_never_removes_through_a_mount_in_the_container",
        ) {
            return;
        }
        let f = fixture("recover_through_mount");
        let name = container_name('a');
        f.parent_dir.mkdir(OsStr::new(&name), 0o700).unwrap();
        let container = f.parent.join(&name);
        std::fs::create_dir_all(container.join("payload/sub")).unwrap();
        let elsewhere = f.root.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep"), "k").unwrap();
        userns::bind(&elsewhere, &container.join("payload/sub")).unwrap();
        let id = dir_id(
            f.parent_dir
                .stat_at(OsStr::new(&name))
                .unwrap()
                .unwrap()
                .object(),
        );
        journal(
            console,
            &f,
            None,
            Pending::Aborting {
                container: name,
                id,
                prior: None,
            },
        );
        recover_all(console, &f.registry).unwrap();
        assert!(elsewhere.join("keep").exists());
        assert!(
            f.registry.load(&f.key).unwrap().unwrap().pending.is_some(),
            "the journal stays while the mount is there"
        );
        userns::unmount(&container.join("payload/sub")).unwrap();
        recover_all(console, &f.registry).unwrap();
        assert_eq!(f.registry.load(&f.key).unwrap(), None);
        assert!(!container.exists());
        assert!(elsewhere.join("keep").exists());
    }

    /// Store a journaled record for `f`'s destination, its parent identity
    /// taken as the transaction would have.
    fn journal(
        console: &crate::output::ConsoleSession,
        f: &Fixture,
        owner: Option<Owner>,
        pending: Pending,
    ) {
        let mut record = Record::new(&f.key, owner);
        record.pending = Some(pending);
        record.parent = Some(dir_id(f.parent_dir.stat().unwrap().object()));
        f.registry.store(console, &record).unwrap();
    }
}
