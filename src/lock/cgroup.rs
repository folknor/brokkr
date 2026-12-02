//! The per-acquisition cgroup: an opportunistic accounting layer.
//!
//! Where the holder's own cgroup v2 directory is delegated to this user, a
//! fresh hold creates `brokkr-<acquisition id>` beneath it and moves the
//! holder in. Every process the holder forks from then on is born inside it,
//! wherever it later reparents, so `cpu.stat`'s `usage_usec` is the CPU of
//! everything born under the hold since entry - exited processes, double-forked
//! helpers and the holder itself included. That is what the process scan
//! cannot give: a scan sees live processes only.
//!
//! What the number is not: work done before entry, after the holder moved
//! out, or delegated elsewhere (a podman container placed by systemd) is not
//! in it, and a nested group's work is. `brokkr lock` labels it "cgroup CPU
//! since entry" and keeps it apart from the sampled-process figures. Memory is
//! `memory.current` when that file exists, labelled as cgroup-charged memory:
//! charges do not follow a migrated process, so it is not the holder's RSS.
//!
//! # When it is used
//!
//! The holder needs a writable cgroup v2 mount that resolves to its current
//! domain, with both the directory and `cgroup.procs` owned by its effective
//! user. Systemd can delegate a subtree with that ownership. Root skips setup
//! because root ownership does not establish delegation. Setup can try another
//! mount after a mount access or path error before migration. The command
//! reports why setup could not proceed and continues with process sampling.
//!
//! # Restoring
//!
//! Once the holder has moved, failure can no longer be silent: release writes
//! `0` to the parent's `cgroup.procs` (moving the whole process back) and
//! removes the group. If the holder has been moved elsewhere by someone else
//! it is left where it is. A failed restore warns once and sets a process-wide
//! flag; and a holder already inside a `brokkr-*` group never creates another,
//! so a stranded group cannot grow a nested chain of them.
//!
//! After setup, enumeration and changes use the retained directory descriptors.
//! The next setup in the same parent sweeps leftover `brokkr-*` groups
//! bottom-up. A group qualifies only when its ownership attribute matches
//! the acquisition in its name, or by name alone where the filesystem
//! refuses user xattrs. A group that `rmdir` cannot remove stays.
//!
//! The holder lives inside the group, so nothing may ever use the group's
//! `cgroup.kill` or `cgroup.freeze` to stop a run - it would stop the holder
//! before its cleanup.

use crate::output::ConsoleSession;
use std::borrow::Cow;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::host::storage::mountinfo;
use brokkr_lock::AcqId;

const PREFIX: &str = "brokkr-";
const OWNER_ATTR: &CStr = c"user.brokkr.acquisition-v1";
brokkr_policy::declare! {
    pub(crate) CGROUP_POLICIES in "src/lock/cgroup.rs" {
        const MAX_MEMBER_PIDS: Count(usize) = 65_536;
        "Cgroup member PID cap";
        const MAX_MEMBER_DEPTH: Count(usize) = 8;
        "Cgroup member traversal depth cap";
        const MAX_WALK_DIRS: Count(usize) = 4_096;
        "Cgroup directory traversal cap";
        // Setup runs on the lock path. Keep the existing five levels below the parent.
        const MAX_LEFTOVER_DEPTH: Count(usize) = 5;
        "Cgroup leftover traversal depth cap";
    }
}
/// A failed restore makes the process ineligible for another migration.
static STRANDED: AtomicBool = AtomicBool::new(false);

/// The hold's ownership of its group: restores the holder on drop.
pub(crate) struct HoldCgroup {
    console: ConsoleSession,
    parent: OwnedFd,
    name: CString,
    /// The holder's cgroup path inside the group, as `/proc/self/cgroup`
    /// prints it - how release tells "still ours" from "moved by someone else".
    inside: PathBuf,
}

/// Read-only access to the group's accounting files.
pub(crate) struct CgroupView {
    dir: OwnedFd,
    pub(crate) name: String,
    pub(crate) entered: Instant,
}

pub(crate) struct CgroupMembers {
    pub(crate) pids: Vec<u32>,
    /// All visited directories and PID lists were read within the scan limits.
    /// Membership can change during enumeration.
    pub(crate) complete: bool,
}

