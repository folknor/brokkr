//! The ownership registry: one JSON record per copy destination under
//! `~/.brokkr/install/`, holding who installed what is there and the journal
//! of an install in flight.
//!
//! A record's file is named by a hash of its destination, and the destination
//! is stored inside it and compared on every read, so a name collision can
//! never hand one destination's authority to another. Every write is an
//! `atomic_write::replace_durable` below a directory chain synced from the
//! home down, and every removal is followed by a strict fsync of the registry
//! directory: a phase is only acted on once its record is durable.

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::tree;
use crate::error::DevError;

pub(super) const VERSION: u32 = 1;

/// Who published the object at a destination, and its fingerprint then.
///
/// The owner is the project and step name, not the checkout, by the
/// documented contract: every checkout of a project, worktrees included,
/// installs the same artifact, so they share it, and renaming the project or
/// the step makes it foreign. Keying ownership to a checkout or to a declared
/// installation identity was refused; it would change what an existing
/// `[[install]]` step may replace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Owner {
    pub project: String,
    pub step: String,
    pub fingerprint: String,
}

/// A directory's identity, used for parent and container checks. It
/// authenticates a directory brokkr created exclusively under a random name;
/// it is never ownership evidence for a published artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DirId {
    pub dev: u64,
    pub ino: u64,
}

/// The journal of an install in flight. Each phase carries what its outcome
/// needs; `prior` is always the record's owner before the transaction, which
/// an abort restores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// Ignoring another phase's fields could turn a published exchange into
// a preparing transaction and authorize deletion of the displaced tree.
#[serde(tag = "phase", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Pending {
    /// Written before the container is created.
    Allocated {
        container: String,
        prior: Option<Owner>,
    },
    /// The container exists, is durable and has this identity; the payload
    /// is being copied into it.
    Preparing {
        container: String,
        id: DirId,
        prior: Option<Owner>,
    },
    /// The payload is complete with `staged`'s fingerprint; `displaced` is
    /// the fingerprint of the destination publication will displace (`None`
    /// for an absent destination).
    Prepared {
        container: String,
        id: DirId,
        prior: Option<Owner>,
        staged: Owner,
        displaced: Option<String>,
    },
    /// Published and verified; the container is being removed, then `owner`
    /// is committed.
    Retiring {
        container: String,
        id: DirId,
        owner: Owner,
    },
    /// Not published; the container is being removed, then `prior` is
    /// restored.
    Aborting {
        container: String,
        id: DirId,
        prior: Option<Owner>,
    },
}

