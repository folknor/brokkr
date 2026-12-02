//! Admission and release of a preflight child's lease, and handoff of the
//! descriptor a child inherits.
//!
//! The spawn choke point (`process::spawn`) makes a lease descriptor
//! inheritable for one child. [`ReadHold`] reserves a run's inputs for
//! reading with no child. Iterations also use the private-directory helper.

use crate::output::ConsoleSession;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};

use super::paths::Spelled;
use super::store::{Access, Disposition, Lease, Resource, descriptor_path};
use crate::error::DevError;
use crate::process::spawn::SpawnLease;

/// The spelling in stored typed benchmark `cli_args`. The history migration
/// and the legacy launch fixtures both use it.
pub(crate) const PRIVATE_DIR_PLACEHOLDER: &str = "@brokkr-private-dir@";

/// The private directory's name prefix; a 128-bit random token follows.
pub(super) const PRIVATE_DIR_PREFIX: &str = ".brokkr-launch-";

/// Admission for preflight children. The resource declarations are fixtures
/// for conflict checks and recovery of leases with private resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchSpec {
    #[cfg(test)]
    cwd: PathBuf,
    #[cfg(test)]
    reads: Vec<PathBuf>,
    #[cfg(test)]
    writes: Vec<PathBuf>,
    #[cfg(test)]
    private_in: Option<PathBuf>,
}

impl LaunchSpec {
    /// Admit a child with no declared resources. Still scan under the gate
    /// to reclaim free leases and refuse when a lease cannot be established.
    pub(crate) fn admit_child(console: &ConsoleSession) -> Result<Launched, DevError> {
        let store = super::store().ok_or_else(|| {
            DevError::Config("$HOME is not set: the launch lease store has nowhere to live".into())
        })?;
        let (tx, scan) = store
            .transaction()
            .and_then(|tx| tx.scan(console))
            .map_err(|e| io_error("cannot admit a launch", e))?;
        refuse_conflicts(&scan, &[])?;
        let lease = tx
            .create(console, Vec::new())
            .map_err(|e| io_error("cannot create a launch lease", e))?;
        Ok(Launched {
            console: console.clone(),
            #[cfg(test)]
            args: Vec::new(),
            lease: Some(lease),
        })
    }

    /// `reads` and `writes` relative to `cwd`, the directory the child runs
    /// in. `private_in`: the directory the private directory is made in, when
    /// the argv carries [`PRIVATE_DIR_PLACEHOLDER`].
    #[cfg(test)]
    pub(crate) fn new(
        cwd: PathBuf,
        reads: Vec<PathBuf>,
        writes: Vec<PathBuf>,
        private_in: Option<PathBuf>,
    ) -> Self {
        Self {
            cwd,
            reads,
            writes,
            private_in,
        }
    }

    /// Admit one launch with `args` in `cwd`. Refuse when an existing
    /// reservation conflicts, then make the lease and private directory.
    /// The launcher adds fresh `disposable` paths, such as a profiler
    /// report, to the lease. The child writes them and the lease's release
    /// or a later scan removes them along with the private directory.
    #[cfg(test)]
    pub(crate) fn launch(
        &self,
        console: &ConsoleSession,
        args: &[String],
        cwd: &Path,
        disposable: &[PathBuf],
    ) -> Result<Launched, DevError> {
        if cwd != self.cwd {
            return Err(DevError::Internal(format!(
                "a launch declared for {} was run in {}",
                crate::output::path(&self.cwd),
                crate::output::path(cwd)
            )));
        }
        let store = super::store().ok_or_else(|| {
            DevError::Config("$HOME is not set: the launch lease store has nowhere to live".into())
        })?;
        let (tx, scan) = store
            .transaction()
            .and_then(|tx| tx.scan(console))
            .map_err(|e| io_error("cannot admit a launch", e))?;
        let spell = |path: &Path| {
            Spelled::of(path, &self.cwd)
                .map_err(|e| DevError::io_at("cannot resolve launch path", path, e))
        };
        let mut resources: Vec<Resource> = Vec::new();
        for (path, access) in self
            .reads
            .iter()
            .map(|p| (p, Access::Read))
            .chain(self.writes.iter().map(|p| (p, Access::Write)))
        {
            resources.push(Resource::new(&spell(path)?, access, Disposition::Reserve));
        }
        let first_disposable = resources.len();
        for path in disposable {
            resources.push(Resource::new(
                &spell(path)?,
                Access::Write,
                Disposition::Reserve,
            ));
        }
        let private = match &self.private_in {
            Some(location) => {
                check_placement(location, &self.writes, &self.cwd)?;
                let token = brokkr_lock::RunToken::mint().ok_or_else(|| {
                    DevError::Internal("no entropy for a private directory name".into())
                })?;
                let dir = location.join(format!("{PRIVATE_DIR_PREFIX}{}", token.as_str()));
                // Its argv spelling first: nothing after the lease exists may
                // fail without releasing it.
                let spelled = crate::utf8_path::path_string(&dir)?;
                let proposal = spell(&dir)?;
                resources.push(Resource::private_directory(&proposal));
                Some((dir, spelled, proposal))
            }
            None => None,
        };
        refuse_conflicts(&scan, &resources)?;
        let mut lease = tx
            .create(console, resources)
            .map_err(|e| io_error("cannot create a launch lease", e))?;
        drop(tx);
        for (offset, path) in disposable.iter().enumerate() {
            if let Err(e) = lease.claim_disposable(first_disposable + offset) {
                if let Err(error) = lease.release(console) {
                    console.warn(&format!(
                        "the failed launch could not release its lease: {error}"
                    ));
                }
                return Err(DevError::io_at(
                    "cannot create the disposable file",
                    path,
                    e,
                ));
            }
        }
        if let Some((dir, _, proposal)) = &private {
            lease = make_private_dir(console, lease, dir, proposal)?.0;
        }
        let args = match &private {
            Some((_, dir, _)) => args
                .iter()
                .map(|a| {
                    if a == PRIVATE_DIR_PLACEHOLDER {
                        dir.clone()
                    } else {
                        a.clone()
                    }
                })
                .collect(),
            None => args.to_vec(),
        };
        Ok(Launched {
            console: console.clone(),
            args,
            lease: Some(lease),
        })
    }
}

