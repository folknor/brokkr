//! Iteration ownership: what one script-bench iteration owns, and the borrow
//! each of its children launches with (`reference/bench-resources.md`).
//!
//! The iteration holds an owner lease, never lent to a child: its record
//! names the run's inputs for reading and one private iteration directory,
//! with `out/`, `scratch/`, `stdout/`, `stderr/`, `profile/` and `work/` inside it,
//! for writing. Each child
//! launches with a borrow of its own, a lease whose record names the owner
//! and the call's declared resources, and inherits that one descriptor. A held borrow pins its owner: a
//! scan keeps a free owner while any borrow of it is held, so a brokkr that
//! dies under a running child never has the iteration reclaimed under it,
//! and the scan after the last holder is gone reclaims both. A borrow's
//! release, which tests that no process holds it any more, is the call's
//! completion: only then is its stdout spool handed back for reading. Its
//! stderr spool the caller keeps apart, so what it holds can be snapshotted
//! even when the release fails.
//!
//! A borrow is admitted in three steps. Bound inputs retain their run pin
//! and other handles are resolved at the call. A call is refused when
//! it writes a read-only input or spool, exceeds the owner's authority,
//! or conflicts with another reservation, including a sibling borrow.
//!
//! brokkr makes its own files in the iteration through directory descriptors
//! opened when the iteration was laid out, never following a link, and
//! checks before each that the advertised path still names the directory it
//! was given, so a child that displaced `stdout/` or `scratch/` makes the
//! next creation fail rather than land somewhere the reservations do not
//! name. What a child does with a path after its admission is outside the
//! guarantee: handles reserve, they do not confine.

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use super::launch::{ReadHold, conflict, io_error, make_private_dir};
use super::paths::Spelled;
use super::store::{
    Access, Disposition, Lease, Resource, Tie, Transaction, descriptor_path, identity_of,
};
use crate::cargo_config_strip::transaction::rename_noreplace;
use crate::error::DevError;
use crate::process::spawn::SpawnLease;

/// The iteration directory's name prefix; a 128-bit random token follows.
pub(crate) const ITERATION_DIR_PREFIX: &str = ".brokkr-iteration-";

/// The directories inside an iteration directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Area {
    Out,
    Scratch,
    Stdout,
    /// Stderr spools, one per call, named as its stdout spool is.
    Stderr,
    /// Hotpath reports, one per marked call; brokkr's own, never a handle.
    Profile,
    /// One private working directory per child.
    Work,
}

impl Area {
    const ALL: [Self; 6] = [
        Self::Out,
        Self::Scratch,
        Self::Stdout,
        Self::Stderr,
        Self::Profile,
        Self::Work,
    ];

    /// The areas whose entries are spools, pinned at their making.
    fn spools(self) -> bool {
        matches!(self, Self::Stdout | Self::Stderr)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Out => "out",
            Self::Scratch => "scratch",
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Profile => "profile",
            Self::Work => "work",
        }
    }
}

/// One area directory, held open by descriptor.
#[derive(Debug)]
struct AreaDir {
    area: Area,
    path: PathBuf,
    file: File,
    identity: (u64, u64),
}

impl AreaDir {
    fn create(
        &self,
        console: &ConsoleSession,
        name: String,
        access: libc::c_int,
    ) -> io::Result<PendingEntry<'_>> {
        let file = open_at(&self.file, &name, access | libc::O_CREAT | libc::O_EXCL)?;
        PendingEntry::new(console, self, name, file)
    }

    fn mkdir(&self, console: &ConsoleSession, name: String) -> io::Result<PendingEntry<'_>> {
        mkdir_at(&self.file, &name)?;
        // If opening fails, the lease reclaims the staging directory with
        // the iteration. Without an open inode we cannot safely unlink it.
        let file = open_dir_at(&self.file, &name)?;
        PendingEntry::new(console, self, name, file)
    }

    fn pinned_path(&self, name: &str) -> PathBuf {
        descriptor_path(&self.file).join(name)
    }
}

/// An entry created after admission. Roll back its name on failure while
/// the descriptor still pins the inode, before leaving the serial section.
struct PendingEntry<'a> {
    // Drop the rollback guard before closing the descriptor that pins it.
    rollback: EntryRollback<'a>,
    file: File,
}

impl<'a> PendingEntry<'a> {
    fn new(
        console: &ConsoleSession,
        dir: &'a AreaDir,
        name: String,
        file: File,
    ) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            rollback: EntryRollback {
                console: console.clone(),
                dir,
                name,
                identity: identity_of(&meta),
                directory: meta.is_dir(),
                keep: false,
            },
            file,
        })
    }

    fn verify(&self) -> Result<(), DevError> {
        verify_name(
            &self.rollback.dir.path.join(&self.rollback.name),
            self.rollback.identity,
            "the entry this iteration just made",
        )
    }

    fn pin(&self) -> Result<File, DevError> {
        self.file.try_clone().map_err(|e| {
            let path = self.rollback.dir.path.join(&self.rollback.name);
            io_error(
                &format!("cannot pin spool {}", crate::output::path(&path)),
                e,
            )
        })
    }

    fn publish(&mut self, name: &str) -> io::Result<()> {
        let dir = self.rollback.dir;
        let source = dir.pinned_path(&self.rollback.name);
        let target = dir.pinned_path(name);
        if identity_of(&std::fs::symlink_metadata(&source)?) != self.rollback.identity {
            return Err(io::Error::other("the staging entry was replaced"));
        }
        if self.rollback.directory {
            rename_noreplace(&source, &target)?;
        } else {
            // The file is disposable with the iteration. This needs atomic
            // visibility through the held directory, without the fsync and
            // permission carry-over of a durable state-file replacement.
            std::fs::rename(&source, &target)?;
        }
        self.rollback.name = name.to_owned();
        Ok(())
    }

    fn commit(mut self) -> File {
        self.rollback.keep = true;
        self.file
    }
}