/// Create the group and move the holder into it, reporting an omitted layer.
pub(crate) fn enter(console: &ConsoleSession, acq: &AcqId) -> Option<(HoldCgroup, CgroupView)> {
    match setup(console, acq) {
        Ok(accounting) => Some(accounting),
        Err(SetupError::Unavailable(reason)) => {
            console.detail_or_console(&format!("accounting cgroup skipped: {reason}"));
            None
        }
        Err(SetupError::Failed(reason) | SetupError::TryNextMount(reason)) => {
            console.warn(&format!("accounting cgroup setup failed: {reason}"));
            None
        }
    }
}

#[derive(Debug)]
enum SetupError {
    Unavailable(Cow<'static, str>),
    Failed(String),
    TryNextMount(String),
}

impl SetupError {
    #[allow(
        clippy::needless_pass_by_value,
        reason = "called from `map_err` closures that own the error"
    )]
    fn io(action: &str, err: io::Error) -> Self {
        Self::Failed(format!("{action}: {err}"))
    }

    fn entry_io(action: &str, err: &io::Error) -> Self {
        let reason = format!("{action}: {err}");
        // Another alias can have different mount flags, path permissions or
        // coverage. Cgroup-wide failures such as ENOSPC or EBUSY are terminal:
        // another view of the hierarchy cannot change the group's limits.
        match err.raw_os_error() {
            Some(
                libc::EROFS
                | libc::EACCES
                | libc::EPERM
                | libc::ENOENT
                | libc::ENOTDIR
                | libc::ELOOP,
            ) => Self::TryNextMount(reason),
            _ => Self::Failed(reason),
        }
    }
}

type ParentId = (libc::dev_t, libc::ino_t);

fn setup(console: &ConsoleSession, acq: &AcqId) -> Result<(HoldCgroup, CgroupView), SetupError> {
    use SetupError::Unavailable;

    if STRANDED.load(Ordering::Relaxed) {
        return Err(Unavailable(
            "an earlier hold could not restore its parent cgroup".into(),
        ));
    }
    // Root ownership by itself cannot establish delegation.
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        return Err(Unavailable(
            "root ownership cannot establish delegation".into(),
        ));
    }
    let group = own_cgroup_path()?;
    if group
        .file_name()
        .is_some_and(|base| base.as_encoded_bytes().starts_with(PREFIX.as_bytes()))
    {
        return Err(Unavailable(
            "the holder is already in a brokkr cgroup".into(),
        ));
    }
    let mounts = std::fs::read("/proc/self/mountinfo")
        .map_err(|err| SetupError::io("could not read /proc/self/mountinfo", err))?;
    let mut original = None;
    select_parent(&mounts, &group, |path| {
        let (parent, identity) = check_parent(path, uid, original)?;
        if original.is_none() {
            let mut remaining_dirs = MAX_WALK_DIRS - 1; // Count the parent.
            sweep_leftovers(parent.as_raw_fd(), 0, &mut remaining_dirs);
            original = Some(identity);
        } else {
            // The alias identifies the verified parent. Read our own
            // membership instead of scanning its entire PID list again.
            match own_cgroup_path() {
                Ok(now) if now == group => {}
                Ok(_) => {
                    return Ok(Err(Unavailable(
                        "the holder changed cgroup during setup".into(),
                    )));
                }
                Err(error) => return Ok(Err(error)),
            }
        }
        // Finish setup on success or a terminal error. Only an error another
        // mount might avoid goes back through the selection loop.
        match enter_at(console, parent, &group, acq) {
            Err(error @ SetupError::TryNextMount(_)) => Err(error),
            result => Ok(result),
        }
    })?
}

fn select_parent<T>(
    mounts: &[u8],
    group: &Path,
    mut check: impl FnMut(&Path) -> Result<T, SetupError>,
) -> Result<T, SetupError> {
    use SetupError::Unavailable;

    let mut rejected = Vec::new();
    let mut check_failed = false;
    let mut read_only_match = false;
    for mount in mountinfo::entries(mounts) {
        let Some(path) = mount.cgroup_dir(group) else {
            continue;
        };
        if mount.is_read_only() {
            read_only_match = true;
            continue;
        }
        let reason = match check(&path) {
            Ok(parent) => return Ok(parent),
            Err(SetupError::Failed(error) | SetupError::TryNextMount(error)) => {
                check_failed = true;
                Cow::Owned(error)
            }
            Err(Unavailable(reason)) => reason,
        };
        let path = crate::output::path(&path).to_string();
        rejected.push(format!("{path:?}: {reason}"));
    }
    if !rejected.is_empty() {
        let reasons = rejected.join("; ");
        return Err(if check_failed {
            SetupError::Failed(reasons)
        } else {
            Unavailable(reasons.into())
        });
    }
    let reason = if read_only_match {
        "the holder's cgroup v2 mount is read-only"
    } else {
        "no cgroup v2 mount resolves the holder's membership"
    };
    Err(Unavailable(reason.into()))
}

