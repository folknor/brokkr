//! What counts as the same observation and the same artifacts: a lane's
//! snapshot and the digests read from it, and the comparison a rebuilt lane
//! is held to its plan with.
//!
//! Two comparisons live here and they are different claims. A snapshot
//! recheck ([`snapshot_drift`]) rereads a fixed set of paths and asks whether
//! any file's content moved. A drift check ([`DriftCheck`]) takes what a build
//! produced - the selected executables, the runtime index, the support
//! executables - and holds it to the plan. When each is taken is the parent's
//! decision: `prepare` snapshots straight after a lane's authoritative build,
//! lists from that snapshot's digests and rechecks it before accepting the
//! lane; `test_phase` rechecks or rebuilds at lane entry; the serial gate and
//! `brokkr test` compare the builds they own.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use super::super::artifacts::{BuildRuntimeIndex, TestBinary, drop_excluded, filter_binaries};
use super::super::cargo_call::test_binaries_as_selected;
use super::super::selection::CargoTargetSelector;
use super::super::support::{SupportArtifact, support_fingerprint};
use super::super::{ArtifactFingerprint, PlannedArtifact, artifact_drift};
use super::{LaneInputs, PreparedLane, PreparedResolution};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::PlannedSweep;
use crate::test_runner::{HashSite, hash_file_at};

/// Build a lane's shape again and prove what it is about to run is what was
/// planned. A no-op build normally (and the rebuild re-uplifts the support
/// binaries a later lane's build may have replaced). Under a certifying claim
/// a difference is a hard error for the lane, never a silent re-plan - a plan
/// that follows the artifacts around certifies whatever happens to be on disk.
///
/// What is verified, precisely: every test executable by path and content,
/// and - where the lane prepared one - the runtime index's fingerprint
/// ([`BuildRuntimeIndex::fingerprint`]: build-script env, out dirs and
/// link-search dirs, support bins by path and content), which is everything
/// the launch envelope is derived from besides the lane's own env. Checked
/// once EVERY resolution of the lane has been rebuilt, since one resolution's
/// build can rewrite another's artifacts in place, and nothing builds between
/// this check and the lane's first launch. What is not verified: the contents
/// of link-search directories (dylibs a build script placed there), which no
/// artifact stream names. A serial or doc-only lane comes here only when its
/// harnesses cannot go through the shim; otherwise its own `cargo test` build
/// is held to the plan when it finishes
/// the same comparison over the
/// build that actually executes, and nothing is rebuilt first.
///
/// `support` is what the lane's `build_packages` pre-builds just produced
/// ([`super::super::support::run_sweep_pre_build`]); hashed here, after the
/// lane's builds, and held to [`PreparedLane::support_fingerprint`].
///
/// Returns the differences rather than failing on them: a certifying lane
/// turns any into [`drift_error`], and a lane that is not certifying is not
/// refused for a plan that went stale (see `run_test_lane`). Operational
/// failures (a build that does not build) are errors.
pub(crate) fn lane_drift_of(
    console: &ConsoleSession,
    inputs: &LaneInputs<'_>,
    sweep: &PlannedSweep,
    prepared: &PreparedLane,
    support: &[SupportArtifact],
) -> Result<Vec<String>, DevError> {
    let env_refs = prepared.env.refs();
    // Every lane's recorded selection is the complete argv its build used.
    lane_drift_with(
        prepared,
        |r| {
            test_binaries_as_selected(
                console,
                inputs.project_root,
                &r.selection,
                &env_refs,
                inputs.commands,
                &sweep.owner("check", r.resolution.as_deref()),
                // The build being repeated has said its warnings.
                None,
            )
        },
        support,
    )
}

/// The error a lane fails with when its artifacts are not the planned ones.
pub(in crate::check_cmd) fn drift_error(label: &str, drift: &[String]) -> DevError {
    DevError::Build(format!(
        "sweep '{label}': artifacts changed since the plan - {}. The lane would run binaries the plan \
         never enumerated, so it does not run at all.",
        drift.join("; ")
    ))
}

