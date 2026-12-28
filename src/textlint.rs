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

use crate::output::ConsoleSession;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use regex::Regex;

use std::borrow::Cow;

use crate::config::{AuthoredTextlintRule, TestCode, TextlintRule};
use crate::error::DevError;
use crate::{globs, lex};

mod matcher;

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

/// A compiled context-window gate: scan `lines` raw physical lines above/below
/// a match for `re`; a hit suppresses the match. The direction and which anchor
/// it counts from live in the call site; every orientation shares this one
/// "is the pattern present in the window" test.
#[derive(Debug, Clone)]
struct Window {
    lines: usize,
    re: Regex,
}

/// A rule with its regexes and glob set compiled once, up front.
#[derive(Debug, Clone)]
pub(crate) struct Compiled {
    name: String,
    pattern: Regex,
    paths: globset::GlobSet,
    exclude: globset::GlobSet,
    /// The globs `paths` and `exclude` were built from, in insertion order,
    /// so a `GlobSet::matches` index names its glob.
    path_globs: Vec<String>,
    exclude_globs: Vec<String>,
    require_live_paths: bool,
    message: String,
    allow_marker: Option<String>,
    allow_marker_above: usize,
    except: Vec<Regex>,
    in_toml_section: Option<String>,
    table_row_only: bool,
    skip_after: Option<Regex>,
    only_if_file_matches: Option<Regex>,
    only_if_file_matches_above: bool,
    region: Option<lex::Region>,
    join_wrapped_use: bool,
    /// `multiline = true`: `pattern` compiled for the whole-file search, in
    /// multi-line mode, CRLF off (the view folds CRLF to LF).
    multiline: Option<regex_automata::meta::Regex>,
    except_above: Option<Window>,
    except_below: Option<Window>,
    require_above: Option<Window>,
    require_below: Option<Window>,
    test_code: TestCode,
    must_scan: Vec<PathBuf>,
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

#[allow(clippy::too_many_lines)] // one pass compiling every optional pattern of a rule
pub(crate) fn compile_rule(rule: &AuthoredTextlintRule) -> Result<Compiled, DevError> {
    let pattern = Regex::new(&rule.pattern).map_err(|e| {
        DevError::Config(format!(
            "[[textlint]] {:?}: invalid pattern: {e}",
            rule.name
        ))
    })?;
    let mut except = Vec::with_capacity(rule.except.len());
    for ex in &rule.except {
        except.push(Regex::new(ex).map_err(|e| {
            DevError::Config(format!(
                "[[textlint]] {:?}: invalid except pattern: {e}",
                rule.name
            ))
        })?);
    }
    // A sample import cannot establish that an exception exempts all
    // imports. Coverage belongs in fixtures exercising the rule's policy.
    if rule.join_wrapped_use
        && let Some(field) = join_incompatible_predicate(rule)
    {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: {field} cannot combine with join_wrapped_use, which matches \
             whole reconstructed `use` statements (always code, never a markdown table row \
             or TOML section). The predicate would silently make the rule a no-op; drop it, \
             or drop join_wrapped_use.",
            rule.name,
        )));
    }
    // A whole-file match has no one line for a line predicate to judge,
    // and a join rule reads reconstructed statements: neither combines.
    if rule.multiline
        && let Some(field) = multiline_incompatible(rule)
    {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: {field} cannot combine with multiline, which matches the \
             whole file rather than one line or statement; drop one of them.",
            rule.name,
        )));
    }
    let multiline = if rule.multiline {
        Some(
            regex_automata::meta::Regex::builder()
                .syntax(regex_automata::util::syntax::Config::new().multi_line(true))
                .build(&rule.pattern)
                .map_err(|e| {
                    DevError::Config(format!(
                        "[[textlint]] {:?}: invalid pattern: {e}",
                        rule.name
                    ))
                })?,
        )
    } else {
        None
    };
    let paths_field = format!("[[textlint]] {:?} paths", rule.name);
    let paths = globs::build_set(&rule.paths, &paths_field)?;
    let exclude_field = format!("[[textlint]] {:?} exclude", rule.name);
    let exclude = globs::build_set(&rule.exclude, &exclude_field)?;
    let skip_after = match &rule.skip_after {
        Some(p) => Some(Regex::new(p).map_err(|e| {
            DevError::Config(format!(
                "[[textlint]] {:?}: invalid skip_after pattern: {e}",
                rule.name
            ))
        })?),
        None => None,
    };
    let only_if_file_matches = match &rule.only_if_file_matches {
        Some(p) => Some(Regex::new(p).map_err(|e| {
            DevError::Config(format!(
                "[[textlint]] {:?}: invalid only_if_file_matches pattern: {e}",
                rule.name
            ))
        })?),
        None => None,
    };
    if rule.allow_marker_above > 0 && rule.allow_marker.is_none() {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: allow_marker_above needs allow_marker to be set",
            rule.name
        )));
    }
    if rule.only_if_file_matches_above && rule.only_if_file_matches.is_none() {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: only_if_file_matches_above needs only_if_file_matches to be set",
            rule.name
        )));
    }
    let region = match &rule.region {
        Some(r) => Some(lex::Region::parse(r).ok_or_else(|| {
            DevError::Config(format!(
                "[[textlint]] {:?}: unknown region {r:?}; expected \"code\", \"string\", \
                 or \"comment\"",
                rule.name
            ))
        })?),
        None => None,
    };
    if let Some(field) = lexical_mode(rule)
        && let Some(glob) = rule.paths.iter().find(|glob| !glob.ends_with(".rs"))
    {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: {field} reads Rust tokens, so every `paths` glob must end \
             in `.rs`, and {glob:?} does not. Narrow the glob to Rust files, or check \
             other file types with a [[script_check]].",
            rule.name,
        )));
    }
    let except_above = compile_window(&rule.except_above, &rule.name, "except_above")?;
    let except_below = compile_window(&rule.except_below, &rule.name, "except_below")?;
    let require_above = compile_window(&rule.require_above, &rule.name, "require_above")?;
    let require_below = compile_window(&rule.require_below, &rule.name, "require_below")?;
    Ok(Compiled {
        name: rule.name.clone(),
        pattern,
        paths,
        exclude,
        path_globs: rule.paths.clone(),
        exclude_globs: rule.exclude.clone(),
        require_live_paths: rule.require_live_paths,
        message: rule.message.clone(),
        allow_marker: rule.allow_marker.clone(),
        allow_marker_above: rule.allow_marker_above,
        except,
        in_toml_section: rule.in_toml_section.clone(),
        table_row_only: rule.table_row_only,
        skip_after,
        only_if_file_matches,
        only_if_file_matches_above: rule.only_if_file_matches_above,
        region,
        join_wrapped_use: rule.join_wrapped_use,
        multiline,
        except_above,
        except_below,
        require_above,
        require_below,
        test_code: rule.test_code,
        must_scan: rule.must_scan.iter().map(PathBuf::from).collect(),
    })
}

/// Compile one optional context-window gate, rejecting a zero-line window (the
/// window would be empty and the gate a no-op) and an invalid regex.
fn compile_window(
    win: &Option<crate::config::ContextWindow>,
    rule_name: &str,
    field: &str,
) -> Result<Option<Window>, DevError> {
    let Some(win) = win else {
        return Ok(None);
    };
    if win.lines < 1 {
        return Err(DevError::Config(format!(
            "[[textlint]] {rule_name:?}: {field}.lines must be >= 1"
        )));
    }
    let re = Regex::new(&win.pattern).map_err(|e| {
        DevError::Config(format!(
            "[[textlint]] {rule_name:?}: invalid {field} pattern: {e}"
        ))
    })?;
    Ok(Some(Window {
        lines: win.lines,
        re,
    }))
}

/// The key that makes a rule read the Rust lexer's tokens, if any.
///
/// The domain such a rule may select is "names ending in `.rs`": a glob whose
/// pattern ends in the literal `.rs` matches only such names, so the check is
/// on spelling alone and holds the same in every tree, user-wide rules
/// included. A basename of just `.rs` is in that domain and lexed as Rust;
/// `is_rust` judges `test_code` only.
fn lexical_mode(rule: &AuthoredTextlintRule) -> Option<&'static str> {
    if rule.region.is_some() {
        Some("region")
    } else if rule.join_wrapped_use {
        Some("join_wrapped_use")
    } else {
        None
    }
}

/// The name of a line/region predicate that is incoherent with
/// `join_wrapped_use` (they scope the *per-line* pass, which the join pass does
/// not run), or `None` if the rule sets none of them. Used only for the
/// compile-time rejection above.
fn join_incompatible_predicate(rule: &AuthoredTextlintRule) -> Option<&'static str> {
    if rule.region.is_some() {
        Some("region")
    } else if rule.test_code != TestCode::Include {
        // The join pass reconstructs imports lexically, so `use` text inside
        // macro input would be read as an import; no rule needs both.
        Some("test_code")
    } else if rule.table_row_only {
        Some("table_row_only")
    } else if rule.in_toml_section.is_some() {
        Some("in_toml_section")
    } else {
        None
    }
}

/// The field that cannot combine with `multiline`, or `None`.
fn multiline_incompatible(rule: &AuthoredTextlintRule) -> Option<&'static str> {
    if rule.join_wrapped_use {
        Some("join_wrapped_use")
    } else if rule.table_row_only {
        Some("table_row_only")
    } else if rule.in_toml_section.is_some() {
        Some("in_toml_section")
    } else {
        None
    }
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
    /// A limit stopped the scan after the findings already observed.
    pub incomplete: Option<DevError>,
}

