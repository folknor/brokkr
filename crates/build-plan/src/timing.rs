//! The outcome filename opts into this extension. A plain outcome stays
//! readable by callers which refuse unknown fields.

use serde::{Deserialize, Serialize};

pub const OUTCOME: &str = "outcome-timed-v1.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timings {
    pub planning: (u64, u64),
    pub compilers: Vec<Call>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    pub start: u64,
    pub end: u64,
    pub unit: Option<u64>,
    pub success: bool,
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
