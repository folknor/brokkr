//! The read-only restriction for a child where the kernel refuses the mount
//! view (`super::read_only`): a Landlock ruleset and a system call filter.
//!
//! A sandbox around brokkr can refuse a new mount namespace and still allow
//! both of these, since a process can only use them to give something up.
//! Neither covers the other's part:
//!
//! - **Landlock** refuses opening a file for writing, truncating it, and
//!   making, linking, renaming or removing one, wherever it is. It has no say
//!   over modes, owners, times, attributes, `access` or ioctls.
//! - **The filter** refuses those. It names the ioctls that pass, since every
//!   filesystem adds its own, and refuses each call newer than this file, since
//!   nothing here says what it does.
//!
//! Every write the mount view refuses is refused here too. A script can still
//! tell the two apart: a refused open is `EACCES` and not `EROFS`, files show
//! their real owners, a FIFO in the tree and devices other than [`DEVICES`]
//! can't be opened for writing, and reading a file can update its access time.
//!
//! Descendants inherit both, and nothing can lift them.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};

use super::read_only::{Step, ViewRefused, check, check_long, inherit_streams_only};

/// Devices that keep nothing written to them.
const DEVICES: [&str; 4] = ["/dev/null", "/dev/zero", "/dev/full", "/dev/tty"];

/// The first Landlock version that covers truncation.
const MINIMUM_ABI: libc::c_long = 3;

/// Landlock's filesystem rights, by the kernel's names.
mod right {
    pub(super) const WRITE_FILE: u64 = 1 << 1;
    pub(super) const TRUNCATE: u64 = 1 << 14;
    /// `REMOVE_DIR` to `REFER`: every way to add, move or remove a name.
    pub(super) const NAMES: u64 = 0x3ff0;
}

/// The kernel's `struct landlock_ruleset_attr`, up to the member every
/// supported version has.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

/// The kernel's `struct landlock_path_beneath_attr`.
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

/// Everything the child needs, made before the fork.
pub(crate) struct Landlocked {
    ruleset: OwnedFd,
    filter: Vec<libc::sock_filter>,
}

impl Landlocked {
    pub(crate) fn prepare() -> Result<Self, ViewRefused> {
        let filter = filter::program().ok_or_else(|| {
            ViewRefused::of(Step::Filter, io::Error::from(io::ErrorKind::Unsupported))
        })?;
        Ok(Self {
            ruleset: ruleset().map_err(|error| ViewRefused::of(Step::Landlock, error))?,
            filter,
        })
    }

    /// Restrict the calling process. Runs between fork and exec: system calls
    /// on memory prepared before the fork, with no allocation and no lock.
    pub(crate) fn enter(&self) -> Result<(), ViewRefused> {
        const ON: libc::c_ulong = 1;
        const UNUSED: libc::c_ulong = 0;
        // Both need it, and setuid programs gain nothing after it.
        // SAFETY: prctl with integer arguments.
        check(Step::Privileges, unsafe {
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, ON, UNUSED, UNUSED, UNUSED)
        })?;
        // SAFETY: a descriptor this value owns.
        check_long(Step::Landlock, unsafe {
            libc::syscall(
                libc::SYS_landlock_restrict_self,
                self.ruleset.as_raw_fd(),
                0_u32,
            )
        })?;
        inherit_streams_only()?;
        let program = libc::sock_fprog {
            len: u16::try_from(self.filter.len()).unwrap_or(0),
            filter: self.filter.as_ptr().cast_mut(),
        };
        // SAFETY: a live program whose length is its own; the kernel copies
        // it and writes nothing.
        check_long(Step::Filter, unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                filter::SET_MODE_FILTER,
                0_u32,
                &raw const program,
            )
        })
    }
}