struct EntryRollback<'a> {
    console: ConsoleSession,
    dir: &'a AreaDir,
    name: String,
    identity: (u64, u64),
    directory: bool,
    keep: bool,
}

impl Drop for EntryRollback<'_> {
    fn drop(&mut self) {
        let console = &self.console.clone();
        if self.keep {
            return;
        }
        let path = self.dir.pinned_path(&self.name);
        let removed = std::fs::symlink_metadata(&path).and_then(|meta| {
            // Keep a replacement. This check and unlink are separate
            // syscalls, within the same namespace boundary as publication.
            if identity_of(&meta) != self.identity {
                return Ok(());
            }
            if self.directory {
                std::fs::remove_dir(&path)
            } else {
                std::fs::remove_file(&path)
            }
        });
        if let Err(e) = removed
            && e.kind() != io::ErrorKind::NotFound
        {
            console.warn(&format!(
                "cannot roll back {}: {e}",
                crate::output::path(&self.dir.path.join(&self.name))
            ));
        }
    }
}

/// The areas a script names entries in: `output()` and `scratch()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NameArea {
    Out,
    Scratch,
}

impl NameArea {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Out => Area::Out.name(),
            Self::Scratch => Area::Scratch.name(),
        }
    }
}

/// Whether `name`, as spelled, is one filename: joining it to a directory
/// names a direct child.
pub(crate) fn one_component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

/// The output stream a call spools, using the same names on real and
/// virtual iterations.
pub(crate) enum SpoolStream {
    Stdout,
    Stderr,
}

impl SpoolStream {
    pub(crate) fn path(self, root: &Path, index: usize) -> PathBuf {
        let area = match self {
            Self::Stdout => Area::Stdout,
            Self::Stderr => Area::Stderr,
        };
        root.join(area.name()).join(index.to_string())
    }
}

/// The output and scratch names one iteration gave out: each is one path
/// component, given once per area. The one rule a real iteration and the
/// virtual one a contract test runs (`crate::bench::contract`) both apply.
#[derive(Debug, Default)]
pub(crate) struct Names {
    given: BTreeSet<(NameArea, String)>,
}

impl Names {
    pub(crate) fn claim(&mut self, area: NameArea, name: &str) -> Result<(), DevError> {
        let key = self.available(area, name)?;
        self.given.insert(key);
        Ok(())
    }

    fn available(&self, area: NameArea, name: &str) -> Result<(NameArea, String), DevError> {
        if !one_component(name) {
            return Err(DevError::Config(format!(
                "{name:?} is not a name for an iteration's {}: it must be one path component",
                area.name()
            )));
        }
        let key = (area, name.to_owned());
        if self.given.contains(&key) {
            return Err(DevError::Config(format!(
                "{}/{name} was already given out in this iteration",
                area.name()
            )));
        }
        Ok(key)
    }
}

/// One iteration's owner lease and its directory. Release it with
/// [`Iteration::release`] once the run published or failed.
#[derive(Debug)]
pub(crate) struct Iteration {
    console: ConsoleSession,
    lease: Option<Lease>,
    dir: PathBuf,
    identity: (u64, u64),
    areas: Vec<AreaDir>,
    /// The inputs as the caller spelled them, resolved afresh at each
    /// admission (a recorded lexical form has its `..` folded already).
    inputs: Vec<PathBuf>,
    pinned_inputs: BTreeMap<PathBuf, Spelled>,
    /// The output and scratch names given out, so none is given twice.
    names: Names,
    /// Every spool made, read-only to every later call, each with a
    /// descriptor kept open until the iteration ends: it pins the inode, so
    /// the identity a later open of the spool is checked against cannot be
    /// reused by a file a child put in its place.
    spools: Vec<PinnedSpool>,
    /// The calls admitted so far: the next call's spools and report are
    /// named by it.
    calls: usize,
}

#[derive(Debug)]
struct PinnedSpool {
    path: PathBuf,
    file: File,
}

/// Check every mkdir operand before making the first change. A missing
/// component followed by .. can disappear from the final reservation.
fn prepare_container(location: &Path, scan: &super::store::Scan) -> Result<(), DevError> {
    for path in location.ancestors() {
        match std::fs::metadata(path) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let write = Resource::new(&spell(path)?, Access::Write, Disposition::Reserve);
                if let Some(why) = conflict(scan, &[write]) {
                    return Err(DevError::Config(why));
                }
            }
            Err(e) => {
                return Err(DevError::io_at(
                    "cannot inspect iteration container",
                    path,
                    e,
                ));
            }
        }
    }
    std::fs::create_dir_all(location)?;
    Ok(())
}