/// A lane's drift as the error a certifying lane fails with, over a given
/// build step: how the tests drive the comparison without cargo.
#[cfg(test)]
pub(in crate::check_cmd) fn verify_lane_with(
    sweep: &PlannedSweep,
    prepared: &PreparedLane,
    build: impl FnMut(&PreparedResolution) -> Result<(Vec<TestBinary>, BuildRuntimeIndex), DevError>,
    support: &[SupportArtifact],
) -> Result<(), DevError> {
    match lane_drift_with(prepared, build, support)? {
        drift if drift.is_empty() => Ok(()),
        drift => Err(drift_error(&sweep.label, &drift)),
    }
}

/// [`lane_drift_of`] over a given build step: rebuild every resolution, then
/// hash, then compare. Every build comes first and every hash after: hashing
/// between builds would certify a file the next resolution's build then
/// rewrote.
fn lane_drift_with(
    prepared: &PreparedLane,
    mut build: impl FnMut(&PreparedResolution) -> Result<(Vec<TestBinary>, BuildRuntimeIndex), DevError>,
    support: &[SupportArtifact],
) -> Result<Vec<String>, DevError> {
    let mut rebuilt: Vec<(Option<String>, Vec<TestBinary>)> = Vec::new();
    let mut indexes = Vec::new();
    for resolution in &prepared.resolutions {
        let (binaries, idx) = build(resolution)?;
        indexes.push((resolution.resolution.clone(), idx));
        rebuilt.push((resolution.resolution.clone(), binaries));
    }
    let mut drift = Vec::new();
    if !prepared.resolution_fingerprints.is_empty() {
        let current = resolution_fingerprints(&indexes, Digests::READ, HashSite::Compare)?;
        for (resolution, _) in &indexes {
            let planned = prepared.resolution_fingerprints.get(resolution);
            let observed = current.get(resolution);
            let (Some(planned), Some(observed)) = (planned, observed) else {
                return Err(DevError::Internal(format!(
                    "missing runtime fingerprint for resolution {resolution:?}"
                )));
            };
            for detail in runtime_drift(planned, observed) {
                drift.push(format!("resolution {resolution:?}: {detail}"));
            }
        }
    }
    // Only nextest holds a lane-wide fingerprint. Its build is unscoped.
    let empty = BuildRuntimeIndex::default();
    let engine = match (prepared.runtime_fingerprint.as_ref(), indexes.as_slice()) {
        (Some(_), [(None, index)]) => index,
        (Some(_), _) => {
            return Err(DevError::Internal(
                "expected one unscoped build for a lane-wide runtime fingerprint".into(),
            ));
        }
        (None, _) => &empty,
    };
    let check = DriftCheck {
        artifacts: prepared.artifacts(),
        target_filters: &prepared.target_filters,
        target_exclusions: &prepared.target_exclusions,
        runtime_fingerprint: prepared.runtime_fingerprint.as_ref(),
        support_fingerprint: &prepared.support_fingerprint,
    };
    drift.extend(check.compare_built(&rebuilt, engine, support)?);
    Ok(drift)
}

/// Observe a shared bin once, keeping its membership in each Cargo stream.
pub(super) fn resolution_fingerprints(
    indexes: &[(Option<String>, BuildRuntimeIndex)],
    digests: Digests<'_>,
    site: HashSite,
) -> Result<HashMap<Option<String>, Vec<String>>, DevError> {
    let mut memo = HashMap::<String, String>::new();
    let mut digest = |exe: &str| -> Result<String, DevError> {
        if let Some(hash) = memo.get(exe) {
            return Ok(hash.clone());
        }
        let hash = digests.of(exe, site)?;
        memo.insert(exe.to_owned(), hash.clone());
        Ok(hash)
    };
    let mut fingerprints = HashMap::new();
    for (resolution, index) in indexes {
        fingerprints.insert(resolution.clone(), index.fingerprint_with(&mut digest)?);
    }
    Ok(fingerprints)
}

