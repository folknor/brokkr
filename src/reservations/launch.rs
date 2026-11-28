//! Admission and release of a preflight child's lease, and handoff of the
//! descriptor a child inherits.
//!
//! The spawn choke point (`process::spawn`) makes a lease descriptor
//! inheritable for one child. [`ReadHold`] reserves a run's inputs for
//! reading with no child. Iterations also use the private-directory helper.

use std::cell::RefCell;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use super::paths::Spelled;
use super::store::{Access, Disposition, Lease, Resource};
use crate::error::DevError;

/// The spelling in stored typed benchmark `cli_args`. The history migration
/// and the legacy launch fixtures both use it.
pub(crate) const PRIVATE_DIR_PLACEHOLDER: &str = "@brokkr-private-dir@";

/// The private directory's name prefix; a 128-bit random token follows.
#[cfg(test)]
const PRIVATE_DIR_PREFIX: &str = ".brokkr-launch-";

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
    pub(crate) fn admit_child(program: &Path) -> Result<Launched, DevError> {
        let store = super::store().ok_or_else(|| {
            DevError::Config("$HOME is not set: the launch lease store has nowhere to live".into())
        })?;
        let _serial = super::serialize().map_err(|e| io_error("cannot admit a launch", e))?;
        refuse_conflicts(&store.scan(), &[])?;
        let lease = store
            .create(Vec::new())
            .map_err(|e| io_error("cannot create a launch lease", e))?;
        if let Some(fd) = lease.fd() {
            arm(fd, program);
        }
        Ok(Launched {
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

    /// Admit one launch of `program` with `args` in `cwd`: refuse when an
    /// existing reservation conflicts, make the lease and the private
    /// directory, and arm the lease descriptor for the next spawn of
    /// `program` on this thread. `disposable` are files the launcher adds to
    /// this one launch beside the argv (a profiler's report, at a fresh
    /// path): written by the child and removed with the lease, by its release
    /// or by a later scan, like the private directory.
    #[cfg(test)]
    pub(crate) fn launch(
        &self,
        program: &Path,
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
        let _serial = super::serialize().map_err(|e| io_error("cannot admit a launch", e))?;
        let scan = store.scan();
        let spell = |path: &Path| {
            Spelled::of(path, &self.cwd).map_err(|e| {
                io_error(
                    &format!("cannot resolve launch path {}", crate::output::path(path)),
                    e,
                )
            })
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
        for path in disposable {
            resources.push(Resource::new(
                &spell(path)?,
                Access::Write,
                Disposition::Private,
            ));
        }
        let private = match &self.private_in {
            Some(location) => {
                check_placement(location, &self.writes, &self.cwd)?;
                let token = crate::lockfile::RunToken::mint().ok_or_else(|| {
                    DevError::Internal("no entropy for a private directory name".into())
                })?;
                let dir = location.join(format!("{PRIVATE_DIR_PREFIX}{}", token.as_str()));
                // Its argv spelling first: nothing after the lease exists may
                // fail without releasing it.
                let spelled = crate::utf8_path::path_string(&dir)?;
                resources.push(Resource::new(
                    &spell(&dir)?,
                    Access::Write,
                    Disposition::Private,
                ));
                Some((dir, spelled))
            }
            None => None,
        };
        refuse_conflicts(&scan, &resources)?;
        let mut lease = store
            .create(resources)
            .map_err(|e| io_error("cannot create a launch lease", e))?;
        if let Some((dir, _)) = &private {
            let index = lease.resources().len() - 1;
            lease = make_private_dir(lease, index, dir)?.0;
        }
        let args = match &private {
            Some((_, dir)) => args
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
        if let Some(fd) = lease.fd() {
            arm(fd, program);
        }
        Ok(Launched {
            args,
            lease: Some(lease),
        })
    }
}

/// One admitted launch. Release it with [`Launched::finish`] once its child
/// has been reaped (or never spawned).
#[derive(Debug)]
pub(crate) struct Launched {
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
    pub(crate) fn finish(mut self) -> Result<(), DevError> {
        self.release()
    }

    fn release(&mut self) -> Result<(), DevError> {
        let Some(lease) = self.lease.take() else {
            return Ok(());
        };
        if let Some(fd) = lease.fd() {
            disarm(fd);
        }
        let _serial = super::serialize()
            .map_err(|e| io_error("the launch could not release its lease", e))?;
        lease
            .release()
            .map_err(|e| io_error("the launch could not release its lease", e))
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        if let Err(e) = self.release() {
            crate::output::warn(&e.to_string());
        }
    }
}

/// Create the private directory `dir`, which the published `lease` names as
/// its resource at `index`, and record its identity durably; the lease and
/// the identity on success. On failure the lease is released: a directory
/// that already existed is forgotten first, so the release never removes
/// what this lease did not create.
pub(super) fn make_private_dir(
    mut lease: Lease,
    index: usize,
    dir: &Path,
) -> Result<(Lease, (u64, u64)), DevError> {
    match std::fs::create_dir(dir) {
        Err(e) => {
            // Never created by this launch (an existing path among them):
            // `forget` first, so the release cannot remove it.
            let forgotten = lease.forget(index);
            let released = lease.release();
            Err(io_error(
                &format!(
                    "cannot create the private directory {}",
                    crate::output::path(dir)
                ),
                forgotten.and(released).err().unwrap_or(e),
            ))
        }
        Ok(()) => match record_private(&mut lease, index, dir) {
            Ok(identity) => Ok((lease, identity)),
            Err(e) => {
                // Created by this launch and named by its record: the release
                // removes it with the lease, or a later scan does.
                let released = lease.release();
                Err(io_error(
                    &format!(
                        "cannot record the private directory {}",
                        crate::output::path(dir)
                    ),
                    released.err().unwrap_or(e),
                ))
            }
        },
    }
}

#[allow(clippy::needless_pass_by_value)] // Called with the error a `map_err` hands over.
pub(super) fn io_error(context: &str, e: io::Error) -> DevError {
    DevError::Io(io::Error::new(e.kind(), format!("{context}: {e}")))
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
    if let Some((id, why)) = scan.unknown.first() {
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
    lease: Option<Lease>,
}

/// Reserve `paths` for reading, refused when any lease writes an overlapping
/// path or cannot be established. It fails closed: without a lease store
/// there is no reservation to stand on, so it is refused.
pub(crate) fn hold_reads(paths: &[&Path]) -> Result<ReadHold, DevError> {
    let store = super::store().ok_or_else(|| {
        DevError::Config("$HOME is not set: the launch lease store has nowhere to live".into())
    })?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let _serial = super::serialize().map_err(|e| io_error("cannot reserve the inputs", e))?;
    let scan = store.scan();
    let resources = paths
        .iter()
        .map(|path| {
            Spelled::of(path, &cwd)
                .map(|s| Resource::new(&s, Access::Read, Disposition::Reserve))
                .map_err(|e| io_error(&format!("cannot resolve {}", crate::output::path(path)), e))
        })
        .collect::<Result<Vec<_>, _>>()?;
    refuse_conflicts(&scan, &resources)?;
    Ok(ReadHold {
        lease: Some(
            store
                .create(resources)
                .map_err(|e| io_error("cannot create the input reservation", e))?,
        ),
    })
}

impl Drop for ReadHold {
    fn drop(&mut self) {
        let Some(lease) = self.lease.take() else {
            return;
        };
        // Without the critical section the lease is dropped unreleased: its
        // descriptor closes, so a later scan finds it free and reclaims it.
        let released = super::serialize().and_then(|_serial| lease.release());
        if let Err(e) = released {
            crate::output::warn(&format!(
                "a bench run could not release its input reservation: {e}"
            ));
        }
    }
}

/// The private directory's location must exist and sit on the same mount as
/// every output's directory, or a rename from it could not publish.
#[cfg(test)]
fn check_placement(location: &Path, writes: &[PathBuf], cwd: &Path) -> Result<(), DevError> {
    let here = mount_identity(location).map_err(|e| {
        io_error(
            &format!(
                "cannot place a private directory in {}",
                crate::output::path(location)
            ),
            e,
        )
    })?;
    for output in writes {
        let absolute = cwd.join(output);
        let Some(parent) = absolute.parent() else {
            continue;
        };
        let there = mount_identity(parent).map_err(|e| {
            io_error(
                &format!(
                    "cannot inspect the directory of output {}",
                    crate::output::path(output)
                ),
                e,
            )
        })?;
        if !here.same_mount(&there) {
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

/// Make the just-created private directory durable and record its identity.
fn record_private(lease: &mut Lease, index: usize, dir: &Path) -> io::Result<(u64, u64)> {
    if let Some(parent) = dir.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    let meta = std::fs::symlink_metadata(dir)?;
    let identity = (meta.dev(), meta.ino());
    lease.set_identity(index, identity)?;
    Ok(identity)
}

#[cfg(test)]
struct MountIdentity {
    dev: u64,
    mount: Option<u64>,
}

#[cfg(test)]
impl MountIdentity {
    fn same_mount(&self, other: &Self) -> bool {
        self.dev == other.dev
            && (self.mount.is_none() || other.mount.is_none() || self.mount == other.mount)
    }
}

/// The device and, where the kernel reports it, the mount id of `path`.
#[cfg(test)]
fn mount_identity(path: &Path) -> io::Result<MountIdentity> {
    use std::os::unix::ffi::OsStrExt as _;
    let meta = std::fs::metadata(path)?;
    if !meta.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            crate::output::path(path)
        )));
    }
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: a zeroed statx is a valid output buffer; the path is a valid C
    // string for the call's duration.
    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            0,
            libc::STATX_MNT_ID,
            &raw mut stx,
        )
    };
    let mount = (rc == 0 && stx.stx_mask & libc::STATX_MNT_ID != 0).then_some(stx.stx_mnt_id);
    Ok(MountIdentity {
        dev: meta.dev(),
        mount,
    })
}

// ---------------------------------------------------------------------------
// The descriptor handoff
// ---------------------------------------------------------------------------

struct Armed {
    fd: RawFd,
    program: PathBuf,
}

thread_local! {
    /// The lease descriptor the next spawn of its program on this thread
    /// inherits. Thread-local, so a spawn on another thread cannot take it.
    static ARMED: RefCell<Option<Armed>> = const { RefCell::new(None) };
}

pub(super) fn arm(fd: RawFd, program: &Path) {
    ARMED.with(|slot| {
        *slot.borrow_mut() = Some(Armed {
            fd,
            program: program.to_path_buf(),
        });
    });
}

/// Clear the slot if it still holds `fd`, a lease about to be released whose
/// child was never spawned; another lease armed since is left armed.
pub(super) fn disarm(fd: RawFd) {
    ARMED.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|armed| armed.fd == fd) {
            *slot = None;
        }
    });
}

