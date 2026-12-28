//! What brokkr hands a program about the peers it built for it: the
//! launcher and snapshot paths, and how each peer was built.
//!
//! [`bind_peers`] alone knows the names, the `_N` numbering and which
//! inherited names go. `run --with`, `serve` and a stack's once steps keep
//! their own launcher lifetimes, pinning and detachment.
//!
//! A [`Provenance`] describes the build this invocation asked for, not the
//! snapshot's bytes: a reused snapshot gets the current build's. Its checkout
//! is sampled before that build's cargo starts and never revised, since by the
//! time a peer is probed later builds may have changed the tree.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use brokkr_child_env::{
    WITH_ARTIFACT_ENV, WITH_COMMIT_ENV, WITH_DIRTY_ENV, WITH_EXE_ENV, WITH_FEATURE_FLAGS_ENV,
    WITH_FEATURES_ENV, WITH_KEYS, WITH_PROFILE_ENV,
};

use super::probed::{FrozenEnv, Program};
use crate::error::DevError;
use crate::git::CheckoutObservation;

/// The longest feature text handed over. The kernel refuses an exec with one
/// string over 128 KiB, and joining flags that each fitted in argv can pass
/// that, so a longer text is left out rather than failing the launch.
const FEATURE_TEXT_LIMIT: usize = 16 << 10;

/// How one executable was built.
#[derive(Debug, Clone)]
pub(crate) struct Provenance {
    pub(crate) checkout: CheckoutObservation,
    /// The selected profile's name, as cargo spells it.
    pub(crate) profile: String,
    /// What cargo resolved for the executable's own unit.
    pub(crate) features: Vec<String>,
    /// The feature arguments cargo was given.
    pub(crate) feature_flags: Vec<String>,
}

/// A probed snapshot with the facts of its build.
#[derive(Debug, Clone)]
pub(crate) struct BuiltProgram {
    pub(crate) program: Program,
    pub(crate) provenance: Provenance,
}

/// The variables that describe `peers` to `outer`, each paired in order with
/// its launcher. Several peers number every name from `_1`.
///
/// Every inherited name of the family is dropped from `outer` and from each
/// peer's record, so an absent one means unknown. The peer launcher falls
/// back to the peer's record for what its caller left alone, so filtering
/// `outer` alone would bring a stale name back. With no peers nothing changes.
pub(crate) fn bind_peers<'a>(
    outer: &mut FrozenEnv,
    peers: &mut [BuiltProgram],
    launchers: impl ExactSizeIterator<Item = &'a Path>,
) -> Result<Vec<(OsString, OsString)>, DevError> {
    if launchers.len() != peers.len() {
        return Err(DevError::Internal(format!(
            "{} peers have {} launchers",
            peers.len(),
            launchers.len()
        )));
    }
    if peers.is_empty() {
        return Ok(Vec::new());
    }
    outer.remove_where(is_peer_key);
    let several = peers.len() > 1;
    let mut bindings = Vec::new();
    for (index, (peer, launcher)) in peers.iter_mut().zip(launchers).enumerate() {
        peer.program.env.remove_where(is_peer_key);
        for (key, value) in describe(peer, launcher) {
            let key = if several {
                format!("{key}_{}", index + 1)
            } else {
                key.to_owned()
            };
            bindings.push((key.into(), value));
        }
    }
    Ok(bindings)
}

fn describe(peer: &BuiltProgram, launcher: &Path) -> Vec<(&'static str, OsString)> {
    let built = &peer.provenance;
    let mut out = vec![
        (WITH_EXE_ENV, launcher.as_os_str().to_owned()),
        (WITH_ARTIFACT_ENV, peer.program.path.as_os_str().to_owned()),
        (WITH_PROFILE_ENV, built.profile.clone().into()),
    ];
    if let Some(commit) = &built.checkout.commit {
        out.push((WITH_COMMIT_ENV, commit.as_str().into()));
    }
    if let Some(dirty) = built.checkout.dirty {
        out.push((WITH_DIRTY_ENV, if dirty { "1" } else { "0" }.into()));
    }
    for (key, text) in [
        (WITH_FEATURES_ENV, built.features.join(",")),
        (WITH_FEATURE_FLAGS_ENV, built.feature_flags.join(" ")),
    ] {
        if text.len() <= FEATURE_TEXT_LIMIT {
            out.push((key, text.into()));
        }
    }
    out
}