fn runtime_drift(planned: &[String], runtime_now: &[String]) -> Vec<String> {
    let mut drift = Vec::new();
    for line in planned.iter().filter(|l| !runtime_now.contains(l)) {
        let line = BuildRuntimeIndex::fingerprint_label(line);
        drift.push(format!("the launch envelope's `{line}` no longer holds"));
    }
    for line in runtime_now.iter().filter(|l| !planned.contains(l)) {
        let line = BuildRuntimeIndex::fingerprint_label(line);
        drift.push(format!("the launch envelope gained `{line}`"));
    }
    drift
}

/// What a lane was planned as, to be held against a fresh build of it: the
/// one definition of "the same artifacts" a lane's pre-run verification, the
/// serial lane's gate and `brokkr test` use, each over a build it owns.
pub(crate) struct DriftCheck<'a> {
    pub(crate) artifacts: Vec<PlannedArtifact>,
    pub(crate) target_filters: &'a [CargoTargetSelector],
    pub(crate) target_exclusions: &'a [crate::profile::TargetName],
    pub(crate) runtime_fingerprint: Option<&'a Vec<String>>,
    pub(crate) support_fingerprint: &'a [String],
}

impl DriftCheck<'_> {
    /// Hash what a build produced - `rebuilt`, its runtime `index` and the
    /// `support` executables - and hold it to the plan. The caller has
    /// finished every build `rebuilt` comes from: hashing before the last one
    /// would certify a file a later build rewrote.
    pub(crate) fn compare_built(
        &self,
        rebuilt: &[(Option<String>, Vec<TestBinary>)],
        index: &BuildRuntimeIndex,
        support: &[SupportArtifact],
    ) -> Result<Vec<String>, DevError> {
        let mut current: Vec<ArtifactFingerprint> = Vec::new();
        let exclusions = crate::profile::LaneFilters {
            exclude: self.target_exclusions.to_vec(),
            ..Default::default()
        };
        for (resolution, binaries) in rebuilt {
            for b in drop_excluded(filter_binaries(binaries, self.target_filters), &exclusions) {
                let hash =
                    hash_file_at(HashSite::Compare, Path::new(&b.executable)).map_err(|e| {
                        DevError::io_at("cannot hash test executable", Path::new(&b.executable), e)
                    })?;
                current.push(ArtifactFingerprint::new(
                    resolution.as_deref(),
                    b.executable.clone(),
                    hash,
                ));
            }
        }
        Ok(self.compare(
            &current,
            &index.fingerprint()?,
            &support_fingerprint(support)?,
        ))
    }

    /// Hold what a build produced to what was planned: `current` is every
    /// executable by (resolution, path, content hash), `runtime_now` the
    /// runtime index's fingerprint, `support_now` the support builds'.
    fn compare(
        &self,
        current: &[ArtifactFingerprint],
        runtime_now: &[String],
        support_now: &[String],
    ) -> Vec<String> {
        let mut drift = artifact_drift(&self.artifacts, current);
        if let Some(planned) = self.runtime_fingerprint {
            drift.extend(runtime_drift(planned, runtime_now));
        }
        for line in self
            .support_fingerprint
            .iter()
            .filter(|l| !support_now.contains(l))
        {
            drift.push(format!("the support build's `{line}` no longer holds"));
        }
        for line in support_now
            .iter()
            .filter(|l| !self.support_fingerprint.contains(l))
        {
            drift.push(format!("the support build gained `{line}`"));
        }
        drift
    }
}

/// File identities taken at one moment: `(path, xxh3 of its content)`, one
/// per path, sorted by path. Only [`take_snapshot`] reads one from disk, so
/// the order [`Digests::of`] searches by holds by construction.
#[derive(Default)]
pub(crate) struct Snapshot(Vec<(String, String)>);