/// The lease descriptor armed for `program`, taken: the spawn choke point
/// makes it inheritable for that one child. `None` for any other program.
pub(crate) fn take_armed(program: &std::ffi::OsStr) -> Option<RawFd> {
    ARMED.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|armed| armed.program.as_os_str() == program)
        {
            slot.take().map(|armed| armed.fd)
        } else {
            None
        }
    })
}

/// Make `fd` survive the exec of `cmd`'s child only, keeping its other
/// descriptor flags. A failure aborts that spawn.
pub(crate) fn inherit_in_child(cmd: &mut std::process::Command, fd: RawFd) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: fcntl is async-signal-safe and touches only the child's copy of
    // the descriptor table between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// The full cycle against a real child spawned through the choke point
    /// (`process::spawn::spawn`): the launch makes the private directory and
    /// substitutes it; with the parent's own descriptor closed, only the
    /// child's inherited one can keep the lease held, and a conflicting launch
    /// is refused while it runs; the release after it exits removes the
    /// directory.
    #[test]
    fn a_launch_lends_its_lease_to_the_child_and_releases_after_it() {
        let _serial = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::scratch("reservations", "launch-cycle");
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
        let mut launched = spec.launch(program, &args, &root, &[]).unwrap();
        let dir = PathBuf::from(&launched.args[3]);
        assert!(dir.starts_with(&root) && dir.is_dir(), "{}", dir.display());
        let mut cmd = std::process::Command::new(program);
        cmd.args(&launched.args);
        let mut child = crate::process::spawn::spawn(cmd, None).unwrap();
        assert!(
            take_armed(program.as_os_str()).is_none(),
            "the spawn took the descriptor"
        );
        launched.close_own_hold_for_test();

        let rival = LaunchSpec::new(root.clone(), vec![out.clone()], Vec::new(), None);
        assert!(
            rival.launch(program, &[], &root, &[]).is_err(),
            "the child's inherited descriptor alone keeps the lease held"
        );

        assert!(
            child.wait().unwrap().success(),
            "the child saw its private directory"
        );
        launched.finish().unwrap();
        assert!(!dir.exists(), "released after the child exited");
        assert!(
            rival
                .launch(program, &[], &root, &[])
                .unwrap()
                .finish()
                .is_ok()
        );
    }

    /// A disposable file the launcher names is reserved while the launch
    /// lives and removed with its lease.
    #[test]
    fn disposable_files_are_reserved_then_removed_with_the_launch() {
        let _serial = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::scratch("reservations", "launch-extra");
        let report = root.join("report.json");
        let program = Path::new("/bin/true");
        let spec = LaunchSpec::new(root.clone(), Vec::new(), Vec::new(), None);
        let launched = spec
            .launch(program, &[], &root, std::slice::from_ref(&report))
            .unwrap();
        std::fs::write(&report, b"{}").unwrap();
        let err = super::super::guard::remove_file(&report).unwrap_err();
        assert!(super::super::guard::is_refusal(&err), "{err}");
        launched.finish().unwrap();
        assert!(!report.exists(), "removed with the lease");
    }

    #[test]
    fn an_armed_descriptor_goes_only_to_its_own_program() {
        arm(42, Path::new("/x/pbfhogg"));
        assert_eq!(take_armed(std::ffi::OsStr::new("/x/osmium")), None);
        assert_eq!(take_armed(std::ffi::OsStr::new("/x/pbfhogg")), Some(42));
        assert_eq!(
            take_armed(std::ffi::OsStr::new("/x/pbfhogg")),
            None,
            "taken once"
        );
    }
}