fn check_parent(
    path: &Path,
    uid: libc::uid_t,
    original: Option<ParentId>,
) -> Result<(OwnedFd, ParentId), SetupError> {
    use SetupError::Unavailable;

    let parent = open_dir(libc::AT_FDCWD, path.as_os_str())
        .map_err(|err| SetupError::io("could not open the holder's cgroup", err))?;
    let dir = parent.as_raw_fd();
    require_cgroup2(dir)
        .map_err(|err| SetupError::io("could not verify the cgroup filesystem", err))?;
    let stat = stat_at(dir, c"", libc::AT_EMPTY_PATH)
        .map_err(|err| SetupError::io("could not read the cgroup owner", err))?;
    let identity = (stat.st_dev, stat.st_ino);
    if original.is_some_and(|expected| expected != identity) {
        return Err(Unavailable(
            "the mount does not expose the original parent cgroup".into(),
        ));
    }
    let procs = stat_at(dir, c"cgroup.procs", libc::AT_SYMLINK_NOFOLLOW)
        .map_err(|err| SetupError::io("could not read the cgroup.procs owner", err))?;
    if stat.st_uid != uid || procs.st_uid != uid {
        return Err(Unavailable(
            "the cgroup and cgroup.procs must both be owned by the holder's user".into(),
        ));
    }
    let kind = read_at(dir, "cgroup.type")
        .map_err(|err| SetupError::io("could not read cgroup.type", err))?;
    if kind.trim() != "domain" {
        return Err(Unavailable("the holder's cgroup is not a domain".into()));
    }
    // A mount alias or namespace offset can resolve to a different group.
    // The first parent needs proof that it contains the holder. Later mounts
    // must match that directory's identity and the holder's original path.
    if original.is_none()
        && !contains_holder(dir)
            .map_err(|err| SetupError::io("could not read cgroup.procs", err))?
    {
        return Err(Unavailable(
            "the resolved cgroup does not contain the holder".into(),
        ));
    }
    Ok((parent, identity))
}

fn enter_at(
    console: &ConsoleSession,
    parent: OwnedFd,
    group: &Path,
    acq: &AcqId,
) -> Result<(HoldCgroup, CgroupView), SetupError> {
    let name_str = format!("{PREFIX}{}", acq.as_str());
    let name = CString::new(name_str.as_bytes())
        .map_err(|err| SetupError::Failed(format!("invalid cgroup directory name: {err}")))?;
    let parent_fd = parent.as_raw_fd();
    // SAFETY: valid dirfd and NUL-terminated name.
    if unsafe { libc::mkdirat(parent_fd, name.as_ptr(), 0o755) } != 0 {
        return Err(SetupError::entry_io(
            "could not create the accounting cgroup",
            &io::Error::last_os_error(),
        ));
    }
    let own = match open_and_enter_child(parent_fd, OsStr::new(&name_str), acq) {
        Ok(own) => own,
        Err(err) => {
            remove_group(parent_fd, &name);
            return Err(err);
        }
    };
    let hold = HoldCgroup {
        console: console.clone(),
        parent,
        name,
        inside: group.join(&name_str),
    };
    // After migration, `hold` handles restoration if verification fails.
    // Such a failure is terminal for this hold, even with other mounts.
    if own_cgroup_path()? != hold.inside {
        return Err(SetupError::Failed(
            "the holder's cgroup membership did not match the new group".into(),
        ));
    }
    Ok((
        hold,
        CgroupView {
            dir: own,
            name: name_str,
            entered: Instant::now(),
        },
    ))
}

