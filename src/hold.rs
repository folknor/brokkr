//! The compilation capability: what lets a rustc run while brokkr holds the
//! lock, and what the lock holder hands its own descendants so they qualify.
//!
//! # Why a capability rather than an inference
//!
//! The guard (`src/bin/rustc_guard.rs`) used to decide that a rustc was
//! brokkr's own by walking `/proc` for an ancestor whose `comm` was `brokkr`.
//! Two things are wrong with that. It is spoofable - any executable *named*
//! `brokkr` admits every compiler beneath it, and a shell copied to that name
//! is enough. And it is an inference about process shape, so it fails in every
//! environment where process shape is not visible: a PID namespace, a
//! restricted `/proc`, a child that reparents. When it fails, it fails in the
//! worst possible direction, refusing the one process that must be allowed,
//! because for brokkr's own builds the lock is *always* held - brokkr is the
//! holder.
//!
//! So the holder marks its descendants instead. The mark is a per-acquisition
//! nonce, minted when a hold begins and inherited by every process the holder
//! starts. Inheritance is the whole point: it reaches a grandchild cargo
//! spawned by a test binary or a script check without brokkr having to predict
//! which executables might eventually invoke cargo.
//!
//! # Why the nonce is per-acquisition and not per-process
//!
//! An identity built from the holder's pid, starttime and boot id names the
//! *process*, not the *hold*. One long-lived brokkr can take hold A, spawn a
//! child, release A, and later take hold B; the child's mark still matches,
//! and it is admitted into a window it was never authorized for. The nonce is
//! minted per `LockInner`, so a nested (re-entrant) acquire shares it and a
//! genuinely new hold in the same process does not.
//!
//! # What is published, and what is handed out
//!
//! The nonce goes to descendants through the environment. Only its *hash* is
//! written to the lock file, so reading the world-readable lock file does not
//! hand a bystander a working capability. That is a guard against accident and
//! casual forgery, not a security boundary: a same-user process can read
//! `/proc/<pid>/environ` of any descendant, and this fence never claimed
//! otherwise.

//!
//! # Where the guard finds the holder's lock
//!
//! The guard resolves the lock from its own `HOME`. A relative `HOME` names a
//! different directory from every cwd, and rustc runs in the package
//! directory, not the holder's, so a holder with `HOME=h` and its own
//! compilers would lease two different compile locks. The capability
//! therefore carries the holder's relative `HOME` spelling and its absolute
//! cwd beside the nonce. The guard uses them only when its own `HOME` is the
//! same relative spelling and its cwd is another directory, so one that sets a
//! different `HOME` keeps choosing its own lock. An absolute `HOME` needs no
//! hint and none is sent. Both values are stamped, empty when there is no
//! hint, with every owned nonce, so a fresh hold always replaces an inherited
//! hint.

use std::path::Path;

use crate::child_env::{
    CAPABILITY_ENV, HOLD_CWD_ENV, HOLD_HOME_ENV, LEASE_MARKER_ENV, RUSTC_INFO_CACHE_ENV,
};
use crate::lockfile::{AuthHash, Nonce};

/// One hold's compilation capability: the nonce and, for a holder whose
/// `HOME` is relative, where that `HOME` was anchored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Capability {
    nonce: Nonce,
    relative_home: Option<RelativeHome>,
}

/// A relative `HOME` spelling and the absolute cwd it resolved against.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RelativeHome {
    home: String,
    cwd: String,
}

impl Capability {
    /// The capability for a hold on `lock`. The hint is attached only when
    /// `lock` is the global lock under the current relative `HOME`, so a
    /// scratch lock never advertises the real one, and only when both values
    /// are UTF-8, since the nextest lane renders them as text.
    pub(crate) fn for_lock(nonce: Nonce, lock: &Path) -> Self {
        let relative_home = crate::user_dirs::home().and_then(|home| {
            let cwd = std::env::current_dir().ok()?;
            RelativeHome::new(&home, &cwd, lock)
        });
        Self {
            nonce,
            relative_home,
        }
    }

    #[cfg(test)]
    pub(crate) fn expose(&self) -> &str {
        self.nonce.expose()
    }

    /// The three entries a child carries for this capability.
    pub(crate) fn env(&self) -> [(String, String); 3] {
        let (home, cwd) = self
            .relative_home
            .as_ref()
            .map_or((String::new(), String::new()), |hint| {
                (hint.home.clone(), hint.cwd.clone())
            });
        [
            (CAPABILITY_ENV.to_owned(), self.nonce.expose().to_owned()),
            (HOLD_HOME_ENV.to_owned(), home),
            (HOLD_CWD_ENV.to_owned(), cwd),
        ]
    }
}

impl RelativeHome {
    fn new(home: &Path, cwd: &Path, lock: &Path) -> Option<Self> {
        if home.is_absolute() || !cwd.is_absolute() {
            return None;
        }
        if crate::user_dirs::lock_file_at(Some(home)).as_deref() != Some(lock) {
            return None;
        }
        Some(Self {
            home: home.to_str()?.to_owned(),
            cwd: cwd.to_str()?.to_owned(),
        })
    }
}

