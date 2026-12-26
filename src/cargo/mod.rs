//! Typed Cargo and rustc facts shared by brokkr commands.
//!
//! [`metadata`] memoizes one `cargo metadata` snapshot per root, query and
//! environment for the invocation, with the indexed dependency graph;
//! `metadata::load_fresh` bypasses the cache for a script bench's per-arm
//! target resolution, and `metadata::forget` empties it after something that
//! may have written the tree. [`packages`] spells a package selection as cargo
//! flags and says which members of a snapshot it reaches. [`rustc`] parses
//! `rustc -vV` and caches it per root,
//! run from the project's directory so rustup selects its toolchain.

pub(crate) mod metadata;
pub(crate) mod packages;
pub(crate) mod rustc;