/// One admitted launch. The spawn takes ownership and returns it with the
/// child, or with the spawn error. Release it after reaping the child or
/// after a failure to start.
#[derive(Debug)]
pub(crate) struct Launched {
    console: ConsoleSession,
    #[cfg(test)]
    pub(crate) args: Vec<String>,
    lease: Option<Lease>,
}

impl Launched {
    /// Close this process's own descriptor on the lease, as a test of what
    /// the child's inherited one holds alone.
    #[cfg(test)]
    pub(crate) fn close_own_hold_for_test(&mut self) {
        if let Some(lease) = self.lease.as_mut() {
            lease.close_own_for_test();
        }
    }

    /// Release the lease. A lease another process still holds is kept as a
    /// live reservation and is this launch's error.
    pub(crate) fn finish(mut self, console: &ConsoleSession) -> Result<(), DevError> {
        self.release(console)
    }

    fn release(&mut self, console: &ConsoleSession) -> Result<(), DevError> {
        let Some(lease) = self.lease.take() else {
            return Ok(());
        };
        lease
            .release(console)
            .map_err(|e| io_error("the launch could not release its lease", e))
    }
}

impl SpawnLease for Launched {
    fn child_fd(&self) -> Option<BorrowedFd<'_>> {
        self.lease.as_ref().and_then(Lease::fd)
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        let console = &self.console.clone();
        if let Err(e) = self.release(console) {
            console.warn(&e.to_string());
        }
    }
}

/// Establish ownership of the proposed directory, then advertise it. On
/// failure, release the lease using the last ownership state it reached.
pub(super) fn make_private_dir(
    console: &ConsoleSession,
    mut lease: Lease,
    dir: &Path,
    proposal: &Spelled,
) -> Result<(Lease, (u64, u64)), DevError> {
    match lease.create_private_directory(dir, proposal) {
        Ok(identity) => Ok((lease, identity)),
        Err(e) => {
            if let Err(error) = lease.release(console) {
                console.warn(&format!(
                    "the failed launch could not release its lease: {error}"
                ));
            }
            Err(DevError::io_at(
                "cannot create the private directory",
                dir,
                e,
            ))
        }
    }
}

pub(super) fn io_error(action: &str, source: io::Error) -> DevError {
    DevError::io_during(action.to_owned(), source)
}

/// Refuse when any reservation's resource overlaps one of `ours` and either
/// side writes it. Unknown leases refuse outright.
fn refuse_conflicts(scan: &super::store::Scan, ours: &[Resource]) -> Result<(), DevError> {
    match conflict(scan, ours) {
        Some(why) => Err(DevError::Config(why)),
        None => Ok(()),
    }
}