impl Iteration {
    /// Admit an iteration reading `inputs` (absolute paths), with its
    /// directory made in `location`. Refused when a reservation conflicts,
    /// as a launch is. The caller must place it where every brokkr removal
    /// that can reach it goes through the gate (`reference/bench-resources.md`).
    #[cfg(test)]
    pub(crate) fn admit(
        console: &ConsoleSession,
        location: &Path,
        inputs: &[PathBuf],
    ) -> Result<Self, DevError> {
        Self::admit_with_inputs(console, location, inputs, None)
    }

    pub(crate) fn admit_with_inputs(
        console: &ConsoleSession,
        location: &Path,
        inputs: &[PathBuf],
        held: Option<&ReadHold>,
    ) -> Result<Self, DevError> {
        let store = iteration_store()?;
        let (tx, scan) = store
            .transaction()
            .and_then(|tx| tx.scan(console))
            .map_err(|e| io_error("cannot admit an iteration", e))?;
        let mut resources = Vec::new();
        let mut pinned_inputs = BTreeMap::new();
        for input in inputs {
            let spelled = match held {
                Some(held) => {
                    let spelled = held.spelled(input)?.clone();
                    spelled
                        .verify(input)
                        .map_err(|e| DevError::io_at("cannot use bound input", input, e))?;
                    pinned_inputs.insert(input.clone(), spelled.clone());
                    spelled
                }
                None => spell(input)?,
            };
            resources.push(Resource::new(&spelled, Access::Read, Disposition::Reserve));
        }
        let token = brokkr_lock::RunToken::mint()
            .ok_or_else(|| DevError::Internal("no entropy for an iteration name".into()))?;
        let dir = location.join(format!("{ITERATION_DIR_PREFIX}{}", token.as_str()));
        prepare_container(location, &scan)?;
        let proposal = spell(&dir)?;
        resources.push(Resource::private_directory(&proposal));
        if let Some(why) = conflict(&scan, &resources) {
            return Err(DevError::Config(why));
        }
        let lease = tx
            .create_tied(console, resources, Tie::Owner)
            .map_err(|e| io_error("cannot create an iteration lease", e))?;
        drop(tx);
        let (lease, identity) = make_private_dir(console, lease, &dir, &proposal)?;
        match lay_out(&dir, identity) {
            Ok(areas) => Ok(Self {
                console: console.clone(),
                lease: Some(lease),
                dir,
                identity,
                areas,
                inputs: inputs.to_vec(),
                pinned_inputs,
                names: Names::default(),
                spools: Vec::new(),
                calls: 0,
            }),
            Err(e) => {
                // The directory is the lease's: the release removes it.
                let released = lease.release(console);
                Err(io_error(
                    &format!(
                        "cannot lay out the iteration directory {}",
                        crate::output::path(&dir)
                    ),
                    released.err().unwrap_or(e),
                ))
            }
        }
    }

    /// The iteration directory: what a managed reset trims through.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The `(st_dev, st_ino)` the lease recorded for the directory, so a
    /// reopen can be checked against it.
    pub(crate) fn dir_identity(&self) -> (u64, u64) {
        self.identity
    }

    /// A fresh output path under `out/`, not created: the child writing it
    /// makes it. `name` is one path component, given once per iteration.
    pub(crate) fn output(&mut self, name: &str) -> Result<PathBuf, DevError> {
        self.names.claim(NameArea::Out, name)?;
        Ok(self.dir.join(Area::Out.name()).join(name))
    }

    /// A fresh empty directory under `scratch/`, made without following a
    /// link. `name` is one path component, given once per iteration. Its
    /// creation is a write admitted as a call's would be, so a sibling
    /// borrow still reserving `scratch/` refuses it.
    pub(crate) fn scratch(
        &mut self,
        console: &ConsoleSession,
        name: &str,
    ) -> Result<PathBuf, DevError> {
        let claim = self.names.available(NameArea::Scratch, name)?;
        let area = self.verified(Area::Scratch)?;
        let path = area.path.join(name);
        let lease = self.claim_declared(
            console,
            vec![Resource::new(
                &spell(&path)?,
                Access::Write,
                Disposition::Reserve,
            )],
        )?;
        let failed = |e| io_error(&format!("cannot make scratch directory {name}"), e);
        let stage = staging_name(name).map_err(failed)?;
        let mut made = area.mkdir(console, stage).map_err(failed)?;
        self.verified(Area::Scratch)?;
        made.publish(name).map_err(failed)?;
        self.verified(Area::Scratch)?;
        made.verify()?;
        drop(made.commit());
        self.names.given.insert(claim);
        lease.release(console)?;
        Ok(path)
    }

