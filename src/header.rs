//! `[header]` check: selected files must contain configured header text with
//! the current year.
//!
//! Ported from nautilus_trader's `check_copyright_year` hook. The one thing a
//! plain regex rule cannot express is the *dynamic* element - "the copyright
//! year must be this year" - so it gets a dedicated feature. A file matching
//! `paths` (minus `exempt`) must contain `pattern` with `{year}` substituted by
//! the current UTC year, from `civil_date::CivilDate`. The byte substring may occur anywhere in the file;
//! this phase does not check its position. Missing text or a stale year fails
//! the same check (neither contains the expanded string).
//!
//! Enabled by a `[header]` section with `paths` and `pattern`; absent by
//! default.

use std::path::PathBuf;

use crate::config::HeaderConfig;
use crate::error::DevError;
use crate::globs;

/// A file that does not contain the expected header text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderViolation {
    pub file: PathBuf,
}

/// Result counters for one header scan, used by the convention status line.
pub(crate) struct HeaderScan {
    pub violations: Vec<HeaderViolation>,
    pub files: usize,
}

/// `` file: missing or stale header (expected `<pattern>`) ``.
pub fn format_one(v: &HeaderViolation, expected: &str) -> String {
    format!(
        "{}: missing or stale header (expected `{expected}`)",
        crate::output::path(&v.file)
    )
}

/// The current year in UTC, using the shared civil-date conversion.
///
/// Returns an error if the clock fails or the timestamp is out of range.
fn current_utc_year() -> Result<i32, DevError> {
    // SAFETY: `time` accepts a null pointer to skip writing the result and
    // returns the current epoch seconds.
    let seconds = unsafe { libc::time(std::ptr::null_mut()) };
    clock_year(seconds)
}

fn clock_year(seconds: libc::time_t) -> Result<i32, DevError> {
    if seconds == -1 {
        return Err(DevError::Io(std::io::Error::other(
            "time() failed while reading the current UTC year",
        )));
    }
    utc_year_at(seconds)
}

/// Convert injected epoch seconds to a UTC year. Kept separate from the clock
/// read so the calendar boundary can be tested without depending on today's
/// date.
// `time_t` is `i64` on 64-bit Linux but narrower on other targets, so the
// checked conversion is a no-op only on some of them.
#[allow(clippy::useless_conversion)]
fn utc_year_at(seconds: libc::time_t) -> Result<i32, DevError> {
    let seconds = i64::try_from(seconds).map_err(|_| {
        DevError::Config("current timestamp is outside the supported date range".into())
    })?;
    crate::civil_date::CivilDate::from_unix_timestamp(seconds)
        .map(crate::civil_date::CivilDate::year)
        .ok_or_else(|| {
            DevError::Config("current timestamp is outside the supported date range".into())
        })
}

pub(crate) fn expected_text(pattern: &str) -> Result<String, DevError> {
    expand(pattern, current_utc_year)
}

fn expand(pattern: &str, year: impl FnOnce() -> Result<i32, DevError>) -> Result<String, DevError> {
    if pattern.contains("{year}") {
        return Ok(pattern.replace("{year}", &year()?.to_string()));
    }
    Ok(pattern.to_owned())
}

/// Scan snapshot files matching `cfg.paths` (minus `cfg.exempt`) for the
/// expanded header text anywhere in each file. `year` is injected so the check
/// is deterministic and testable.
#[cfg(test)]
pub fn scan(
    tree: &crate::scope::TreeSnapshot,
    cfg: &HeaderConfig,
    year: i32,
) -> Result<Vec<HeaderViolation>, DevError> {
    let expected = expand(&cfg.pattern, || Ok(year))?;
    Ok(scan_report(tree, cfg, &expected)?.violations)
}

/// Validate path patterns while config is loaded, before any phase runs.
pub(crate) fn validate_config(cfg: &HeaderConfig) -> Result<(), DevError> {
    if cfg.paths.is_empty() {
        return Err(DevError::Config(
            "[header].paths is empty - list the files that require the header".into(),
        ));
    }
    globs::build_set(&cfg.paths, "[header].paths")?;
    globs::build_set(&cfg.exempt, "[header].exempt")?;
    Ok(())
}

