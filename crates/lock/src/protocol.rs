//! Literal values shared by the lock holder and the standalone rustc guard.

pub const HOME_ENV: &str = "HOME";
pub const STATE_DIRECTORY: &str = ".brokkr";
pub const LOCK_FILE: &str = "brokkr.lock";
pub const COMPILE_LOCK_FILE: &str = "compile.lock";

/// The record key carrying the capability hash, also written on the
/// permanent lock inode for the guard.
pub const AUTH_KEY: &str = "auth";

pub const GUARD_INFO_ARG: &str = "--brokkr-guard-info";
/// Version of the guard handshake. The lock file and status reply use their
/// own field contracts.
/// Version 2: the guard follows the holder's relative-`HOME` anchor.
/// Version 3: a query reached through a nested wrapper chain is admitted as
/// a query, which brokkr's own wrapped compiler probes rely on.
/// Version 4: a compile beneath a script check is refused.
/// Version 5: so is one beneath the command of a `brokkr lock run`.
pub const GUARD_PROTOCOL: u32 = 5;
pub const GUARD_HANDSHAKE_PREFIX: &str = "brokkr-rustc-guard protocol=";
pub const GUARD_CAPABILITIES_KEY: &str = "capabilities";
pub const GUARD_CAPABILITIES: &str = "capability-lease-v1,query-bypass-v1,holder-home-v1,\
     nested-query-v1,script-check-v1,lock-run-v1";

pub fn guard_handshake() -> String {
    format!(
        "{GUARD_HANDSHAKE_PREFIX}{GUARD_PROTOCOL} {GUARD_CAPABILITIES_KEY}={GUARD_CAPABILITIES}"
    )
}