    /// Admit one call declaring `resources` (absolute paths,
    /// each with the access this call needs) and make its spools and working
    /// directory.
    /// `stdin`, one of `resources` declared for reading, is opened as
    /// [`Iteration::open_file`] opens a file, against the same admission and
    /// while the borrow covers the declared paths. Pass the call to the reserved
    /// spawn, with [`Call::stdout`] and [`Call::stderr`] as its spools and
    /// [`Call::take_stdin`] as its stdin. With
    /// `report`, an empty hotpath report is made under `profile/`, named as
    /// the spool is and declared written as the spool is (`Call::report`).
    pub(crate) fn call(
        &mut self,
        console: &ConsoleSession,
        resources: &[(PathBuf, Access)],
        stdin: Option<&Path>,
        report: bool,
    ) -> Result<Call, DevError> {
        let name = self.calls.to_string();
        let spool_path = SpoolStream::Stdout.path(&self.dir, self.calls);
        let stderr_path = SpoolStream::Stderr.path(&self.dir, self.calls);
        let work_path = self.dir.join(Area::Work.name()).join(&name);
        let report_path = report.then(|| self.dir.join(Area::Profile.name()).join(&name));
        let stdin = stdin
            .map(|path| {
                verify_stdin(path, resources)?;
                Ok::<_, DevError>((path, self.spell_call_path(path)?))
            })
            .transpose()?;
        let mut declared = Vec::new();
        for (path, access) in resources {
            let spelled = match &stdin {
                Some((stdin_path, spelled)) if *stdin_path == path.as_path() => spelled.clone(),
                _ => self.spell_call_path(path)?,
            };
            declared.push(Resource::new(&spelled, *access, Disposition::Reserve));
        }
        for path in [&spool_path, &stderr_path, &work_path]
            .into_iter()
            .chain(&report_path)
        {
            declared.push(Resource::new(
                &spell(path)?,
                Access::Write,
                Disposition::Reserve,
            ));
        }
        let borrow = self.claim_declared(console, declared)?;
        let stdin = match &stdin {
            Some((path, spelled)) => Some(self.open_admitted(path, spelled)?),
            None => None,
        };
        let stdout = self.create_call_file(console, Area::Stdout, &name, libc::O_RDWR)?;
        let stderr = self.create_call_file(console, Area::Stderr, &name, libc::O_RDWR)?;
        let stdout_pin = stdout.pin()?;
        let stderr_pin = stderr.pin()?;
        // The child opens the initially empty report by path.
        let report = report_path
            .as_ref()
            .map(|_| self.create_call_file(console, Area::Profile, &name, libc::O_WRONLY))
            .transpose()?;
        let work_area = self.verified(Area::Work)?;
        let work = work_area.mkdir(console, name).map_err(|e| {
            DevError::io_at("cannot create the child's working directory", &work_path, e)
        })?;
        self.verified(Area::Work)?;
        work.verify()?;
        // Everything fallible has completed. Keep the files and publish
        // both pins and the index together before handing back the call.
        let file = stdout.commit();
        let stderr = stderr.commit();
        let work = work.commit();
        drop(report.map(PendingEntry::commit));
        self.spools.extend([
            PinnedSpool {
                path: spool_path.clone(),
                file: stdout_pin,
            },
            PinnedSpool {
                path: stderr_path.clone(),
                file: stderr_pin,
            },
        ]);
        self.calls += 1;
        Ok(Call {
            console: console.clone(),
            lease: Some(borrow),
            spool: Some(Spool {
                path: spool_path,
                file,
            }),
            stderr: Some(Spool {
                path: stderr_path,
                file: stderr,
            }),
            stdin,
            report: report_path,
            work,
            work_path,
        })
    }

