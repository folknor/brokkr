//! `brokkr-fstrim`: the one privileged step of a brokkr trim, `syncfs` then
//! `FITRIM` on a filesystem brokkr hands over as an open directory.
//!
//! Installed once by the operator, root-owned at a fixed path with
//! `cap_sys_admin` as a file capability (`brokkr man fstrim`). It resolves no
//! pathname: the target is the directory descriptor brokkr opened and
//! validated, so the filesystem checked is the one trimmed. Its authority is
//! whole-filesystem sync and trim through any ext4 directory descriptor its
//! caller can obtain, which is the authority the install grants the
//! operator's group.
//!
//! The brokkr flock rides in on a second descriptor, a duplicate of the
//! holder's open file description, kept open until this process exits: the
//! lock stays held while the trim runs even if brokkr dies. A parent-death
//! SIGKILL, set here because exec of a capability binary clears the
//! inherited one, ends a trim whose brokkr is gone at ext4's next
//! fatal-signal checkpoint. Neither descriptor proves the caller is brokkr:
//! the `fdinfo` lock check is a diagnostic, reported and never refused on.
//!
//! Self-contained: std and libc. The helper reports each timed stage on
//! stdout, so a caller can keep stage evidence even if the helper stops.
//!
//! It refuses a protocol other than its own and, before any stage, a run
//! without CAP_SYS_ADMIN effective.
//!
//! Usage: `brokkr-fstrim --probe`, or
//! `brokkr-fstrim --trim PROTOCOL PPID DIR_FD LOCK_FD`.

use std::io::Write as _;

#[path = "../fstrim_wire.rs"]
#[allow(dead_code, reason = "only the caller decodes the wire lines")]
mod wire;
use wire::{EXIT_FAILED, EXIT_OK, Line, PROBE, Stage, TRIM, VERSION as PROTOCOL};

const CAP_SYS_ADMIN: u32 = 21;
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// `_IOWR('X', 121, struct fstrim_range)`.
const FITRIM: libc::c_ulong = 0xC018_5879;

#[repr(C)]
struct FstrimRange {
    start: u64,
    len: u64,
    minlen: u64,
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let Some(args) = args
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>()
    else {
        std::process::exit(refuse("arguments must be valid UTF-8"));
    };
    let code = match args.as_slice() {
        [PROBE] => probe(),
        [TRIM, protocol, ppid, dir, lock] => {
            match (
                protocol.parse::<u32>(),
                ppid.parse(),
                dir.parse(),
                lock.parse(),
            ) {
                (Ok(p), _, _, _) if p != PROTOCOL => refuse(&format!(
                    "protocol {p} requested, this helper speaks {PROTOCOL}"
                )),
                (Ok(_), Ok(ppid), Ok(dir), Ok(lock)) => trim(ppid, dir, lock),
                _ => refuse("arguments are a protocol, a parent pid and two descriptor numbers"),
            }
        }
        _ => refuse(&format!(
            "usage: brokkr-fstrim {PROBE} | {TRIM} PROTOCOL PPID DIR_FD LOCK_FD"
        )),
    };
    std::process::exit(code);
}

fn line(text: Line<'_>) {
    let mut out = std::io::stdout().lock();
    // A closed stdout leaves the caller nothing to read; the exit code still
    // says how the run ended.
    writeln!(out, "{text}").ok();
    out.flush().ok();
}

fn refuse(why: &str) -> i32 {
    line(Line::Refused(why));
    2
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn now_ns() -> std::io::Result<u128> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec for the call's duration.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut ts) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (Ok(sec), Ok(nsec)) = (u128::try_from(ts.tv_sec), u128::try_from(ts.tv_nsec)) else {
        return Err(std::io::Error::other("invalid boot-clock reading"));
    };
    if nsec >= 1_000_000_000 {
        return Err(std::io::Error::other("invalid boot-clock reading"));
    }
    Ok(sec * 1_000_000_000 + nsec)
}

#[derive(Debug)]
enum StageError {
    Clock {
        when: &'static str,
        error: std::io::Error,
    },
    Syscall(i32),
}

fn time_stage(
    mut clock: impl FnMut() -> std::io::Result<u128>,
    operation: impl FnOnce() -> Result<(), i32>,
) -> Result<u64, StageError> {
    let start = clock().map_err(|error| StageError::Clock {
        when: "before",
        error,
    })?;
    operation().map_err(StageError::Syscall)?;
    let end = clock().map_err(|error| StageError::Clock {
        when: "after",
        error,
    })?;
    end.checked_sub(start)
        .and_then(|ns| u64::try_from(ns).ok())
        .ok_or_else(|| StageError::Clock {
            when: "after",
            error: std::io::Error::other("elapsed time is out of range"),
        })
}

fn report_stage_failure(stage: Stage, failure: StageError) -> i32 {
    match failure {
        StageError::Syscall(errno) => line(Line::Failed(stage, errno)),
        StageError::Clock { when, error } => {
            // Leave this stage unreported in protocol 1. Stderr gives the
            // clock error without putting a syscall failure on the wire.
            writeln!(
                std::io::stderr().lock(),
                "CLOCK_BOOTTIME {when} {stage}: {error}"
            )
            .ok();
        }
    }
    EXIT_FAILED
}

