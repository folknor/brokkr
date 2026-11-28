//! Small wrapper over `globset` for the path-glob lists shared by the `[header]`,
//! `[[textlint]]`, and `[manifest]` checks and `[gremlins].include`. These name
//! which files a rule applies to or is excused from.
//!
//! It also has the scanned-extension policy, matched case-insensitively,
//! that gremlins scans by and `scope::dirt`'s prose-only shortcut reads.

use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::error::DevError;

/// Extensions understood by the gremlin scanner and the prose-only check
/// shortcut. Keeping the policy here means a prose extension cannot bypass
/// gremlin scanning just because one caller has a narrower list.
#[derive(Clone, Copy)]
struct ScannedExtension {
    name: &'static str,
    prose: bool,
}

const SCANNED_EXTENSIONS: &[ScannedExtension] = &[
    ScannedExtension {
        name: "rs",
        prose: false,
    },
    ScannedExtension {
        name: "toml",
        prose: false,
    },
    ScannedExtension {
        name: "md",
        prose: true,
    },
    ScannedExtension {
        name: "markdown",
        prose: true,
    },
    ScannedExtension {
        name: "js",
        prose: false,
    },
    ScannedExtension {
        name: "sh",
        prose: false,
    },
    ScannedExtension {
        name: "py",
        prose: false,
    },
    ScannedExtension {
        name: "yml",
        prose: false,
    },
    ScannedExtension {
        name: "yaml",
        prose: false,
    },
];

/// Whether an extension (without its leading dot) is scanned by gremlins.
/// Extension spelling is case-insensitive, matching common filesystem and
/// documentation conventions such as `README.MD`.
pub(crate) fn is_scanned_extension(extension: &str) -> bool {
    SCANNED_EXTENSIONS
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(extension))
}

/// Whether a path has a Markdown extension. The rest of the path can contain
/// native filename bytes. Prose extensions are also in the scanned set.
pub(crate) fn is_prose_path(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return false;
    };
    SCANNED_EXTENSIONS
        .iter()
        .any(|entry| entry.prose && entry.name.eq_ignore_ascii_case(extension))
}

/// Compile a list of glob patterns into a matcher. An empty list yields a set
/// that matches nothing (the natural identity for an `exempt`/`paths` list).
pub fn build_set(patterns: &[String], field: &str) -> Result<GlobSet, DevError> {
    compile(patterns.iter().map(String::as_str), field)
}

fn compile<'a>(
    patterns: impl IntoIterator<Item = &'a str>,
    field: &str,
) -> Result<GlobSet, DevError> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        // The inventory supplies project-relative paths. Keep accepting
        // syntactically valid patterns that cannot match that inventory.
        // Match a single `*` within one path component. `**` retains globset's
        // recursive behavior for patterns that intentionally cross `/`.
        let glob = GlobBuilder::new(pat)
            .literal_separator(true)
            .build()
            .map_err(|e| DevError::Config(format!("{field}: invalid glob {pat:?}: {e}")))?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| DevError::Config(format!("{field}: {e}")))
}

/// An effective glob list with the field and spellings used in audit output.
pub(crate) struct Selector<'a> {
    field: &'static str,
    patterns: Vec<&'a str>,
    matcher: GlobSet,
}

impl<'a> Selector<'a> {
    pub(crate) fn new(
        configured: &'a [String],
        field: &'static str,
        default: Option<&'a str>,
    ) -> Result<Self, DevError> {
        let patterns: Vec<_> = if configured.is_empty() {
            default.into_iter().collect()
        } else {
            configured.iter().map(String::as_str).collect()
        };
        let matcher = compile(patterns.iter().copied(), field)?;
        Ok(Self {
            field,
            patterns,
            matcher,
        })
    }

    pub(crate) fn matches(&self, path: &Path) -> bool {
        matches(&self.matcher, path)
    }

    pub(crate) fn unmatched<'p>(&self, paths: impl IntoIterator<Item = &'p Path>) -> Vec<String> {
        unmatched(
            self.patterns.iter().copied(),
            &self.matcher,
            paths,
            self.field,
        )
    }
}

/// Include matching paths, then apply exemptions to that candidate set.
pub(crate) struct Selection<'a> {
    pub(crate) paths: Selector<'a>,
    pub(crate) exclude: Selector<'a>,
}

