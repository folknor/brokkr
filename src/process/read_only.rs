//! The read-only view a child gets when it may not write files: a user and
//! mount namespace of its own in which every mount is read-only.
//!
//! The kernel enforces it at the mount, so it covers what a list of system
//! calls would have to enumerate: creating, writing, renaming, removing, and
//! also modes, owners, times, extended attributes and inode flags. Landlock
//! was passed over because it leaves those last ones alone, and `touch` on an
//! existing file changes what cargo considers fresh. Where the kernel refuses
//! the view, `super::landlocked` pairs it with a filter that covers those.
//! A refused write fails with `EROFS`, "Read-only file system". Writing to a
//! pipe, a socket or a device such as `/dev/null` changes no file's contents,
//! so it still works.
//!
//! Descendants inherit the view and can't undo it: the capabilities the user
//! namespace granted are gone before the exec, the bounding set with them.
//!
//! What the view doesn't cover: a descriptor opened before it (the caller
//! replaces stdin, and every descriptor above stderr closes at the exec), a
//! daemon asked over a socket, a lock on a file opened for reading, and
//! another process's own view through `/proc/PID/root`.
//!
//! The namespace maps the caller's own IDs and no others, so a file of any
//! other owner or group is shown as `nobody` or `nogroup`. Access by
//! supplementary group still works.

use std::ffi::CStr;
use std::fmt;
use std::io;

/// Which step of the setup the kernel refused. The number crosses the launch
/// marker pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Step {
    Namespace,
    IdMap,
    Private,
    ReadOnly,
    Privileges,
    Descriptors,
    Landlock,
    Filter,
}

impl Step {
    const ALL: [Self; 8] = [
        Self::Namespace,
        Self::IdMap,
        Self::Private,
        Self::ReadOnly,
        Self::Privileges,
        Self::Descriptors,
        Self::Landlock,
        Self::Filter,
    ];

    fn describe(self) -> &'static str {
        match self {
            Self::Namespace => "create a user and mount namespace",
            Self::IdMap => "map the user and group ID in the namespace",
            Self::Private => "detach the namespace's mounts from the host's",
            Self::ReadOnly => "make the namespace's mounts read-only",
            Self::Privileges => "give up privileges",
            Self::Descriptors => "close the inherited descriptors",
            Self::Landlock => "restrict writes with Landlock",
            Self::Filter => "filter system calls",
        }
    }
}

/// The setup did not complete, so the command was not started.
#[derive(Debug)]
pub(crate) struct ViewRefused {
    step: Option<Step>,
    source: io::Error,
}

/// The size of a refusal on the marker pipe, after its tag byte.
pub(crate) const REFUSAL_BYTES: usize = 1 + size_of::<libc::c_int>();

impl ViewRefused {
    pub(super) fn of(step: Step, source: io::Error) -> Self {
        Self {
            step: Some(step),
            source,
        }
    }

    /// Async-signal-safe: no allocation.
    fn last(step: Step) -> Self {
        Self::of(step, io::Error::last_os_error())
    }

    /// Whether the mount view itself was refused, so that another restriction
    /// may still work. A step this build doesn't know proves nothing.
    pub(crate) fn is_of_the_mounts(&self) -> bool {
        matches!(
            self.step,
            Some(Step::Namespace | Step::IdMap | Step::Private | Step::ReadOnly | Step::Privileges)
        )
    }

    /// Async-signal-safe.
    pub(crate) fn to_bytes(&self) -> [u8; REFUSAL_BYTES] {
        let mut bytes = [u8::MAX; REFUSAL_BYTES];
        if let Some(step) = self.step {
            bytes[0] = step as u8;
        }
        let errno = self.source.raw_os_error().unwrap_or(libc::EIO);
        bytes[1..].copy_from_slice(&errno.to_ne_bytes());
        bytes
    }

    pub(crate) fn from_bytes(bytes: [u8; REFUSAL_BYTES]) -> Self {
        let [step, errno @ ..] = bytes;
        Self {
            step: Step::ALL.into_iter().find(|known| *known as u8 == step),
            source: io::Error::from_raw_os_error(libc::c_int::from_ne_bytes(errno)),
        }
    }

    pub(crate) fn errno(&self) -> io::Error {
        io::Error::from_raw_os_error(self.source.raw_os_error().unwrap_or(libc::EIO))
    }
}

impl fmt::Display for ViewRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let step = self
            .step
            .map_or("set up the read-only file system view", Step::describe);
        write!(f, "the kernel refused to {step}: {}", self.source)
    }
}

impl std::error::Error for ViewRefused {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Everything the child needs, rendered before the fork.
pub(crate) struct ReadOnlyView {
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
}

/// The kernel's `struct mount_attr`.
#[repr(C)]
struct MountAttr {
    set: u64,
    clear: u64,
    propagation: u64,
    userns_fd: u64,
}

const MOUNT_ATTR_RDONLY: u64 = 1;

/// The kernel's `struct __user_cap_header_struct`, and the version whose
/// data is two sets of three words.
#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

const CAPABILITY_VERSION_3: u32 = 0x2008_0522;

impl ReadOnlyView {
    pub(crate) fn prepare() -> Self {
        // SAFETY: both calls only read this process's credentials.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Self {
            uid_map: format!("{uid} {uid} 1").into_bytes(),
            gid_map: format!("{gid} {gid} 1").into_bytes(),
        }
    }