pub(crate) fn scan_report(
    tree: &crate::scope::TreeSnapshot,
    cfg: &HeaderConfig,
    expected: &str,
) -> Result<HeaderScan, DevError> {
    if cfg.paths.is_empty() {
        return Err(DevError::Config(
            "[header].paths is empty - list the files that require the header".into(),
        ));
    }
    let paths = globs::build_set(&cfg.paths, "[header].paths")?;
    let exempt = globs::build_set(&cfg.exempt, "[header].exempt")?;

    let files = tree.files();
    // Dead scope is an audit finding, not a refusal - see `globs::unmatched`.
    let selected: Vec<PathBuf> = files
        .iter()
        .filter(|rel| globs::matches(&paths, rel))
        .cloned()
        .collect();

    let mut out = Vec::new();
    let mut scanned = 0usize;
    for rel in &selected {
        if globs::matches(&exempt, rel) {
            continue;
        }
        // Bytes, not a `String`: a file that is not valid UTF-8 used to fail
        // `read_to_string` and be skipped - i.e. pass. Matching the header's
        // bytes judges it on content like any other file. An unreadable file
        // is an error (see `TreeSnapshot::read_file`); only a path deleted
        // from the working tree is skipped.
        let Some(bytes) = tree.read_file(rel)? else {
            continue;
        };
        scanned += 1;
        if !contains_bytes(bytes.as_ref(), expected.as_bytes()) {
            out.push(HeaderViolation { file: rel.clone() });
        }
    }
    Ok(HeaderScan {
        violations: out,
        files: scanned,
    })
}

/// Whether `needle` occurs in `haystack`. An empty needle always does, as
/// with `str::contains`.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn expands_year_placeholder() {
        assert_eq!(
            expand("Copyright (C) 2015-{year}", || Ok(2026)).unwrap(),
            "Copyright (C) 2015-2026"
        );
        // No placeholder is a valid (static) header requirement.
        assert_eq!(
            expand("SPDX-License-Identifier: MIT", || panic!(
                "literal header read the clock"
            ))
            .unwrap(),
            "SPDX-License-Identifier: MIT"
        );
    }

    #[test]
    fn header_match_works_on_non_utf8_bytes() {
        // A Latin-1 file is judged on its content, not skipped as a pass.
        assert!(contains_bytes(b"\xA9 Copyright 2026\n", b"Copyright 2026"));
        assert!(!contains_bytes(b"\xA9 nothing here\n", b"Copyright 2026"));
        assert!(contains_bytes(b"", b""));
        assert!(!contains_bytes(b"ab", b"abc"));
    }

    #[test]
    fn utc_year_uses_the_supplied_epoch() {
        assert_eq!(utc_year_at(0).unwrap(), 1970);
        assert_eq!(utc_year_at(946_684_800).unwrap(), 2000);
    }

    #[test]
    fn clock_failure_is_rejected_before_calendar_conversion() {
        assert!(matches!(
            expand("Copyright {year}", || clock_year(-1)),
            Err(DevError::Io(_))
        ));
        assert_eq!(utc_year_at(-1).unwrap(), 1969);
    }

    #[test]
    fn scan_observes_globs_exemptions_and_file_contents() {
        let root = crate::scope::test_git_tree("header", "scan_globs");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "missing header\n").unwrap();
        std::fs::write(root.join("tests/helper.rs"), "missing but exempt\n").unwrap();
        let cfg = HeaderConfig {
            paths: vec!["**/*.rs".into()],
            pattern: "Copyright {year}".into(),
            exempt: vec!["tests/**".into()],
        };

        let tree = crate::scope::TreeSnapshot::load(&root).unwrap();
        let violations = scan(&tree, &cfg, 2025).unwrap();
        assert_eq!(
            violations,
            vec![HeaderViolation {
                file: PathBuf::from("src/lib.rs")
            }]
        );
    }
}
