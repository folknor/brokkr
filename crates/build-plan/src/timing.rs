//! Optional observations beside a request. Neither program needs the other
//! to understand them. Change the filename for an incompatible revision.

use serde::{Deserialize, Serialize};

pub const FILE: &str = "timing-v1.jsonl";

#[derive(Serialize, Deserialize)]
pub struct Timing {
    pub start: u64,
    pub end: u64,
    pub work: Work,
}

#[derive(Serialize, Deserialize)]
pub enum Work {
    Plan,
    Compile { unit: Option<u64>, success: bool },
}

/// Shared clock across the two processes, in microseconds.
pub fn now() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts is writable throughout the call.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    u64::try_from(ts.tv_sec * 1_000_000 + ts.tv_nsec / 1000).unwrap_or_default()
}
