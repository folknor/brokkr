//! `[[textlint]]` check: declarative regex rules over selected files.
//!
//! A rule selects files by path and searches physical lines, reconstructed
//! imports, or a multiline projection. The matcher uses physical source spans
//! for position, context gates and diagnostics. Rule patterns operate on the
//! projection specified by the rule.
//!
//! Path audit and require_live_paths use the scanner's path selectors. The
//! scan counts files only after at least one rule admits content. Classifier
//! failures withhold dependent pairs and a scan budget can end the remaining
//! work. In both cases available findings travel with the incomplete verdict.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::config::TextlintRule;
use crate::error::DevError;
use crate::output::ConsoleSession;

mod classify;
mod compile;
mod matcher;
mod selection;

use classify::{
    Classify, FileClass, Withheld, classification_notes, classify_tests, is_rust, refuse_unresolved,
};
pub(crate) use compile::{Compiled, compile_rule};
pub use selection::{DeadScope, format_dead_scope};
pub(crate) use selection::{Selection, audit_selection};
use selection::{applies, select};

/// One forbidden-pattern hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextlintViolation {
    pub file: PathBuf,
    pub line: usize,
    pub rule: String,
    pub message: String,
    /// The offending line, trimmed and length-capped for display.
    pub content: String,
}

/// `file:line: [rule] message` plus the offending line.
pub fn format_one(v: &TextlintViolation) -> String {
    format!(
        "{}:{}: [{}] {}\n      {}",
        crate::output::path(&v.file),
        v.line,
        v.rule,
        v.message,
        v.content,
    )
}

brokkr_policy::declare! {
    pub(crate) TEXTLINT_POLICIES in "src/textlint.rs" {
        /// Maximum character count in one rendered source line. This is a presentation
        /// bound shared by every rule, not a per-project matching option.
        const DISPLAY_CAP: Chars(usize) = 200;
        "Textlint diagnostic excerpt cap";
        const BINARY_PROBE: Bytes(usize) = 8000;
        "Textlint binary prefix probe";
        const MAX_FILE_BYTES: Bytes(usize) = 4 * 1024 * 1024;
        "Textlint per-file source limit";
        const MAX_INPUT_BYTES: Bytes(usize) = 128 * 1024 * 1024;
        "Textlint aggregate selected source limit";
        const MAX_MULTILINE_RESEARCH: Seconds = 1;
        "Textlint multiline repeat search time limit per file and rule";
        const MAX_FINDINGS: Count(usize) = 20_000;
        "Textlint retained finding limit";
    }
}

#[derive(Debug)]
enum ScanLimit {
    Input,
    Work,
    Findings,
}

impl ScanLimit {
    fn refused(&self, rel: &Path) -> DevError {
        let reason = match self {
            Self::Input => "source byte budget exhausted",
            Self::Work => "matching work budget exhausted",
            Self::Findings => "finding budget exhausted",
        };
        DevError::Refused(format!(
            "textlint scan incomplete at {}: {reason}",
            crate::output::path(rel)
        ))
    }
}

struct ScanBudget {
    input_left: usize,
    findings_left: usize,
}

impl ScanBudget {
    fn new() -> Self {
        Self {
            input_left: MAX_INPUT_BYTES,
            findings_left: MAX_FINDINGS,
        }
    }

    fn input(&mut self, bytes: usize) -> Result<(), ScanLimit> {
        self.input_left = self.input_left.checked_sub(bytes).ok_or(ScanLimit::Input)?;
        Ok(())
    }

    fn finding(&mut self) -> Result<(), ScanLimit> {
        self.findings_left = self
            .findings_left
            .checked_sub(1)
            .ok_or(ScanLimit::Findings)?;
        Ok(())
    }
}

fn cap(mut chars: impl Iterator<Item = char>) -> String {
    const ELLIPSIS: &str = "...";
    let mut excerpt: String = chars.by_ref().take(DISPLAY_CAP).collect();
    if chars.next().is_some() {
        for _ in 0..ELLIPSIS.len() {
            excerpt.pop();
        }
        excerpt.push_str(ELLIPSIS);
    }
    excerpt
}