pub(super) fn conflict(scan: &super::store::Scan, ours: &[Resource]) -> Option<String> {
    if let Some((id, why)) = scan.blocking_unknown() {
        return Some(format!(
            "lease {id} in the launch lease store cannot be established ({why}); nothing is \
             admitted until it is resolved"
        ));
    }
    for reservation in &scan.reservations {
        for theirs in &reservation.resources {
            for mine in ours {
                if (theirs.access == Access::Write || mine.access == Access::Write)
                    && theirs.spelled().overlaps(&mine.spelled())
                {
                    return Some(format!(
                        "{} overlaps {} of lease {}, still {}",
                        crate::output::path(&mine.lexical),
                        crate::output::path(&theirs.lexical),
                        reservation.id,
                        if reservation.retained.is_some() {
                            "kept after a failed cleanup"
                        } else {
                            "held"
                        },
                    ));
                }
            }
        }
    }
    None
}

/// A read reservation this process holds with no child: a script-bench run's
/// bound inputs, from before their preflight digests until the run ends, so
/// no other lease writes them between the hash and the last iteration
/// (`reference/bench-resources.md`, The run's inputs). Never lent: a crash
/// leaves it free and a scan reclaims it, while each iteration's owner lease
/// records the same inputs and is pinned by any borrow still running.
#[derive(Debug)]
pub(crate) struct ReadHold {
    console: ConsoleSession,
    lease: Option<Lease>,
    inputs: BTreeMap<PathBuf, Spelled>,
}

impl ReadHold {
    pub(super) fn spelled(&self, path: &Path) -> Result<&Spelled, DevError> {
        self.inputs.get(path).ok_or_else(|| {
            DevError::Internal(format!(
                "{} was not pinned by the input reservation",
                crate::output::path(path)
            ))
        })
    }

    /// Use the held object for the digest, including a tree's root.
    pub(crate) fn digest_path(&self, path: &Path) -> Result<PathBuf, DevError> {
        let file = self
            .spelled(path)?
            .pin()
            .map_err(|e| DevError::io_at("cannot inspect bound input", path, e))?;
        Ok(descriptor_path(file))
    }

    pub(crate) fn open(&self, path: &Path) -> Result<File, DevError> {
        self.spelled(path)?
            .open_regular()
            .map_err(|e| DevError::io_at("cannot open bound input", path, e))
    }
}

/// Reserve paths and pin each input before its digest or any preflight read.
pub(crate) fn hold_reads(
    console: &ConsoleSession,
    paths: &[PathBuf],
    base: &Path,
) -> Result<ReadHold, DevError> {
    let store = super::store().ok_or_else(|| {
        DevError::Config("$HOME is not set: the launch lease store has nowhere to live".into())
    })?;
    let (tx, scan) = store
        .transaction()
        .and_then(|tx| tx.scan(console))
        .map_err(|e| io_error("cannot reserve the inputs", e))?;
    let mut inputs = BTreeMap::new();
    let mut resources = Vec::new();
    for path in paths {
        let spelled = Spelled::of(path, base)
            .and_then(|spelled| {
                spelled.verify(&base.join(path))?;
                Ok(spelled)
            })
            .map_err(|e| DevError::io_at("cannot resolve bound input", path, e))?;
        resources.push(Resource::new(&spelled, Access::Read, Disposition::Reserve));
        inputs.insert(path.clone(), spelled);
    }
    refuse_conflicts(&scan, &resources)?;
    let lease = tx
        .create(console, resources)
        .map_err(|e| io_error("cannot create the input reservation", e))?;
    Ok(ReadHold {
        console: console.clone(),
        lease: Some(lease),
        inputs,
    })
}

impl Drop for ReadHold {
    fn drop(&mut self) {
        let console = &self.console.clone();
        let Some(lease) = self.lease.take() else {
            return;
        };
        if let Err(e) = lease.release(console) {
            console.warn(&format!(
                "a bench run could not release its input reservation: {e}"
            ));
        }
    }
}

/// The private directory's location must exist and sit on the same mount as
/// every output's directory, or a rename from it could not publish.
#[cfg(test)]
fn check_placement(location: &Path, writes: &[PathBuf], cwd: &Path) -> Result<(), DevError> {
    let here = mount_identity(location, cwd)
        .map_err(|e| DevError::io_at("cannot place a private directory in", location, e))?;
    for output in writes {
        let absolute = cwd.join(output);
        let Some(parent) = absolute.parent() else {
            continue;
        };
        let there = mount_identity(parent, cwd)
            .map_err(|e| DevError::io_at("cannot inspect the output directory", parent, e))?;
        if here != there {
            return Err(DevError::Config(format!(
                "output {} is on another mount than {}, where its private directory would go; \
                 publication uses rename, so one launch cannot write across mounts",
                crate::output::path(output),
                crate::output::path(location)
            )));
        }
    }
    Ok(())
}

