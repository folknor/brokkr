//! A pinned process directory for procfs reads tied to one PID generation.

use std::ffi::CStr;
use std::fs::File;
use std::io::Read as _;
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, FromRawFd as _};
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
        let stat = ProcStat::parse(&String::from_utf8_lossy(&bytes))?;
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
}

impl AsFd for ProcDirectory {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.dir.as_fd()
    }
}
