//! The names brokkr gives entries under a Cargo target root.
//!
//! Cargo puts each profile's artifacts in `<target>/<profile dir>/`, and
//! brokkr shares that root with it: worktree targets and scratch live beside
//! the profile directories under exact names, and a custom Cargo profile
//! whose name matched one would build into it, so
//! [`crate::build::ProfileName`] refuses to select a profile that
//! [`reserved_reason`] names.
//!
//! Isolated caches (sweep rustflags, feature unification, fixture lint,
//! bench recipes) live one level down, in `crate::isolated_target`'s
//! container, under the dot-led leaf names below. No profile name can
//! contain a dot, so no brokkr profile selection reaches them, and ownership
//! there is a marker rather than a name. Older brokkrs wrote them directly
//! under the target root as `rustflags-*`, `unify-*` and `fixture-*`; those
//! names are no longer reserved, since nothing brokkr writes or removes
//! lives there, and clean only reports such directories.
//!
//! Reservations are part of the config contract once a profile name is in
//! use: adding an entry here can turn a `profile = "<name>"` that loads
//! today into a refusal. Add one only with the user's approval.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

/// Isolated rustflags caches for sweeps and bench recipes:
/// `.rustflags-<key>`.
pub(crate) const RUSTFLAGS_LEAF: &str = ".rustflags-";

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

/// Isolated feature-unification caches: `.unify-<mode>[-<hash>]`.
pub(crate) const UNIFY_LEAF: &str = ".unify-";

/// A `[[fixture_lint]]` entry with an all-lowercase name: `.fixture-<name>`.
const FIXTURE_LEAF: &str = ".fixture-";

/// Any other entry: `.fixture.<XXH3-128 of the exact name>`. Entries whose
/// names differ only in case would share `.fixture-<name>` on a
/// case-folding store; a digest keeps them apart at a bounded length, and
/// the dot, outside the name charset, keeps the two forms from colliding.
const FIXTURE_HASHED_LEAF: &str = ".fixture.";

/// The leaf of a `[[fixture_lint]]` entry's cache.
pub(crate) fn fixture_leaf(name: &str) -> String {
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        format!(
            "{FIXTURE_HASHED_LEAF}{:032x}",
            xxhash_rust::xxh3::xxh3_128(name.as_bytes())
        )
    } else {
        format!("{FIXTURE_LEAF}{name}")
    }
}

/// Whether `name` is one brokkr gives an isolated cache.
pub(crate) fn is_isolated_leaf(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    [
        RUSTFLAGS_LEAF,
        UNIFY_LEAF,
        FIXTURE_LEAF,
        FIXTURE_HASHED_LEAF,
    ]
    .iter()
    .any(|p| {
        bytes
            .strip_prefix(p.as_bytes())
            .is_some_and(|rest| !rest.is_empty())
    })
}

/// The flat names older brokkrs gave isolated caches at the target root.
/// Clean names directories matching them and holding a `CACHEDIR.TAG`, as
/// possible leftovers to delete by hand; a name proves no ownership there.
pub(crate) const LEGACY_PREFIXES: &[&str] = &["rustflags-", "unify-", "fixture-"];

/// Per-worktree targets: `brokkr-worktrees/<key>/<commit id>`.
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

/// Why `name` cannot be a custom profile directory, or `None` when it is free.
pub(crate) fn reserved_reason(name: &str) -> Option<String> {
    if CARGO_OWNED.contains(&name) {
        return Some(format!(
            "`{name}` is a Cargo built-in profile or target-dir entry"
        ));
    }
    EXACT
        .contains(&name)
        .then(|| format!("`{name}` is a directory brokkr owns under the Cargo target root"))
}

#[cfg(test)]
mod tests {
    use super::{fixture_leaf, is_isolated_leaf, reserved_reason};
    use std::ffi::OsStr;

    #[test]
    fn brokkr_and_cargo_entries_are_reserved_and_others_are_free() {
        for name in ["dev", "debug", "doc", "tmp", "verify", "brokkr-worktrees"] {
            assert!(reserved_reason(name).is_some(), "{name}");
        }
        for name in [
            "corpus",
            "fast-dev",
            "unify-package",
            "fixture-a",
            "rustflags-x",
        ] {
            assert!(reserved_reason(name).is_none(), "{name}");
        }
    }

    #[test]
    fn fixture_leaves_differ_by_case_and_are_isolated_names() {
        let (lower, upper) = (fixture_leaf("lint"), fixture_leaf("Lint"));
        assert_eq!(lower, ".fixture-lint");
        assert_ne!(lower.to_lowercase(), upper.to_lowercase());
        assert_ne!(fixture_leaf("LINT"), upper);
        for leaf in [
            lower.as_str(),
            upper.as_str(),
            ".unify-package",
            ".rustflags-v1-sweep-0",
        ] {
            assert!(is_isolated_leaf(OsStr::new(leaf)), "{leaf}");
        }
        for name in [".fixture-", ".unify-", "unify-package", "debug", ".claim-x"] {
            assert!(!is_isolated_leaf(OsStr::new(name)), "{name}");
        }
    }
}