impl Snapshot {
    /// A snapshot from literal pairs. Sorted here; a repeated path is a
    /// fixture bug, since a real snapshot hashes each path once.
    #[cfg(test)]
    pub(super) fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut pairs: Vec<(String, String)> = pairs.into_iter().collect();
        pairs.sort();
        assert!(
            pairs.windows(2).all(|w| w[0].0 != w[1].0),
            "a snapshot holds one digest per path"
        );
        Self(pairs)
    }

    /// Every path the snapshot covers, in path order.
    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(p, _)| p.as_str())
    }
}

/// Hash every path once.
pub(super) fn take_snapshot(
    console: &ConsoleSession,
    paths: impl IntoIterator<Item = String>,
) -> Result<Snapshot, DevError> {
    let set: Vec<String> = paths
        .into_iter()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let hashes = hash_all(console, &set, HashSite::Snapshot)?;
    set.into_iter()
        .zip(hashes)
        .map(|(p, h)| match h {
            Ok(h) => Ok((p, h)),
            Err(e) => Err(DevError::Build(format!("could not hash {p}: {e}"))),
        })
        .collect::<Result<_, _>>()
        .map(Snapshot)
}

/// What no longer matches `snapshot`, one line per file in path order. Empty
/// when every file still has the content it was snapshotted with. A stop
/// during the reads is `Interrupted`, never drift: an empty answer would let
/// a lane run unverified and a non-empty one would send it into a rebuild.
pub(crate) fn snapshot_drift(
    console: &ConsoleSession,
    snapshot: &Snapshot,
) -> Result<Vec<String>, DevError> {
    let paths: Vec<String> = snapshot.paths().map(str::to_owned).collect();
    let hashes = hash_all(console, &paths, HashSite::Recheck)?;
    Ok(snapshot
        .0
        .iter()
        .zip(hashes)
        .filter_map(|((p, h), now)| match now {
            Ok(now) if &now == h => None,
            Ok(_) => Some(format!("{p} has other content")),
            Err(e) => Some(format!("{p} could not be read: {e}")),
        })
        .collect())
}

/// Hash every path, the reads spread over the process-wide reader budget,
/// each result at its path's index. Returns once every read has finished, so
/// a caller's next build still starts after its snapshot. A stop is checked
/// before each file is taken; once one is seen the batch is `Interrupted`.
fn hash_all(
    console: &ConsoleSession,
    paths: &[String],
    site: HashSite,
) -> Result<Vec<std::io::Result<String>>, DevError> {
    use crate::test_runner::{hash_file_until, hash_reader_count};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let workers = hash_reader_count() as usize;
    let next = AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<std::io::Result<String>>>> =
        paths.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(path) = paths.get(i) else { return };
            if crate::shutdown::should_unwind() {
                return;
            }
            let hash = hash_file_until(site, Path::new(path), crate::shutdown::should_unwind);
            *slots[i]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hash);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..workers.min(paths.len()) {
            if let Err(error) = std::thread::Builder::new().spawn_scoped(scope, work) {
                console.warn(&format!("snapshot hash worker could not start: {error}"));
                break;
            }
        }
        // The caller also drains the queue when no helper can start.
        work();
    });
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    Ok(slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .unwrap_or_else(|| Err(std::io::Error::other("not hashed")))
        })
        .collect())
}

/// Where a lane's preparation takes the content digests its inventory and
/// runtime fingerprint record. On the checked route (`CargoPreparer::prepare`)
/// they come from the lane's snapshot, which was read just before listing
/// and is checked again after it before the inventory is accepted, so a
/// digest read between the two would be the same observation read twice. A
/// path outside the snapshot there is a plan whose inventory and
/// verification set disagree, and is refused. Every other route (a lane
/// prepared at lane entry) reads the file.
#[derive(Clone, Copy)]
pub(crate) struct Digests<'a> {
    known: Option<&'a Snapshot>,
}

impl<'a> Digests<'a> {
    pub(crate) const READ: Digests<'static> = Digests { known: None };

    pub(super) fn from_snapshot(snapshot: &'a Snapshot) -> Self {
        Self {
            known: Some(snapshot),
        }
    }