fn ruleset() -> io::Result<OwnedFd> {
    // SAFETY: a null ruleset with size 0 asks for the version alone.
    let abi = returned(unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0_usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    })?;
    if abi < MINIMUM_ABI {
        return Err(io::Error::other(format!(
            "Landlock ABI {abi} doesn't cover truncation"
        )));
    }
    let writing = right::WRITE_FILE | right::TRUNCATE;
    let attr = RulesetAttr {
        handled_access_fs: writing | right::NAMES,
    };
    // SAFETY: a live struct of the size passed.
    let ruleset = owned(unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attr,
            size_of::<RulesetAttr>(),
            0_u32,
        )
    })?;
    for device in DEVICES {
        // One that isn't there needs no exception.
        let Ok(file) = File::options()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(device)
        else {
            continue;
        };
        // A sandbox can have put a regular file in its place.
        if !file.metadata()?.file_type().is_char_device() {
            continue;
        }
        let rule = PathBeneathAttr {
            allowed_access: writing,
            parent_fd: file.as_raw_fd(),
        };
        // SAFETY: a live struct of the type the rule names, and two live
        // descriptors.
        returned(unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                LANDLOCK_RULE_PATH_BENEATH,
                &raw const rule,
                0_u32,
            )
        })?;
    }
    Ok(ruleset)
}

