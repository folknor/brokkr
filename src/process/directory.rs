//! A pinned process directory for procfs reads tied to one PID generation.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::Read as _;
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use super::{Pid, ProcIdentity, ProcStat};

pub(crate) struct ProcDirectory {
    pid: Pid,
    dir: File,
}

impl ProcDirectory {
    /// Open a process named in our PID namespace. The caller keeps the
    /// process identity stable until this call pins its directory.
    pub(crate) fn open_local(pid: Pid) -> Option<Self> {
        if !super::procfs_is_own_namespace() {
            return None;
        }
        Self::pin(Path::new("/proc"), pid)
    }

    /// Open a process named by an identity obtained from this procfs.
    /// Its PID can differ from the one visible to a caller in a child
    /// namespace.
    pub(super) fn open_at(procfs: &Path, identity: ProcIdentity) -> Option<Self> {
        let process = Self::pin(procfs, identity.pid())?;
        (process.stat()?.identity() == identity).then_some(process)
    }

    fn pin(procfs: &Path, pid: Pid) -> Option<Self> {
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(procfs.join(pid.get().to_string()))
            .ok()?;
        Some(Self { pid, dir })
    }

    pub(super) const fn pid(&self) -> Pid {
        self.pid
    }

    pub(crate) fn stat(&self) -> Option<ProcStat> {
        let bytes = self.read(c"stat")?;
        let stat = ProcStat::parse_bytes(&bytes)?;
        (stat.identity().pid() == self.pid).then_some(stat)
    }

    pub(crate) fn read(&self, name: &CStr) -> Option<Vec<u8>> {
        // SAFETY: the descriptor and the NUL-terminated name live through open.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: the successful open transferred sole ownership of fd.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    /// Each live thread's `status`, by thread id, from one walk of `task`.
    /// `None` when the walk itself fails, part way included, so a caller
    /// never mistakes a partial listing for the thread set. A thread that
    /// exits between the listing and its read is left out.
    pub(crate) fn task_statuses(&self) -> Option<Vec<(u32, Vec<u8>)>> {
        // SAFETY: the descriptor and the NUL-terminated name live through open.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                c"task".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: the successful open transferred sole ownership of fd.
        let task = unsafe { OwnedFd::from_raw_fd(fd) };
        // The fd's magic link resolves to the pinned directory itself.
        let entries = std::fs::read_dir(format!("/proc/self/fd/{}", task.as_raw_fd())).ok()?;
        let mut tids = Vec::new();
        for entry in entries {
            tids.extend(
                entry
                    .ok()?
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<u32>().ok()),
            );
        }
        let mut statuses = Vec::with_capacity(tids.len());
        for tid in tids {
            let Ok(name) = CString::new(format!("{tid}/status")) else {
                continue;
            };
            // SAFETY: a valid directory fd and NUL-terminated relative name.
            let fd = unsafe {
                libc::openat(
                    task.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                continue;
            }
            // SAFETY: the successful open transferred sole ownership of fd.
            let mut file = unsafe { File::from_raw_fd(fd) };
            let mut bytes = Vec::new();
            if file.read_to_end(&mut bytes).is_ok() {
                statuses.push((tid, bytes));
            }
        }
        Some(statuses)
    }
}

impl AsFd for ProcDirectory {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.dir.as_fd()
    }
}
