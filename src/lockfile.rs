//! Compatibility surface for lock acquisition and lock-record operations.
//!
//! The implementation lives under `lock/`; process identity primitives live
//! under `process/`.

#[path = "lock/mod.rs"]
mod lock;

pub use self::lock::*;
pub(crate) use self::lock::{AcqId, AuthHash, MaintenancePhase, Nonce, RunToken};
pub(crate) use self::lock::{GUARD_HANDSHAKE_PREFIX, GUARD_INFO_ARG, GUARD_PROTOCOL};
pub(crate) use self::lock::{
    activity, cell_cursor_path, collector, layout, observe, queue, queue_dir, report, schema,
    total_lock_wait,
};
pub(crate) use self::lock::{escape_value, shell_quote, unescape_value};
