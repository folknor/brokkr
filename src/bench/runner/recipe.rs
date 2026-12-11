//! Which build recipe a bench builds at a commit: the table's own, or the
//! `[[bench.NAME.before]]` entry of the oldest boundary the commit does not
//! contain.
//!
//! The boundaries are an unordered set as written; their order is git's.
//! Every pair must be ordered by ancestry, so "the oldest boundary not
//! contained" names one entry on any history: a commit that lacks a
//! boundary lacks every later one. Ancestry is the whole selector, as it
//! is for `since()`: a cherry-picked or reverted cutover is not seen.
//! Each spelling resolves once per invocation, in the map `since()` shares,
//! so a ref moving mid-run cannot give the two answers different commits.
//!
//! Selection happens before preflight and before anything is built, and
//! never falls back: a recipe whose build fails fails the arm, naming the
//! recipe and the entry that chose it.

use super::Revisions;
use crate::config::bench::{Bench, BuildRecipe};
use crate::error::DevError;
use crate::output::ConsoleSession;
use brokkr_bench_store as store;

/// The recipe one bench builds at one commit under test.
#[derive(Debug, Clone, Copy)]
pub(super) struct Selected<'a> {
    pub(super) recipe: &'a BuildRecipe,
    /// The `before` entry's commit as written; `None` for the table's own.
    pub(super) boundary: Option<&'a str>,
}

impl Selected<'_> {
    /// How a message names where the recipe came from: empty for the
    /// table's own.
    pub(super) fn origin(&self) -> String {
        self.boundary
            .map_or_else(String::new, |commit| format!(" (before {commit})"))
    }
}

/// The table's own recipe, for a bench with no `before` entries or a
/// caller that names no commit.
pub(super) fn table(bench: &Bench) -> Selected<'_> {
    Selected {
        recipe: &bench.recipe,
        boundary: None,
    }
}

/// The recipe `bench` builds at the commit under test `index`, refused
/// when the boundaries are not one ancestry chain or two spell one commit.
/// Under a profiling `measurement` a recipe naming no features for it is
/// refused here, before preflight.
pub(super) fn select<'a>(
    console: &ConsoleSession,
    bench: &'a Bench,
    revisions: &Revisions,
    index: usize,
    measurement: store::Measurement,
) -> Result<Selected<'a>, DevError> {
    let selected = if bench.before.is_empty() {
        table(bench)
    } else {
        let refused =
            |why: String| DevError::Config(format!("[bench.{}] before: {why}", bench.name));
        let mut boundaries = Vec::with_capacity(bench.before.len());
        for entry in &bench.before {
            let commit = revisions.freeze(console, &entry.commit)?;
            if let Some((other, _)) = boundaries
                .iter()
                .find(|(_, seen): &&(&str, crate::git::Commit)| *seen == commit)
            {
                // Two spellings of one boundary would make the pick depend
                // on which entry a scan met first.
                return Err(refused(format!(
                    "{other:?} and {:?} are one commit, {}: each boundary is its own cutover",
                    entry.commit,
                    commit.as_str()
                )));
            }
            boundaries.push((entry.commit.as_str(), commit));
        }
        // An entry's age: how many other boundaries it descends from. With
        // every pair ordered, the ages are distinct, 0 the oldest.
        let mut ages = vec![0usize; boundaries.len()];
        for i in 0..boundaries.len() {
            for j in i + 1..boundaries.len() {
                let (spelled_i, commit_i) = &boundaries[i];
                let (spelled_j, commit_j) = &boundaries[j];
                if crate::git::is_ancestor(console, &revisions.repo, commit_j, commit_i)? {
                    ages[i] += 1;
                } else if crate::git::is_ancestor(console, &revisions.repo, commit_i, commit_j)? {
                    ages[j] += 1;
                } else {
                    return Err(refused(format!(
                        "{spelled_i:?} and {spelled_j:?} are on different lines of history, so \
                         neither is the earlier cutover: every boundary must be an ancestor or a \
                         descendant of every other"
                    )));
                }
            }
        }
        let under_test = &revisions.commits[index];
        let mut oldest_missing: Option<usize> = None;
        for (at, (_, boundary)) in boundaries.iter().enumerate() {
            let contained =
                crate::git::is_ancestor(console, &revisions.repo, boundary, under_test)?;
            if !contained && oldest_missing.is_none_or(|best| ages[at] < ages[best]) {
                oldest_missing = Some(at);
            }
        }
        match oldest_missing {
            None => table(bench),
            Some(at) => Selected {
                recipe: &bench.before[at].recipe,
                boundary: Some(bench.before[at].commit.as_str()),
            },
        }
    };
    admit(
        bench,
        &selected,
        revisions.commits[index].as_str(),
        measurement,
    )?;
    Ok(selected)
}