impl Pending {
    pub(super) fn container(&self) -> &str {
        match self {
            Self::Allocated { container, .. }
            | Self::Preparing { container, .. }
            | Self::Prepared { container, .. }
            | Self::Retiring { container, .. }
            | Self::Aborting { container, .. } => container,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    pub version: u32,
    pub destination: String,
    pub owner: Option<Owner>,
    pub pending: Option<Pending>,
    /// The identity of the destination's parent directory the transaction
    /// runs in; set whenever `pending` is. Recovery acts only when the
    /// parent path still names it, since a container missing from a
    /// replaced parent is not gone, only elsewhere.
    pub parent: Option<DirId>,
    /// A missing destination recreated as a parent. Keep the receipt for
    /// restoration, but this directory is not the installed artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_parent: Option<DirId>,
}

impl Record {
    pub(super) fn new(destination: &str, owner: Option<Owner>) -> Self {
        Self {
            version: VERSION,
            destination: destination.to_owned(),
            owner,
            pending: None,
            parent: None,
            created_parent: None,
        }
    }

    /// End the transaction with `owner` holding the destination.
    pub(super) fn settle(&mut self, owner: Option<Owner>) {
        self.created_parent = None;
        self.owner = owner;
        self.pending = None;
        self.parent = None;
    }
}

pub(super) struct Registry {
    /// The directory the registry's durability is anchored at: one assumed
    /// durably reachable, the user's home in production.
    anchor: PathBuf,
    dir: PathBuf,
}

/// What [`Registry::all`] found.
#[derive(Default)]
pub(super) struct Scan {
    pub records: Vec<(PathBuf, Record)>,
    /// One message per record file that could not be trusted.
    pub broken: Vec<String>,
}

impl Registry {
    /// The registry kept in `dir` ([`crate::user_dirs::install_registry`]
    /// in production), below `anchor` (`$HOME`).
    pub(super) fn at(anchor: PathBuf, dir: PathBuf) -> Self {
        Self { anchor, dir }
    }

    pub(super) fn directory(&self) -> &Path {
        &self.dir
    }

    pub(super) fn file_for(&self, destination: &str) -> PathBuf {
        let digest = tree::sha256_hex(destination.as_bytes());
        self.dir.join(format!("{}.json", &digest[..32]))
    }

    /// The record for `destination`, if one exists.
    pub(super) fn load(&self, destination: &str) -> Result<Option<Record>, DevError> {
        let path = self.file_for(destination);
        // By name and unbounded: the registry lives under the user's home,
        // which no checked-out tree supplies, and only brokkr writes it.
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(registry_error(&path, &e.to_string())),
        };
        let record = parse(&path, &text)?;
        if record.destination != destination {
            return Err(registry_error(
                &path,
                &format!("records {:?}, not {destination:?}", record.destination),
            ));
        }
        Ok(Some(record))
    }

    /// Every record, with its file, and every record file that cannot be
    /// trusted - unreadable, unparseable, another version's, or misnamed for
    /// its destination. Those are reported rather than fatal, so one bad file
    /// does not stop every install on the machine; a caller that needs the
    /// whole picture (a copy step's nesting check) refuses on them instead.
    pub(super) fn all(&self) -> Result<Scan, DevError> {
        let mut scan = Scan::default();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(scan),
            Err(e) => return Err(registry_error(&self.dir, &e.to_string())),
        };
        for entry in entries {
            let path = entry
                .map_err(|e| registry_error(&self.dir, &e.to_string()))?
                .path();
            let is_record = path.extension().is_some_and(|x| x == "json")
                && !path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'));
            if !is_record {
                continue;
            }
            let parsed = std::fs::read_to_string(&path)
                .map_err(|e| registry_error(&path, &e.to_string()))
                .and_then(|text| parse(&path, &text));
            match parsed {
                Ok(record) if self.file_for(&record.destination) == path => {
                    scan.records.push((path, record));
                }
                Ok(record) => scan.broken.push(
                    registry_error(
                        &path,
                        &format!(
                            "records {:?}, whose record file has another name",
                            record.destination
                        ),
                    )
                    .to_string(),
                ),
                Err(e) => scan.broken.push(e.to_string()),
            }
        }
        scan.records
            .sort_by(|a, b| a.1.destination.cmp(&b.1.destination));
        Ok(scan)
    }

    /// Make `record` durable. A record with neither owner nor transaction
    /// says nothing, so its file is removed instead, durably too.
    ///
    /// Every call re-establishes what it relies on rather than trusting what
    /// it finds, since an earlier call may have died between a change and its
    /// sync: the directory chain from the anchor down is synced on every
    /// write, and the directory is synced after a removal even when the
    /// record was already gone. An absent directory holds no record, so its
    /// absence needs no sync.
    pub(super) fn store(&self, console: &ConsoleSession, record: &Record) -> Result<(), DevError> {
        record.validate().map_err(|why| {
            DevError::Internal(format!("install record for {}: {why}", record.destination))
        })?;
        let path = self.file_for(&record.destination);
        if record.owner.is_none() && record.pending.is_none() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(registry_error(&path, &e.to_string())),
            }
            return match super::fs::Dir::open(&self.dir).and_then(|d| d.sync()) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(registry_error(&self.dir, &e.to_string()))
                }
                _ => Ok(()),
            };
        }
        crate::atomic_write::create_dir_all_durable(&self.anchor, &self.dir)
            .map_err(|e| registry_error(&self.dir, &e.to_string()))?;
        let json = serde_json::to_vec_pretty(record)
            .map_err(|e| DevError::Internal(format!("install record does not serialize: {e}")))?;
        crate::atomic_write::replace_durable(console, &path, &json)
            .map_err(|e| registry_error(&path, &e.to_string()))
    }
}

