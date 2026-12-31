//! Test code and production code, for the rules with a `test_code` scope: when
//! to ask the classifier, and which (rule, file) pairs its failure withholds.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::{Compiled, applies};
use crate::config::TestCode;
use crate::error::DevError;
use crate::output::ConsoleSession;

/// The (rule, file) pairs a classifier failure kept from being judged.
pub(super) enum Withheld {
    Nothing,
    /// The classification failed outright: every `test_code` rule's Rust
    /// files. Other files never reach the classifier, so they are judged.
    TestCode,
    /// The classification stands for every other pair.
    Pairs(HashMap<usize, HashSet<PathBuf>>),
}

impl Withheld {
    pub(super) fn covers(&self, index: usize, c: &Compiled, rel: &Path) -> bool {
        match self {
            Self::Nothing => false,
            Self::TestCode => c.test_code != TestCode::Include && is_rust(rel),
            Self::Pairs(pairs) => pairs.get(&index).is_some_and(|files| files.contains(rel)),
        }
    }
}

/// The test-code classification step, a parameter so tests can make it fail.
pub(super) type Classify<'a> = dyn Fn(
        &crate::scope::TreeSnapshot,
        &[&Compiled],
        &[PathBuf],
    ) -> Result<Option<crate::test_code::Classification>, DevError>
    + 'a;

pub(super) fn is_rust(rel: &Path) -> bool {
    rel.extension().is_some_and(|e| e == "rs")
}

/// What the classifier says about one Rust file, for the rules that ask.
#[derive(Clone, Copy, Default)]
pub(super) struct FileClass<'a> {
    /// What `test_code = "skip"` blanks.
    pub(super) mask: Option<&'a crate::test_code::FileMask>,
    /// What `test_code = "only"` keeps.
    pub(super) tests: Option<&'a [std::ops::Range<usize>]>,
}

/// The test-code classification, computed once when some rule with a
/// `test_code` scope applies to at least one Git-visible `.rs` file. Otherwise no
/// `cargo metadata` runs and nothing is parsed: a user-wide scoped rule must
/// not make a tree it has nothing to scan in fail for lacking a Cargo
/// workspace.
pub(super) fn classify_tests(
    console: &ConsoleSession,
    tree: &crate::scope::TreeSnapshot,
    compiled: &[&Compiled],
    files: &[PathBuf],
) -> Result<Option<crate::test_code::Classification>, DevError> {
    let rust: Vec<_> = files
        .iter()
        .filter(|f| {
            is_rust(f)
                && compiled
                    .iter()
                    .any(|rule| rule.test_code != TestCode::Include && applies(rule, f))
        })
        .cloned()
        .collect();
    if rust.is_empty() {
        return Ok(None);
    }
    let select_tests = compiled.iter().any(|rule| rule.test_code == TestCode::Only);
    let roots = crate::test_code::workspace_roots(console, tree.root())?;
    let resolve = |path: &Path, max| tree.resolve_source(path, max);
    crate::test_code::classify(tree.root(), &roots, &rust, &resolve, select_tests).map(Some)
}

pub(super) fn classification_notes<'a>(
    classification: &'a crate::test_code::Classification,
    compiled: &'a [&Compiled],
) -> impl Iterator<Item = &'a str> {
    classification.notes.iter().filter_map(move |(file, note)| {
        file.as_ref()
            .is_none_or(|rel| {
                compiled
                    .iter()
                    .any(|rule| rule.test_code != TestCode::Include && applies(rule, rel))
            })
            .then_some(note.as_str())
    })
}

/// Withhold only the scoped pairs that need unobserved source bytes or a
/// test selection the graph could not prove.
pub(super) fn refuse_unresolved(
    c: &crate::test_code::Classification,
    compiled: &[&Compiled],
    files: &[PathBuf],
) -> (HashMap<usize, HashSet<PathBuf>>, Option<DevError>) {
    let mut sites = Vec::new();
    let mut pairs: HashMap<usize, HashSet<PathBuf>> = HashMap::new();
    let mut shadowed = false;
    for (index, rule) in compiled
        .iter()
        .enumerate()
        .filter(|(_, r)| r.test_code != TestCode::Include)
    {
        for rel in files
            .iter()
            .filter(|rel| is_rust(rel) && applies(rule, rel))
        {
            let only = rule.test_code == TestCode::Only;
            let why = if let Some(why) = c.problem(rel).filter(|_| only || c.source(rel).is_none())
            {
                why
            } else if only && c.is_unresolved(rel) {
                shadowed = true;
                "cannot tell whether bare #[test] functions are test code"
            } else {
                continue;
            };
            sites.push(format!(
                "{} (rule {:?}): {why}",
                crate::output::path(rel),
                rule.name
            ));
            pairs.entry(index).or_default().insert(rel.clone());
        }
    }
    if sites.is_empty() {
        return (pairs, None);
    }
    let mut message = format!(
        "[[textlint]] test_code classification incomplete for:\n  {}",
        sites.join("\n  ")
    );
    if shadowed {
        message.push_str("\nsomething could shadow the builtin attribute:\n  ");
        message.push_str(&c.shadows.join("\n  "));
    }
    (pairs, Some(DevError::Refused(message)))
}