    fn create_call_file(
        &self,
        console: &ConsoleSession,
        area: Area,
        name: &str,
        access: libc::c_int,
    ) -> Result<PendingEntry<'_>, DevError> {
        let dir = self.verified(area)?;
        let file = dir.create(console, name.to_owned(), access).map_err(|e| {
            io_error(
                &format!(
                    "cannot create {}",
                    crate::output::path(&dir.path.join(name))
                ),
                e,
            )
        })?;
        self.verified(area)?;
        file.verify()?;
        Ok(file)
    }

    /// Open the file at `path` for brokkr's own reading (`read()`,
    /// `filesize()`): admitted as a call reading it would be (the read-only
    /// veto, authority, conflicts) inside the store's critical section, then
    /// opened against that admission without following a link, and refused
    /// unless it is a regular file.
    pub(crate) fn open_file(
        &mut self,
        console: &ConsoleSession,
        path: &Path,
    ) -> Result<File, DevError> {
        let spelled = self.spell_call_path(path)?;
        let declared = [Resource::new(&spelled, Access::Read, Disposition::Reserve)];
        let _tx = self.admit_declared(console, &declared)?;
        self.open_admitted(path, &spelled)
    }

    /// Replace the output at `path` (`write()`) with `contents`, admitted as
    /// a call writing it would be. Fill a fresh file through `out/`'s held
    /// descriptor, then rename it over the output. A directory is refused,
    /// and links at the output name only lose that name.
    pub(crate) fn write_file(
        &mut self,
        console: &ConsoleSession,
        path: &Path,
        contents: &[u8],
    ) -> Result<(), DevError> {
        let name = match self.place(path) {
            Some((Area::Out, name)) => name,
            _ => {
                return Err(DevError::Config(format!(
                    "{} is not an output of this iteration: only an output's file is written",
                    crate::output::path(path)
                )));
            }
        };
        let target = spell(path)?
            .replacing_entry(path)
            .map_err(|e| DevError::io_at("cannot inspect iteration output", path, e))?;
        let lease = self.claim_declared(
            console,
            vec![Resource::new(&target, Access::Write, Disposition::Reserve)],
        )?;
        let area = self.verified(Area::Out)?;
        let failed = |e: io::Error| DevError::io_at("cannot write iteration file", path, e);
        let stage = staging_name(name).map_err(failed)?;
        let mut made = area
            .create(console, stage, libc::O_WRONLY)
            .map_err(failed)?;
        io::Write::write_all(&mut made.file, contents).map_err(failed)?;
        self.verified(Area::Out)?;
        match made.publish(name) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EISDIR) => {
                return Err(DevError::Config(format!(
                    "{} is a directory: write() writes a file",
                    crate::output::path(path)
                )));
            }
            Err(e) => return Err(failed(e)),
        }
        // Rename committed the new bytes. A later inspection failure
        // cannot restore the old entry, so leave the published file in place.
        made.rollback.keep = true;
        self.verified(Area::Out)?;
        made.verify()?;
        lease.release(console)?;
        Ok(())
    }

    /// Where `path` sits in the iteration directory, if it is one entry of
    /// an area: the handles carry exactly the paths brokkr made.
    fn place<'p>(&self, path: &'p Path) -> Option<(Area, &'p str)> {
        let name = path.file_name()?.to_str()?;
        let parent = path.parent()?;
        Area::ALL
            .into_iter()
            .find(|area| parent == self.dir.join(area.name()))
            .map(|area| (area, name))
    }

    /// Open `path` for reading, as admitted by `spelled`: an entry of the
    /// iteration through its area's held descriptor (a spool only as the
    /// inode it was made as), anything else by walking its resolved form
    /// without following a link, so a link substituted since the admission
    /// fails the open. Displacement is detected, not prevented: what a
    /// child does to the namespace meanwhile can only make the open fail.
    fn open_admitted(&self, path: &Path, spelled: &Spelled) -> Result<File, DevError> {
        match self.place(path) {
            Some((Area::Scratch, _)) => Err(DevError::Config(format!(
                "{} is a scratch directory, not a file",
                crate::output::path(path)
            ))),
            Some((area, name)) => {
                let dir = self.verified(area)?;
                let (file, identity) = open_regular(path, |flags| open_at(&dir.file, name, flags))?;
                if area.spools() {
                    self.check_spool(path, identity)?;
                }
                // After the open too: an area moved since it was verified
                // makes the advertised path name something else.
                self.verified(area)?;
                verify_name(path, identity, "the file brokkr opened there")?;
                Ok(file)
            }
            None => open_resolved_input(path, spelled),
        }
    }

    /// Fail unless `file`, opened at the spool path `path`, is the spool
    /// this iteration made there.
    fn check_spool(&self, path: &Path, identity: (u64, u64)) -> Result<(), DevError> {
        let pinned = self.spools.iter().find(|s| s.path == path).ok_or_else(|| {
            DevError::Config(format!(
                "{} is no spool of this iteration",
                crate::output::path(path)
            ))
        })?;
        if identity == identity_of(&pinned.file.metadata()?) {
            Ok(())
        } else {
            Err(DevError::Config(format!(
                "{} is no longer the spool its call wrote: something replaced it",
                crate::output::path(path)
            )))
        }
    }

    /// Release the owner lease. The directory goes once no borrow of it is
    /// held; a held one keeps it, which is this call's error, and a later
    /// scan reclaims it.
    pub(crate) fn release(mut self, console: &ConsoleSession) -> Result<(), DevError> {
        self.release_lease(console)
    }

    fn release_lease(&mut self, console: &ConsoleSession) -> Result<(), DevError> {
        let Some(lease) = self.lease.take() else {
            return Ok(());
        };
        lease
            .release(console)
            .map_err(|e| io_error("the iteration could not release its lease", e))
    }

    /// Close this process's own descriptor without releasing, as a brokkr
    /// that died would.
    #[cfg(test)]
    pub(crate) fn abandon_for_test(mut self) {
        if let Some(mut lease) = self.lease.take() {
            lease.close_own_for_test();
        }
    }

    fn spell_call_path(&self, path: &Path) -> Result<Spelled, DevError> {
        match self.pinned_inputs.get(path) {
            Some(pinned) => {
                // A child receives a pathname. Refuse a stale name before
                // handing it out. Reads brokkr performs use the held inode.
                pinned
                    .verify(path)
                    .map_err(|e| DevError::io_at("cannot use bound input", path, e))?;
                Ok(pinned.clone())
            }
            None => spell(path),
        }
    }

    /// Check the read-only veto, authority and conflicts while holding the
    /// transaction. The caller can publish a borrow using this authority.
    fn admit_declared(
        &self,
        console: &ConsoleSession,
        declared: &[Resource],
    ) -> Result<Transaction<'static>, DevError> {
        let store = iteration_store()?;
        let (tx, mut scan) = store
            .transaction()
            .and_then(|tx| tx.scan(console))
            .map_err(|e| io_error("cannot admit iteration resources", e))?;
        let owner = self.owner()?;
        authorize(owner.resources(), &self.inputs, &self.spools, declared)?;
        scan.reservations.retain(|r| r.id != owner.id());
        match conflict(&scan, declared) {
            Some(why) => Err(DevError::Config(why)),
            None => Ok(tx),
        }
    }

    fn owner(&self) -> Result<&Lease, DevError> {
        self.lease
            .as_ref()
            .ok_or_else(|| DevError::Internal("an admission on a released iteration".into()))
    }

    fn claim_declared(
        &self,
        console: &ConsoleSession,
        declared: Vec<Resource>,
    ) -> Result<Lease, DevError> {
        self.admit_declared(console, &declared)?
            .create_borrow(console, declared, self.owner()?)
            .map_err(|e| io_error("cannot create a borrow lease", e))
    }

    /// The area's descriptor, once the iteration directory and the area are
    /// still where their paths say: a displaced one fails the creation.
    fn verified(&self, area: Area) -> Result<&AreaDir, DevError> {
        let dir = self
            .areas
            .iter()
            .find(|a| a.area == area)
            .ok_or_else(|| DevError::Internal(format!("no {} area", area.name())))?;
        for (path, identity) in [(&self.dir, self.identity), (&dir.path, dir.identity)] {
            verify_name(path, identity, "the directory this iteration made")?;
        }
        Ok(dir)
    }
}