impl Selection<'_> {
    pub(crate) fn selects(&self, path: &Path) -> bool {
        self.paths.matches(path) && !self.exclude.matches(path)
    }

    /// Audit-only liveness preserves empty scopes for absent or generated
    /// files, including paths configured in the user-wide layer.
    pub(crate) fn audit<'p>(
        &self,
        present: &'p [PathBuf],
        findings: &mut Vec<String>,
    ) -> (bool, Vec<&'p Path>) {
        let paths = present.iter().map(PathBuf::as_path);
        findings.extend(self.paths.unmatched(paths.clone()));
        let mut candidates: Vec<_> = paths.filter(|path| self.paths.matches(path)).collect();
        let had_candidates = !candidates.is_empty();
        findings.extend(self.exclude.unmatched(candidates.iter().copied()));
        candidates.retain(|path| !self.exclude.matches(path));
        (had_candidates, candidates)
    }
}

/// Audit each authored glob against the same compiled set used for scanning.
/// Its index identifies it even when a sibling selects the same path.
pub(crate) fn unmatched<'a, 'p>(
    patterns: impl IntoIterator<Item = &'a str>,
    matcher: &GlobSet,
    paths: impl IntoIterator<Item = &'p Path>,
    field: &str,
) -> Vec<String> {
    if matcher.is_empty() {
        return Vec::new();
    }
    let mut seen = vec![false; matcher.len()];
    let mut indices = Vec::new();
    for path in paths {
        matcher.matches_into(path, &mut indices);
        for &index in &indices {
            seen[index] = true;
        }
    }
    patterns
        .into_iter()
        .zip(seen)
        .filter(|(_, seen)| !*seen)
        .map(|(pattern, _)| unmatched_finding(field, pattern))
        .collect()
}

/// The audit's wording of one dead glob in `field`.
pub fn unmatched_finding(field: &str, pattern: &str) -> String {
    format!("{field}: glob {pattern:?} matches no in-scope present path")
}

/// Whether `rel` (a project-root-relative path) matches any glob in the set.
pub fn matches(set: &GlobSet, rel: &Path) -> bool {
    set.is_match(rel)
}

#[cfg(test)]
mod extension_tests {
    use super::*;

    #[test]
    fn every_prose_extension_is_scanned_case_insensitively() {
        for entry in SCANNED_EXTENSIONS.iter().filter(|entry| entry.prose) {
            assert!(is_scanned_extension(entry.name));
            assert!(is_scanned_extension(&entry.name.to_ascii_uppercase()));
            let path = format!("file.{}", entry.name.to_ascii_uppercase());
            assert!(is_prose_path(Path::new(&path)));
        }
        assert!(is_scanned_extension("py"));
        assert!(is_scanned_extension("YML"));
        assert!(is_scanned_extension("yaml"));
    }
}

#[cfg(test)]
mod selector_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn selection_audits_each_glob_in_its_runtime_scope() {
        let paths = ["src/*.rs", "src/**", "missing/**"].map(str::to_owned);
        let exclude = ["src/generated.rs", "docs/**", "docs/**"].map(str::to_owned);
        let selection = Selection {
            paths: Selector::new(&paths, "paths", None).unwrap(),
            exclude: Selector::new(&exclude, "exclude", None).unwrap(),
        };
        let present = ["src/lib.rs", "src/generated.rs", "docs/readme.md"].map(PathBuf::from);
        let mut findings = Vec::new();
        let (had_candidates, included) = selection.audit(&present, &mut findings);
        assert!(had_candidates);
        assert_eq!(included, [Path::new("src/lib.rs")]);
        for path in &present {
            assert_eq!(selection.selects(path), included.contains(&path.as_path()));
        }
        assert_eq!(
            findings,
            [
                unmatched_finding("paths", "missing/**"),
                unmatched_finding("exclude", "docs/**"),
                unmatched_finding("exclude", "docs/**"),
            ]
        );
    }

    #[test]
    fn syntactically_valid_absolute_or_parent_patterns_still_load() {
        let paths = ["/src/*.rs", "../outside/*.rs"].map(str::to_owned);
        let selector = Selector::new(&paths, "paths", None).unwrap();
        let present = [Path::new("src/lib.rs"), Path::new("outside/lib.rs")];
        assert!(present.iter().all(|path| !selector.matches(path)));
        assert_eq!(selector.unmatched(present).len(), 2);
    }
}