/// The (rule, file) pairs a classifier failure kept from being judged.
enum Withheld {
    Nothing,
    /// The classification failed outright: every `test_code` rule's Rust
    /// files. Other files never reach the classifier, so they are judged.
    TestCode,
    /// The classification stands for every other pair.
    Pairs(HashMap<usize, HashSet<PathBuf>>),
}

impl Withheld {
    fn covers(&self, index: usize, c: &Compiled, rel: &Path) -> bool {
        match self {
            Self::Nothing => false,
            Self::TestCode => c.test_code != TestCode::Include && is_rust(rel),
            Self::Pairs(pairs) => pairs.get(&index).is_some_and(|files| files.contains(rel)),
        }
    }
}

/// One `require_live_paths` failure: a rule's selectors, not a line, are
/// what is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadScope {
    pub rule: String,
    pub message: String,
}

/// `[rule] message`, the rule-level counterpart of [`format_one`].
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
    fn dead_scope(&self) -> Vec<DeadScope> {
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
fn select(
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

/// The test-code classification step, a parameter so tests can make it fail.
type Classify<'a> = dyn Fn(
        &crate::scope::TreeSnapshot,
        &[&Compiled],
        &[PathBuf],
    ) -> Result<Option<crate::test_code::Classification>, DevError>
    + 'a;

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

fn is_rust(rel: &Path) -> bool {
    rel.extension().is_some_and(|e| e == "rs")
}

/// What the classifier says about one Rust file, for the rules that ask.
#[derive(Clone, Copy, Default)]
struct FileClass<'a> {
    /// What `test_code = "skip"` blanks.
    mask: Option<&'a crate::test_code::FileMask>,
    /// What `test_code = "only"` keeps.
    tests: Option<&'a [std::ops::Range<usize>]>,
}