/// Whether `key` is one of the names above, bare or numbered.
fn is_peer_key(key: &OsStr) -> bool {
    WITH_KEYS.iter().any(|name| {
        key.as_bytes()
            .strip_prefix(name.as_bytes())
            .is_some_and(|rest| match rest {
                [] => true,
                [b'_', digits @ ..] => !digits.is_empty() && digits.iter().all(u8::is_ascii_digit),
                _ => false,
            })
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::launch::probed::test_env;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn peer(name: &str, commit: Option<&str>, dirty: Option<bool>) -> BuiltProgram {
        BuiltProgram {
            program: Program {
                path: Path::new("/store").join(name),
                env: test_env(),
            },
            provenance: Provenance {
                checkout: CheckoutObservation {
                    commit: commit.map(|commit| commit.parse().unwrap()),
                    dirty,
                },
                profile: "corpus".into(),
                features: vec!["a".into(), "b".into()],
                feature_flags: vec!["--features".into(), "a dep/x".into()],
            },
        }
    }

    fn bind(
        outer: &mut FrozenEnv,
        peers: &mut [BuiltProgram],
        launchers: &[&str],
    ) -> Vec<(OsString, OsString)> {
        bind_peers(outer, peers, launchers.iter().map(Path::new)).unwrap()
    }

    fn text(bindings: &[(OsString, OsString)]) -> Vec<String> {
        bindings
            .iter()
            .map(|(key, value)| format!("{}={}", key.to_str().unwrap(), value.to_str().unwrap()))
            .collect()
    }

    #[test]
    fn one_peer_is_described_without_a_suffix() {
        let mut peers = [peer("app", Some(COMMIT), Some(false))];
        let bindings = bind(&mut test_env(), &mut peers, &["/launch/peer"]);
        assert_eq!(
            text(&bindings),
            [
                "BROKKR_WITH_EXE=/launch/peer",
                "BROKKR_WITH_ARTIFACT=/store/app",
                "BROKKR_WITH_PROFILE=corpus",
                "BROKKR_WITH_COMMIT=0123456789abcdef0123456789abcdef01234567",
                "BROKKR_WITH_DIRTY=0",
                "BROKKR_WITH_FEATURES=a,b",
                "BROKKR_WITH_FEATURE_FLAGS=--features a dep/x",
            ]
        );
    }

    #[test]
    fn numbered_peers_keep_their_own_facts_and_omit_unknown_ones() {
        let mut peers = [
            peer("app", Some(COMMIT), Some(true)),
            peer("tool", None, None),
        ];
        peers[1].provenance.features.clear();
        peers[1].provenance.feature_flags = vec!["x".repeat(FEATURE_TEXT_LIMIT + 1)];
        assert!(bind_peers(&mut test_env(), &mut peers, [Path::new("/one")].into_iter()).is_err());
        let bindings = bind(&mut test_env(), &mut peers, &["/one", "/two"]);
        assert_eq!(
            text(&bindings)[3..],
            [
                "BROKKR_WITH_COMMIT_1=0123456789abcdef0123456789abcdef01234567",
                "BROKKR_WITH_DIRTY_1=1",
                "BROKKR_WITH_FEATURES_1=a,b",
                "BROKKR_WITH_FEATURE_FLAGS_1=--features a dep/x",
                "BROKKR_WITH_EXE_2=/two",
                "BROKKR_WITH_ARTIFACT_2=/store/tool",
                "BROKKR_WITH_PROFILE_2=corpus",
                "BROKKR_WITH_FEATURES_2=",
            ]
        );
    }

    #[test]
    fn inherited_bindings_reach_neither_the_program_nor_the_peer() {
        let stale = ["BROKKR_WITH_EXE_4", "BROKKR_WITH_COMMIT"];
        let kept = [
            "BROKKR_WITH_TIMEOUT",
            "BROKKR_WITH_EXE_",
            "BROKKR_WITH_EXE_4X",
            "HOME",
        ];
        let seeded = || {
            let mut env = test_env();
            for key in stale.iter().chain(&kept) {
                env.set(*key, "inherited");
            }
            env
        };
        let names = |env: &FrozenEnv, additions| {
            let full = env.with_additions(additions);
            move |key: &str| full.get(OsStr::new(key)).cloned()
        };

        let mut outer = seeded();
        assert!(bind(&mut outer, &mut [], &[]).is_empty());
        let get = names(&outer, Vec::new());
        assert!(stale.iter().all(|key| get(key).is_some()));

        let mut peers = [peer("app", None, None)];
        peers[0].program.env = seeded();
        let bindings = bind(&mut outer, &mut peers, &["/launch/peer"]);
        for (env, additions) in [(&outer, bindings), (&peers[0].program.env, Vec::new())] {
            let get = names(env, additions);
            assert!(stale.iter().all(|key| get(key).is_none()));
            assert!(kept.iter().all(|key| get(key).is_some()));
        }
    }
}