fn parse(path: &Path, text: &str) -> Result<Record, DevError> {
    let record: Record =
        serde_json::from_str(text).map_err(|e| registry_error(path, &e.to_string()))?;
    if record.version != VERSION {
        return Err(registry_error(
            path,
            &format!(
                "record version {} is not {VERSION}, which this brokkr reads",
                record.version
            ),
        ));
    }
    record
        .validate()
        .map_err(|why| registry_error(path, &why))?;
    Ok(record)
}

/// The staging container name prefix; the rest is a run token.
pub(super) const CONTAINER_PREFIX: &str = ".brokkr-install-";

/// Whether `name` is a container name brokkr mints.
pub(super) fn is_container_name(name: &str) -> bool {
    name.strip_prefix(CONTAINER_PREFIX)
        .is_some_and(|token| brokkr_lock::RunToken::parse(token).is_some())
}

fn check_fingerprint(what: &str, fingerprint: &str) -> Result<(), String> {
    if fingerprint.len() == 64
        && fingerprint
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(format!(
            "{what} fingerprint {fingerprint:?} is not a SHA-256 in lowercase hex"
        ))
    }
}

fn check_owner(what: &str, owner: &Owner) -> Result<(), String> {
    if !super::valid_step_name(&owner.step) {
        return Err(format!("{what} step name is blank"));
    }
    check_fingerprint(what, &owner.fingerprint)
}

impl Record {
    /// The invariants every record the writer produces holds. A record that
    /// breaks one was not written by this brokkr's transaction, so recovery
    /// never acts on it: its container name, roles and fingerprints are the
    /// authority recovery would act with.
    pub(super) fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(format!(
                "record version {} is not {VERSION}, which this brokkr reads",
                self.version
            ));
        }
        let dest = Path::new(&self.destination);
        let normal = dest.is_absolute()
            && !self.destination.contains('\0')
            && dest.components().collect::<PathBuf>().as_os_str() == dest.as_os_str()
            && dest
                .components()
                .skip(1)
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            && dest.file_name().is_some()
            && dest.parent().is_some();
        if !normal {
            return Err(format!(
                "destination {:?} is not a normalized absolute path",
                self.destination
            ));
        }
        // A destination named like a container stays readable: an older
        // brokkr admitted one. Admission refuses new ones, and recovery
        // checks the container is not the destination before acting.
        if let Some(owner) = &self.owner {
            check_owner("the owner's", owner)?;
        }
        if self.created_parent.is_some() && (self.pending.is_some() || self.owner.is_none()) {
            return Err("a created parent requires a settled owner".into());
        }
        if self.parent.is_some() != self.pending.is_some() {
            return Err("the parent identity and the journal are not recorded together".into());
        }
        let Some(pending) = &self.pending else {
            return Ok(());
        };
        if !is_container_name(pending.container()) {
            return Err(format!(
                "staging directory name {:?} is not one brokkr mints",
                pending.container()
            ));
        }
        let prior = match pending {
            Pending::Allocated { prior, .. }
            | Pending::Preparing { prior, .. }
            | Pending::Aborting { prior, .. } => Some(prior),
            Pending::Prepared {
                prior,
                staged,
                displaced,
                ..
            } => {
                check_owner("the staged", staged)?;
                if let Some(displaced) = displaced {
                    check_fingerprint("the displaced", displaced)?;
                    let consistent = prior.as_ref().is_some_and(|p| {
                        &p.fingerprint == displaced
                            && p.project == staged.project
                            && p.step == staged.step
                    });
                    if !consistent {
                        return Err(
                            "a replacement's displaced tree is not the prior owner's install of the same step"
                                .into(),
                        );
                    }
                }
                Some(prior)
            }
            Pending::Retiring { owner, .. } => {
                check_owner("the retiring", owner)?;
                None
            }
        };
        if let Some(prior) = prior {
            if let Some(p) = prior {
                check_owner("the prior", p)?;
            }
            if prior != &self.owner {
                return Err("the journal's prior owner is not the record's owner".into());
            }
        }
        Ok(())
    }
}

