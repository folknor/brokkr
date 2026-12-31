//! Git commit identity ([`Commit`], [`ShortCommit`]), the run-provenance
//! collection ([`GitInfo`]), and [`TreeState`], the one parsed status every
//! cleanliness question is answered from.

use crate::output::ConsoleSession;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use crate::error::DevError;
pub(crate) use brokkr_provenance::{Cleanliness, SHORT_HASH_LEN};
use brokkr_provenance::{short_commit, valid_object_id};

mod command;
mod tree_state;

#[cfg(test)]
pub(crate) use command::git_command;
pub(crate) use command::{
    DEFAULT_PATHSPECS, ReadDeadline, checkout_root, fold_nul_records, is_ignored, run,
    run_mutation, run_read, run_reserved_mutation, visible_paths,
};
pub(crate) use tree_state::TreeState;

/// A full Git commit object id. Only SHA-1 (40 hex digits) and SHA-256
/// (64 hex digits) object ids are accepted.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Commit(String);

impl Commit {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The fixed-width abbreviation used for display and result provenance.
    pub fn short(&self) -> ShortCommit {
        ShortCommit(short_commit(&self.0).to_owned())
    }
}

impl FromStr for Commit {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if !valid_object_id(value.as_bytes()) {
            return Err(format!(
                "commit id must be 40 or 64 hexadecimal characters; got {value:?}"
            ));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
}

impl fmt::Debug for Commit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Commit({})", self.0)
    }
}

impl fmt::Display for Commit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A commit abbreviation used for result provenance and display. Stored legacy
/// prefixes may be shorter than the current fixed width, and a value read
/// from an old store may be non-hex legacy text kept verbatim
/// ([`ShortCommit::from_stored_lossy`]); new abbreviations always come from
/// [`Commit::short`] and have [`SHORT_HASH_LEN`] digits.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShortCommit(String);

impl ShortCommit {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Convert a persisted commit field written by older brokkr versions.
    /// New rows are abbreviated, while some external stores may retain the
    /// full object id.
    pub fn from_stored(value: &str) -> Result<Self, String> {
        if matches!(value.len(), 40 | 64) {
            value.parse::<Commit>().map(|commit| commit.short())
        } else {
            value.parse()
        }
    }

    /// The read policy for stored rows: a recognised commit is normalised as
    /// [`Self::from_stored`] does, and anything else (`""`, `unknown`,
    /// `dirty`, other legacy text) is kept verbatim rather than refused, so a
    /// store written by an older brokkr always stays readable. New values
    /// never take this path; they come from [`Commit::short`].
    pub fn from_stored_lossy(value: &str) -> Self {
        Self::from_stored(value).unwrap_or_else(|_| Self(value.to_owned()))
    }
}

impl FromStr for ShortCommit {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty()
            || value.len() > SHORT_HASH_LEN
            || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(format!(
                "short commit id must contain 1 to {SHORT_HASH_LEN} hexadecimal characters; got {value:?}"
            ));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
}

impl fmt::Debug for ShortCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShortCommit({})", self.0)
    }
}

impl fmt::Display for ShortCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Resolve `rev` to the commit it names, peeling tags. The single entry point
/// for turning a user-typed revision into brokkr's commit identity, so a hash
/// pasted at any width names the same worktree and baseline.
pub fn resolve_commit(
    console: &ConsoleSession,
    repo: &Path,
    rev: &str,
) -> Result<Commit, DevError> {
    resolve_commit_with_deadline(console, repo, rev, ReadDeadline::Standard)
}

fn resolve_commit_with_deadline(
    console: &ConsoleSession,
    repo: &Path,
    rev: &str,
    deadline: ReadDeadline,
) -> Result<Commit, DevError> {
    let spec = format!("{rev}^{{commit}}");
    let bytes = match run_read(
        console,
        repo,
        "rev-parse --verify",
        [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
        &[],
        deadline,
    ) {
        Err(DevError::Subprocess {
            ending: crate::error::ProcessEnding::Code(1),
            ..
        }) => {
            return Err(DevError::Config(format!(
                "{rev:?} does not name a commit in {}",
                crate::output::path(repo)
            )));
        }
        result => result?,
    };
    String::from_utf8_lossy(&bytes)
        .trim()
        .parse()
        .map_err(|error: String| {
            DevError::ContractViolation(format!(
                "git returned an invalid commit id for {rev:?}: {error}"
            ))
        })
}

/// The current commit, with the same identity and error handling as any revision.
pub(crate) fn head(
    console: &ConsoleSession,
    repo: &Path,
    deadline: ReadDeadline,
) -> Result<Commit, DevError> {
    resolve_commit_with_deadline(console, repo, "HEAD", deadline)
}

/// Check an old abbreviated label against Git's object namespace. Looking
/// up the prefix as a revision could resolve a same-named ref instead.
pub(crate) fn uniquely_abbreviates(
    console: &ConsoleSession,
    repo: &Path,
    prefix: &str,
    commit: &Commit,
) -> bool {
    let spec = format!("--disambiguate={prefix}");
    run(
        console,
        repo,
        "rev-parse --disambiguate",
        ["rev-parse", &spec],
    )
    .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).trim() == commit.as_str())
}

