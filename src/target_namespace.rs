//! The names brokkr owns directly under a Cargo target root.
//!
//! Cargo puts each profile's artifacts in `<target>/<profile dir>/`, and
//! brokkr shares that root with it: isolated sweep targets, worktree targets,
//! fixture-lint targets and scratch all live beside the profile directories.
//! A custom Cargo profile whose name matched one of brokkr's entries would
//! build into it, and `brokkr clean` would treat the profile's artifacts as
//! brokkr scratch. Every writer of a target-root entry takes its name from
//! here, and [`crate::build::ProfileName`] refuses to select a profile that
//! [`reserved_reason`] names, so the two cannot drift apart.
//!
//! Reservations are part of the config contract once a profile name is in
//! use: adding an entry here can turn a `profile = "<name>"` that loads
//! today into a refusal. Add one only with the user's approval.

/// Isolated rustflags targets for sweeps and bench recipes. Clean also uses
/// this prefix to find caches written with earlier key formats.
pub(crate) const RUSTFLAGS_PREFIX: &str = "rustflags-";

/// Sweeps and bench recipes apply flags differently and use separate caches.
pub(crate) enum RustflagsKeyDomain {
    Sweep,
    Bench,
}

impl RustflagsKeyDomain {
    /// Encode the ordered tokens as `v1-<domain>-<digest>`. XXH3-128 hashes
    /// `v1-<domain>` followed by a NUL, then each UTF-8 token
    /// prefixed by its byte length as a little-endian u64.
    pub(crate) fn key(self, tokens: &[String]) -> String {
        let version = "v1";
        let domain = match self {
            Self::Sweep => "sweep",
            Self::Bench => "bench",
        };
        let mut hash = xxhash_rust::xxh3::Xxh3::new();
        hash.update(version.as_bytes());
        hash.update(b"-");
        hash.update(domain.as_bytes());
        hash.update(b"\0");
        for token in tokens {
            hash.update(&(token.len() as u64).to_le_bytes());
            hash.update(token.as_bytes());
        }
        format!("{version}-{domain}-{:032x}", hash.digest128())
    }
}

/// Isolated feature-unification sweep targets: `unify-<mode>[-<hash>]`.
pub(crate) const UNIFY_PREFIX: &str = "unify-";

/// Per-entry `[[fixture_lint]]` targets: `fixture-<name>`.
pub(crate) const FIXTURE_PREFIX: &str = "fixture-";

/// Per-worktree targets: `brokkr-worktrees/<key>/<short>`.
pub(crate) const WORKTREES: &str = "brokkr-worktrees";

/// The scratch dir exported to tests as `TMPDIR`-style storage.
pub(crate) const TMP: &str = "tmp";

/// Pbfhogg's retired `verify` output dir. Keep reserving the exact name
/// while clean reclaims it under Cargo's target root.
pub(crate) const VERIFY: &str = "verify";

/// Entries Cargo itself creates at the target root, or profile names Cargo
/// treats specially. A custom profile cannot take these either. The rustdoc
/// phase shares Cargo's doc directory to keep the sweep's build cache warm
/// within its phase deadline. It reserves no additional profile name.
const CARGO_OWNED: &[&str] = &[
    "dev", "release", "test", "bench", "debug", "doc", "build", "package",
];

/// Exact brokkr-owned names.
const EXACT: &[&str] = &[WORKTREES, TMP, VERIFY];

/// Brokkr-owned name prefixes.
const PREFIXES: &[&str] = &[RUSTFLAGS_PREFIX, UNIFY_PREFIX, FIXTURE_PREFIX];

/// Why `name` cannot be a custom profile directory, or `None` when it is free.
pub(crate) fn reserved_reason(name: &str) -> Option<String> {
    if CARGO_OWNED.contains(&name) {
        return Some(format!(
            "`{name}` is a Cargo built-in profile or target-dir entry"
        ));
    }
    if EXACT.contains(&name) {
        return Some(format!(
            "`{name}` is a directory brokkr owns under the Cargo target root"
        ));
    }
    PREFIXES.iter().find(|p| name.starts_with(**p)).map(|p| {
        format!("`{name}` starts with `{p}`, a prefix brokkr owns under the Cargo target root")
    })
}

#[cfg(test)]
mod tests {
    use super::reserved_reason;

    #[test]
    fn brokkr_and_cargo_entries_are_reserved_and_others_are_free() {
        for name in [
            "dev",
            "debug",
            "doc",
            "tmp",
            "verify",
            "brokkr-worktrees",
            "rustflags-x",
            "unify-package",
            "fixture-a",
        ] {
            assert!(reserved_reason(name).is_some(), "{name}");
        }
        for name in ["corpus", "fast-dev", "unify", "fixture", "rustflags"] {
            assert!(reserved_reason(name).is_none(), "{name}");
        }
    }
}