/// What a scan found, and how much it looked at.
///
/// A green phase reports the second half so "ok" is a statement about a known
/// corpus rather than an unfalsifiable one - a rule whose `paths` glob stopped
/// matching anything still passes unless it sets `require_live_paths`, and
/// `0 files` is the only thing that distinguishes that from a rule doing its
/// job.
pub struct TextlintScan {
    pub violations: Vec<TextlintViolation>,
    /// What the test-code classifier says about files a rule selects. The
    /// caller prints them as warnings.
    pub notes: Vec<String>,
    /// Dead scope of the rules that set `require_live_paths`: a violation of
    /// the rule with no file or line to point at.
    pub dead_scope: Vec<DeadScope>,
    /// Files in which at least one rule admitted a position with content.
    pub files: usize,
    /// The test-code classifier's failure or refusal, its kind kept. The
    /// (rule, file) pairs it left undecidable were withheld - unknown, never
    /// clean - and every other pair was judged, so the findings above stand
    /// beside it. A scan carrying one must fail the phase with it.
    pub classifier_error: Option<DevError>,
    /// A limit stopped the scan after the findings already observed, or a
    /// selected file holds an unfinished repair and was passed over.
    pub incomplete: Option<DevError>,
}

/// Scan one tree snapshot against every rule, one pass per file.
///
/// A classifier failure or refusal does not end the scan: it withholds the
/// pairs it left undecidable and travels out in
/// [`TextlintScan::classifier_error`], so every finding the scan could make
/// without it is reported beside it. An interruption, a config error and a
/// file the scan itself cannot read stay hard errors and drop what was found
/// so far; a read failure inside the classifier is the classifier's.
pub fn scan(
    console: &ConsoleSession,
    tree: &crate::scope::TreeSnapshot,
    rules: &[TextlintRule],
) -> Result<TextlintScan, DevError> {
    scan_with(console, tree, rules, &|tree, rules, files| {
        classify_tests(console, tree, rules, files)
    })
}

fn scan_with(
    console: &ConsoleSession,
    tree: &crate::scope::TreeSnapshot,
    rules: &[TextlintRule],
    classify: &Classify<'_>,
) -> Result<TextlintScan, DevError> {
    if rules.is_empty() {
        return Ok(TextlintScan {
            violations: Vec::new(),
            notes: Vec::new(),
            dead_scope: Vec::new(),
            files: 0,
            classifier_error: None,
            incomplete: None,
        });
    }
    let files = tree.files();
    let compiled: Vec<_> = rules.iter().map(TextlintRule::compiled).collect();
    // Dead scope (a glob matching nothing, an exclude excusing everything) is
    // a `brokkr check --audit` finding, never a refusal nor a warning here,
    // unless the rule opts in with `require_live_paths`: user-wide rules reach
    // every tree brokkr checks, and most trees lack most of the paths a
    // personal rule names.
    let present = |rel: &Path| tree.presence(rel);
    let mut dead_scope = Vec::new();
    for c in compiled.iter().filter(|c| c.require_live_paths) {
        dead_scope.extend(select(c, files, &present)?.dead_scope());
    }
    let mut notes = Vec::new();
    let (classification, withheld, classifier_error) = match classify(tree, &compiled, files) {
        // A stop request is not a verdict to report beside findings: the
        // phase must see it now, not after scanning the rest of the tree.
        Err(DevError::Interrupted) => return Err(DevError::Interrupted),
        Err(error) => (None, Withheld::TestCode, Some(error)),
        Ok(None) => (None, Withheld::Nothing, None),
        Ok(Some(c)) => {
            notes.extend(
                classification_notes(&c, &compiled)
                    .map(|note| format!("[[textlint]] test_code: {note}")),
            );
            let (pairs, refusal) = refuse_unresolved(&c, &compiled, files);
            (Some(c), Withheld::Pairs(pairs), refusal)
        }
    };
    let mut scan = TextlintScan {
        violations: Vec::new(),
        notes,
        dead_scope,
        files: 0,
        classifier_error,
        incomplete: None,
    };
    let scanned = scan_selected(
        tree,
        &compiled,
        classification.as_ref(),
        &withheld,
        &mut scan,
    );
    if let Err(error) = scanned {
        // The caller gets no scan to print them from.
        for note in &scan.notes {
            console.warn(note);
        }
        return Err(error);
    }
    Ok(scan)
}

