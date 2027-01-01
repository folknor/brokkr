//! The names brokkr gives entries under a Cargo target root.
//!
//! Cargo puts each profile's artifacts in `<target>/<profile dir>/`, and
//! brokkr shares that root with it: worktree targets and scratch live beside
//! the profile directories under exact names, and a custom Cargo profile
//! whose name matched one would build into it, so
//! [`crate::build::ProfileName`] refuses to select a profile that
//! [`reserved_reason`] names.
//!
//! Isolated caches (bench recipes, and what older brokkrs kept for sweeps and
//! fixtures) live one level down, in `crate::isolated_target`'s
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

/// Isolated rustflags caches, of bench recipes and of an older brokkr's sweeps:
/// `.rustflags-<key>`.
pub(crate) const RUSTFLAGS_LEAF: &str = ".rustflags-";

/// The key of a bench recipe's ordered rustflags: `v1-bench-<digest>`. XXH3-128
/// hashes `v1-bench` followed by a NUL, then each UTF-8 token prefixed by its
/// byte length as a little-endian u64.
pub(crate) fn rustflags_key(tokens: &[String]) -> String {
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    hash.update(b"v1-bench\0");
    for token in tokens {
        hash.update(&(token.len() as u64).to_le_bytes());
        hash.update(token.as_bytes());
    }
    format!("v1-bench-{:032x}", hash.digest128())
}

/// Isolated feature-unification caches: `.unify-<mode>[-<hash>]`.
pub(crate) const UNIFY_LEAF: &str = ".unify-";

/// An older brokkr's `[[fixture_lint]]` caches: `.fixture-<name>` and
/// `.fixture.<digest>`.
const FIXTURE_LEAF: &str = ".fixture-";
const FIXTURE_HASHED_LEAF: &str = ".fixture.";

/// Whether `name` is one brokkr gives, or gave, an isolated cache.
pub(crate) fn is_isolated_leaf(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let digest = |s: &str| brokkr_lock::RunToken::parse(s).is_some();
    let sweep = |s: &str| s.strip_prefix("v1-sweep-").is_some_and(digest);
    if let Some(key) = name.strip_prefix(RUSTFLAGS_LEAF) {
        return sweep(key)
            || key.strip_prefix("v1-bench-").is_some_and(|key| {
                key.split_once('-').map_or_else(
                    || digest(key),
                    |(recipe, owner)| digest(recipe) && digest(owner),
                )
            });
    }
    if let Some(key) = name.strip_prefix(UNIFY_LEAF) {
        let (mode, flags) = key
            .split_once('-')
            .map_or((key, None), |(m, f)| (m, Some(f)));
        return matches!(mode, "package" | "selected" | "workspace") && flags.is_none_or(sweep);
    }
    name.strip_prefix(FIXTURE_HASHED_LEAF).is_some_and(digest)
        || name.strip_prefix(FIXTURE_LEAF).is_some_and(|key| {
            !key.is_empty()
                && key.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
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
    use super::{is_isolated_leaf, reserved_reason};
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
    fn isolated_names_are_known_and_others_are_not() {
        for leaf in [
            ".fixture-lint",
            ".fixture.0123456789abcdef0123456789abcdef",
            ".unify-package",
            ".rustflags-v1-sweep-0123456789abcdef0123456789abcdef",
        ] {
            assert!(is_isolated_leaf(OsStr::new(leaf)), "{leaf}");
        }
        for name in [
            ".fixture-",
            ".fixture.0123",
            ".rustflags-recipe",
            ".unify-bogus",
            ".unify-",
            "unify-package",
            "debug",
            ".claim-x",
        ] {
            assert!(!is_isolated_leaf(OsStr::new(name)), "{name}");
        }
    }
}