/// Whether CAP_SYS_ADMIN is in this process's effective set.
fn has_sys_admin() -> Option<bool> {
    let mut header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [CapData::default(); 2];
    // SAFETY: a version-3 header and the two data structs it names.
    let rc = unsafe { libc::syscall(libc::SYS_capget, &raw mut header, data.as_mut_ptr()) };
    (rc == 0).then(|| data[0].effective & (1 << CAP_SYS_ADMIN) != 0)
}

fn probe() -> i32 {
    line(Line::Version(PROTOCOL));
    match has_sys_admin() {
        Some(true) => {
            line(Line::CapEffective);
            EXIT_OK
        }
        Some(false) => {
            line(Line::CapAbsent);
            EXIT_FAILED
        }
        None => {
            line(Line::CapUnknown(errno()));
            EXIT_FAILED
        }
    }
}

/// Whether `/proc/self/fdinfo/FD` lists an exclusive flock on that open
/// file description; `None` when procfs could not tell.
fn holds_flock(fd: i32) -> Option<bool> {
    let text = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
    Some(
        text.lines()
            .any(|l| l.starts_with("lock:") && l.contains("FLOCK") && l.contains("WRITE")),
    )
}

fn trim(ppid: i32, dir: i32, lock: i32) -> i32 {
    // SAFETY: plain prctl and getppid calls.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
            return refuse(&format!("pdeathsig {}", errno()));
        }
        if libc::getppid() != ppid {
            return refuse("parent gone");
        }
    }
    line(Line::Version(PROTOCOL));
    if has_sys_admin() != Some(true) {
        return refuse("cap_sys_admin is not effective");
    }
    // SAFETY: zeroed out-structs for fstat and fstatfs.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir, &raw mut st) } != 0 {
        return refuse(&format!("target {}", errno()));
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return refuse("target is not a directory");
    }
    // SAFETY: as above.
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(dir, &raw mut sfs) } != 0 {
        return refuse(&format!("target {}", errno()));
    }
    // The kernel uses this magic for the ext family. FITRIM determines
    // whether this filesystem and device support discard.
    if sfs.f_type != libc::EXT4_SUPER_MAGIC {
        return refuse(&format!("fstype 0x{:x}", sfs.f_type));
    }
    match holds_flock(lock) {
        Some(true) => line(Line::LockHeld),
        _ => line(Line::LockUnverified),
    }
    // SAFETY: f_fsid is two plain ints however libc names its fields.
    let fsid: [i32; 2] = unsafe { std::mem::transmute(sfs.f_fsid) };
    line(Line::Target {
        device: &format!("{}:{}", libc::major(st.st_dev), libc::minor(st.st_dev)),
        fsid: &format!(
            "{:08x}{:08x}",
            fsid[0].cast_unsigned(),
            fsid[1].cast_unsigned()
        ),
    });

    match time_stage(now_ns, || {
        // SAFETY: syncfs on a descriptor validated above.
        if unsafe { libc::syncfs(dir) } != 0 {
            return Err(errno());
        }
        Ok(())
    }) {
        Ok(ns) => line(Line::SyncOk(ns)),
        Err(failure) => return report_stage_failure(Stage::Sync, failure),
    }

    let mut range = FstrimRange {
        start: 0,
        len: u64::MAX,
        minlen: 0,
    };
    match time_stage(now_ns, || {
        // SAFETY: FITRIM with a valid fstrim_range for the call's duration.
        if unsafe { libc::ioctl(dir, FITRIM as _, &raw mut range) } != 0 {
            return Err(errno());
        }
        Ok(())
    }) {
        Ok(ns) => line(Line::TrimOk {
            bytes: range.len,
            ns,
        }),
        Err(failure) => return report_stage_failure(Stage::Trim, failure),
    }
    EXIT_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock_error() -> std::io::Error {
        std::io::Error::from_raw_os_error(libc::EIO)
    }

    #[test]
    fn bad_start_read_skips_the_syscall() {
        let result = time_stage(|| Err(clock_error()), || panic!("syscall must not run"));
        assert!(matches!(
            result,
            Err(StageError::Clock { when: "before", error })
                if error.raw_os_error() == Some(libc::EIO)
        ));
    }

    #[test]
    fn bad_end_read_preserves_the_clock_error_after_the_syscall() {
        let ran = std::cell::Cell::new(false);
        let result = time_stage(
            || {
                if ran.get() {
                    Err(clock_error())
                } else {
                    Ok(20)
                }
            },
            || {
                ran.set(true);
                Ok(())
            },
        );
        assert!(matches!(
            result,
            Err(StageError::Clock { when: "after", error })
                if error.raw_os_error() == Some(libc::EIO)
        ));
    }

    #[test]
    fn a_syscall_error_wins_without_an_end_read() {
        let mut reads = 0;
        let result = time_stage(
            || {
                reads += 1;
                Ok(20)
            },
            || Err(libc::EOPNOTSUPP),
        );
        assert_eq!(reads, 1);
        assert!(matches!(result, Err(StageError::Syscall(libc::EOPNOTSUPP))));
    }

    #[test]
    fn elapsed_time_must_fit_the_wire() {
        let timed = |start, end| {
            let mut reads = [start, end].into_iter();
            time_stage(|| Ok(reads.next().expect("two readings")), || Ok(()))
        };
        assert!(matches!(timed(20, 25), Ok(5)));
        assert!(matches!(timed(20, 20), Ok(0)));
        for end in [19, u128::from(u64::MAX) + 21] {
            assert!(matches!(
                timed(20, end),
                Err(StageError::Clock { when: "after", .. })
            ));
        }
    }
}