fn registry_error(path: &Path, msg: &str) -> DevError {
    DevError::Refused(format!(
        "install registry {}: {msg}",
        crate::output::path(path)
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_record_round_trips_and_an_empty_one_is_removed() {
        let console = &crate::output::ConsoleSession::new();
        let state = crate::test_scratch::SCRATCH.dir("install_step_registry", "round_trip");
        let registry = Registry::at(state.clone(), state.join("install"));
        let owner = Owner {
            project: "p".into(),
            step: "s".into(),
            fingerprint: "ab".repeat(32),
        };
        let mut record = Record::new("/x/y", Some(owner.clone()));
        record.pending = Some(Pending::Allocated {
            container: format!("{CONTAINER_PREFIX}{}", "1".repeat(32)),
            prior: Some(owner),
        });
        record.parent = Some(DirId { dev: 1, ino: 2 });
        registry.store(console, &record).unwrap();
        assert_eq!(registry.load("/x/y").unwrap(), Some(record.clone()));
        assert_eq!(registry.all().unwrap().records.len(), 1);

        record.settle(None);
        registry.store(console, &record).unwrap();
        assert_eq!(registry.load("/x/y").unwrap(), None);
        assert!(registry.all().unwrap().records.is_empty());
    }

    #[test]
    fn a_record_for_another_destination_is_refused() {
        let console = &crate::output::ConsoleSession::new();
        let state = crate::test_scratch::SCRATCH.dir("install_step_registry", "mismatch");
        let registry = Registry::at(state.clone(), state.join("install"));
        registry
            .store(
                console,
                &Record::new(
                    "/a",
                    Some(Owner {
                        project: "p".into(),
                        step: "s".into(),
                        fingerprint: "f".repeat(64),
                    }),
                ),
            )
            .unwrap();
        std::fs::rename(registry.file_for("/a"), registry.file_for("/b")).unwrap();
        assert!(registry.load("/b").is_err());
        let scan = registry.all().unwrap();
        assert!(
            scan.records.is_empty(),
            "enumeration checks the file name too"
        );
        assert_eq!(scan.broken.len(), 1);
        std::fs::write(registry.file_for("/c"), "not json").unwrap();
        assert_eq!(
            registry.all().unwrap().broken.len(),
            2,
            "an unparseable file is reported, not fatal"
        );
    }

    #[test]
    fn a_journal_the_writer_could_not_have_produced_is_broken() {
        let owner = Owner {
            project: "p".into(),
            step: "s".into(),
            fingerprint: "0".repeat(64),
        };
        let journaled = |container: &str| {
            let mut record = Record::new("/x/y", Some(owner.clone()));
            record.pending = Some(Pending::Preparing {
                container: container.into(),
                id: DirId { dev: 1, ino: 2 },
                prior: Some(owner.clone()),
            });
            record.parent = Some(DirId { dev: 1, ino: 3 });
            record
        };
        let token = "a".repeat(32);
        assert_eq!(
            journaled(&format!("{CONTAINER_PREFIX}{token}")).validate(),
            Ok(())
        );
        for bad in [
            "../escape",
            ".brokkr-install-feed",
            "y",
            &format!("{CONTAINER_PREFIX}{token}/x"),
        ] {
            assert!(journaled(bad).validate().is_err(), "{bad}");
        }
        let mut no_parent = journaled(&format!("{CONTAINER_PREFIX}{token}"));
        no_parent.parent = None;
        assert!(no_parent.validate().is_err());
        let mut other_prior = journaled(&format!("{CONTAINER_PREFIX}{token}"));
        other_prior.owner = None;
        assert!(other_prior.validate().is_err());
        let mut relative = journaled(&format!("{CONTAINER_PREFIX}{token}"));
        relative.destination = "/x/../y".into();
        assert!(relative.validate().is_err());

        let state = crate::test_scratch::SCRATCH.dir("install_step_registry", "invalid");
        let registry = Registry::at(state.clone(), state.join("install"));
        std::fs::create_dir_all(state.join("install")).unwrap();
        let text = serde_json::to_string(&journaled("../escape")).unwrap();
        std::fs::write(registry.file_for("/x/y"), text).unwrap();
        assert!(registry.load("/x/y").is_err());
        assert_eq!(registry.all().unwrap().broken.len(), 1);
    }
}