fn open_and_enter_child(parent: RawFd, name: &OsStr, acq: &AcqId) -> Result<OwnedFd, SetupError> {
    let own = open_dir(parent, name)
        .map_err(|err| SetupError::entry_io("could not open the new cgroup", &err))?;
    let dir = own.as_raw_fd();
    require_cgroup2(dir)
        .map_err(|err| SetupError::entry_io("could not verify the new cgroup filesystem", &err))?;
    let kind = read_at(dir, "cgroup.type")
        .map_err(|err| SetupError::entry_io("could not read the new cgroup's type", &err))?;
    if kind.trim() != "domain" {
        return Err(SetupError::Unavailable(
            "the new cgroup is not a domain".into(),
        ));
    }
    write_at(dir, "cgroup.procs", b"0").map_err(|err| {
        SetupError::entry_io("could not move the holder into the new cgroup", &err)
    })?;
    // Publish after moving in so another sweep cannot remove a marked but
    // still empty group. The kernel keeps the attribute for the group's
    // lifetime, including after holder death. If the kernel or delegation
    // rejects it, accounting and normal release still work. A later sweep
    // skips unmarked groups where user xattrs are supported. On EOPNOTSUPP
    // it accepts an acquisition-shaped name and lets rmdir check emptiness.
    let id = acq.as_str().as_bytes();
    // SAFETY: valid descriptor, C string and byte buffer for this call.
    unsafe {
        libc::fsetxattr(
            dir,
            OWNER_ATTR.as_ptr(),
            id.as_ptr().cast(),
            id.len(),
            libc::XATTR_CREATE,
        );
    }
    Ok(own)
}

impl Drop for HoldCgroup {
    fn drop(&mut self) {
        let console = &self.console;
        // A verified move elsewhere by someone else is not ours to undo. An
        // unreadable location is not a verified move: restore then too, and
        // report a failure like any other.
        let moved_elsewhere = own_cgroup_path().is_ok_and(|now| now != self.inside);
        if !moved_elsewhere
            && let Err(err) = write_at(self.parent.as_raw_fd(), "cgroup.procs", b"0")
        {
            STRANDED.store(true, Ordering::Relaxed);
            let inside = crate::output::path(&self.inside).to_string();
            console.warn(&format!(
                "could not move brokkr back out of its accounting cgroup {inside:?}: {err}; \
                 later holds by this process skip the cgroup layer"
            ));
            return;
        }
        remove_group(self.parent.as_raw_fd(), &self.name);
    }
}

impl HoldCgroup {
    /// The holder's original cgroup directory, the parent of the hold's
    /// group: where a process meant to outlive the hold is moved before it
    /// execs (`process::spawn::spawn_detached`), so it never keeps the hold's
    /// group populated.
    pub(crate) fn parent_fd(&self) -> RawFd {
        self.parent.as_raw_fd()
    }
}

impl CgroupView {
    /// Cumulative CPU of everything charged to the group, microseconds.
    pub(crate) fn cpu_usec(&self) -> Option<u64> {
        let text = read_at(self.dir.as_raw_fd(), "cpu.stat").ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix("usage_usec "))
            .and_then(|v| v.trim().parse().ok())
    }

    /// `memory.current`, when the memory controller is enabled for the group.
    pub(crate) fn memory_bytes(&self) -> Option<u64> {
        read_at(self.dir.as_raw_fd(), "memory.current")
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Distinct member PIDs of the group and its descendants, numbered in the
    /// holder's active PID namespace. Bounded.
    pub(crate) fn members(&self) -> CgroupMembers {
        let mut out = CgroupMembers {
            pids: Vec::new(),
            complete: true,
        };
        let mut remaining_dirs = MAX_WALK_DIRS - 1; // Count the root.
        collect_pids(self.dir.as_raw_fd(), 0, &mut remaining_dirs, &mut out);
        // A PID can recur within one cgroup.procs read or across groups as
        // processes move. Count it once, while charging every occurrence to
        // the scan limit.
        out.pids.sort_unstable();
        out.pids.dedup();
        out
    }
}

fn collect_pids(dir: RawFd, depth: usize, remaining_dirs: &mut usize, out: &mut CgroupMembers) {
    match open_file_at(dir, "cgroup.procs", libc::O_RDONLY) {
        Ok(file) => out.complete &= append_member_pids(BufReader::new(file), &mut out.pids),
        Err(_) => out.complete = false,
    }
    if out.pids.len() == MAX_MEMBER_PIDS {
        return;
    }
    let Ok(children) = subdirs(dir) else {
        out.complete = false;
        return;
    };
    for child in children {
        if depth == MAX_MEMBER_DEPTH || *remaining_dirs == 0 {
            out.complete = false;
            return;
        }
        // Empty groups and unreadable entries also cost traversal work.
        *remaining_dirs -= 1;
        match child.and_then(|name| open_dir(dir, &name)) {
            Ok(fd) => collect_pids(fd.as_raw_fd(), depth + 1, remaining_dirs, out),
            Err(_) => out.complete = false,
        }
        if out.pids.len() == MAX_MEMBER_PIDS {
            return;
        }
    }
}