/// The test-code classification, computed once when some rule with a
/// `test_code` scope applies to at least one Git-visible `.rs` file. Otherwise no
/// `cargo metadata` runs and nothing is parsed: a user-wide scoped rule must
/// not make a tree it has nothing to scan in fail for lacking a Cargo
/// workspace.
fn classify_tests(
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

fn classification_notes<'a>(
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
fn refuse_unresolved(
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

/// Whether a compiled rule scans `rel`: matched by `paths` and not excused by
/// `exclude`.
fn applies(c: &Compiled, rel: &Path) -> bool {
    globs::matches(&c.paths, rel) && !globs::matches(&c.exclude, rel)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::matcher::{span_excerpt, toml_section};
    use super::*;

    fn scan_file(
        rel: &Path,
        content: &str,
        rules: &[&Compiled],
        class: FileClass<'_>,
        out: &mut Vec<TextlintViolation>,
    ) -> Vec<usize> {
        matcher::scan_file(rel, content, rules, class, &mut ScanBudget::new(), out).unwrap()
    }

    fn compile(rules: &[AuthoredTextlintRule]) -> Result<Vec<Compiled>, DevError> {
        rules.iter().map(compile_rule).collect()
    }

    fn executable(rules: Vec<AuthoredTextlintRule>) -> Vec<TextlintRule> {
        rules
            .into_iter()
            .map(|rule| TextlintRule::new(rule).unwrap())
            .collect()
    }

    #[test]
    fn no_rules_scans_nothing_and_says_so() {
        let console = &crate::output::ConsoleSession::new();
        // The early return must not report a file count it never earned - the
        // green line's whole value is that the number is falsifiable.
        let root = crate::scope::test_git_tree(console, "textlint", "no_rules");
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let scan = scan(console, &tree, &[]).unwrap();
        assert!(scan.violations.is_empty());
        assert_eq!(scan.files, 0);
    }

    #[test]
    fn scan_walks_git_files_and_applies_rule_globs() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "textlint", "scan_tree");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "unsafe { work(); }\n").unwrap();

        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let result = scan(console, &tree, &executable(vec![rule("unsafe")])).unwrap();
        assert_eq!(result.files, 1);
        assert_eq!(result.violations.len(), 1);
        assert_eq!(result.violations[0].file, PathBuf::from("src/lib.rs"));
    }

    #[test]
    fn file_count_requires_admission() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "textlint", "file_admission");
        std::fs::write(root.join("sample.rs"), "fn visible() {}\n").unwrap();
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let mut r = rule("visible");
        r.only_if_file_matches = Some("absent".into());
        let result = scan(console, &tree, &executable(vec![r])).unwrap();
        assert_eq!(result.files, 0);
        assert!(result.violations.is_empty());
    }

    #[test]
    fn large_binary_prefix_is_skipped_and_large_text_is_incomplete() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "textlint", "source_limits");
        let binary = std::fs::File::create(root.join("asset.bin")).unwrap();
        binary.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
        let rules = executable(vec![rule("xxx")]);
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let result = scan(console, &tree, &rules).unwrap();
        assert!(result.incomplete.is_none());
        assert_eq!(result.files, 0);

        std::fs::write(root.join("asset.txt"), vec![b'x'; MAX_FILE_BYTES + 1]).unwrap();
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let result = scan(console, &tree, &rules).unwrap();
        let message = result.incomplete.unwrap().to_string();
        assert!(message.contains("textlint scan incomplete"), "{message}");
        assert!(message.contains("asset.txt"), "{message}");
    }

    /// Scan `src` with one rule under a test-code mask; return the hit lines
    /// and whether the rule admitted the file (`must_scan`'s notion).
    fn run_masked(
        rule: AuthoredTextlintRule,
        src: &str,
        mask: &crate::test_code::FileMask,
    ) -> (Vec<usize>, bool) {
        let class = FileClass {
            mask: Some(mask),
            tests: None,
        };
        run_classed(rule, "t.rs", src, class)
    }

    fn run_classed(
        rule: AuthoredTextlintRule,
        rel: &str,
        src: &str,
        class: FileClass<'_>,
    ) -> (Vec<usize>, bool) {
        let compiled = compile(&[rule]).unwrap();
        let refs: Vec<&Compiled> = compiled.iter().collect();
        let mut out = Vec::new();
        let admitted = scan_file(Path::new(rel), src, &refs, class, &mut out);
        (out.iter().map(|v| v.line).collect(), admitted == vec![0])
    }

    /// Scan `src` with one rule given a test selection of the spans of
    /// `needles`.
    fn run_selected(rule: AuthoredTextlintRule, src: &str, needles: &[&str]) -> (Vec<usize>, bool) {
        let spans: Vec<std::ops::Range<usize>> = needles
            .iter()
            .map(|n| {
                let start = src.find(n).unwrap();
                start..start + n.len()
            })
            .collect();
        let class = FileClass {
            mask: None,
            tests: Some(&spans),
        };
        run_classed(rule, "t.rs", src, class)
    }

    #[test]
    fn only_test_matches_inside_the_selection_alone() {
        let src = "fn p() { sleep(); }\n#[cfg(test)]\nmod tests {\n    fn t() { sleep(); }\n}\n";
        let mut r = rs(rule("sleep"));
        r.test_code = TestCode::Only;
        r.region = Some("code".into());
        let test_mod = "#[cfg(test)]\nmod tests {\n    fn t() { sleep(); }\n}";
        assert_eq!(run_selected(r.clone(), src, &[test_mod]), (vec![4], true));
        // Nothing selected: nothing matches and the file is not admitted.
        assert_eq!(run_selected(r.clone(), src, &[]), (vec![], false));
        // A whitespace-shaped pattern never fires on hidden production lines.
        let mut blank = rule(r"^\s*$");
        blank.test_code = TestCode::Only;
        assert_eq!(
            run_selected(blank, "fn p() {}\n\n", &[]).0,
            Vec::<usize>::new()
        );
    }

    #[test]
    fn only_test_scans_no_file_without_a_selection() {
        // Not Rust, or not classified: an `only` rule has nothing in scope,
        // while a `skip` rule scans the file whole.
        let mut only = rule("sleep");
        only.test_code = TestCode::Only;
        assert_eq!(
            run_classed(only, "notes.md", "sleep\n", FileClass::default()),
            (vec![], false)
        );
        let mut skip = rule("sleep");
        skip.test_code = TestCode::Skip;
        assert_eq!(
            run_classed(skip, "notes.md", "sleep\n", FileClass::default()),
            (vec![1], true)
        );
    }

    fn masked_span(src: &str, needle: &str) -> crate::test_code::FileMask {
        let start = src.find(needle).unwrap();
        let span = start..start + needle.len();
        crate::test_code::FileMask::Production(std::iter::once(span).collect())
    }

    #[test]
    fn skip_test_blanks_test_bytes_and_composes_with_region() {
        let src = "fn p() { forbidden(); } fn q() { \"forbidden\"; }\n#[cfg(test)]\nfn t() { forbidden(); }\n";
        let mask = masked_span(src, "#[cfg(test)]\nfn t() { forbidden(); }");
        let mut r = rs(rule("forbidden"));
        r.test_code = TestCode::Skip;
        r.region = Some("code".into());
        assert_eq!(run_masked(r.clone(), src, &mask), (vec![1], true));
        // Without skip_test the mask is ignored.
        r.test_code = TestCode::Include;
        assert_eq!(run_masked(r, src, &mask).0, vec![1, 3]);
    }

    #[test]
    fn a_wholly_test_file_is_not_admitted() {
        let mut r = rule("forbidden");
        r.test_code = TestCode::Skip;
        let src = "fn t() { forbidden(); }\n";
        assert_eq!(
            run_masked(r, src, &crate::test_code::FileMask::Test),
            (vec![], false)
        );
    }

    #[test]
    fn blanked_test_lines_never_reach_the_pattern() {
        let mut r = rule(r"^\s+$");
        r.test_code = TestCode::Skip;
        let src = "fn t() { forbidden(); }\n";
        assert_eq!(
            run_masked(r.clone(), src, &crate::test_code::FileMask::Test).0,
            Vec::<usize>::new()
        );
        let mixed = "fn p() {}\n#[cfg(test)]\nfn t() {}\n";
        let mask = masked_span(mixed, "#[cfg(test)]\nfn t() {}");
        assert_eq!(run_masked(r.clone(), mixed, &mask).0, Vec::<usize>::new());
        // An indented masked statement leaves its indentation unmasked.
        let indented = "fn p() {\n    #[cfg(test)] let fixture = 1;\n}\n";
        let mask = masked_span(indented, "#[cfg(test)] let fixture = 1;");
        assert_eq!(
            run_masked(r.clone(), indented, &mask).0,
            Vec::<usize>::new()
        );
        // Blank lines inside a masked module are test code; blank lines
        // between production items are not.
        let blanks = "fn p() {}\n    \n#[cfg(test)]\nmod tests {\n    \n\n}\n";
        let mask = masked_span(blanks, "#[cfg(test)]\nmod tests {\n    \n\n}");
        assert_eq!(run_masked(r.clone(), blanks, &mask).0, vec![2]);
        let mut empty = rule("^$");
        empty.test_code = TestCode::Skip;
        assert_eq!(
            run_masked(empty.clone(), blanks, &mask).0,
            Vec::<usize>::new()
        );
        assert_eq!(
            run_masked(empty, "a\n\nb\n", &crate::test_code::FileMask::Test).0,
            Vec::<usize>::new()
        );
    }

    #[test]
    fn a_comment_beside_masked_code_does_not_admit_the_file() {
        let src = "// explanation\n#[cfg(test)]\nmod fixtures {}\n";
        let mask = masked_span(src, "#[cfg(test)]\nmod fixtures {}");
        let mut r = rule("never");
        r.test_code = TestCode::Skip;
        assert!(!run_masked(r, src, &mask).1);
    }

    #[test]
    fn an_unsatisfied_positional_precondition_does_not_admit_the_file() {
        let mut r = rule("never");
        r.only_if_file_matches = Some("^use x".into());
        r.only_if_file_matches_above = true;
        let none = crate::test_code::FileMask::Production(Vec::new());
        assert!(!run_masked(r.clone(), "fn p() {}\n", &none).1);
        assert!(run_masked(r, "use x;\nfn p() {}\n", &none).1);
    }

    #[test]
    fn skip_test_with_join_wrapped_use_is_a_config_error() {
        let mut r = rule("use a");
        r.test_code = TestCode::Skip;
        r.join_wrapped_use = true;
        assert!(compile(&[r]).is_err());
    }

    #[test]
    fn must_scan_reports_each_path_the_rule_did_not_scan() {
        let mut r = rule("never");
        r.paths = vec!["src/**".into()];
        r.must_scan = vec!["src/a.rs".into(), "src/b.rs".into(), "docs/c.md".into()];
        let compiled = compile(&[r]).unwrap();
        let files = vec![
            PathBuf::from("src/a.rs"),
            PathBuf::from("src/b.rs"),
            PathBuf::from("docs/c.md"),
        ];
        let admitted = vec![HashSet::from([PathBuf::from("src/a.rs")])];
        let missing: Vec<PathBuf> =
            must_scan_violations(&[&compiled[0]], &admitted, &files, &Withheld::Nothing)
                .map(|v| v.file)
                .collect();
        assert_eq!(
            missing,
            vec![PathBuf::from("src/b.rs"), PathBuf::from("docs/c.md")]
        );
    }

    fn tripwire_notes(selecting: TestCode) -> Vec<String> {
        let mut excluded = rule("forbidden");
        excluded.test_code = TestCode::Skip;
        excluded.exclude = vec!["src/*_tests.rs".into()];
        let mut other = rule("forbidden");
        other.test_code = selecting;
        let compiled = compile(&[excluded, other]).unwrap();
        let compiled: Vec<_> = compiled.iter().collect();
        let mut classification = crate::test_code::Classification::default();
        classification.notes.push((
            Some(PathBuf::from("src/config_tests.rs")),
            "scanned as production".into(),
        ));
        classification_notes(&classification, &compiled)
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn tripwire_is_silent_when_no_scoped_rule_selects_the_file() {
        assert!(tripwire_notes(TestCode::Include).is_empty());
    }

    #[test]
    fn tripwire_warns_when_a_scoped_rule_selects_the_file() {
        for scoped in [TestCode::Skip, TestCode::Only] {
            assert_eq!(tripwire_notes(scoped), vec!["scanned as production"]);
        }
    }

    fn selection_of(r: AuthoredTextlintRule, files: &[&str], absent: &[&str]) -> Selection {
        let compiled = compile(&[r]).unwrap();
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        let present = |rel: &Path| Ok(!absent.iter().any(|a| rel == Path::new(a)));
        select(&compiled[0], &files, &present).unwrap()
    }

    #[test]
    fn selection_judges_each_paths_glob_and_the_excludes_together() {
        let mut r = rule("never");
        r.paths = vec!["src/**".into(), "benches/**".into(), "src/lib.rs".into()];
        r.exclude = vec!["src/a.rs".into(), "gen/**".into()];
        let s = selection_of(r, &["src/a.rs", "src/lib.rs", "docs/x.md"], &[]);
        // Overlapping globs each count as live; a live sibling hides no dead one.
        assert_eq!(s.dead_paths, vec!["benches/**".to_owned()]);
        assert_eq!(s.dead_excludes, vec!["gen/**".to_owned()]);
        assert_eq!((s.selected, s.remaining), (2, 1));
        assert!(!s.excuses_everything());

        // Two excludes, neither excusing everything alone, excuse it together.
        let mut r = rule("never");
        r.paths = vec!["src/**".into()];
        r.exclude = vec!["src/a.rs".into(), "src/b.rs".into()];
        let s = selection_of(r, &["src/a.rs", "src/b.rs"], &[]);
        assert!(s.dead_paths.is_empty());
        assert!(s.excuses_everything());
    }

    #[test]
    fn an_absent_listed_path_keeps_no_glob_live() {
        // Git keeps listing an unstaged deletion; it selects nothing.
        let mut r = rule("never");
        r.paths = vec!["benches/**".into()];
        let s = selection_of(r, &["benches/a.rs"], &["benches/a.rs"]);
        assert_eq!(s.dead_paths, vec!["benches/**".to_owned()]);
        assert_eq!(s.selected, 0);
        // An empty selection is dead paths, not an exclude excusing all.
        assert!(!s.excuses_everything());
    }

    #[test]
    fn require_live_paths_fails_dead_paths_and_total_exclusion_but_not_a_dead_exclude() {
        let mut r = rule("never");
        r.require_live_paths = true;
        r.exclude = vec!["reserved/**".into()];
        let live = selection_of(r.clone(), &["src/a.rs"], &[]);
        assert_eq!(live.dead_excludes, vec!["reserved/**".to_owned()]);
        assert!(live.dead_scope().is_empty());

        r.paths = vec!["src/**".into(), "benches/**".into()];
        r.exclude = vec!["src/**".into()];
        let messages: Vec<String> = selection_of(r, &["src/a.rs"], &[])
            .dead_scope()
            .into_iter()
            .map(|d| d.message)
            .collect();
        assert_eq!(
            messages,
            vec![
                "require_live_paths: paths glob \"benches/**\" selects no present file".to_owned(),
                "require_live_paths: exclude excuses all 1 file paths selects".to_owned(),
            ]
        );
    }

    #[test]
    fn scan_reports_dead_scope_only_for_rules_that_opt_in() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "textlint", "dead_scope");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "fn f() {}\n").unwrap();
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let mut quiet = rule("never");
        quiet.name = "quiet".into();
        quiet.paths = vec!["benches/**".into()];
        let mut strict = quiet.clone();
        strict.name = "strict".into();
        strict.require_live_paths = true;
        let result = scan(console, &tree, &executable(vec![quiet, strict])).unwrap();
        assert!(result.violations.is_empty());
        assert_eq!(
            result.dead_scope,
            vec![DeadScope {
                rule: "strict".into(),
                message: "require_live_paths: paths glob \"benches/**\" selects no present file"
                    .into(),
            }]
        );
        assert!(!tree.presence(Path::new("benches/gone.rs")).unwrap());
        assert!(tree.presence(Path::new("src/lib.rs")).unwrap());
    }

    /// `src/b.rs`: `forbidden` in production on line 1 and in a test module
    /// on line 3.
    const MIXED: &str =
        "fn p() { forbidden(); }\n#[cfg(test)]\nmod t { fn x() { forbidden(); } }\n";

    /// The rules a scan over `src/lib.rs`, `src/b.rs` ([`MIXED`]) and
    /// `notes.md`, each holding `forbidden`, is judged by: one per `test_code`
    /// scope, each naming `src/lib.rs` in `must_scan`, plus a
    /// `require_live_paths` rule over an absent directory.
    fn classifier_fixture(
        console: &crate::output::ConsoleSession,
        name: &str,
    ) -> (crate::scope::TreeSnapshot, Vec<TextlintRule>) {
        let root = crate::scope::test_git_tree(console, "textlint", name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "fn f() { forbidden(); }\n").unwrap();
        std::fs::write(root.join("src/b.rs"), MIXED).unwrap();
        std::fs::write(root.join("notes.md"), "forbidden\n").unwrap();
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let mut rules = Vec::new();
        for (name, test_code) in [
            ("plain", TestCode::Include),
            ("skip", TestCode::Skip),
            ("only", TestCode::Only),
        ] {
            let mut r = rule("forbidden");
            r.name = name.into();
            r.test_code = test_code;
            r.must_scan = vec!["src/lib.rs".into(), "src/gone.rs".into()];
            rules.push(r);
        }
        let mut strict = rule("never");
        strict.name = "strict".into();
        strict.paths = vec!["benches/**".into()];
        strict.require_live_paths = true;
        rules.push(strict);
        (tree, executable(rules))
    }

    /// (rule, file, line) of every violation, sorted; a `must_scan` failure
    /// is line 0.
    fn hits(scan: &TextlintScan) -> Vec<(String, String, usize)> {
        let mut out: Vec<(String, String, usize)> = scan
            .violations
            .iter()
            .map(|v| (v.rule.clone(), v.file.display().to_string(), v.line))
            .collect();
        out.sort();
        out
    }

    fn hit(rule: &str, file: &str, line: usize) -> (String, String, usize) {
        (rule.into(), file.into(), line)
    }

    /// A classifier that fails outright withholds every `test_code` rule's
    /// Rust files and nothing else: the plain rule, the `skip` rule's
    /// non-Rust file, dead scope and the selector-only `must_scan` failures
    /// are all still reported, beside the classifier's own error, kind kept
    /// (a metadata failure is not turned into a refusal).
    #[test]
    fn a_failed_classification_withholds_only_what_needs_it() {
        let console = &crate::output::ConsoleSession::new();
        let (tree, rules) = classifier_fixture(console, "classifier_failed");
        let failing: &Classify = &|_, _, _| Err(DevError::Config("metadata failed".into()));
        let scan = scan_with(console, &tree, &rules, failing).unwrap();
        assert!(matches!(
            scan.classifier_error,
            Some(DevError::Config(ref m)) if m == "metadata failed"
        ));
        assert_eq!(scan.dead_scope.len(), 1);
        assert_eq!(scan.dead_scope[0].rule, "strict");
        assert_eq!(
            hits(&scan),
            vec![
                hit("only", "src/gone.rs", 0),
                hit("plain", "notes.md", 1),
                hit("plain", "src/b.rs", 1),
                hit("plain", "src/b.rs", 3),
                hit("plain", "src/gone.rs", 0),
                hit("plain", "src/lib.rs", 1),
                hit("skip", "notes.md", 1),
                hit("skip", "src/gone.rs", 0),
            ]
        );

        // An interruption is not deferred behind the rest of the scan.
        let interrupted: &Classify = &|_, _, _| Err(DevError::Interrupted);
        assert!(matches!(
            scan_with(console, &tree, &rules, interrupted),
            Err(DevError::Interrupted)
        ));
    }

    /// An unresolved bare `#[test]` withholds exactly the `only` rule's pair
    /// with the unresolved file: the same rule still selects the test module
    /// of a resolved file, the `skip` rule still masks it, and the withheld
    /// `must_scan` path is not reported as unscanned.
    #[test]
    fn an_unresolved_refusal_withholds_only_its_pairs() {
        let console = &crate::output::ConsoleSession::new();
        let (tree, rules) = classifier_fixture(console, "classifier_unresolved");
        let unresolved: &Classify = &|_, _, _| {
            let start = MIXED.find("#[cfg(test)]").unwrap();
            let span = start..MIXED.len();
            Ok(Some(crate::test_code::Classification::for_tests(
                vec![(
                    "src/b.rs",
                    crate::test_code::FileMask::Production(vec![span.clone()]),
                    vec![span],
                )],
                &["src/lib.rs"],
                &["src/lib.rs: use x as test"],
            )))
        };
        let scan = scan_with(console, &tree, &rules, unresolved).unwrap();
        let Some(DevError::Refused(message)) = &scan.classifier_error else {
            panic!(
                "expected a refusal, got {:?}",
                scan.classifier_error.is_some()
            );
        };
        assert!(message.contains("src/lib.rs (rule \"only\")"), "{message}");
        assert_eq!(scan.dead_scope.len(), 1);
        assert_eq!(
            hits(&scan),
            vec![
                hit("only", "src/b.rs", 3),
                hit("only", "src/gone.rs", 0),
                hit("plain", "notes.md", 1),
                hit("plain", "src/b.rs", 1),
                hit("plain", "src/b.rs", 3),
                hit("plain", "src/gone.rs", 0),
                hit("plain", "src/lib.rs", 1),
                hit("skip", "notes.md", 1),
                hit("skip", "src/b.rs", 1),
                hit("skip", "src/gone.rs", 0),
                hit("skip", "src/lib.rs", 1),
            ]
        );
    }

    #[test]
    fn project_rules_catch_a_violation_in_their_authored_scope() {
        let config = toml::from_str(include_str!("../brokkr.toml")).unwrap();
        for rule in crate::config::parse_textlint(&config).unwrap() {
            let (rel, source) = violating_fixture(&rule.name);
            let compiled = rule.compiled();
            let rel = Path::new(rel);
            assert!(
                applies(compiled, rel),
                "{:?} excludes its fixture",
                rule.name
            );
            let mut violations = Vec::new();
            scan_file(
                rel,
                source,
                &[compiled],
                FileClass::default(),
                &mut violations,
            );
            assert_eq!(
                violations.len(),
                1,
                "{:?} did not catch one violation",
                rule.name
            );
        }
    }

    // Exercise the real selector and matcher for every repo rule. Some
    // fixtures split their spelling to stay inert in the enclosing source.
    fn violating_fixture(name: &str) -> (&str, &str) {
        let rust = "src/example.rs";
        let schema = "src/cli/schema.rs";
        match name {
            "docs-cite-no-line-numbers" => ("README.md", "See app.rs:12."),
            "docs-never-cite-notes" => ("README.md", "See notes/internal.md."),
            "docs-never-cite-reference" => ("docs/commands/check.md", "See reference/internal.md."),
            "durable-docs-avoid-machine-local-paths" => ("README.md", "Read /home/person/input."),
            "owned-source-comments-have-durable-context" => (schema, "// TODO #123"),
            "owned-source-strings-have-durable-context" => {
                (schema, r#"const MSG: &str = "TODO #123";"#)
            }
            "dataset-defaults-have-one-owner" => (schema, r#"#[arg(default_value = "denmark")]"#),
            "comments-never-cite-notes" => (rust, "// See notes/internal.md."),
            "brokkr-state-paths-use-layouts" => (rust, concat!("let _ = \".", "brokkr/state\";")),
            "cargo-home-has-one-resolver" => (rust, concat!("env::var_os(", r#""CARGO_HOME")"#)),
            "cargo-config-names-have-one-owner" => (rust, r#"path.join("config.toml")"#),
            "child-environment-keys-use-catalogue" => {
                (rust, r#"const KEY: &str = "BROKKR_EXAMPLE";"#)
            }
            "git-commands-have-one-constructor" => {
                (rust, concat!("ChildPolicy::plain_command(", r#""git")"#))
            }
            "launch-paths-keep-their-spelling" => {
                ("src/runnables.rs", "path.display().to_string()")
            }
            "startup-arguments-and-environment-use-snapshot" => (rust, "env::args_os()"),
            "startup-working-directory-use-snapshot" => ("src/project.rs", "env::current_dir()"),
            "rustc-version-probe-has-one-owner" => (rust, concat!(r#"cmd.arg("-v"#, r#"V")"#)),
            "dellingr-crate-through-the-seam" => (rust, "use ::dellingr::Vm;"),
            "reserved-mutations-through-the-gate" => {
                ("src/atomic_write.rs", "fs::remove_file(path)")
            }
            "procfs-clock-tick-source" => (rust, "libc::_SC_CLK_TCK"),
            "no-system-temp" => ("crates/example/src/lib.rs", "std::env::temp_dir()"),
            "no-system-temp-literal" => (rust, concat!("let _ = \"/t", "mp/x\";")),
            "operator-prefixes-use-output" => (rust, concat!("println!", r#"("[run] hello")"#)),
            "padded-operator-prefixes-use-output" => {
                (rust, concat!("let _ = \"[", "run]  hello\";"))
            }
            // A crate path, so the fixture proves the rule reaches crates/.
            "diagnostic-paths-use-output" => ("crates/example/src/lib.rs", "path\n    .display()"),
            "standard-streams-use-output" => (rust, "std::io::stdout()"),
            "warnings-use-output-levels" => (rust, concat!("let _ = \"WARN", "ING: example\";")),
            "preserve-io-error-causes" => (
                "src/scope/tree/repair.rs",
                "io::Error::new(e.kind(), e.to_string())",
            ),
            "catalogued-time-budgets-have-one-owner" => {
                ("src/bench/lua.rs", "Duration::from_secs(2)")
            }
            "cargo-env-capture-budgets-have-one-owner" => {
                ("src/cargo_env.rs", "Budget { stdout: 512 }")
            }
            "catalogued-capture-budgets-have-one-owner" => (
                "src/output/child.rs",
                "const DEFAULT_CAPTURE_BYTES: usize = 10;",
            ),
            "litehtml-script-budgets-have-one-owner" => {
                ("src/litehtml/capture.js", "const MAX_IMAGE_BYTES = 100;")
            }
            _ => panic!("missing violating fixture for {name:?}"),
        }
    }

    /// Compile one rule and scan a source string; return (line, rule) hits.
    fn run(rule: AuthoredTextlintRule, src: &str) -> Vec<(usize, String)> {
        let compiled = compile(&[rule]).unwrap();
        let refs: Vec<&Compiled> = compiled.iter().collect();
        let mut out = Vec::new();
        scan_file(
            Path::new("t.rs"),
            src,
            &refs,
            FileClass::default(),
            &mut out,
        );
        out.iter().map(|v| (v.line, v.rule.clone())).collect()
    }

    fn rule(pattern: &str) -> AuthoredTextlintRule {
        AuthoredTextlintRule {
            name: "r".into(),
            pattern: pattern.into(),
            paths: vec!["**/*".into()],
            exclude: Vec::new(),
            message: "m".into(),
            allow_marker: None,
            allow_marker_above: 0,
            except: Vec::new(),
            in_toml_section: None,
            table_row_only: false,
            skip_after: None,
            only_if_file_matches: None,
            only_if_file_matches_above: false,
            region: None,
            join_wrapped_use: false,
            multiline: false,
            except_above: None,
            except_below: None,
            require_above: None,
            require_below: None,
            test_code: TestCode::Include,
            must_scan: Vec::new(),
            require_live_paths: false,
        }
    }

    /// `rule` scoped to Rust files, as `region` and `join_wrapped_use` require.
    fn rs(rule: AuthoredTextlintRule) -> AuthoredTextlintRule {
        AuthoredTextlintRule {
            paths: vec!["**/*.rs".into()],
            ..rule
        }
    }

    fn multiline(pattern: &str) -> AuthoredTextlintRule {
        AuthoredTextlintRule {
            multiline: true,
            ..rule(pattern)
        }
    }

    fn lines_hit(rule: AuthoredTextlintRule, rel: &str, src: &str) -> Vec<usize> {
        run_classed(rule, rel, src, FileClass::default()).0
    }

    const RESTRING: &str =
        r"\bio::Error::new\(\s*\w+\.kind\(\)\s*,\s*(?:\w+\.to_string\(\)|format!)";

    #[test]
    fn multiline_matches_a_rustfmt_wrapped_call_at_its_first_line() {
        let src = "fn f() {\n    let e = io::Error::new(\n        e.kind(),\n        format!(\"x\"),\n    );\n}\n";
        assert_eq!(lines_hit(multiline(RESTRING), "a.rs", src), vec![2]);
        // The per-line rule is blind to it, which is the ticket.
        assert!(lines_hit(rule(RESTRING), "a.rs", src).is_empty());
    }

    #[test]
    fn multiline_reads_crlf_as_lf() {
        let lf = "a\nio::Error::new(\n e.kind(),\n format!(\"x\"))\n";
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(lines_hit(multiline(RESTRING), "a.rs", lf), vec![2]);
        assert_eq!(lines_hit(multiline(RESTRING), "a.rs", &crlf), vec![2]);
        // An explicit \n and a $ anchor read the same in both.
        assert_eq!(
            lines_hit(multiline(r"one$\ntwo"), "a.txt", "one\r\ntwo\r\n"),
            vec![1]
        );
        assert_eq!(
            lines_hit(multiline(r"one$\ntwo"), "a.txt", "one\ntwo\n"),
            vec![1]
        );
    }

    #[test]
    fn multiline_treats_a_lone_cr_as_text_like_the_line_pass() {
        // `str::lines` does not split on a lone CR, so neither does the view.
        assert!(lines_hit(multiline("^bad$"), "a.txt", "ok\rbad\n").is_empty());
        assert!(lines_hit(rule("^bad$"), "a.txt", "ok\rbad\n").is_empty());
    }

    #[test]
    fn multiline_reports_the_first_visible_line_and_drops_blank_matches() {
        // A leading \s* may start the match on a blank line above.
        assert_eq!(
            lines_hit(multiline(r"^\s*bad\(\)"), "a.txt", "\n\n    bad()\n"),
            vec![3]
        );
        // An anchor-only or all-whitespace match has nothing to point at.
        assert!(lines_hit(multiline("^$"), "a.txt", "a\n\nb\n").is_empty());
        assert!(lines_hit(multiline(r"\n\s*\n"), "a.txt", "a\n\n\nb\n").is_empty());
    }

    #[test]
    fn multiline_reports_every_match_once() {
        let src = "bad(\n)\nok\nbad(\n)\n";
        assert_eq!(
            lines_hit(multiline(r"bad\(\s*\)"), "a.txt", src),
            vec![1, 4]
        );
    }

    #[test]
    fn multiline_region_blanks_a_comment_that_whitespace_then_crosses() {
        let src = "io::Error::new( // why\n    e.kind(), /* note */ format!(\"x\"))\n";
        let r = AuthoredTextlintRule {
            region: Some("code".into()),
            ..rs(multiline(RESTRING))
        };
        assert_eq!(lines_hit(r, "a.rs", src), vec![1]);
        // A match quoted in a comment is out of the code region.
        let quoted = "// io::Error::new(\n//   e.kind(), format!(\"x\"))\n";
        let r = AuthoredTextlintRule {
            region: Some("code".into()),
            ..rs(multiline(RESTRING))
        };
        assert!(lines_hit(r, "a.rs", quoted).is_empty());
    }

    #[test]
    fn multiline_skip_after_bounds_what_a_match_consumes() {
        let r = AuthoredTextlintRule {
            skip_after: Some("^STOP".into()),
            ..multiline(r"first\s+second")
        };
        // The boundary line stays in scope, the lines after it do not.
        assert!(lines_hit(r.clone(), "a.txt", "STOP first\nsecond\n").is_empty());
        assert_eq!(
            lines_hit(r.clone(), "a.txt", "first\nsecond\nSTOP\n"),
            vec![1]
        );
        assert!(lines_hit(r, "a.txt", "STOP\nfirst\nsecond\n").is_empty());
    }

    #[test]
    fn multiline_cannot_consume_test_code_but_its_assertions_see_it() {
        let src = "first();\n#[cfg(test)]\nfn t() {}\nlast();\n";
        let hidden_start = src.find("#[cfg").unwrap();
        let hidden_end = src.find("last").unwrap();
        let hidden: Vec<std::ops::Range<usize>> =
            std::iter::once(hidden_start..hidden_end).collect();
        let mask = crate::test_code::FileMask::Production(hidden);
        let skip = |pattern: &str| AuthoredTextlintRule {
            test_code: TestCode::Skip,
            ..multiline(pattern)
        };
        // A match may not bridge the hidden test item.
        assert!(
            run_masked(skip(r"first\(\);[\s\S]*last\(\);"), src, &mask)
                .0
                .is_empty()
        );
        // Production text on either side still matches.
        assert_eq!(run_masked(skip(r"last\(\);"), src, &mask).0, vec![4]);
        // `^` after the hidden span sees the real line start.
        assert_eq!(run_masked(skip(r"^last"), src, &mask).0, vec![4]);
    }

    #[test]
    fn multiline_bounds_are_not_synthetic_line_or_file_edges() {
        // A hidden statement mid-line: a sliced search would see `bad` at a
        // line start; the bounded one reads the real text before it.
        let src = "fn f() { helper(); bad(); }\n";
        let start = src.find("helper").unwrap();
        let end = src.find("bad").unwrap();
        let hidden: Vec<std::ops::Range<usize>> = std::iter::once(start..end).collect();
        let mask = crate::test_code::FileMask::Production(hidden);
        let skip = |pattern: &str| AuthoredTextlintRule {
            test_code: TestCode::Skip,
            ..multiline(pattern)
        };
        assert!(run_masked(skip(r"^\s*bad"), src, &mask).0.is_empty());
        assert_eq!(run_masked(skip(r"\bbad"), src, &mask).0, vec![1]);
        // The skip_after cut is not the end of the file.
        let cut = AuthoredTextlintRule {
            skip_after: Some("^STOP".into()),
            ..multiline(r"STOP\n\z")
        };
        assert!(lines_hit(cut.clone(), "a.txt", "STOP\nmore\n").is_empty());
        assert_eq!(lines_hit(cut, "a.txt", "x\nSTOP\n"), vec![2]);
    }

    #[test]
    fn multiline_positional_precondition_uses_the_first_visible_line() {
        let r = AuthoredTextlintRule {
            only_if_file_matches: Some("^use x".into()),
            only_if_file_matches_above: true,
            ..multiline(r"bad\(\s*\)")
        };
        assert_eq!(
            lines_hit(r.clone(), "a.txt", "bad(\n)\nuse x\nbad(\n)\n"),
            vec![4]
        );
        assert!(lines_hit(r, "a.txt", "bad(\n)\n").is_empty());
    }

    #[test]
    fn multiline_gates_anchor_to_the_span() {
        let src = "x(\n  y) // ok-here\n";
        let marked = AuthoredTextlintRule {
            allow_marker: Some("ok-here".into()),
            ..multiline(r"x\(\s*y\)")
        };
        assert!(lines_hit(marked, "a.txt", src).is_empty());
        let excepted = AuthoredTextlintRule {
            except: vec!["ok-here".into()],
            ..multiline(r"x\(\s*y\)")
        };
        assert!(lines_hit(excepted, "a.txt", src).is_empty());
        // A marker below the span's last visible line does not count.
        let below = AuthoredTextlintRule {
            allow_marker: Some("ok-here".into()),
            ..multiline(r"a\s*b")
        };
        assert_eq!(lines_hit(below, "a.txt", "a\nb\n// ok-here\n"), vec![1]);
    }

    #[test]
    fn multiline_refuses_line_predicates_and_join() {
        for (r, field) in [
            (
                AuthoredTextlintRule {
                    join_wrapped_use: true,
                    ..multiline("use")
                },
                "join_wrapped_use",
            ),
            (
                AuthoredTextlintRule {
                    table_row_only: true,
                    ..multiline("x")
                },
                "table_row_only",
            ),
            (
                AuthoredTextlintRule {
                    in_toml_section: Some("deps".into()),
                    ..multiline("x")
                },
                "in_toml_section",
            ),
        ] {
            let error = compile(&[r]).unwrap_err().to_string();
            assert!(
                error.contains(field) && error.contains("multiline"),
                "{error}"
            );
        }
    }

    #[test]
    fn multiline_keeps_line_numbers_across_multibyte_text_and_a_bom() {
        let src = "\u{FEFF}// ééé\nbad(\n)\n";
        let r = AuthoredTextlintRule {
            region: Some("code".into()),
            ..rs(multiline(r"bad\(\s*\)"))
        };
        assert_eq!(lines_hit(r, "a.rs", src), vec![2]);
    }

    #[test]
    fn displayed_content_marks_truncation() {
        let exact = "\u{e9}".repeat(DISPLAY_CAP);
        assert_eq!(cap(exact.chars()), exact);
        assert_eq!(span_excerpt(&[&exact]), exact);

        let prefix = "\u{e9}".repeat(DISPLAY_CAP - 2);
        assert_eq!(span_excerpt(&[&prefix, "x"]), format!("{prefix} x"));
        let long = format!("{prefix} xy");
        let expected = format!("{}...", "\u{e9}".repeat(DISPLAY_CAP - 3));
        assert_eq!(cap(long.chars()), expected);
        assert_eq!(span_excerpt(&[&prefix, "xy"]), expected);
    }

    fn win(lines: usize, pattern: &str) -> crate::config::ContextWindow {
        crate::config::ContextWindow {
            lines,
            pattern: pattern.into(),
        }
    }

    #[test]
    fn forbids_a_pattern() {
        assert_eq!(
            run(rule("todo!"), "let x = 1;\ntodo!();\n"),
            vec![(2, "r".into())]
        );
    }

    #[test]
    fn leading_bom_does_not_mis_anchor_line_one() {
        // A file starting with U+FEFF must not shift line 1's first character:
        // a `^use ` rule fires on line 1. Before the BOM strip it silently missed.
        assert_eq!(
            run(rule("^use "), "\u{FEFF}use foo;\n"),
            vec![(1, "r".into())]
        );
    }

    #[test]
    fn non_utf8_text_is_scanned_and_binary_is_skipped() {
        // Latin-1 text: decoded lossily and scanned, not skipped as a pass.
        let latin1 = b"caf\xE9 todo!()\n";
        let text = text_of(latin1).unwrap();
        assert_eq!(run(rule("todo!"), &text), vec![(1, "r".into())]);
        // A NUL in the probe window marks the file binary.
        assert!(text_of(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").is_none());
        assert!(text_of(b"").is_some());
    }

    #[test]
    fn allow_marker_skips_line() {
        let mut r = rule("unwrap\\(\\)");
        r.allow_marker = Some("allow-unwrap".into());
        assert!(run(r, "a.unwrap(); // allow-unwrap\n").is_empty());
    }

    #[test]
    fn except_regex_skips_line() {
        let mut r = rule("panic!");
        r.except = vec!["// in test".into()];
        assert!(run(r, "panic!(); // in test\n").is_empty());
    }

    #[test]
    fn table_row_only_checks_the_first_non_whitespace_character() {
        let mut r = rule("foo-bar");
        r.table_row_only = true;
        let fenced = "```sh\n  | foo-bar\n```\na | foo-bar\n";
        assert_eq!(run(r.clone(), fenced), vec![(2, "r".into())]);
        let src = "a foo-bar in prose\n| cell | foo-bar |\n";
        assert_eq!(run(r, src), vec![(2, "r".into())]);
    }

    #[test]
    fn below_window_does_not_overflow_on_huge_line_distance() {
        let mut r = rule("bad");
        r.require_below = Some(win(usize::MAX, "c"));
        assert_eq!(run(r.clone(), "bad\na\nb\n"), vec![(1, "r".into())]);
        assert!(run(r, "bad\nb\nc\n").is_empty());
    }

    #[test]
    fn header_shaped_values_keep_the_enclosing_section() {
        for delimiter in ["\"\"\"", "'''"] {
            let src = format!(
                "[package]\ndescription = {delimiter}\n[dependencies]\n{delimiter}\n\
                 forbidden = true\nitems = [ # ]\n[1]\n]\nforbidden = false\n\
                 [dependencies]\nforbidden = true"
            );
            let mut r = rule("forbidden");
            r.in_toml_section = Some("package".into());
            assert_eq!(run(r.clone(), &src), vec![(5, "r".into()), (9, "r".into())]);
            r.in_toml_section = Some("dependencies".into());
            assert_eq!(run(r, &src), vec![(11, "r".into())]);
        }
    }

    #[test]
    fn in_toml_section_gates_to_a_section() {
        let mut r = rule("^tokio");
        r.in_toml_section = Some("dependencies".into());
        let src = "[dependencies]\ntokio = \"1\"\n\n[dev-dependencies]\ntokio = \"1\"\n";
        // Only the `tokio` under [dependencies] (line 2) fires; the one under
        // [dev-dependencies] (line 5) is out of section.
        assert_eq!(run(r, src), vec![(2, "r".into())]);
    }

    #[test]
    fn in_toml_section_recognizes_header_with_trailing_comment() {
        let mut r = rule("^bar");
        r.in_toml_section = Some("dev-dependencies".into());
        let src = "[dependencies]\nbar = \"1\"\n\n[dev-dependencies] # workspace test deps\nbar = \"1\"\n";
        // The `bar` under the commented [dev-dependencies] header (line 5) fires;
        // the one under [dependencies] (line 2) is out of section.
        assert_eq!(run(r, src), vec![(5, "r".into())]);
    }

    #[test]
    fn exclude_glob_excuses_matching_files() {
        let mut r = rule("panic!");
        r.paths = vec!["crates/**/*.rs".into()];
        r.exclude = vec!["**/*ANYHOW*".into(), "**/anyhow_style_guide*".into()];
        let compiled = compile(&[r]).unwrap();
        let c = &compiled[0];
        // A normal source file is scanned; the style-guide docs are excused.
        assert!(applies(c, Path::new("crates/core/src/lib.rs")));
        assert!(!applies(c, Path::new("crates/core/src/ANYHOW.rs")));
        assert!(!applies(
            c,
            Path::new("crates/core/docs/anyhow_style_guide.rs")
        ));
        // Outside `paths` entirely -> not applicable regardless of exclude.
        assert!(!applies(c, Path::new("examples/demo.rs")));
    }

    #[test]
    fn skip_after_exempts_lines_past_the_boundary() {
        let mut r = rule("tokio::spawn\\(");
        r.skip_after = Some("^#\\[cfg\\(test\\)\\]".into());
        // The boundary line itself is still checked; only lines *after* it are
        // exempt. Line 2 fires, line 5 (inside the test module) does not.
        let src = "\
tokio::spawn(a);
let x = 1;
#[cfg(test)]
mod tests {
    tokio::spawn(b);
}
";
        assert_eq!(run(r, src), vec![(1, "r".into())]);
    }

    #[test]
    fn allow_marker_above_suppresses_within_window() {
        let mut r = rule("panic!");
        r.allow_marker = Some("allow-panic".into());
        r.allow_marker_above = 2;
        // Marker two lines above the match -> suppressed.
        assert!(run(r, "// allow-panic\nlet x = 1;\npanic!();\n").is_empty());

        let mut r2 = rule("panic!");
        r2.allow_marker = Some("allow-panic".into());
        r2.allow_marker_above = 1;
        // Marker three lines above but window is only 1 -> still flagged.
        assert_eq!(
            run(r2, "// allow-panic\na;\nb;\npanic!();\n"),
            vec![(4, "r".into())]
        );
    }

    #[test]
    fn allow_marker_above_zero_is_same_line_only() {
        let mut r = rule("panic!");
        r.allow_marker = Some("allow-panic".into());
        // Default window 0: a marker on the line above does not suppress.
        assert_eq!(run(r, "// allow-panic\npanic!();\n"), vec![(2, "r".into())]);
    }

    #[test]
    fn only_if_file_matches_gates_the_whole_file() {
        let mut r = rule("Instant::now\\(\\)");
        r.only_if_file_matches = Some("use std::time::Instant".into());
        // Condition present -> the bare call is flagged.
        let with = "use std::time::Instant;\nlet t = Instant::now();\n";
        assert_eq!(run(r.clone(), with), vec![(2, "r".into())]);
        // Condition absent -> the rule does not fire at all.
        let without = "let t = Instant::now();\n";
        assert!(run(r, without).is_empty());
    }

    #[test]
    fn only_if_file_matches_above_ignores_imports_below_the_match() {
        let mut r = rule("TcpStream::connect");
        r.only_if_file_matches = Some("use\\s+tokio::[^;]*\\bnet\\b".into());
        r.only_if_file_matches_above = true;
        // The seam-correct call on line 1 with the tokio::net import only *below*
        // it (inside a test module) is not armed -> no violation. The whole-file
        // variant would wrongly flag it.
        let src =
            "let s = TcpStream::connect(addr);\nmod tests {\n    use tokio::net::TcpListener;\n}\n";
        assert!(run(r.clone(), src).is_empty());
        // The whole-file (position-blind) variant does flag it.
        let mut blind = r.clone();
        blind.only_if_file_matches_above = false;
        assert_eq!(run(blind, src), vec![(1, "r".into())]);
    }

    #[test]
    fn only_if_file_matches_above_arms_when_import_precedes_the_match() {
        let mut r = rule("TcpStream::connect");
        r.only_if_file_matches = Some("use\\s+tokio::[^;]*\\bnet\\b".into());
        r.only_if_file_matches_above = true;
        // Import above the call -> armed, and the call is flagged.
        let src = "use tokio::net::TcpStream;\nlet s = TcpStream::connect(addr);\n";
        assert_eq!(run(r, src), vec![(2, "r".into())]);
    }

    #[test]
    fn only_if_file_matches_above_without_base_is_a_config_error() {
        let mut r = rule("x");
        r.only_if_file_matches_above = true;
        assert!(compile(&[r]).is_err());
    }

    #[test]
    fn region_code_ignores_matches_in_strings_and_comments() {
        let mut r = rs(rule("todo"));
        r.region = Some("code".into());
        // Only the bare `todo` identifier (line 3) is code; the quoted and
        // commented occurrences are masked out.
        let src = "let s = \"todo later\";\n// todo: nope\nlet todo = 1;\n";
        assert_eq!(run(r, src), vec![(3, "r".into())]);
    }

    #[test]
    fn region_string_targets_message_text_only() {
        let mut r = rs(rule(", got"));
        r.region = Some("string".into());
        // The `, got` inside the message string fires; the one in a comment
        // and the one in a code expression do not.
        let src = "// x, got y\nlet e = \"expected a, got b\";\nfoo(a, got);\n";
        assert_eq!(run(r, src), vec![(2, "r".into())]);
    }

    #[test]
    fn region_comment_targets_comments_only() {
        let mut r = rs(rule("FIXME"));
        r.region = Some("comment".into());
        let src = "let FIXME = 1; // FIXME real\n";
        // Only the comment occurrence is flagged, not the identifier.
        assert_eq!(run(r, src), vec![(1, "r".into())]);
    }

    #[test]
    fn lexical_modes_refuse_a_glob_that_can_select_other_file_types() {
        for glob in ["src/**", "**/*.ts", "**/*.{rs,ts}", "docs/*.md"] {
            let mut region = rule("x");
            region.region = Some("code".into());
            region.paths = vec!["src/**/*.rs".into(), glob.into()];
            let err = compile(&[region]).unwrap_err().to_string();
            assert!(err.contains("region") && err.contains(glob), "{err}");

            let mut join = rule("use x");
            join.join_wrapped_use = true;
            join.paths = vec![glob.into()];
            let err = compile(&[join]).unwrap_err().to_string();
            assert!(
                err.contains("join_wrapped_use") && err.contains(glob),
                "{err}"
            );
        }
        // Without a lexical mode any glob stays legal.
        assert!(compile(&[rule("x")]).is_ok());
    }

    #[test]
    fn a_file_named_dot_rs_is_in_the_lexical_domain() {
        // `**/*.rs` selects `src/.rs`, which has no extension to Path; the
        // rule's domain is names ending in `.rs`, so the file is lexed.
        let mut r = rs(rule("todo"));
        r.region = Some("code".into());
        assert!(r.paths.iter().all(|glob| glob.ends_with(".rs")));
        let compiled = compile(&[r]).unwrap();
        assert!(compiled[0].paths.is_match("src/.rs"));
        let refs: Vec<&Compiled> = compiled.iter().collect();
        let mut out = Vec::new();
        let src = "// todo\nlet todo = 1;\n";
        scan_file(
            Path::new("src/.rs"),
            src,
            &refs,
            FileClass::default(),
            &mut out,
        );
        assert_eq!(out.iter().map(|v| v.line).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn join_wrapped_use_matches_across_lines() {
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        // The wrapped import is caught and reported at the `use` line (1).
        let src = "use tracing::{\n    info,\n    warn,\n};\n";
        assert_eq!(run(r, src), vec![(1, "r".into())]);
    }

    #[test]
    fn join_wrapped_use_single_line_still_matches() {
        let mut r = rs(rule("use tracing::"));
        r.join_wrapped_use = true;
        assert_eq!(run(r, "use tracing::info;\n"), vec![(1, "r".into())]);
    }

    #[test]
    fn join_wrapped_use_marker_on_any_statement_line_suppresses() {
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        r.allow_marker = Some("import-ok".into());
        // Marker on the closing line of the wrapped statement still suppresses.
        let src = "use tracing::{\n    info,\n    warn,\n}; // import-ok\n";
        assert!(run(r, src).is_empty());
    }

    #[test]
    fn unknown_region_is_a_config_error() {
        let mut r = rule("x");
        r.region = Some("doc".into());
        assert!(compile(&[r]).is_err());
    }

    #[test]
    fn allow_marker_above_without_marker_is_a_config_error() {
        let mut r = rule("panic!");
        r.allow_marker_above = 3;
        assert!(compile(&[r]).is_err());
    }

    #[test]
    fn skip_after_boundary_line_is_still_checked() {
        // A match on the very boundary line is reported before the latch arms.
        let mut r = rule("MARK");
        r.skip_after = Some("MARK".into());
        let src = "ok\nMARK here\nMARK after\n";
        assert_eq!(run(r, src), vec![(2, "r".into())]);
    }

    #[test]
    fn toml_section_parses_single_and_array_headers() {
        assert_eq!(toml_section("[dependencies]"), Some("dependencies"));
        assert_eq!(toml_section("[[bin]]"), Some("bin"));
        assert_eq!(toml_section("tokio = \"1\""), None);
        // A trailing `# comment` after the closing `]` is ignored.
        assert_eq!(
            toml_section("[dev-dependencies] # workspace test deps"),
            Some("dev-dependencies")
        );
        // A line that merely starts with `[` and contains a `]` is NOT a header:
        // arbitrary trailing text, a markdown reference link, or a slice-pattern
        // match arm must leave the `in_toml_section` latch untouched.
        assert_eq!(toml_section("[foo] bar"), None);
        assert_eq!(toml_section("[label]: http://example.com"), None);
        assert_eq!(toml_section("[a, b] => process(),"), None);
    }

    #[test]
    fn except_above_suppresses_when_pattern_in_window() {
        let mut r = rule("std::thread::spawn");
        r.except_above = Some(win(15, "cfg\\(test\\)"));
        // The `#[cfg(test)]` two lines above is within the 15-line window.
        let src = "#[cfg(test)]\nmod tests {\n    std::thread::spawn(f);\n}\n";
        assert!(run(r, src).is_empty());
    }

    #[test]
    fn except_above_outside_window_still_flags() {
        let mut r = rule("std::thread::spawn");
        // Window of 1: the cfg attribute two lines up is out of reach.
        r.except_above = Some(win(1, "cfg\\(test\\)"));
        let src = "#[cfg(test)]\nlet x = 1;\nstd::thread::spawn(f);\n";
        assert_eq!(run(r, src), vec![(3, "r".into())]);
    }

    #[test]
    fn require_below_flags_unless_token_follows() {
        let mut r = rule("tokio::select!\\s*\\{");
        r.require_below = Some(win(3, "biased;"));
        // `biased;` within 3 lines below -> the select! is disciplined, no hit.
        let ok = "tokio::select! {\n    biased;\n    a = f() => {}\n}\n";
        assert!(run(r.clone(), ok).is_empty());
        // No `biased;` below -> the opener stands as a violation at its line.
        let bad = "tokio::select! {\n    a = f() => {}\n    b = g() => {}\n}\n";
        assert_eq!(run(r, bad), vec![(1, "r".into())]);
    }

    #[test]
    fn window_excludes_the_match_line() {
        let mut r = rule("select");
        // The required token sits only on the match line; the below-window
        // (which excludes it) is clear, so the violation must still stand.
        r.require_below = Some(win(2, "select"));
        let src = "select x\ny;\nz;\n";
        assert_eq!(run(r, src), vec![(1, "r".into())]);
    }

    #[test]
    fn windows_clamp_at_file_boundaries() {
        // A match on the first line with an above-window, and a match on the
        // last line with a below-window: neither over-runs the buffer.
        let mut top = rule("top");
        top.except_above = Some(win(5, "nope"));
        assert_eq!(run(top, "top here\n"), vec![(1, "r".into())]);

        let mut bottom = rule("bottom");
        bottom.require_below = Some(win(5, "nope"));
        assert_eq!(run(bottom, "a;\nbottom here\n"), vec![(2, "r".into())]);
    }

    #[test]
    fn any_matching_context_window_suppresses() {
        let mut base = rule("select");
        base.except_above = Some(win(1, "cfg"));
        base.require_below = Some(win(1, "biased"));
        // cfg above -> suppressed.
        assert!(run(base.clone(), "cfg here\nselect {\n").is_empty());
        // biased below -> suppressed.
        assert!(run(base.clone(), "select {\nbiased;\n").is_empty());
        // Neither window hits -> the violation stands.
        assert_eq!(run(base, "x;\nselect {\ny;\n"), vec![(2, "r".into())]);
    }

    #[test]
    fn join_wrapped_use_anchors_above_to_first_line() {
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        // The marker one line above the `use` opener is inside a 1-line
        // above-window anchored to the statement's first physical line.
        r.except_above = Some(win(1, "allow-import"));
        let src = "// allow-import\nuse tracing::{\n    warn,\n};\n";
        assert!(run(r, src).is_empty());
    }

    #[test]
    fn join_wrapped_use_anchors_below_to_last_line() {
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        // The token one line below the closing `};` is inside a 1-line
        // below-window anchored to the statement's last physical line - proving
        // the below-anchor is the end, not the start (a start-anchored window
        // would land inside the block and miss it).
        r.require_below = Some(win(1, "import-ok"));
        let src = "use tracing::{\n    warn,\n};\n// import-ok\n";
        assert!(run(r, src).is_empty());
    }

    #[test]
    fn join_wrapped_use_sample_can_be_legitimately_excepted() {
        let mut r = rs(rule("use "));
        r.join_wrapped_use = true;
        r.except = vec![r"^use a::b;$".into()];
        assert_eq!(run(r, "use a::b;\nuse a::c;\n"), vec![(2, "r".into())]);
    }

    #[test]
    fn join_wrapped_use_with_specific_except_is_allowed() {
        // A genuine import rule may except one *specific* import without tripping
        // the guard - the probe `use a::b;` does not match a narrow pattern.
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        r.except = vec!["use tracing::info".into()];
        assert!(compile(&[r]).is_ok());
    }

    #[test]
    fn join_wrapped_use_skip_after_exempts_past_boundary() {
        // The join pass must honour `skip_after`: the wrapped import above the
        // `#[cfg(test)]` boundary fires (line 1); the one inside the test module
        // is past the boundary and exempt. Before the fix the latch never armed
        // for a join rule, so both fired.
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        r.skip_after = Some("^#\\[cfg\\(test\\)\\]".into());
        let src = "\
use tracing::{
    warn,
};
#[cfg(test)]
mod tests {
    use tracing::{
        warn,
    };
}
";
        assert_eq!(run(r, src), vec![(1, "r".into())]);
    }

    #[test]
    fn import_must_finish_at_or_before_the_cut() {
        let mut r = rs(rule("use .*forbidden"));
        r.join_wrapped_use = true;
        r.skip_after = Some("BOUNDARY".into());
        let source = "use a::{\n    // BOUNDARY\n    forbidden,\n};\n";
        assert_eq!(
            run_classed(r, "lib.rs", source, FileClass::default()),
            (vec![], false)
        );
    }

    #[test]
    fn region_requires_visible_content_for_admission() {
        let mut r = rs(rule("never"));
        r.region = Some("string".into());
        assert!(!run_classed(r.clone(), "lib.rs", "fn f() {}\n", FileClass::default()).1);
        assert!(run_classed(r, "lib.rs", "fn f() { \"text\"; }\n", FileClass::default()).1);
    }

    #[test]
    fn quoted_toml_header_preserves_hash_and_bracket() {
        let mut r = rule("^bad");
        r.in_toml_section = Some(r#"extra."a#b]c""#.into());
        let source = "[extra.\"a#b]c\"] # header\nbad = 1\n[other]\nbad = 2\n";
        assert_eq!(lines_hit(r, "Cargo.toml", source), vec![2]);
    }

    #[test]
    fn large_rust_module_completes_with_multiline_rules_and_gates() {
        use std::fmt::Write as _;

        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "textlint", "large_rust_module");
        let path = "src/readers.rs";
        let mut source = String::from(
            r#"//! Readers for the fields of a binary record.
use std::io;
fn legacy_error(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("legacy header"))
}
"#,
        );
        for field in 0..2_999 {
            writeln!(
                source,
                r#"
/// Read field {field} of the record.
fn read_{field}(input: &[u8]) -> io::Result<u32> {{
    parse_field(input, {field}).map_err(|e| {{
        // The wire error needs the field name.
        io::Error::new(
            e.kind(), format!("café field {field}: {{e}}"),
        )
    }})
}}"#
            )
            .unwrap();
        }
        source.push_str(
            r#"fn read_tail(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("tail"))
}
#[cfg(test)]
fn test_error(e: io::Error) { io::Error::new(e.kind(), format!("test")); }
"#,
        );
        assert_eq!(source.lines().count(), 30_000);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join(path), source).unwrap();
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();

        let mut errors = multiline(RESTRING);
        errors.name = "preserve-io-error-source".into();
        errors.only_if_file_matches = Some(r"^/// Read field 0\b".into());
        errors.only_if_file_matches_above = true;
        errors.skip_after = Some(r"^#\[cfg\(test\)\]".into());
        errors.except_above = Some(win(2, "wire error needs the field name"));
        errors.must_scan = vec![path.into()];

        let mut index = rs(multiline(r"\bparse_field\(\s*input,\s*\d+\s*\)"));
        index.name = "field-index-must-use-schema".into();
        index.require_above = Some(win(2, r"^/// Read field \d+"));
        index.region = Some("code".into());

        let mut annotate = multiline(r"\.map_err\(\s*\|\w+\|\s*\{");
        annotate.name = "use-error-context-helper".into();
        annotate.require_below = Some(win(2, "wire error needs the field name"));

        let rules = executable(vec![
            errors,
            index,
            annotate,
            AuthoredTextlintRule {
                name: "no-debug-output".into(),
                ..rule(r"\b(?:dbg|println)!\(")
            },
            AuthoredTextlintRule {
                name: "no-unsafe-in-readers".into(),
                ..rule(r"\bunsafe\s*\{")
            },
            AuthoredTextlintRule {
                name: "borrow-input".into(),
                ..multiline(r"\binput\s*\.\s*to_vec\(\)")
            },
        ]);
        let scan = scan(console, &tree, &rules).unwrap();
        assert!(scan.incomplete.is_none(), "{:?}", scan.incomplete);
        assert_eq!(scan.files, 1);
        assert_eq!(
            hits(&scan),
            vec![hit("preserve-io-error-source", path, 29_997)]
        );
    }

    #[test]
    fn multiline_work_exhaustion_preserves_previous_findings() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "textlint", "quadratic_multiline");
        let path = "input.txt";
        std::fs::write(root.join(path), "A".repeat(512 * 1024)).unwrap();
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();

        // The first alternative searches to the end on every attempt before
        // the second alternative matches one letter. The marker suppresses
        // those matches, so the finding limit cannot end the scan first.
        let mut quadratic = multiline(r".*[^A-Z]|[A-Z]");
        quadratic.name = "quadratic".into();
        quadratic.allow_marker = Some("AAAA".into());
        let rules = executable(vec![rule("^AAAA"), quadratic]);
        let scan = scan(console, &tree, &rules).unwrap();
        let message = scan.incomplete.as_ref().unwrap().to_string();
        assert!(
            message.contains("matching work budget exhausted"),
            "{message}"
        );
        assert_eq!(hits(&scan), vec![hit("r", path, 1)]);
    }

    #[test]
    fn join_wrapped_use_with_region_is_a_config_error() {
        // `region` scopes the per-line pass; the join pass matches joined `use`
        // statements (always code), so the predicate can only no-op the rule.
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        r.region = Some("code".into());
        assert!(compile(&[r]).is_err());
    }

    #[test]
    fn join_wrapped_use_with_table_row_only_is_a_config_error() {
        // A `use` statement is never a markdown table row.
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        r.table_row_only = true;
        assert!(compile(&[r]).is_err());
    }

    #[test]
    fn join_wrapped_use_with_in_toml_section_is_a_config_error() {
        // A `use` statement is never inside a TOML `[section]`.
        let mut r = rs(rule("use tracing::.*warn"));
        r.join_wrapped_use = true;
        r.in_toml_section = Some("dependencies".into());
        assert!(compile(&[r]).is_err());
    }

    #[test]
    fn except_use_lines_without_join_is_fine() {
        // Without join_wrapped_use the rule scans every physical line, so
        // excepting `use` lines is the ordinary, valid way to skip imports.
        let mut r = rule("nautilus_[a-z_]+::.*::[A-Z]");
        r.except = vec![r"^\s*use\s".into()];
        assert!(compile(&[r]).is_ok());
    }

    #[test]
    fn zero_line_window_is_a_config_error() {
        let mut r = rule("x");
        r.require_below = Some(win(0, "y"));
        assert!(compile(&[r]).is_err());
    }

    #[test]
    fn invalid_window_pattern_is_a_config_error() {
        let mut r = rule("x");
        r.except_above = Some(win(3, "["));
        assert!(compile(&[r]).is_err());
    }
}