fn returned(result: libc::c_long) -> io::Result<libc::c_long> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// A descriptor a system call returned. Landlock's are close-on-exec.
fn owned(result: libc::c_long) -> io::Result<OwnedFd> {
    let fd = i32::try_from(returned(result)?).map_err(io::Error::other)?;
    // SAFETY: the kernel just returned it, so nobody else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The system call filter, a classic BPF program over `struct seccomp_data`.
mod filter {
    use libc::{c_int, c_long, sock_filter};

    pub(super) const SET_MODE_FILTER: u32 = 1;

    const LOAD: u16 = 0x20;
    const JUMP_EQUAL: u16 = 0x15;
    const JUMP_GREATER: u16 = 0x25;
    const JUMP_AT_LEAST: u16 = 0x35;
    const JUMP_ANY_BIT: u16 = 0x45;
    const RETURN: u16 = 0x06;

    const ALLOW: u32 = 0x7fff_0000;
    const ERRNO: u32 = 0x0005_0000;

    /// Offsets in `struct seccomp_data`.
    const NUMBER: u32 = 0;
    const ARCHITECTURE: u32 = 4;
    const ARGUMENTS: u32 = 16;

    /// The highest call number this file has judged. Numbers from 424 up are
    /// the same on every architecture. Raise it only after reading what the
    /// calls up to the new one do, and list those that change a file.
    const LAST_KNOWN: u32 = 470;

    const FCHMODAT2: c_long = 452;
    const SETXATTRAT: c_long = 463;
    const REMOVEXATTRAT: c_long = 466;
    const FILE_SETATTR: c_long = 469;
    /// A ring runs file operations no filter sees.
    const IO_URING: [c_long; 3] = [425, 426, 427];

    /// The calls that change a file's metadata by path or descriptor.
    const METADATA: &[c_long] = &[
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        FCHMODAT2,
        libc::SYS_fchown,
        libc::SYS_fchownat,
        libc::SYS_utimensat,
        libc::SYS_setxattr,
        libc::SYS_lsetxattr,
        libc::SYS_fsetxattr,
        SETXATTRAT,
        libc::SYS_removexattr,
        libc::SYS_lremovexattr,
        libc::SYS_fremovexattr,
        REMOVEXATTRAT,
        FILE_SETATTR,
    ];

    /// The calls that ask whether a file may be accessed, and which argument
    /// is the mode.
    const ACCESS: &[(c_long, u32)] = &[(libc::SYS_faccessat, 2), (libc::SYS_faccessat2, 2)];

    /// The ioctls that pass: what programs ask their own streams, and
    /// descriptor flags. The request is an `unsigned int` to the kernel.
    const IOCTLS: &[u32] = &[
        0x5401,      // TCGETS
        0x802c_542a, // TCGETS2
        0x540f,      // TIOCGPGRP
        0x5413,      // TIOCGWINSZ
        0x541b,      // FIONREAD
        0x5421,      // FIONBIO
        0x5450,      // FIONCLEX
        0x5451,      // FIOCLEX
        0x5452,      // FIOASYNC
    ];

    #[cfg(target_arch = "x86_64")]
    mod arch {
        use libc::c_long;

        pub(super) const AUDIT: Option<u32> = Some(0xc000_003e);
        pub(super) const METADATA: &[c_long] = &[
            libc::SYS_chmod,
            libc::SYS_chown,
            libc::SYS_lchown,
            libc::SYS_utime,
            libc::SYS_utimes,
            libc::SYS_futimesat,
        ];
        pub(super) const ACCESS: &[(c_long, u32)] = &[(libc::SYS_access, 1)];
        /// Numbers below [`super::LAST_KNOWN`] that name no call yet, first
        /// and last.
        pub(super) const UNASSIGNED: &[(u32, u32)] = &[(337, 423)];
    }

    #[cfg(target_arch = "aarch64")]
    mod arch {
        use libc::c_long;

        pub(super) const AUDIT: Option<u32> = Some(0xc000_00b7);
        pub(super) const METADATA: &[c_long] = &[];
        pub(super) const ACCESS: &[(c_long, u32)] = &[];
        pub(super) const UNASSIGNED: &[(u32, u32)] = &[(244, 259), (295, 423)];
    }

    /// Without its call numbers read there is no filter to install.
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    mod arch {
        use libc::c_long;

        pub(super) const AUDIT: Option<u32> = None;
        pub(super) const METADATA: &[c_long] = &[];
        pub(super) const ACCESS: &[(c_long, u32)] = &[];
        pub(super) const UNASSIGNED: &[(u32, u32)] = &[];
    }

    const fn load(offset: u32) -> sock_filter {
        instruction(LOAD, 0, 0, offset)
    }

    const fn refuse(errno: c_int) -> sock_filter {
        instruction(RETURN, 0, 0, ERRNO | errno.unsigned_abs())
    }

    const fn allow() -> sock_filter {
        instruction(RETURN, 0, 0, ALLOW)
    }

    const fn instruction(code: u16, jt: u8, jf: u8, k: u32) -> sock_filter {
        sock_filter { code, jt, jf, k }
    }

    /// Run the next instruction only when the comparison holds.
    const fn when(comparison: u16, value: u32) -> sock_filter {
        instruction(comparison, 0, 1, value)
    }

    /// The low half of an argument. Both architectures are little-endian.
    const fn argument(index: u32) -> sock_filter {
        load(ARGUMENTS + 8 * index)
    }

    /// `None` where this file doesn't know the architecture's call numbers.
    pub(super) fn program() -> Option<Vec<sock_filter>> {
        let audit = arch::AUDIT?;
        let mut program = vec![
            load(ARCHITECTURE),
            instruction(JUMP_EQUAL, 1, 0, audit),
            // Another calling convention has other numbers.
            refuse(libc::ENOSYS),
            load(NUMBER),
            // Also x32's, which start at 2^30.
            when(JUMP_GREATER, LAST_KNOWN),
            refuse(libc::ENOSYS),
        ];
        for (first, last) in arch::UNASSIGNED {
            program.extend([
                instruction(JUMP_AT_LEAST, 0, 2, *first),
                instruction(JUMP_GREATER, 1, 0, *last),
                refuse(libc::ENOSYS),
            ]);
        }
        for call in METADATA.iter().chain(arch::METADATA) {
            program.extend([when(JUMP_EQUAL, number(*call)?), refuse(libc::EROFS)]);
        }
        for call in IO_URING {
            program.extend([when(JUMP_EQUAL, number(call)?), refuse(libc::EPERM)]);
        }
        for (call, mode) in ACCESS.iter().chain(arch::ACCESS) {
            program.extend([
                instruction(JUMP_EQUAL, 0, 4, number(*call)?),
                argument(*mode),
                when(JUMP_ANY_BIT, libc::W_OK.unsigned_abs()),
                refuse(libc::EROFS),
                allow(),
            ]);
        }
        let judged = u8::try_from(2 * IOCTLS.len() + 2).ok()?;
        program.extend([
            instruction(JUMP_EQUAL, 0, judged, number(libc::SYS_ioctl)?),
            argument(1),
        ]);
        for request in IOCTLS {
            program.extend([when(JUMP_EQUAL, *request), allow()]);
        }
        program.extend([refuse(libc::EROFS), allow()]);
        Some(program)
    }

    fn number(call: c_long) -> Option<u32> {
        u32::try_from(call).ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// What the program answers, read the way the kernel runs it.
        fn verdict(arch: u32, call: c_long, args: [u64; 6]) -> u32 {
            let program = program().expect("a known architecture");
            let word = |offset: u32| match offset {
                NUMBER => u32::try_from(call).expect("a call number"),
                ARCHITECTURE => arch,
                _ => {
                    let at = usize::try_from((offset - ARGUMENTS) / 8).expect("an index");
                    u32::try_from(args[at] & 0xffff_ffff).expect("a half")
                }
            };
            let (mut at, mut value) = (0_usize, 0_u32);
            loop {
                let step = &program[at];
                at += 1;
                let holds = match step.code {
                    LOAD => {
                        value = word(step.k);
                        continue;
                    }
                    RETURN => return step.k,
                    JUMP_EQUAL => value == step.k,
                    JUMP_GREATER => value > step.k,
                    JUMP_AT_LEAST => value >= step.k,
                    JUMP_ANY_BIT => value & step.k != 0,
                    other => panic!("instruction {other:#x}"),
                };
                at += usize::from(if holds { step.jt } else { step.jf });
            }
        }

        fn refused(errno: c_int) -> u32 {
            ERRNO | errno.unsigned_abs()
        }

        #[test]
        fn each_call_gets_its_own_answer() {
            let here = arch::AUDIT.expect("a known architecture");
            let plain = |call| verdict(here, call, [0; 6]);
            for call in METADATA.iter().chain(arch::METADATA) {
                assert_eq!(plain(*call), refused(libc::EROFS), "{call}");
            }
            for call in IO_URING {
                assert_eq!(plain(call), refused(libc::EPERM), "{call}");
            }
            for call in [
                libc::SYS_openat,
                libc::SYS_openat2,
                libc::SYS_execve,
                libc::SYS_close_range,
                libc::SYS_clone3,
                i64::from(LAST_KNOWN),
            ] {
                assert_eq!(plain(call), ALLOW, "{call}");
            }
            let unassigned = arch::UNASSIGNED.iter().flat_map(|(a, b)| [*a, *b]);
            for call in unassigned.chain([LAST_KNOWN + 1, 0x4000_0000]) {
                assert_eq!(plain(i64::from(call)), refused(libc::ENOSYS), "{call}");
            }
            for (first, last) in arch::UNASSIGNED {
                assert_eq!(plain(i64::from(first - 1)), ALLOW);
                assert_eq!(plain(i64::from(last + 1)), ALLOW);
            }
            assert_eq!(
                verdict(0x4000_0003, libc::SYS_openat, [0; 6]),
                refused(libc::ENOSYS)
            );
        }

        #[test]
        fn access_and_ioctl_are_judged_by_their_argument() {
            let here = arch::AUDIT.expect("a known architecture");
            for (call, at) in ACCESS.iter().chain(arch::ACCESS) {
                let mut args = [0; 6];
                let mut ask = |mode: c_int| {
                    args[*at as usize] = u64::from(mode.unsigned_abs());
                    verdict(here, *call, args)
                };
                assert_eq!(ask(libc::R_OK | libc::X_OK), ALLOW, "{call}");
                assert_eq!(ask(libc::R_OK | libc::W_OK), refused(libc::EROFS), "{call}");
            }
            let ioctl = |request: u64| verdict(here, libc::SYS_ioctl, [0, request, 0, 0, 0, 0]);
            // The kernel drops the high half, so it may not hide a request.
            for request in IOCTLS {
                assert_eq!(ioctl(u64::from(*request)), ALLOW);
                assert_eq!(ioctl(u64::from(*request) | 1 << 40), ALLOW);
            }
            let (set_flags, btrfs_set_flags) = (0x4008_6602, 0x4008_941a);
            for request in [set_flags, btrfs_set_flags, set_flags | 1 << 40] {
                assert_eq!(ioctl(request), refused(libc::EROFS), "{request:#x}");
            }
        }
    }
}