/// Refuse a profiling run on a recipe that names no features for it.
fn admit(
    bench: &Bench,
    selected: &Selected<'_>,
    commit: &str,
    measurement: store::Measurement,
) -> Result<(), DevError> {
    let key = match measurement {
        store::Measurement::Timing => return Ok(()),
        store::Measurement::Hotpath => "hotpath_features",
        store::Measurement::Alloc => "alloc_features",
    };
    if super::profile_features(selected.recipe, measurement).is_empty() {
        return Err(DevError::Refused(format!(
            "bench {} cannot be profiled with {} at {}: the recipe it builds there{} sets no \
             {key}, the features that instrument its build",
            bench.name,
            measurement.flag().unwrap_or_default(),
            crate::uuid::short_uuid(commit),
            match selected.boundary {
                Some(boundary) => format!(", its before entry {boundary:?},"),
                None => String::new(),
            }
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::config::bench::{Before, BenchScript};
    use std::path::Path;
    use std::sync::Arc;

    fn git(console: &ConsoleSession, root: &Path, args: &[&str]) -> String {
        let mut command = crate::process::spawn::ChildPolicy::plain_command("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                command.env_remove(name);
            }
        }
        command
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=brokkr test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .current_dir(root);
        let output =
            crate::output::child::command_output(console, &mut command).expect("git is available");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit(console: &ConsoleSession, root: &Path, message: &str) -> String {
        git(
            console,
            root,
            &["commit", "--quiet", "--allow-empty", "-m", message],
        );
        git(console, root, &["rev-parse", "HEAD"])
    }

    fn recipe(target: &str, hotpath: &[&str]) -> BuildRecipe {
        BuildRecipe {
            target: Some(target.to_owned()),
            profile: None,
            features: Vec::new(),
            default_features: true,
            hotpath_features: hotpath.iter().map(|f| (*f).to_owned()).collect(),
            alloc_features: Vec::new(),
        }
    }

    fn bench(before: &[(&str, BuildRecipe)]) -> Bench {
        let mut bench = crate::bench::tests::bench(BenchScript::Inline {
            source: "x = 1".into(),
            declared_in: "brokkr.toml".into(),
            lines: Err("test".into()),
        });
        bench.recipe = recipe("now", &["hotpath"]);
        bench.before = before
            .iter()
            .map(|(commit, recipe)| Before {
                commit: (*commit).to_owned(),
                recipe: recipe.clone(),
            })
            .collect();
        bench
    }

    fn revisions(console: &ConsoleSession, root: &Path, commits: &[&str]) -> Revisions {
        let commits: Vec<crate::git::Commit> = commits
            .iter()
            .map(|c| crate::git::resolve_commit(console, root, c).unwrap())
            .collect();
        Revisions {
            live: false,
            refs: commits.iter().map(|c| c.as_str().to_owned()).collect(),
            commits,
            repo: root.to_path_buf(),
            resolved: Arc::default(),
        }
    }

    /// Main line c0..c3 with a side branch s1 off c1: the boundaries c1
    /// and c2 are listed newest last, which the pick does not depend on.
    #[test]
    fn the_oldest_boundary_a_commit_lacks_picks_its_recipe() {
        let console = &ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("bench_recipe", "pick");
        git(
            console,
            &root,
            &["init", "--quiet", "--initial-branch=main"],
        );
        let c0 = commit(console, &root, "c0");
        let c1 = commit(console, &root, "c1");
        let c2 = commit(console, &root, "c2");
        let c3 = commit(console, &root, "c3");
        git(console, &root, &["checkout", "--quiet", "-b", "side", &c1]);
        let s1 = commit(console, &root, "s1");
        let history = bench(&[
            (&c1[..10], recipe("old", &[])),
            (&c2, recipe("mid", &["hotpath"])),
        ]);
        let revs = revisions(console, &root, &[&c0, &c1, &c2, &c3, &s1]);
        let timing = store::Measurement::Timing;
        let picked: Vec<(Option<String>, Option<&str>)> = (0..5)
            .map(|k| {
                let selected = select(console, &history, &revs, k, timing).unwrap();
                (selected.recipe.target.clone(), selected.boundary)
            })
            .collect();
        assert_eq!(
            picked,
            [
                (Some("old".to_owned()), Some(&c1[..10])),
                (Some("mid".to_owned()), Some(c2.as_str())),
                (Some("now".to_owned()), None),
                (Some("now".to_owned()), None),
                (Some("mid".to_owned()), Some(c2.as_str())),
            ]
        );
        // The recipe c0 builds names no hotpath features: refused there,
        // before preflight, and admitted where the recipe has them.
        let hotpath = store::Measurement::Hotpath;
        let refused = select(console, &history, &revs, 0, hotpath).unwrap_err();
        assert!(
            refused.to_string().contains("sets no hotpath_features"),
            "{refused}"
        );
        assert!(select(console, &history, &revs, 1, hotpath).is_ok());

        // Boundaries on two lines of history order nothing.
        let split = bench(&[(&c2, recipe("a", &[])), (&s1, recipe("b", &[]))]);
        let refused = select(console, &split, &revs, 0, timing).unwrap_err();
        assert!(refused.to_string().contains("different lines"), "{refused}");

        // Two spellings of one boundary are refused.
        let alias = bench(&[(&c1, recipe("a", &[])), ("side~1", recipe("b", &[]))]);
        let refused = select(console, &alias, &revs, 0, timing).unwrap_err();
        assert!(refused.to_string().contains("are one commit"), "{refused}");
    }
}