    /// A view whose ID map the kernel refuses.
    #[cfg(test)]
    pub(crate) fn refused_for_test() -> Self {
        Self {
            uid_map: b"not a map".to_vec(),
            ..Self::prepare()
        }
    }

    /// Move the calling process into the view. Runs between fork and exec:
    /// system calls and their thin libc wrappers, on memory prepared before
    /// the fork, with no allocation and no lock. The
    /// process is single-threaded there, which a user namespace requires.
    ///
    /// Every open file of the process stays usable until the exec, so the
    /// caller can still report through a close-on-exec pipe.
    pub(crate) fn enter(&self) -> Result<(), ViewRefused> {
        // SAFETY: no pointers, and a refusal changes nothing.
        check(Step::Namespace, unsafe {
            libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS)
        })?;
        // An unprivileged process may map its group only once setgroups is
        // off.
        write_file(c"/proc/self/setgroups", b"deny")?;
        write_file(c"/proc/self/uid_map", &self.uid_map)?;
        write_file(c"/proc/self/gid_map", &self.gid_map)?;
        // Private first, so that no host mount made later appears here,
        // writable.
        // SAFETY: static C strings and null where the call ignores the
        // argument.
        check(Step::Private, unsafe {
            libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            )
        })?;
        let attr = MountAttr {
            set: MOUNT_ATTR_RDONLY,
            clear: 0,
            propagation: 0,
            userns_fd: 0,
        };
        // SAFETY: a static path and a live struct of the size passed.
        check_long(Step::ReadOnly, unsafe {
            libc::syscall(
                libc::SYS_mount_setattr,
                libc::AT_FDCWD,
                c"/".as_ptr(),
                libc::AT_RECURSIVE,
                &raw const attr,
                size_of::<MountAttr>(),
            )
        })?;
        drop_privileges()?;
        inherit_streams_only()
    }
}

/// Mark every descriptor above stderr close-on-exec. Not closed here: the
/// launch markers are still in use. Async-signal-safe.
pub(super) fn inherit_streams_only() -> Result<(), ViewRefused> {
    // SAFETY: affects only this process's descriptor flags.
    check_long(Step::Descriptors, unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3_u32,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    })
}

/// Give up what would let the command make a mount writable again. Most
/// users lose it at the exec anyway; root would keep it through the bounding
/// set.
fn drop_privileges() -> Result<(), ViewRefused> {
    const FIRST: libc::c_ulong = 1;
    const UNUSED: libc::c_ulong = 0;
    let mut capability: libc::c_ulong = 0;
    // SAFETY: prctl with integer arguments. The kernel answers EINVAL past
    // its last capability.
    while unsafe { libc::prctl(libc::PR_CAPBSET_DROP, capability, UNUSED, UNUSED, UNUSED) } == 0 {
        capability += 1;
    }
    if io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL) {
        return Err(ViewRefused::last(Step::Privileges));
    }
    let header = CapHeader {
        version: CAPABILITY_VERSION_3,
        pid: 0,
    };
    let none = [0_u32; 6];
    // SAFETY: a live header, and data of the size its version names.
    check_long(Step::Privileges, unsafe {
        libc::syscall(libc::SYS_capset, &raw const header, none.as_ptr())
    })?;
    // SAFETY: prctl with integer arguments.
    check(Step::Privileges, unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, FIRST, UNUSED, UNUSED, UNUSED)
    })
}

pub(super) fn check(step: Step, result: libc::c_int) -> Result<(), ViewRefused> {
    if result == 0 {
        Ok(())
    } else {
        Err(ViewRefused::last(step))
    }
}

pub(super) fn check_long(step: Step, result: libc::c_long) -> Result<(), ViewRefused> {
    if result == 0 {
        Ok(())
    } else {
        Err(ViewRefused::last(step))
    }
}

/// One write, as the ID map files require.
fn write_file(path: &CStr, bytes: &[u8]) -> Result<(), ViewRefused> {
    // SAFETY: a C string and a live buffer, and the descriptor is ours.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(ViewRefused::last(Step::IdMap));
        }
        let written = libc::write(fd, bytes.as_ptr().cast(), bytes.len());
        // Read before close can replace errno. A short write sets none.
        let result = match usize::try_from(written) {
            Ok(length) if length == bytes.len() => Ok(()),
            Ok(_) => Err(ViewRefused {
                step: Some(Step::IdMap),
                source: io::Error::from_raw_os_error(libc::EIO),
            }),
            Err(_) => Err(ViewRefused::last(Step::IdMap)),
        };
        libc::close(fd);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_survives_the_marker_pipe() {
        let refused = ViewRefused {
            step: Some(Step::Namespace),
            source: io::Error::from_raw_os_error(libc::EPERM),
        };
        let read = ViewRefused::from_bytes(refused.to_bytes());
        assert_eq!(read.step, Some(Step::Namespace));
        assert_eq!(read.to_string(), refused.to_string());
        assert!(read.to_string().contains("user and mount namespace"));
    }
}