impl Drop for Iteration {
    fn drop(&mut self) {
        let console = &self.console.clone();
        if let Err(e) = self.release_lease(console) {
            console.warn(&e.to_string());
        }
    }
}

/// One admitted call. Release it with [`Call::finish`] once its child has
/// been reaped (or never spawned).
#[derive(Debug)]
pub(crate) struct Call {
    console: ConsoleSession,
    lease: Option<Lease>,
    spool: Option<Spool>,
    stderr: Option<Spool>,
    stdin: Option<File>,
    report: Option<PathBuf>,
    work: File,
    work_path: PathBuf,
}

impl Call {
    pub(crate) fn work_path(&self) -> &Path {
        &self.work_path
    }

    /// The pinned directory used by the child before exec, and by brokkr
    /// when making its FIFO. Keep the borrow and descriptor through spawn.
    pub(crate) fn pinned_work_path(&self) -> PathBuf {
        descriptor_path(&self.work)
    }

    /// A descriptor on the spool for the child's stderr.
    pub(crate) fn stderr(&self) -> io::Result<File> {
        match &self.stderr {
            Some(spool) => spool.file.try_clone(),
            None => Err(io::Error::other("the call's stderr spool was taken")),
        }
    }

    /// The stderr spool, kept by the caller apart from the call so it can be
    /// read whether or not the release succeeds. Take it after
    /// [`stderr`](Self::stderr) gave the child its descriptor.
    pub(crate) fn take_stderr_spool(&mut self) -> Option<Spool> {
        self.stderr.take()
    }

    /// The call's hotpath report path under `profile/`, when it asked for
    /// one: read it back with [`Iteration::open_file`] once the call is
    /// finished.
    pub(crate) fn report(&self) -> Option<&Path> {
        self.report.as_deref()
    }

    /// The child's stdin, opened at admission; `None` when the call has none
    /// (or it was taken already).
    pub(crate) fn take_stdin(&mut self) -> Option<File> {
        self.stdin.take()
    }

    /// A descriptor on the spool for the child's stdout.
    pub(crate) fn stdout(&self) -> io::Result<File> {
        match &self.spool {
            Some(spool) => spool.file.try_clone(),
            None => Err(io::Error::other("the call is finished")),
        }
    }

    /// Release the borrow. Its spool comes back only when no process holds
    /// the borrow any more: a borrow still held after the release window is
    /// this call's error, stays a live reservation and pins the iteration.
    pub(crate) fn finish(self, console: &ConsoleSession) -> Result<Spool, DevError> {
        self.finish_observed(console, &mut || {})
    }

    /// [`finish`](Self::finish), calling `wait` while the release window
    /// waits for the borrow's last holder: a descendant still writing to
    /// something brokkr drains (the call's marker FIFO) is never left blocked
    /// on it until the window closes.
    pub(crate) fn finish_observed(
        mut self,
        console: &ConsoleSession,
        wait: &mut dyn FnMut(),
    ) -> Result<Spool, DevError> {
        self.release(console, wait)?;
        self.spool
            .take()
            .ok_or_else(|| DevError::Internal("a call finished twice".into()))
    }

    fn release(
        &mut self,
        console: &ConsoleSession,
        wait: &mut dyn FnMut(),
    ) -> Result<(), DevError> {
        let Some(lease) = self.lease.take() else {
            return Ok(());
        };
        lease
            .release_with(console, wait)
            .map_err(|e| io_error("the call could not release its borrow", e))
    }

    /// Close this process's own descriptor without releasing, as a brokkr
    /// that died would.
    #[cfg(test)]
    pub(crate) fn abandon_for_test(mut self) {
        if let Some(mut lease) = self.lease.take() {
            lease.close_own_for_test();
        }
    }
}