/// The capability to stamp onto a child, if this process holds one.
///
/// The capability lives on the active `LockInner`; looking it up there ties
/// it to the hold whose lock-file record publishes its hash. Cloning it here
/// lets a spawn finish constructing its environment without extending the
/// lock's lifetime.
pub(crate) fn capability() -> Option<Capability> {
    crate::lockfile::current_capability()
}

/// Environment entries emitted by the hold policy. Keeping these as values
/// also lets process engines without a `Command` handle render the same
/// entries into their own configuration.
pub(crate) fn child_env() -> Vec<(String, String)> {
    let mut env = Vec::with_capacity(4);
    if let Some(capability) = capability() {
        env.extend(capability.env());
    }
    // Unconditional, hold or no hold: replay protection is about what a cargo
    // READS, not about what this process is authorized to do.
    env.push((RUSTC_INFO_CACHE_ENV.to_owned(), "0".to_owned()));
    env
}

/// The published hash of the capability this process INHERITED - the nonce
/// of whatever hold its ancestor owned when it was spawned - or `None` when it
/// inherited none.
///
/// Distinct from [`capability`], which is the hold this process itself owns:
/// a brokkr that takes its own hold stamps that nonce over the inherited one on
/// its children, and the inherited value never becomes an owned one. What the
/// inherited hash is for is recognising, while waiting for the lock, that the
/// current holder is this process's own ancestor (`lockfile::acquire`).
pub fn inherited_capability_hash() -> Option<AuthHash> {
    std::env::var(CAPABILITY_ENV)
        .ok()
        .and_then(|n| Nonce::parse(&n))
        .map(|nonce| nonce.auth_hash())
}

/// Stamp the current capability onto a child command.
///
/// Called at the end of shared child-policy construction, after caller env and
/// the other policy steps. Direct `Command` constructors must use that policy
/// too if their descendants need the hold capability.
pub fn stamp(cmd: &mut std::process::Command) {
    for (name, value) in child_env() {
        cmd.env(name, value);
    }
}

/// Whether this process is running inside a compilation the guard admitted.
///
/// A brokkr command started from there cannot take a *fresh* hold: it would take
/// `brokkr.lock` and then wait forever for an exclusive compile lease that its
/// own waiting ancestor holds a share of. See `lockfile::acquire`.
pub fn inside_admitted_compilation() -> bool {
    std::env::var_os(LEASE_MARKER_ENV).is_some_and(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn a_minted_nonce_is_thirty_two_hex_chars() {
        let n = Nonce::mint().expect("/dev/urandom readable on any test host");
        assert_eq!(n.expose().len(), 32);
        assert!(n.expose().bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn two_minted_nonces_differ() {
        // Not a randomness test - a guard against a constant sneaking in.
        assert_ne!(Nonce::mint().unwrap(), Nonce::mint().unwrap());
    }

    #[test]
    fn the_hash_is_stable_and_hides_the_nonce() {
        let n = Nonce::parse("0123456789abcdef0123456789abcdef").unwrap();
        let other = Nonce::parse("0123456789abcdef0123456789abcdee").unwrap();
        assert_eq!(n.auth_hash(), n.auth_hash());
        assert_ne!(n.auth_hash().as_str(), n.expose());
        assert_ne!(n.auth_hash(), other.auth_hash());
    }

    #[test]
    fn only_the_global_lock_under_a_relative_home_carries_a_hint() {
        let cwd = Path::new("/work/project");
        let home = Path::new("state");
        let global = crate::user_dirs::lock_file_at(Some(home)).unwrap();
        let hint = RelativeHome::new(home, cwd, &global).expect("relative home hint");
        assert_eq!(hint.home, "state");
        assert_eq!(hint.cwd, "/work/project");

        let absolute = Path::new("/home/u");
        let absolute_lock = crate::user_dirs::lock_file_at(Some(absolute)).unwrap();
        assert_eq!(RelativeHome::new(absolute, cwd, &absolute_lock), None);
        assert_eq!(
            RelativeHome::new(home, cwd, Path::new("/scratch/brokkr.lock")),
            None
        );
        assert_eq!(RelativeHome::new(home, Path::new("rel"), &global), None);
    }

    #[test]
    fn a_capability_without_a_hint_stamps_empty_hint_values() {
        let nonce = Nonce::parse("0123456789abcdef0123456789abcdef").unwrap();
        let capability = Capability {
            nonce,
            relative_home: None,
        };
        let env: std::collections::HashMap<_, _> = capability.env().into_iter().collect();
        assert_eq!(
            env.get(CAPABILITY_ENV).map(String::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(env.get(HOLD_HOME_ENV).map(String::as_str), Some(""));
        assert_eq!(env.get(HOLD_CWD_ENV).map(String::as_str), Some(""));
    }

    #[test]
    fn stamp_disables_the_probe_cache_without_a_capability() {
        let mut cmd = std::process::Command::new("/bin/true");
        stamp(&mut cmd);
        let env: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        assert_eq!(env.get(RUSTC_INFO_CACHE_ENV).map(String::as_str), Some("0"));
        if let Some(capability) = capability() {
            assert_eq!(
                env.get(CAPABILITY_ENV).map(String::as_str),
                Some(capability.expose())
            );
        } else {
            assert!(!env.contains_key(CAPABILITY_ENV));
        }
    }
}
