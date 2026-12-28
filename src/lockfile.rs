//! Compatibility surface for lock acquisition and lock-record operations.
//!
//! The implementation lives under `lock/`; process identity primitives live
//! under `process/`; the protocol shared with the rustc guard (tokens,
//! layout, probe, wire literals) is the `brokkr_lock` crate.

#[path = "lock/mod.rs"]
mod lock;

pub(crate) use self::lock::MaintenancePhase;
pub use self::lock::*;
pub(crate) use self::lock::{
    activity, cell_cursor_path, collector, contended, layout, observe, queue, queue_dir, report,
    schema, total_lock_wait,
};
pub(crate) use self::lock::{escape_value, shell_quote, unescape_value};