impl SpawnLease for Call {
    fn child_fd(&self) -> Option<BorrowedFd<'_>> {
        self.lease.as_ref().and_then(Lease::fd)
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let console = &self.console.clone();
        if let Err(e) = self.release(console, &mut || {}) {
            console.warn(&e.to_string());
        }
    }
}

/// A finished call's stdout, in full in its spool file.
#[derive(Debug)]
pub(crate) struct Spool {
    path: PathBuf,
    file: File,
}

/// The start of a spool and whether there was more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Preview {
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
}

fn preview_size(size: u64, limit: usize) -> usize {
    usize::try_from(size).unwrap_or(usize::MAX).min(limit)
}

fn tail_start(size: u64, take: usize) -> u64 {
    size - u64::try_from(take).unwrap_or(size)
}

impl Preview {
    fn new(bytes: Vec<u8>, size: u64) -> Self {
        Self {
            truncated: (bytes.len() as u64) < size,
            bytes,
        }
    }

    pub(crate) fn from_bytes(bytes: &[u8], limit: usize) -> Self {
        let size = bytes.len() as u64;
        Self::new(bytes[..preview_size(size, limit)].to_vec(), size)
    }

    pub(crate) fn tail_bytes(bytes: &[u8], limit: usize) -> Vec<u8> {
        let size = bytes.len() as u64;
        let take = preview_size(size, limit);
        bytes[usize::try_from(tail_start(size, take)).unwrap_or(0)..].to_vec()
    }
}

impl Spool {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The spool's size now, through its own descriptor.
    pub(crate) fn size(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    /// The first `limit` bytes, read through the spool's own descriptor
    /// (never the path, which a child may have replaced). The truncated flag
    /// reports bytes outside the preview's range. An incomplete read of
    /// that range is an error.
    pub(crate) fn preview(&self, limit: usize) -> io::Result<Preview> {
        self.preview_at(limit, self.size()?)
    }

    /// Read the head at a size already observed for this spool's tail.
    pub(crate) fn preview_at(&self, limit: usize, size: u64) -> io::Result<Preview> {
        let take = preview_size(size, limit);
        let bytes = self.read_range(0, take, size)?;
        Ok(Preview::new(bytes, size))
    }

    /// The last `limit` bytes as of one observation of the spool's size,
    /// read through its own descriptor. A writer that only appends gives a
    /// coherent snapshot; a file that shrank before the range was read is an
    /// error, never a shorter tail passed off as the end.
    pub(crate) fn tail(&self, limit: usize) -> io::Result<Tail> {
        let size = self.size()?;
        let take = preview_size(size, limit);
        let start = tail_start(size, take);
        let bytes = self.read_range(start, take, size)?;
        Ok(Tail {
            bytes,
            size,
            cut: start > 0,
        })
    }

    fn read_range(&self, start: u64, take: usize, size: u64) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; take];
        self.file.read_exact_at(&mut bytes, start).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                io::Error::new(
                    e.kind(),
                    format!("the spool shrank while reading a range of its observed {size} bytes"),
                )
            } else {
                e
            }
        })?;
        Ok(bytes)
    }
}

/// The end of a spool as observed once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tail {
    pub(crate) bytes: Vec<u8>,
    /// The size observed.
    pub(crate) size: u64,
    /// Whether bytes before the tail were not read.
    pub(crate) cut: bool,
}

/// Exercise preflight's regular-file check in fixtures without a run hold.
#[cfg(test)]
pub(crate) fn open_input(path: &Path) -> Result<File, DevError> {
    open_resolved_input(path, &spell(path)?)
}

fn open_resolved_input(path: &Path, spelled: &Spelled) -> Result<File, DevError> {
    spelled
        .open_regular()
        .map_err(|e| DevError::io_at("cannot open iteration input", path, e))
}

fn open_regular(
    path: &Path,
    open: impl FnOnce(libc::c_int) -> io::Result<File>,
) -> Result<(File, (u64, u64)), DevError> {
    let failed = |e: io::Error| {
        if e.raw_os_error() == Some(libc::ELOOP) {
            DevError::Config(format!(
                "{} is a link, which brokkr does not follow",
                crate::output::path(path)
            ))
        } else {
            DevError::io_at("cannot open iteration input", path, e)
        }
    };
    let file = open(libc::O_RDONLY | libc::O_NONBLOCK).map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() {
        return Err(DevError::Config(format!(
            "{} is not a regular file",
            crate::output::path(path)
        )));
    }
    Ok((file, identity_of(&meta)))
}

fn iteration_store() -> Result<&'static super::store::Store, DevError> {
    super::store().ok_or_else(|| {
        DevError::Config("$HOME is not set: the launch lease store has nowhere to live".into())
    })
}

/// Use one spelling for the stdin's declaration and its admitted open.
fn verify_stdin(path: &Path, resources: &[(PathBuf, Access)]) -> Result<(), DevError> {
    if !resources
        .iter()
        .any(|(p, access)| p == path && *access == Access::Read)
    {
        return Err(DevError::Internal(format!(
            "stdin {} is not declared read by its call",
            crate::output::path(path)
        )));
    }
    Ok(())
}

