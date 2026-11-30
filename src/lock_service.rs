//! Compatibility re-exports for the lock control service.

#[path = "lock/service.rs"]
mod service;
#[path = "lock/termination.rs"]
pub(crate) mod termination;

pub use self::service::*;