fn append_member_pids(reader: impl BufRead, out: &mut Vec<u32>) -> bool {
    // Bound each read by the remaining budget, including the root group.
    let remaining = MAX_MEMBER_PIDS - out.len();
    let mut complete = true;
    for line in reader.lines().take(remaining) {
        let Ok(line) = line else { return false };
        match line.parse::<u32>() {
            Ok(pid) => out.push(pid),
            Err(_) => complete = false,
        }
    }
    complete && out.len() < MAX_MEMBER_PIDS
}

/// Sweep leftover acquisition groups under `dir`, bottom-up. Charge every
/// directory entry we could descend into, including unowned or unreadable
/// entries, so a wide delegated parent cannot monopolize lock setup.
fn sweep_leftovers(dir: RawFd, depth: usize, remaining_dirs: &mut usize) {
    if depth == MAX_LEFTOVER_DEPTH || *remaining_dirs == 0 {
        return;
    }
    let Ok(mut children) = subdirs(dir) else {
        return;
    };
    while *remaining_dirs > 0 {
        let Some(child) = children.next() else { break };
        *remaining_dirs -= 1;
        let Ok(child) = child else { continue };
        let Some(id) = child.to_str().and_then(|name| name.strip_prefix(PREFIX)) else {
            continue;
        };
        if AcqId::parse(id).is_none() {
            continue;
        }
        let Ok(child_dir) = open_dir(dir, &child) else {
            continue;
        };
        let child_fd = child_dir.as_raw_fd();
        if !has_owner_marker(child_fd, id.as_bytes()) {
            continue;
        }
        sweep_leftovers(child_fd, depth + 1, remaining_dirs);
        if let Ok(name) = CString::new(child.as_encoded_bytes()) {
            remove_group(dir, &name);
        }
    }
}

fn has_owner_marker(dir: RawFd, id: &[u8]) -> bool {
    if require_cgroup2(dir).is_err() {
        return false;
    }
    let mut marker = [0_u8; 32];
    // SAFETY: valid descriptor, C string and writable byte buffer.
    let len = unsafe {
        libc::fgetxattr(
            dir,
            OWNER_ATTR.as_ptr(),
            marker.as_mut_ptr().cast(),
            marker.len(),
        )
    };
    if len < 0 {
        // Where cgroupfs refuses user xattrs no group can carry a marker,
        // so fall back to the name-based sweep. `rmdir` still leaves any
        // group with members.
        let errno = io::Error::last_os_error().raw_os_error();
        return matches!(errno, Some(libc::EOPNOTSUPP));
    }
    usize::try_from(len) == Ok(id.len()) && marker.get(..id.len()) == Some(id)
}

fn remove_group(parent: RawFd, name: &CStr) {
    // SAFETY: valid dirfd and NUL-terminated name. Nonempty groups are
    // left for the next sweep.
    unsafe { libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR) };
}

/// Follow procfs's descriptor link directly, so a rename cannot redirect
/// enumeration through a saved pathname. Open children relative to `dir`.
fn subdirs(dir: RawFd) -> io::Result<impl Iterator<Item = io::Result<OsString>>> {
    Ok(
        std::fs::read_dir(format!("/proc/self/fd/{dir}"))?.filter_map(|entry| {
            entry
                .and_then(|entry| Ok(entry.file_type()?.is_dir().then(|| entry.file_name())))
                .transpose()
        }),
    )
}

/// The `0::` line of `/proc/self/cgroup`: this process's cgroup v2 path.
fn own_cgroup_path() -> Result<PathBuf, SetupError> {
    let membership = std::fs::read("/proc/self/cgroup")
        .map_err(|err| SetupError::io("could not read /proc/self/cgroup", err))?;
    parse_own_path(&membership)
        .map(Path::to_path_buf)
        .ok_or(SetupError::Unavailable(
            "/proc/self/cgroup has no usable cgroup v2 membership".into(),
        ))
}

fn parse_own_path(membership: &[u8]) -> Option<&Path> {
    mountinfo::cgroup2_path(membership)
        // Treat a possibly deleted group as unavailable before any migration.
        .filter(|path| !path.as_os_str().as_encoded_bytes().ends_with(b" (deleted)"))
}

