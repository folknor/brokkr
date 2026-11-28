//! Protocol shared with the separately installed, privileged fstrim helper.
//! Keep protocol 1's arguments and complete stdout lines readable by both
//! binaries. Supervision, syscall policy and stored reset records live outside
//! this module.

use std::fmt;

pub(crate) const VERSION: u32 = 1;
pub(crate) const PROBE: &str = "--probe";
pub(crate) const TRIM: &str = "--trim";
pub(crate) const EXIT_OK: i32 = 0;
pub(crate) const EXIT_FAILED: i32 = 1;

const HEADER: &str = "brokkr-fstrim ";
const CAP_EFFECTIVE: &str = "cap_sys_admin effective";
const CAP_ABSENT: &str = "cap_sys_admin absent";
const CAP_UNKNOWN: &str = "cap_sys_admin unknown ";
const REFUSED: &str = "refused ";
const LOCK_HELD: &str = "lock held";
const LOCK_UNVERIFIED: &str = "lock unverified";
const TARGET: &str = "target";
const SYNC: &str = "sync";
const DISCARD: &str = "trim";
const OK: &str = "ok";
const FAILED: &str = "failed";

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Sync,
    Trim,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Sync => SYNC,
            Self::Trim => DISCARD,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Line<'a> {
    Version(u32),
    CapEffective,
    CapAbsent,
    CapUnknown(i32),
    Refused(&'a str),
    LockHeld,
    LockUnverified,
    Target { device: &'a str, fsid: &'a str },
    SyncOk(u64),
    TrimOk { bytes: u64, ns: u64 },
    Failed(Stage, i32),
}

impl fmt::Display for Line<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version(version) => write!(f, "{HEADER}{version}"),
            Self::CapEffective => f.write_str(CAP_EFFECTIVE),
            Self::CapAbsent => f.write_str(CAP_ABSENT),
            Self::CapUnknown(errno) => write!(f, "{CAP_UNKNOWN}{errno}"),
            Self::Refused(why) => write!(f, "{REFUSED}{why}"),
            Self::LockHeld => f.write_str(LOCK_HELD),
            Self::LockUnverified => f.write_str(LOCK_UNVERIFIED),
            Self::Target { device, fsid } => write!(f, "{TARGET} {device} {fsid}"),
            Self::SyncOk(ns) => write!(f, "{SYNC} {OK} {ns}"),
            Self::TrimOk { bytes, ns } => write!(f, "{DISCARD} {OK} {bytes} {ns}"),
            Self::Failed(stage, errno) => write!(f, "{stage} {FAILED} {errno}"),
        }
    }
}

pub(crate) fn decimal(text: &str) -> Option<u32> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl<'a> Line<'a> {
    /// Decode one complete line. The caller owns the transcript order and
    /// any checks against the descriptor it sent.
    pub(crate) fn parse(line: &'a str) -> Option<Self> {
        match line {
            CAP_EFFECTIVE => return Some(Self::CapEffective),
            CAP_ABSENT => return Some(Self::CapAbsent),
            LOCK_HELD => return Some(Self::LockHeld),
            LOCK_UNVERIFIED => return Some(Self::LockUnverified),
            _ => {}
        }
        if let Some(version) = line.strip_prefix(HEADER) {
            if version.len() > 1 && version.starts_with('0') {
                return None;
            }
            return decimal(version).map(Self::Version);
        }
        if let Some(errno) = line.strip_prefix(CAP_UNKNOWN) {
            return i32::try_from(decimal(errno)?).ok().map(Self::CapUnknown);
        }
        if let Some(why) = line.strip_prefix(REFUSED) {
            return Some(Self::Refused(why));
        }
        let mut words = line.split(' ');
        match (words.next()?, words.next()?, words.next()?, words.next()) {
            (TARGET, device, fsid, None) => Some(Self::Target { device, fsid }),
            (SYNC, OK, ns, None) => Some(Self::SyncOk(ns.parse().ok()?)),
            (SYNC, FAILED, errno, None) => Some(Self::Failed(Stage::Sync, errno.parse().ok()?)),
            (DISCARD, OK, bytes, Some(ns)) if words.next().is_none() => Some(Self::TrimOk {
                bytes: bytes.parse().ok()?,
                ns: ns.parse().ok()?,
            }),
            (DISCARD, FAILED, errno, None) => Some(Self::Failed(Stage::Trim, errno.parse().ok()?)),
            _ => None,
        }
    }
}