fn scan_selected(
    tree: &crate::scope::TreeSnapshot,
    compiled: &[&Compiled],
    classification: Option<&crate::test_code::Classification>,
    withheld: &Withheld,
    scan: &mut TextlintScan,
) -> Result<(), DevError> {
    let mut budget = ScanBudget::new();
    let files = tree.files();
    let mut admitted = vec![HashSet::new(); compiled.len()];
    for rel in files {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        let applicable: Vec<_> = compiled
            .iter()
            .copied()
            .enumerate()
            .filter(|(i, c)| applies(c, rel) && !withheld.covers(*i, c, rel))
            .collect();
        if applicable.is_empty() {
            continue;
        }
        // Asked before the binary probe, which the repair marker's NUL would
        // satisfy. The saved original is no substitute: its lines are not the
        // ones on disk, and the author may want the repaired version.
        if let Some(why) = tree.unfinished_repair(rel)? {
            scan.incomplete = Some(DevError::Refused(format!(
                "textlint scan incomplete at {}: {why}",
                crate::output::path(rel)
            )));
            continue;
        }
        let observed = classification.and_then(|c| c.source(rel));
        let bytes = match observed {
            Some(bytes) => bytes.clone(),
            None => match tree.read_bounded_text(
                rel,
                MAX_FILE_BYTES.min(budget.input_left),
                BINARY_PROBE,
            ) {
                Ok(bytes) => bytes,
                Err(error @ DevError::Refused(_)) => {
                    scan.incomplete = Some(error);
                    break;
                }
                Err(error) => return Err(error),
            },
        };
        let Some(bytes) = bytes else { continue };
        if let Err(limit) = budget.input(bytes.len()) {
            scan.incomplete = Some(limit.refused(rel));
            break;
        }
        let Some(content) = text_of(&bytes) else {
            continue;
        };
        let class = classification.filter(|_| is_rust(rel));
        let view = FileClass {
            mask: class.and_then(|c| c.mask(rel)),
            tests: class.and_then(|c| c.test_selection(rel)),
        };
        let rules: Vec<_> = applicable.iter().map(|(_, rule)| *rule).collect();
        match matcher::scan_file(
            rel,
            &content,
            &rules,
            view,
            &mut budget,
            &mut scan.violations,
        ) {
            Ok(matches) => {
                scan.files += usize::from(!matches.is_empty());
                for k in matches {
                    let (index, rule) = applicable[k];
                    if rule.must_scan.contains(rel) {
                        admitted[index].insert(rel.clone());
                    }
                }
            }
            Err(limit) => {
                scan.incomplete = Some(limit.refused(rel));
                break;
            }
        }
    }
    if scan.incomplete.is_none() {
        for violation in must_scan_violations(compiled, &admitted, files, withheld) {
            if let Err(limit) = budget.finding() {
                scan.incomplete = Some(limit.refused(&violation.file));
                break;
            }
            scan.violations.push(violation);
        }
    }
    Ok(())
}

/// One violation per `must_scan` path its rule did not actually scan. A path
/// the classifier's failure withheld from its rule is unknown, not unscanned,
/// so it is judged only on what holds without the classifier: tracked, and
/// selected.
fn must_scan_violations<'a>(
    compiled: &'a [&'a Compiled],
    admitted: &'a [HashSet<PathBuf>],
    files: &'a [PathBuf],
    withheld: &'a Withheld,
) -> impl Iterator<Item = TextlintViolation> + 'a {
    compiled
        .iter()
        .zip(admitted)
        .enumerate()
        .flat_map(move |(index, (rule, seen))| {
            rule.must_scan.iter().filter_map(move |path| {
                if seen.contains(path) {
                    return None;
                }
                let why = if !files.contains(path) {
                    "is outside the tree's Git file list (tracked and unignored untracked paths)"
                } else if !applies(rule, path) {
                    "is not selected by this rule's paths/exclude"
                } else if withheld.covers(index, rule, path) {
                    return None;
                } else {
                    "has no readable text position admitted by this rule"
                };
                Some(TextlintViolation {
                    file: path.clone(),
                    line: 0,
                    rule: rule.name.clone(),
                    message: format!("must_scan: {} {why}", crate::output::path(path)),
                    content: String::new(),
                })
            })
        })
}

/// The text a rule is matched against, or `None` for a binary file.
///
/// A file that merely is not valid UTF-8 (a Latin-1 `.md`, say) used to fail
/// `read_to_string` and be skipped, so no rule ever saw it - a silent pass.
/// It is now decoded lossily: every ASCII byte, which is what patterns are
/// written against, survives verbatim, and an invalid byte becomes U+FFFD
/// (gremlins reports the byte itself). Only a *binary* file is skipped, by
/// git's own heuristic - a NUL in the first 8000 bytes - because rule globs
/// are author-supplied and a broad one (`**/*`) legitimately sweeps in
/// images and archives, where a line pattern means nothing. Reporting those
/// as violations would fail every tree with a binary asset in it.
fn text_of(bytes: &[u8]) -> Option<Cow<'_, str>> {
    if bytes[..bytes.len().min(BINARY_PROBE)].contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(bytes))
}

#[cfg(test)]
mod tests;