fn contains_holder(dir: RawFd) -> io::Result<bool> {
    let file = open_file_at(dir, "cgroup.procs", libc::O_RDONLY)?;
    let pid = std::process::id();
    for line in BufReader::new(file).lines() {
        if line?.parse::<u32>() == Ok(pid) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn require_cgroup2(dir: RawFd) -> io::Result<()> {
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid descriptor and out-parameter.
    if unsafe { libc::fstatfs(dir, &raw mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if stat.f_type != libc::CGROUP2_SUPER_MAGIC {
        return Err(io::Error::other("resolved path is not on cgroup v2"));
    }
    Ok(())
}

fn open_dir(at: RawFd, path: &OsStr) -> io::Result<OwnedFd> {
    open_at(at, path, libc::O_DIRECTORY | libc::O_RDONLY)
}

fn open_at(at: RawFd, path: &OsStr, access: libc::c_int) -> io::Result<OwnedFd> {
    let c = CString::new(path.as_encoded_bytes())?;
    let flags = access | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    // SAFETY: valid dirfd or AT_FDCWD and NUL-terminated path.
    let fd = unsafe { libc::openat(at, c.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn stat_at(dir: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: valid dirfd, NUL-terminated name, zeroed out-parameter.
    if unsafe { libc::fstatat(dir, name.as_ptr(), &raw mut st, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

fn open_file_at(dir: RawFd, name: &str, access: libc::c_int) -> io::Result<File> {
    open_at(dir, OsStr::new(name), access).map(File::from)
}

fn read_at(dir: RawFd, name: &str) -> io::Result<String> {
    io::read_to_string(open_file_at(dir, name, libc::O_RDONLY)?)
}

fn write_at(dir: RawFd, name: &str, bytes: &[u8]) -> io::Result<()> {
    open_file_at(dir, name, libc::O_WRONLY)?.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_path_takes_the_v2_line_and_refuses_odd_paths() {
        assert_eq!(
            parse_own_path(b"12:cpu:/x\n0::/user.slice/a.scope \n"),
            Some(Path::new("/user.slice/a.scope "))
        );
        assert_eq!(parse_own_path(b"0::/a/../b\n"), None);
        assert_eq!(parse_own_path(b"0::/a (deleted)\n"), None);
        assert_eq!(parse_own_path(b"1:name=systemd:/x\n"), None);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn setup_tries_matching_writable_mounts_until_it_can_verify_the_parent() {
        let mounts = b"\
            20 1 0:5 / /proc rw - proc proc rw\n\
            21 1 0:22 / /hidden ro - cgroup2 cgroup2 rw\n\
            22 1 0:22 / /alias rw - cgroup2 cgroup2 rw\n\
            23 1 0:22 /user.slice /run/cg\\040name\xff rw - cgroup2 cgroup2 rw\n";
        let mut tried = Vec::new();
        let parent = select_parent(mounts, Path::new("/user.slice/hold"), |path| {
            let bytes = path.as_os_str().as_encoded_bytes();
            tried.push(bytes.to_vec());
            if bytes == b"/alias/user.slice/hold" {
                return Err(SetupError::Unavailable("wrong group".into()));
            }
            Ok(path.to_path_buf())
        })
        .unwrap();
        assert_eq!(
            tried,
            [
                b"/alias/user.slice/hold".to_vec(),
                b"/run/cg name\xff/hold".to_vec()
            ]
        );
        assert_eq!(
            parent.as_os_str().as_encoded_bytes(),
            b"/run/cg name\xff/hold"
        );
    }

    #[test]
    fn setup_explains_read_only_and_unmappable_mounts() {
        let mounts = b"\
            21 1 0:22 /.. /outside rw - cgroup2 cgroup2 rw\n\
            22 1 0:22 /tenant /readonly rw - cgroup2 cgroup2 ro\n";
        for (group, message) in [
            ("/tenant/leaf", "the holder's cgroup v2 mount is read-only"),
            (
                "/tenant2/leaf",
                "no cgroup v2 mount resolves the holder's membership",
            ),
        ] {
            let result = select_parent(mounts, Path::new(group), |_| {
                Err::<(), _>(SetupError::Failed("unexpected mount".into()))
            });
            assert!(matches!(result, Err(SetupError::Unavailable(reason)) if reason == message));
        }
    }

    #[test]
    fn one_group_cannot_exceed_the_remaining_pid_budget() {
        let mut pids = vec![1; MAX_MEMBER_PIDS - 2];
        let mut procs = io::Cursor::new(b"2\n3\n4\n");
        append_member_pids(&mut procs, &mut pids);
        assert_eq!(pids.len(), MAX_MEMBER_PIDS);
        assert_eq!(&pids[MAX_MEMBER_PIDS - 2..], &[2, 3]);
        assert_eq!(procs.position(), 4);
    }
}
