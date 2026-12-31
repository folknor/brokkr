//! Which files a rule selects, by path alone. The scan, its dead-scope failure
//! and the audit all ask here.

use std::path::{Path, PathBuf};

use super::Compiled;
use crate::config::TextlintRule;
use crate::error::DevError;
use crate::globs;

/// One `require_live_paths` failure: a rule's selectors, not a line, are
/// what is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadScope {
    pub rule: String,
    pub message: String,
}

/// `[rule] message`, the rule-level counterpart of [`super::format_one`].
pub fn format_dead_scope(d: &DeadScope) -> String {
    format!("[{}] {}", d.rule, d.message)
}

/// How one rule's `paths` and `exclude` select over a file list, by path
/// alone. The one definition of dead scope: `check --audit` reports it for
/// every rule and the textlint phase fails on it for a rule that sets
/// `require_live_paths`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) rule: String,
    /// Whether the rule sets `require_live_paths`.
    pub(crate) enforced: bool,
    /// `paths` globs that select no present file, each judged alone so a
    /// live sibling cannot hide a dead one.
    pub(crate) dead_paths: Vec<String>,
    /// `exclude` globs that match none of the files `paths` selected.
    pub(crate) dead_excludes: Vec<String>,
    /// Files `paths` selects.
    pub(crate) selected: usize,
    /// Of those, the files `exclude` leaves: the scanner's own `applies`.
    pub(crate) remaining: usize,
}

impl Selection {
    /// `exclude`, all its globs together, excuses every file `paths` picked.
    pub(crate) fn excuses_everything(&self) -> bool {
        self.selected > 0 && self.remaining == 0
    }

    /// What `require_live_paths` fails on. A dead `exclude` glob is not
    /// among it: an exclusion may reserve a path that is absent today.
    pub(super) fn dead_scope(&self) -> Vec<DeadScope> {
        let mut out: Vec<DeadScope> = self
            .dead_paths
            .iter()
            .map(|glob| DeadScope {
                rule: self.rule.clone(),
                message: format!("require_live_paths: paths glob {glob:?} selects no present file"),
            })
            .collect();
        if self.excuses_everything() {
            out.push(DeadScope {
                rule: self.rule.clone(),
                message: format!(
                    "require_live_paths: exclude excuses all {} paths selects",
                    crate::output::count(self.selected, "file")
                ),
            });
        }
        out
    }
}

/// Judge one compiled rule's selectors over `files`, asking `present` only
/// of the paths some `paths` glob matches. Liveness is credited before
/// exclusion, so an excluded file still keeps its `paths` glob live.
pub(super) fn select(
    c: &Compiled,
    files: &[PathBuf],
    present: &dyn Fn(&Path) -> Result<bool, DevError>,
) -> Result<Selection, DevError> {
    let mut path_live = vec![false; c.path_globs.len()];
    let mut exclude_live = vec![false; c.exclude_globs.len()];
    let mut hits = Vec::new();
    let (mut selected, mut remaining) = (0usize, 0usize);
    for rel in files {
        hits.clear();
        c.paths.matches_into(rel, &mut hits);
        if hits.is_empty() || !present(rel)? {
            continue;
        }
        selected += 1;
        for &i in &hits {
            path_live[i] = true;
        }
        hits.clear();
        c.exclude.matches_into(rel, &mut hits);
        for &i in &hits {
            exclude_live[i] = true;
        }
        if applies(c, rel) {
            remaining += 1;
        }
    }
    let dead = |globs: &[String], live: &[bool]| -> Vec<String> {
        globs
            .iter()
            .zip(live)
            .filter(|(_, live)| !**live)
            .map(|(glob, _)| glob.clone())
            .collect()
    };
    Ok(Selection {
        rule: c.name.clone(),
        enforced: c.require_live_paths,
        dead_paths: dead(&c.path_globs, &path_live),
        dead_excludes: dead(&c.exclude_globs, &exclude_live),
        selected,
        remaining,
    })
}

/// The audit probes presence using the rule's compiled positive selector,
/// then counts and reports the scope with the same selectors as the scan.
pub(crate) fn audit_selection(
    rule: &TextlintRule,
    present: impl FnOnce(&globset::GlobSet) -> Result<Vec<PathBuf>, DevError>,
) -> Result<Selection, DevError> {
    let compiled = rule.compiled();
    let files = present(&compiled.paths)?;
    select(compiled, &files, &|_| Ok(true))
}

/// Whether a compiled rule scans `rel`: matched by `paths` and not excused by
/// `exclude`.
pub(super) fn applies(c: &Compiled, rel: &Path) -> bool {
    globs::matches(&c.paths, rel) && !globs::matches(&c.exclude, rel)
}