/// An actual mount ID is required for rename eligibility, since bind
/// mounts can have equal device IDs and still reject a cross-mount rename.
#[cfg(test)]
fn mount_identity(path: &Path, base: &Path) -> io::Result<crate::host::storage::MountId> {
    let spelled = Spelled::of(path, base)?;
    let file = spelled.pin()?;
    if !file.metadata()?.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    crate::host::storage::mount_id(file)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_retargeted_input_keeps_its_digest_and_refuses_iteration_admission() {
        use std::io::Read as _;
        let console = &crate::output::ConsoleSession::new();
        let _process = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "pinned-input");
        let input = root.join("input");
        std::fs::write(root.join("before"), b"before").unwrap();
        std::fs::write(root.join("after"), b"after").unwrap();
        std::os::unix::fs::symlink("before", &input).unwrap();
        let inputs = std::slice::from_ref(&input);
        let held = hold_reads(console, inputs, &root).unwrap();
        let expected = crate::preflight::digest::compute_file_digest(&input).unwrap();

        std::fs::remove_file(&input).unwrap();
        std::os::unix::fs::symlink("after", &input).unwrap();
        let digest_path = held.digest_path(&input).unwrap();
        assert_eq!(
            crate::preflight::digest::compute_file_digest(&digest_path).unwrap(),
            expected
        );
        let mut contents = Vec::new();
        held.open(&input)
            .unwrap()
            .read_to_end(&mut contents)
            .unwrap();
        assert_eq!(contents, b"before");
        let refused =
            super::super::Iteration::admit_with_inputs(console, &root, inputs, Some(&held))
                .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("no longer names the admitted input")
        );
    }

    /// The full cycle against a real child spawned through the choke point
    /// (`process::spawn::spawn_reserved_for_test`). The lease substitutes
    /// its private directory. Once the parent closes its descriptor, the
    /// child keeps a conflicting launch from starting. Release after the
    /// child exits removes the directory.
    #[test]
    fn a_launch_lends_its_lease_to_the_child_and_releases_after_it() {
        let console = &crate::output::ConsoleSession::new();
        let _serial = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "launch-cycle");
        let out = root.join("out.pbf");
        let spec = LaunchSpec::new(
            root.clone(),
            Vec::new(),
            vec![out.clone()],
            Some(root.clone()),
        );
        let program = Path::new("/bin/sh");
        let args = vec![
            "-c".to_owned(),
            "sleep 0.5; test -d \"$1\"".to_owned(),
            "sh".to_owned(),
            PRIVATE_DIR_PLACEHOLDER.to_owned(),
        ];
        let launched = spec.launch(console, &args, &root, &[]).unwrap();
        let dir = PathBuf::from(&launched.args[3]);
        assert!(dir.starts_with(&root) && dir.is_dir(), "{}", dir.display());
        let mut cmd = std::process::Command::new(program);
        cmd.args(&launched.args);
        let child = crate::process::spawn::spawn_reserved_for_test(console, cmd, launched).unwrap();
        let (mut child, mut launched) = child.into_parts_for_test();
        launched.close_own_hold_for_test();

        let rival = LaunchSpec::new(root.clone(), vec![out.clone()], Vec::new(), None);
        assert!(
            rival.launch(console, &[], &root, &[]).is_err(),
            "the child's inherited descriptor alone keeps the lease held"
        );

        assert!(
            child.wait().unwrap().success(),
            "the child saw its private directory"
        );
        launched.finish(console).unwrap();
        assert!(!dir.exists(), "released after the child exited");
        assert!(
            rival
                .launch(console, &[], &root, &[])
                .unwrap()
                .finish(console)
                .is_ok()
        );
    }

    /// A disposable file the launcher names is reserved while the launch
    /// lives and removed with its lease.
    #[test]
    fn disposable_files_are_reserved_then_removed_with_the_launch() {
        let console = &crate::output::ConsoleSession::new();
        let _serial = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::SCRATCH.dir("reservations", "launch-extra");
        let report = root.join("report.json");
        let spec = LaunchSpec::new(root.clone(), Vec::new(), Vec::new(), None);
        let launched = spec
            .launch(console, &[], &root, std::slice::from_ref(&report))
            .unwrap();
        std::fs::write(&report, b"{}").unwrap();
        let err = super::super::guard::remove_file(console, &report).unwrap_err();
        assert!(super::super::guard::is_refusal(&err), "{err}");
        launched.finish(console).unwrap();
        assert!(!report.exists(), "removed with the lease");
    }
}