/// Whether `ancestor` is `descendant` or one of its ancestors in `repo`
/// (`git merge-base --is-ancestor`). Any answer other than yes or no is an
/// error, never a guess.
pub fn is_ancestor(
    console: &ConsoleSession,
    repo: &Path,
    ancestor: &Commit,
    descendant: &Commit,
) -> Result<bool, DevError> {
    match run(
        console,
        repo,
        "merge-base --is-ancestor",
        [
            "merge-base",
            "--is-ancestor",
            ancestor.as_str(),
            descendant.as_str(),
        ],
    ) {
        Ok(_) => Ok(true),
        Err(DevError::Subprocess {
            ending: crate::error::ProcessEnding::Code(1),
            ..
        }) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The first line of `commit`'s message.
pub fn commit_subject(
    console: &ConsoleSession,
    repo: &Path,
    commit: &Commit,
) -> Result<String, DevError> {
    let bytes = run(
        console,
        repo,
        "log",
        ["log", "-1", "--format=%s", commit.as_str()],
    )?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

/// Git provenance for a visual run or approval.
pub struct GitInfo {
    pub commit: Commit,
    /// True when the tree is clean under the measurement policy.
    pub is_clean: bool,
}

/// The resolved project directory is the only source of sluggrs approvals.
pub(crate) fn sluggrs_baseline_root(detection: &crate::project::Detection) -> Option<&Path> {
    (detection.project == crate::project::Project::Sluggrs)
        .then(|| detection.project_root.as_path())
}

pub(crate) enum MeasurementUnknown {
    Git(DevError),
    CheckoutMoved,
}

/// Observe measurement provenance at the time the caller samples it. A
/// dirty status already rules out a clean observation. To certify a clean
/// one, check HEAD again after status and any committed-blob reads.
pub(crate) fn observe_measurement(
    console: &ConsoleSession,
    build_root: &Path,
    included_config_files: &[std::path::PathBuf],
    approved_baseline_root: Option<&Path>,
) -> Result<(Commit, Cleanliness<MeasurementUnknown>), DevError> {
    let deadline = ReadDeadline::Standard;
    let commit = head(console, build_root, deadline)?;
    let cleanliness = (|| -> Result<Cleanliness<MeasurementUnknown>, DevError> {
        let state = TreeState::read_measurement_with_deadline(
            console,
            build_root,
            included_config_files,
            approved_baseline_root,
            deadline,
        )?;
        Ok(if state.for_measurement_with_deadline(console, deadline) {
            Cleanliness::Dirty
        } else if head(console, build_root, deadline)? == commit {
            Cleanliness::Clean
        } else {
            Cleanliness::Unknown(MeasurementUnknown::CheckoutMoved)
        })
    })();
    match cleanliness {
        Ok(cleanliness) => Ok((commit, cleanliness)),
        Err(DevError::Interrupted) => Err(DevError::Interrupted),
        Err(error) => Ok((commit, Cleanliness::Unknown(MeasurementUnknown::Git(error)))),
    }
}

/// The checkout a build is about to read, for a record of how it was built.
/// An absent field is unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CheckoutObservation {
    pub(crate) commit: Option<Commit>,
    /// Any change Git reports, brokkr's own state and verified edits aside
    /// ([`TreeState::for_install`]).
    pub(crate) dirty: Option<bool>,
}

/// Observe the checkout containing `build_root`. A failed read goes to the
/// run log and leaves its fact unknown; only a stop is an error.
///
/// Unlike [`observe_measurement`], a dirty checkout needs a stable HEAD too:
/// the commit is reported beside the change, not discarded because of it.
pub(crate) fn observe_checkout(
    console: &ConsoleSession,
    build_root: &Path,
) -> Result<CheckoutObservation, DevError> {
    // The status exemptions answer a failed read, an interrupted one
    // included, with "dirty". Without a guard over all the reads, the request
    // would be cleared when that one read's guard left.
    let interrupts = crate::shutdown::SigtermGuard::install(console);
    let read_head = || head(console, build_root, ReadDeadline::Standard);
    let observed = settle_checkout(console, read_head, || {
        let root = checkout_root(console, build_root)?;
        let state = TreeState::read_for_install(console, &root, build_root)?;
        Ok(state.for_install(console))
    });
    if interrupts.leave() {
        return Err(DevError::Interrupted);
    }
    observed
}

fn settle_checkout(
    console: &ConsoleSession,
    mut head: impl FnMut() -> Result<Commit, DevError>,
    dirty: impl FnOnce() -> Result<bool, DevError>,
) -> Result<CheckoutObservation, DevError> {
    let unknown = |what: &str, error: DevError| match error {
        DevError::Interrupted => Err(DevError::Interrupted),
        error => {
            console.detail(&format!("build provenance: {what} is unknown: {error}"));
            Ok(())
        }
    };
    let commit = match head() {
        Ok(commit) => commit,
        Err(error) => {
            unknown("the commit", error)?;
            return Ok(CheckoutObservation::default());
        }
    };
    let dirty = match dirty() {
        Ok(dirty) => Some(dirty),
        Err(error) => {
            unknown("whether the checkout has changes", error)?;
            None
        }
    };
    // If the two reads disagree, neither fact describes the tree cargo reads.
    match head() {
        Ok(closing) if closing == commit => Ok(CheckoutObservation {
            commit: Some(commit),
            dirty,
        }),
        Ok(closing) => {
            console.detail(&format!(
                "build provenance: the commit is unknown: HEAD moved from {commit} to {closing} \
                 while it was read"
            ));
            Ok(CheckoutObservation::default())
        }
        Err(error) => {
            unknown("the commit", error)?;
            Ok(CheckoutObservation::default())
        }
    }
}

/// Collect git information using the already-resolved paths of included
/// brokkr configuration files. Paths are absolute as recorded by config
/// composition. Callers with a `Detection` should pass its composition
/// sources. `approved_baseline_root` comes from the resolved sluggrs project.
pub(crate) fn collect_with_config_paths(
    console: &ConsoleSession,
    workspace_root: &Path,
    included_config_files: &[std::path::PathBuf],
    approved_baseline_root: Option<&Path>,
) -> Result<GitInfo, DevError> {
    let (commit, cleanliness) = observe_measurement(
        console,
        workspace_root,
        included_config_files,
        approved_baseline_root,
    )?;
    if let Cleanliness::Unknown(MeasurementUnknown::Git(error)) = &cleanliness {
        console.detail(&error.to_string());
    }
    Ok(GitInfo {
        commit,
        is_clean: matches!(cleanliness, Cleanliness::Clean),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_checkout_is_described_only_while_its_head_holds() {
        let console = &ConsoleSession::new();
        let id = |digit: &str| digit.repeat(40).parse::<Commit>().unwrap();
        let failed = || DevError::Build("no answer".into());
        let facts = |commit: Option<Commit>, dirty| CheckoutObservation { commit, dirty };
        let settle = |first, dirty, closing| {
            let mut heads = [first, closing].into_iter();
            settle_checkout(console, || heads.next().unwrap(), || dirty)
        };

        for dirty in [true, false] {
            assert_eq!(
                settle(Ok(id("a")), Ok(dirty), Ok(id("a"))).unwrap(),
                facts(Some(id("a")), Some(dirty))
            );
            // A dirty answer does not vouch for the commit beside it.
            for closing in [Ok(id("b")), Err(failed())] {
                assert_eq!(
                    settle(Ok(id("a")), Ok(dirty), closing).unwrap(),
                    facts(None, None)
                );
            }
        }
        assert_eq!(
            settle(Ok(id("a")), Err(failed()), Ok(id("a"))).unwrap(),
            facts(Some(id("a")), None)
        );
        assert_eq!(
            settle(Err(failed()), Ok(false), Ok(id("a"))).unwrap(),
            facts(None, None)
        );
        for stopped in [
            settle(Err(DevError::Interrupted), Ok(false), Ok(id("a"))),
            settle(Ok(id("a")), Err(DevError::Interrupted), Ok(id("a"))),
            settle(Ok(id("a")), Ok(false), Err(DevError::Interrupted)),
        ] {
            assert!(matches!(stopped, Err(DevError::Interrupted)));
        }
    }

    #[test]
    fn a_checkout_observation_follows_the_tree() {
        let console = &ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "git", "observe_checkout");
        assert_eq!(
            observe_checkout(console, &root).unwrap(),
            CheckoutObservation::default(),
            "an unborn checkout has no commit to name"
        );

        let member = root.join("member");
        std::fs::create_dir(&member).unwrap();
        std::fs::write(member.join("notes.md"), b"one").unwrap();
        run(console, &root, "add", ["add", "--all"]).unwrap();
        let commit = [
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "--no-gpg-sign",
            "-m",
            "fixture",
        ];
        run(console, &root, "commit", commit).unwrap();
        let clean = observe_checkout(console, &member).unwrap();
        assert_eq!(
            clean.commit,
            Some(head(console, &root, ReadDeadline::Standard).unwrap())
        );
        assert_eq!(clean.dirty, Some(false));

        // Prose counts, and so does a change outside the build root.
        std::fs::write(root.join("todo.md"), b"new").unwrap();
        let dirty = observe_checkout(console, &member).unwrap();
        assert_eq!((dirty.commit, dirty.dirty), (clean.commit, Some(true)));
    }
}