    pub(crate) fn of(&self, path: &str, site: HashSite) -> Result<String, DevError> {
        match self.known {
            Some(snapshot) => snapshot
                .0
                .binary_search_by(|(p, _)| p.as_str().cmp(path))
                .map(|i| snapshot.0[i].1.clone())
                .map_err(|_| DevError::Build(format!("{path} is not in the lane's snapshot: its plan would record a file no check covers"))),
            None => hash_file_at(site, Path::new(path))
                .map_err(|e| DevError::io_at("cannot hash test-plan input", Path::new(path), e)),
        }
    }
}

#[cfg(test)]
mod verify_tests {
    #![allow(clippy::unwrap_used)]

    use super::super::fixtures::{prepared_from, sweep};
    use super::*;
    use crate::check_cmd::{BinaryUnit, test_binary_for_tests};

    /// A snapshot names exactly the files whose content moved.
    #[test]
    fn snapshot_drift_names_changed_and_missing_files() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("prepare", "snapshot_drift");
        let (same, changed, gone) = (dir.join("same"), dir.join("changed"), dir.join("gone"));
        for p in [&same, &changed, &gone] {
            std::fs::write(p, b"before").unwrap();
        }
        let snap = take_snapshot(
            console,
            [&same, &changed, &gone].map(|p| p.display().to_string()),
        )
        .unwrap();
        assert!(snapshot_drift(console, &snap).unwrap().is_empty());
        std::fs::write(&changed, b"after").unwrap();
        std::fs::remove_file(&gone).unwrap();
        let drift = snapshot_drift(console, &snap).unwrap();
        assert_eq!(drift.len(), 2, "{drift:?}");
        // In path order whatever order the parallel reads finished in.
        assert!(
            drift[0].contains("changed") && drift[1].contains("gone"),
            "{drift:?}"
        );
        assert!(
            drift
                .iter()
                .any(|l| l.contains("changed") && l.contains("other content"))
        );
        assert!(
            drift
                .iter()
                .any(|l| l.contains("gone") && l.contains("could not be read"))
        );
    }

    /// Verification hashes after EVERY resolution is rebuilt: a later
    /// resolution's build that rewrites an earlier one's binary in place is
    /// drift, where hashing each resolution right after its own build
    /// certified the file the next build then replaced.
    #[test]
    fn verification_hashes_after_every_resolution_is_built() {
        let dir = crate::test_scratch::SCRATCH.dir("prepare", "verify_after_all_builds");
        let p = prepared_from(
            &dir,
            &[("a", b"a planned"), ("b", b"b planned")],
            &[Some("pa"), Some("pb")],
        );
        let a_path = dir.join("a");
        let mut builds = 0;
        let s = sweep("one");
        let err = verify_lane_with(
            &s,
            &p,
            |r| {
                builds += 1;
                // The second resolution's build clobbers the first's binary.
                if r.resolution.as_deref() == Some("pb") {
                    std::fs::write(&a_path, b"another shape's a").unwrap();
                }
                let b = r.binaries[0].binary.clone();
                Ok((vec![b], BuildRuntimeIndex::default()))
            },
            &[],
        )
        .unwrap_err()
        .to_string();
        assert_eq!(builds, 2);
        assert!(err.contains("different content"), "{err}");

        // Untouched, the same plan verifies.
        let dir = crate::test_scratch::SCRATCH.dir("prepare", "verify_untouched");
        let p = prepared_from(&dir, &[("a", b"a planned")], &[None]);
        verify_lane_with(
            &s,
            &p,
            |r| {
                Ok((
                    vec![r.binaries[0].binary.clone()],
                    BuildRuntimeIndex::default(),
                ))
            },
            &[],
        )
        .unwrap();
    }

    #[test]
    fn swapping_link_paths_between_resolutions_is_drift() {
        let dir = crate::test_scratch::SCRATCH.dir("prepare", "verify_link_swap");
        let mut lane = prepared_from(&dir, &[("a", b"a"), ("b", b"b")], &[Some("pa"), Some("pb")]);
        let index = |path: &str| {
            let record = serde_json::json!({
                "reason": "build-script-executed",
                "package_id": "shared",
                "out_dir": "/t/debug/build/shared/out",
                "linked_paths": [path],
            });
            crate::check_cmd::artifacts::parse_test_binaries(&record.to_string()).1
        };
        for name in ["pa", "pb"] {
            let facts = index(name).fingerprint().unwrap();
            assert!(!facts.is_empty());
            lane.resolution_fingerprints
                .insert(Some(name.into()), facts);
        }
        let drift = lane_drift_with(
            &lane,
            |r| {
                let other = match r.resolution.as_deref() {
                    Some("pa") => "pb",
                    _ => "pa",
                };
                Ok((vec![r.binaries[0].binary.clone()], index(other)))
            },
            &[],
        )
        .unwrap();
        for name in ["pa", "pb"] {
            assert!(
                drift
                    .iter()
                    .any(|line| { line.contains(name) && line.contains("launch envelope") })
            );
        }
    }

    /// The launch envelope is verified with the executables: a support bin
    /// behind `CARGO_BIN_EXE_<name>` rebuilt with other content since the plan
    /// is drift, though every test executable is unchanged.
    #[test]
    fn verification_covers_the_runtime_index() {
        let dir = crate::test_scratch::SCRATCH.dir("prepare", "verify_runtime_index");
        let mut p = prepared_from(&dir, &[("a", b"a planned")], &[None]);
        let support = dir.join("server");
        std::fs::write(&support, b"planned server").unwrap();
        let index = || {
            let mut i = BuildRuntimeIndex::default();
            i.insert_bin_exe_for_tests("pkg-id", "server", &support.to_string_lossy());
            i
        };
        p.runtime_fingerprint = Some(index().fingerprint().unwrap());
        let s = sweep("one");
        let build = |r: &PreparedResolution| Ok((vec![r.binaries[0].binary.clone()], index()));
        verify_lane_with(&s, &p, build, &[]).unwrap();
        std::fs::write(&support, b"another shape's server").unwrap();
        let err = verify_lane_with(&s, &p, build, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("launch envelope"), "{err}");
    }

    fn bin(package: &str, target: &str, kind: &str, exe: &str) -> TestBinary {
        let mut binary = test_binary_for_tests(package, kind, target);
        binary.executable = exe.into();
        binary
    }

    /// Re-verification excludes the same binaries as the prepared lane.
    /// Otherwise a rebuild would report an excluded target as drift.
    #[test]
    fn re_verification_holds_out_excluded_binaries() {
        let root = crate::test_scratch::SCRATCH.dir("binaries", "drift_exclusion");
        let kept_exe = root.join("kept");
        let slow_exe = root.join("slow_parse");
        std::fs::write(&kept_exe, b"kept").unwrap();
        std::fs::write(&slow_exe, b"slow").unwrap();
        let kept = bin("a", "kept", "test", &kept_exe.display().to_string());
        let slow = bin("a", "slow_parse", "test", &slow_exe.display().to_string());
        let planned = vec![PlannedArtifact::new(
            None,
            BinaryUnit::of(&kept),
            kept.executable.clone(),
            crate::test_runner::hash_file(&kept_exe).unwrap(),
        )];
        let excluded = [crate::profile::TargetName::new("slow_*")];
        let check = |exclusions: &[crate::profile::TargetName]| {
            DriftCheck {
                artifacts: planned.clone(),
                target_filters: &[],
                target_exclusions: exclusions,
                runtime_fingerprint: None,
                support_fingerprint: &[],
            }
            .compare_built(
                &[(None, vec![kept.clone(), slow.clone()])],
                &BuildRuntimeIndex::default(),
                &[],
            )
            .unwrap()
        };
        assert!(
            check(&excluded).is_empty(),
            "the excluded binary is not drift"
        );
        assert!(!check(&[]).is_empty(), "without the exclusion it would be");
    }
}