/// Spell an absolute path.
fn spell(path: &Path) -> Result<Spelled, DevError> {
    if !path.is_absolute() {
        return Err(DevError::Internal(format!(
            "an iteration resource must be absolute: {}",
            crate::output::path(path)
        )));
    }
    Spelled::of(path, Path::new("/"))
        .map_err(|e| DevError::io_at("cannot resolve iteration path", path, e))
}

/// A call's declared resources against its owner's: no write overlapping an
/// input (as the owner recorded it, and as the caller's spelling resolves
/// now) or a spool, and every resource, as it resolves now, inside an owner
/// resource that allows its access.
fn authorize(
    owner: &[Resource],
    inputs: &[PathBuf],
    spools: &[PinnedSpool],
    declared: &[Resource],
) -> Result<(), DevError> {
    let mut read_only: Vec<(Spelled, &Path)> = Vec::new();
    for input in owner.iter().filter(|r| r.access == Access::Read) {
        read_only.push((input.spelled(), &input.lexical));
    }
    // As the caller spelled them, resolved now: an input that cannot be
    // resolved refuses the admission rather than weaken the veto.
    for input in inputs {
        read_only.push((spell(input)?, input));
    }
    // A child can move the inode and leave a different file at its name.
    let mut pinned = std::collections::BTreeMap::new();
    for spool in spools {
        read_only.push((spell(&spool.path)?, &spool.path));
        pinned.insert(identity_of(&spool.file.metadata()?), &spool.path);
    }
    for resource in declared {
        let spelled = resource.spelled();
        if resource.access == Access::Write
            && let Some(what) = spelled.existing_inode().and_then(|id| pinned.get(&id))
        {
            return Err(DevError::Config(format!(
                "a call may not write {}: the spool {} is read-only for the run",
                crate::output::path(&resource.lexical),
                crate::output::path(what)
            )));
        }
        if resource.access == Access::Write
            && let Some((_, what)) = read_only.iter().find(|(r, _)| r.overlaps(&spelled))
        {
            return Err(DevError::Config(format!(
                "a call may not write {}: it overlaps {}, which is read-only for the run",
                crate::output::path(&resource.lexical),
                crate::output::path(what)
            )));
        }
        let authorized = owner.iter().any(|o| {
            (o.access == Access::Write || resource.access == Access::Read)
                && o.spelled().contains_resolved(&spelled)
        });
        if !authorized {
            return Err(DevError::Config(format!(
                "{} ({}) is not within what the iteration holds for {}",
                crate::output::path(&resource.lexical),
                crate::output::path(&resource.resolved),
                match resource.access {
                    Access::Read => "reading",
                    Access::Write => "writing",
                }
            )));
        }
    }
    Ok(())
}

/// Open the just-made iteration directory without following a link, check
/// it is the one the lease recorded, and make its areas inside it.
fn lay_out(dir: &Path, identity: (u64, u64)) -> io::Result<Vec<AreaDir>> {
    let root = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    if identity_of(&root.metadata()?) != identity {
        return Err(io::Error::other("it was replaced before it was laid out"));
    }
    let mut areas = Vec::new();
    for area in Area::ALL {
        mkdir_at(&root, area.name())?;
        let file = open_dir_at(&root, area.name())?;
        let identity = identity_of(&file.metadata()?);
        areas.push(AreaDir {
            area,
            path: dir.join(area.name()),
            file,
            identity,
        });
    }
    root.sync_all()?;
    Ok(areas)
}

/// Compare the final entry without following a link. Only a successful
/// inspection of a different inode establishes replacement.
fn verify_name(path: &Path, identity: (u64, u64), expected: &str) -> Result<(), DevError> {
    let found =
        std::fs::symlink_metadata(path).map_err(|e| DevError::io_at("cannot inspect", path, e))?;
    if identity_of(&found) == identity {
        Ok(())
    } else {
        Err(DevError::Config(format!(
            "{} no longer names {expected}: something replaced it",
            crate::output::path(path)
        )))
    }
}

/// Independent of the destination's length so any supported output or
/// scratch name can be published. Creation is exclusive at the staging name.
fn staging_name(target: &str) -> io::Result<String> {
    let id = brokkr_lock::RunToken::try_mint()?;
    let name = format!(".brokkr-stage-{}", id.as_str());
    Ok(if name == target {
        format!("{name}-")
    } else {
        name
    })
}

fn c_name(name: impl AsRef<OsStr>) -> io::Result<CString> {
    CString::new(name.as_ref().as_bytes()).map_err(io::Error::other)
}

fn mkdir_at(parent: &File, name: impl AsRef<OsStr>) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: an open directory descriptor and a valid C string for the
    // call's duration.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `openat` below `parent`, never following a link in `name`.
fn open_at(parent: &File, name: impl AsRef<OsStr>, flags: libc::c_int) -> io::Result<File> {
    let name = c_name(name)?;
    let mode: libc::c_uint = 0o600;
    // SAFETY: as for `mkdir_at`; the returned descriptor is owned here.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_dir_at(parent: &File, name: impl AsRef<OsStr>) -> io::Result<File> {
    open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)
}
