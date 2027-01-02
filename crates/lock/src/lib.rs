//! The machine lock's shared protocol: what the brokkr holder and the
//! standalone `brokkr-rustc-guard` must agree on byte for byte.
//!
//! - [`protocol`]: file names, the `auth` record key and the guard handshake.
//! - [`auth`]: the `auth` line on the permanent lock inode, written by the
//!   holder and read by the guard, with the guard's read budget.
//! - [`token`]: the 128-bit tokens (capability nonce, its published hash,
//!   acquisition and run identities) and the entropy they are minted from.
//! - [`queries`]: one check's compiler answers, shared with the guard and front end.
//! - [`probe`]: the non-blocking shared flock observation.
//! - [`layout`]: the private state directory and the lock files inside it.
//! - [`home`]: the HOME and state-root rules, over a caller-supplied lookup.
//!
//! The holder record codec stays with the holder in brokkr: it samples live
//! process identity, which the guard never needs.

pub mod auth;
pub mod home;
pub mod layout;
pub mod probe;
pub mod protocol;
pub mod queries;
pub mod token;

pub use layout::{LockLayout, PrivateDir};
pub use token::{AcqId, AuthHash, Nonce, RunToken, identity_bytes};
