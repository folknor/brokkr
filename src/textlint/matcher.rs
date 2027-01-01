//! Match projections and physical-line policy for one selected file.
//!
//! Each mode supplies physical lines to the same gates. Regexes search the
//! mode's projection. Raw line gates index matching lines once per rule,
//! while joined-import exceptions use the reconstructed import.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

use regex_automata::util::iter::Searcher;

use super::{
    Compiled, FileClass, MAX_MULTILINE_RESEARCH, ScanBudget, ScanLimit, TextlintViolation, cap,
    is_rust,
};
use crate::config::TestCode;
use crate::lex;

/// Per-byte membership of `spans` in `content` (already BOM-stripped;
/// `shift` is the stripped length, since the classifier counts file bytes).
fn span_bytes(spans: &[std::ops::Range<usize>], content: &str, shift: usize) -> Vec<bool> {
    let mut bytes = vec![false; content.len()];
    for span in spans {
        let start = span.start.saturating_sub(shift).min(bytes.len());
        let end = span.end.saturating_sub(shift).min(bytes.len());
        bytes[start..end].fill(true);
    }
    bytes
}

/// Per-byte test mask of `content`: what `test_code = "skip"` blanks.
fn test_bytes(mask: &crate::test_code::FileMask, content: &str, shift: usize) -> Vec<bool> {
    match mask {
        crate::test_code::FileMask::Test => vec![true; content.len()],
        crate::test_code::FileMask::Production(spans) => span_bytes(spans, content, shift),
    }
}

/// The bytes of one file a rule may not match, per its `test_code`.
#[derive(Clone, Copy)]
enum Hidden<'a> {
    /// Every byte is in scope.
    Nothing,
    /// The flagged bytes are out of scope.
    Bytes(&'a [bool]),
    /// No byte is in scope: a `test_code = "only"` rule in a file with no
    /// test selection (not Rust, or not classified).
    All,
}

impl Hidden<'_> {
    fn hides(self, b: usize) -> bool {
        match self {
            Self::Nothing => false,
            Self::Bytes(t) => t.get(b).copied().unwrap_or(false),
            Self::All => true,
        }
    }
}

/// The per-byte views of one file the rules need, computed once.
struct Views {
    /// Test bytes, for `skip`; `None` leaves the file whole.
    skip: Option<Vec<bool>>,
    /// Bytes outside the test selection, for `only`; `None` hides it all.
    only: Option<Vec<bool>>,
}

impl Views {
    /// The views `rules` need of `content` (BOM-stripped by `shift` bytes).
    fn of(class: FileClass<'_>, rules: &[&Compiled], content: &str, shift: usize) -> Self {
        let wants = |scope: TestCode| rules.iter().any(|r| r.test_code == scope);
        Self {
            skip: class
                .mask
                .filter(|_| wants(TestCode::Skip))
                .map(|m| test_bytes(m, content, shift)),
            only: class.tests.filter(|_| wants(TestCode::Only)).map(|spans| {
                let mut bytes = span_bytes(spans, content, shift);
                bytes.iter_mut().for_each(|b| *b = !*b);
                bytes
            }),
        }
    }

    fn hidden(&self, rule: &Compiled) -> Hidden<'_> {
        match rule.test_code {
            TestCode::Include => Hidden::Nothing,
            TestCode::Skip => self.skip.as_deref().map_or(Hidden::Nothing, Hidden::Bytes),
            TestCode::Only => self.only.as_deref().map_or(Hidden::All, Hidden::Bytes),
        }
    }
}

/// The text `rule.pattern` is matched against for one physical line: the
/// line itself, or a copy with bytes outside the rule's lexical region and
/// its `test_code` scope blanked.
fn haystack<'a>(
    rule: &Compiled,
    raw: &'a str,
    offset: usize,
    regions: Option<&[lex::Region]>,
    hidden: Hidden<'_>,
) -> Cow<'a, str> {
    if rule.region.is_none() && matches!(hidden, Hidden::Nothing) {
        return Cow::Borrowed(raw);
    }
    Cow::Owned(lex::mask_line_by(raw, offset, |b| {
        rule.region
            .is_none_or(|target| regions.and_then(|r| r.get(b)).copied() == Some(target))
            && !hidden.hides(b)
    }))
}

/// Whether a scoped rule must pass over this line entirely, because none of
/// it is in the rule's `test_code` scope. Matching its blanked copy could
/// still fire a whitespace-shaped pattern, so such a line is not a position
/// at all.
/// - A line with content is out of scope when every non-whitespace byte is
///   hidden (syn spans leave indentation outside a masked statement).
/// - A blank line is out of scope when it lies inside a hidden span: all of
///   its bytes and its line terminator are hidden. A blank line between
///   in-scope items stays a position.
fn wholly_hidden(hidden: Hidden<'_>, raw: &str, offset: usize) -> bool {
    let t = match hidden {
        Hidden::Nothing => return false,
        Hidden::All => return true,
        Hidden::Bytes(t) => t,
    };
    let Some(span) = t.get(offset..offset + raw.len()) else {
        return false;
    };
    let mut content = raw
        .bytes()
        .zip(span)
        .filter(|(b, _)| !b.is_ascii_whitespace())
        .peekable();
    if content.peek().is_some() {
        return content.all(|(_, masked)| *masked);
    }
    // Blank: the terminator is the byte after the line (absent at the end of
    // a file without a trailing newline, which then judges by the line alone).
    let end = (offset + raw.len() + 1).min(t.len());
    t.get(offset..end)
        .is_some_and(|s| !s.is_empty() && s.iter().all(|m| *m))
}

/// The text a multiline rule searches: the file with every CRLF folded to LF
/// and, under `region`, each out-of-region character blanked to one space (a
/// line break is always kept), as the line pass projects a line. Test code a
/// `test_code` scope hides stays visible here, so assertions such as `\b` and
/// `^` read the real neighbour; it is only ineligible.
struct View {
    text: String,
    /// Per byte of `text`: whether a match may consume it. False under the
    /// rule's `test_code` hiding and past its `skip_after` cut.
    eligible: Vec<bool>,
    /// Byte offset in `text` of each line's first byte.
    line_starts: Vec<usize>,
}

impl View {
    fn of(file: &FileText<'_>, rule: &Compiled, hidden: Hidden<'_>, last_line: usize) -> Self {
        let bytes = file.content.as_bytes();
        let mut text = String::with_capacity(file.content.len());
        let mut eligible = Vec::with_capacity(file.content.len());
        let mut line_starts = vec![0];
        let mut line = 0usize;
        let keep = |b: usize, line: usize| !hidden.hides(b) && line <= last_line;
        let mut chars = file.content.char_indices().peekable();
        while let Some((b, ch)) = chars.next() {
            if ch == '\r' && bytes.get(b + 1) == Some(&b'\n') {
                // The pair reads as one LF, eligible only if both bytes are.
                chars.next();
                text.push('\n');
                eligible.push(keep(b, line) && keep(b + 1, line));
                line += 1;
                line_starts.push(text.len());
                continue;
            }
            if ch == '\n' {
                text.push('\n');
                eligible.push(keep(b, line));
                line += 1;
                line_starts.push(text.len());
                continue;
            }
            let in_region = rule.region.is_none_or(|target| {
                file.regions.as_deref().and_then(|r| r.get(b)).copied() == Some(target)
            });
            let shown = if in_region { ch } else { ' ' };
            text.push(shown);
            let ok = keep(b, line);
            eligible.extend(std::iter::repeat_n(ok, shown.len_utf8()));
        }
        Self {
            text,
            eligible,
            line_starts,
        }
    }

    /// The 0-based line holding byte `at` of `text`.
    fn line_of(&self, at: usize) -> usize {
        self.line_starts
            .partition_point(|&start| start <= at)
            .saturating_sub(1)
    }

    /// The maximal runs of eligible bytes, each a range a match may consume.
    fn ranges(&self) -> Vec<std::ops::Range<usize>> {
        let mut out = Vec::new();
        let mut start = None;
        for (i, ok) in self.eligible.iter().copied().enumerate() {
            match (ok, start) {
                (true, None) => start = Some(i),
                (false, Some(s)) => {
                    out.push(s..i);
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            out.push(s..self.eligible.len());
        }
        out
    }
}

/// A span's lines, trimmed and joined by single spaces, built only as far as
/// [`cap`] shows, so many matches on one long line copy no more than that.
pub(super) fn span_excerpt(span: &[&str]) -> String {
    // Accept rescanning padding per match to avoid a per-line trim index
    // for excerpts that usually occur only once on a line.
    cap(span
        .iter()
        .map(|line| line.trim())
        .skip_while(|line| line.is_empty())
        .enumerate()
        .flat_map(|(index, line)| (index != 0).then_some(' ').into_iter().chain(line.chars())))
}

/// The inclusive physical lines of a match or candidate, zero-based.
#[derive(Clone, Copy)]
struct SourceSpan {
    first: usize,
    last: usize,
}

impl SourceSpan {
    fn line(i: usize) -> Self {
        Self { first: i, last: i }
    }
}

struct FileText<'a> {
    rel: &'a Path,
    content: &'a str,
    lines: Vec<&'a str>,
    starts: Vec<usize>,
    regions: Option<Vec<lex::Region>>,
    sections: Vec<Option<&'a str>>,
}

impl<'a> FileText<'a> {
    fn new(rel: &'a Path, content: &'a str, rules: &[&Compiled]) -> Self {
        let lines: Vec<_> = content.lines().collect();
        let starts = lines
            .iter()
            .map(|raw| raw.as_ptr() as usize - content.as_ptr() as usize)
            .collect();
        // Region and join rules select only names ending in `.rs` (refused
        // otherwise when the rule compiles). test_code needs the Rust
        // extension as well, for the classifier's masks.
        let regions = rules
            .iter()
            .any(|r| {
                r.region.is_some()
                    || r.join_wrapped_use
                    || (r.test_code != TestCode::Include && is_rust(rel))
            })
            .then(|| lex::classify(content));
        let sections = if rules.iter().any(|r| r.in_toml_section.is_some()) {
            let mut current = None;
            let mut value = TomlValue::default();
            lines
                .iter()
                .map(|line| {
                    if let Some(header) = value.header(line) {
                        current = Some(header);
                    }
                    current
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            rel,
            content,
            lines,
            starts,
            regions,
            sections,
        }
    }

    fn line_of(&self, byte: usize) -> usize {
        self.starts
            .partition_point(|&start| start <= byte)
            .saturating_sub(1)
    }

    fn span_of(&self, bytes: &Range<usize>) -> SourceSpan {
        SourceSpan {
            first: self.line_of(bytes.start),
            last: self.line_of(bytes.end - 1),
        }
    }

    fn line_in_scope(&self, rule: &Compiled, i: usize, raw: &str) -> bool {
        (!rule.table_row_only || raw.trim_start().starts_with('|'))
            && rule
                .in_toml_section
                .as_deref()
                .is_none_or(|want| self.sections.get(i).copied().flatten() == Some(want))
    }
}

fn line_hits(lines: &[&str], arming: impl Fn(&str) -> bool) -> Vec<usize> {
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, raw)| arming(raw).then_some(i))
        .collect()
}

fn any_hit(hits: &[usize], between: Range<usize>) -> bool {
    hits.get(hits.partition_point(|&line| line < between.start))
        .is_some_and(|&line| line < between.end)
}

struct WindowHits {
    distance: usize,
    lines: Vec<usize>,
    above: bool,
}

impl WindowHits {
    fn suppresses(&self, span: SourceSpan) -> bool {
        let range = if self.above {
            span.first.saturating_sub(self.distance)..span.first
        } else {
            let start = span.last + 1;
            start..start.saturating_add(self.distance)
        };
        any_hit(&self.lines, range)
    }
}

/// A rule's gates indexed once per file. Overlapping windows use the same
/// match-line list for each gate.
struct Gates<'a> {
    rule: &'a Compiled,
    first: usize,
    last: usize,
    suppressions: OnceCell<Suppressions>,
}

struct Suppressions {
    markers: Vec<usize>,
    exceptions: Vec<usize>,
    windows: Vec<WindowHits>,
}

impl<'a> Gates<'a> {
    fn new(rule: &'a Compiled, lines: &[&str]) -> Option<Self> {
        let first = match &rule.only_if_file_matches {
            Some(re) => {
                let first = lines.iter().position(|l| re.is_match(l))?;
                if rule.only_if_file_matches_above {
                    first
                } else {
                    0
                }
            }
            None => 0,
        };
        let last = rule
            .skip_after
            .as_ref()
            .and_then(|re| lines.iter().position(|l| re.is_match(l)))
            .unwrap_or(usize::MAX);
        Some(Self {
            rule,
            first,
            last,
            suppressions: OnceCell::new(),
        })
    }

    fn admits(&self, span: SourceSpan) -> bool {
        self.first <= span.first && span.last <= self.last
    }

    fn report(
        &self,
        file: &FileText<'_>,
        span: SourceSpan,
        joined: Option<&str>,
        budget: &mut ScanBudget,
        out: &mut Vec<TextlintViolation>,
    ) -> Result<(), ScanLimit> {
        if self.admits(span)
            && !self
                .suppressions
                .get_or_init(|| Suppressions::new(self.rule, &file.lines))
                .suppresses(self.rule, span, joined)
        {
            budget.finding()?;
            out.push(TextlintViolation {
                file: file.rel.to_path_buf(),
                line: span.first + 1,
                rule: self.rule.name.clone(),
                message: self.rule.message.clone(),
                content: joined.map_or_else(
                    || span_excerpt(file.lines.get(span.first..=span.last).unwrap_or_default()),
                    |s| cap(s.chars()),
                ),
            });
        }
        Ok(())
    }
}

impl Suppressions {
    fn new(rule: &Compiled, lines: &[&str]) -> Self {
        // The empty substring matches every line, including when authored
        // as an empty allow_marker in an existing config.
        let markers = rule
            .allow_marker
            .as_ref()
            .map_or_else(Vec::new, |m| line_hits(lines, |l| l.contains(m)));
        let exceptions = if rule.join_wrapped_use || rule.except.is_empty() {
            Vec::new()
        } else {
            line_hits(lines, |l| rule.except.iter().any(|re| re.is_match(l)))
        };
        let windows = [
            (&rule.except_above, true),
            (&rule.require_above, true),
            (&rule.except_below, false),
            (&rule.require_below, false),
        ]
        .into_iter()
        .filter_map(|(window, above)| {
            let window = window.as_ref()?;
            Some(WindowHits {
                distance: window.lines,
                lines: line_hits(lines, |l| window.re.is_match(l)),
                above,
            })
        })
        .collect();
        Self {
            markers,
            exceptions,
            windows,
        }
    }

    fn suppresses(&self, rule: &Compiled, span: SourceSpan, joined: Option<&str>) -> bool {
        let end = span.last + 1;
        any_hit(
            &self.markers,
            span.first.saturating_sub(rule.allow_marker_above)..end,
        ) || any_hit(&self.exceptions, span.first..end)
            || joined.is_some_and(|s| rule.except.iter().any(|re| re.is_match(s)))
            || self.windows.iter().any(|window| window.suppresses(span))
    }
}

/// For a fixed file, region and test scope determine both projections.
/// Keep at most one of each per pair (four regions including unrestricted,
/// three scopes). A multiline cut changes eligibility and needs its own view.
#[derive(Default)]
struct Projection<'a> {
    lines: Vec<OnceCell<Option<Cow<'a, str>>>>,
    multiline: OnceCell<View>,
}

/// Scan one file, keeping gate indexes only while the rule that uses them
/// runs. Admission is independent of exceptions and forbidden matches.
pub(super) fn scan_file(
    rel: &Path,
    content: &str,
    rules: &[&Compiled],
    class: FileClass<'_>,
    budget: &mut ScanBudget,
    out: &mut Vec<TextlintViolation>,
) -> Result<Vec<usize>, ScanLimit> {
    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    let file = FileText::new(rel, body, rules);
    let views = Views::of(class, rules, body, content.len() - body.len());
    let imports = file
        .regions
        .as_deref()
        .filter(|_| rules.iter().any(|r| r.join_wrapped_use))
        .map_or_else(Vec::new, |regions| lex::use_statements(body, regions));

    // Bound both the retained text and line indexes on newline-heavy input.
    let share = body.len() <= 64 * 1024 && file.lines.len() <= 4096;
    let mut projections = HashMap::new();
    let mut admitted = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let Some(gates) = Gates::new(rule, &file.lines) else {
            continue;
        };
        let eligible = if rule.join_wrapped_use {
            scan_imports(&file, &gates, &imports, budget, out)?
        } else {
            let hidden = views.hidden(rule);
            let mut scratch = Projection::default();
            let projection = if share && (rule.multiline.is_none() || gates.last == usize::MAX) {
                let key = (rule.region, rule.test_code);
                let shared = projections.entry(key).or_insert_with(Projection::default);
                if rule.multiline.is_none() && shared.lines.is_empty() {
                    shared.lines.resize_with(file.lines.len(), OnceCell::new);
                }
                shared
            } else {
                &mut scratch
            };
            let eligible = scan_lines(&file, &gates, hidden, projection, budget, out)?;
            if let Some(re) = &rule.multiline {
                scan_multiline(&file, &gates, re, hidden, projection, budget, out)?;
            }
            eligible
        };
        if eligible {
            admitted.push(index);
        }
    }
    Ok(admitted)
}

fn scan_lines<'a>(
    file: &FileText<'a>,
    gates: &Gates<'_>,
    hidden: Hidden<'_>,
    projection: &Projection<'a>,
    budget: &mut ScanBudget,
    out: &mut Vec<TextlintViolation>,
) -> Result<bool, ScanLimit> {
    let rule = gates.rule;
    let rust = is_rust(file.rel);
    let mut admitted = false;
    for (i, raw) in file
        .lines
        .iter()
        .copied()
        .enumerate()
        .take(gates.last.saturating_add(1))
        .skip(gates.first)
    {
        if !file.line_in_scope(rule, i, raw) {
            continue;
        }
        let offset = file.starts[i];
        let regions = file.regions.as_deref();
        if rule.multiline.is_some() {
            // Multiline matching has its own projection. Only admission matters here.
            if !wholly_hidden(hidden, raw, offset)
                && holds_content(rust, rule, raw, offset, regions, hidden)
            {
                return Ok(true);
            }
            continue;
        }
        let scratch = OnceCell::new();
        let Some(line) = projection.lines.get(i).unwrap_or(&scratch).get_or_init(|| {
            (!wholly_hidden(hidden, raw, offset))
                .then(|| haystack(rule, raw, offset, regions, hidden))
        }) else {
            continue;
        };
        if !admitted && holds_content(rust, rule, raw, offset, regions, hidden) {
            admitted = true;
        }
        if rule.pattern.is_match(line) {
            gates.report(file, SourceSpan::line(i), None, budget, out)?;
        }
    }
    Ok(admitted)
}

fn scan_imports(
    file: &FileText<'_>,
    gates: &Gates<'_>,
    imports: &[lex::UseStmt],
    budget: &mut ScanBudget,
    out: &mut Vec<TextlintViolation>,
) -> Result<bool, ScanLimit> {
    let mut admitted = false;
    for stmt in imports {
        let span = file.span_of(&stmt.bytes);
        if !gates.admits(span) {
            continue;
        }
        admitted = true;
        if gates.rule.pattern.is_match(&stmt.joined) {
            gates.report(file, span, Some(&stmt.joined), budget, out)?;
        }
    }
    Ok(admitted)
}

fn holds_content(
    rust: bool,
    rule: &Compiled,
    raw: &str,
    offset: usize,
    regions: Option<&[lex::Region]>,
    hidden: Hidden<'_>,
) -> bool {
    let has_region = |want: lex::Region| {
        raw.char_indices().any(|(j, ch)| {
            let at = offset + j;
            !ch.is_whitespace()
                && !hidden.hides(at)
                && regions.and_then(|r| r.get(at)).copied() == Some(want)
        })
    };
    if rust && rule.test_code != TestCode::Include && !has_region(lex::Region::Code) {
        return false;
    }
    rule.region
        .map_or_else(|| !raw.trim().is_empty(), has_region)
}

fn scan_multiline(
    file: &FileText<'_>,
    gates: &Gates<'_>,
    re: &regex_automata::meta::Regex,
    hidden: Hidden<'_>,
    projection: &Projection<'_>,
    budget: &mut ScanBudget,
    out: &mut Vec<TextlintViolation>,
) -> Result<(), ScanLimit> {
    if matches!(hidden, Hidden::All) {
        return Ok(());
    }
    let view = projection
        .multiline
        .get_or_init(|| View::of(file, gates.rule, hidden, gates.last));
    let mut time_left = MAX_MULTILINE_RESEARCH;
    for range in view.ranges() {
        // The range bounds consumption. Assertions still see its neighbours.
        let mut search = Searcher::new(regex_automata::Input::new(&view.text).span(range));
        let mut advance = || search.advance(|input| Ok(re.search(input)));
        // The first search in each disjoint range is linear in that range.
        // Later searches can revisit bytes the engine already examined.
        let mut matched = advance();
        while let Some(found) = matched {
            let text = &view.text[found.range()];
            if let (Some(first), Some(last)) = (
                text.find(|c: char| !c.is_whitespace()),
                text.rfind(|c: char| !c.is_whitespace()),
            ) {
                gates.report(
                    file,
                    SourceSpan {
                        first: view.line_of(found.start() + first),
                        last: view.line_of(found.start() + last),
                    },
                    None,
                    budget,
                    out,
                )?;
            }
            // Regex exposes the match's end, but can look well past it to
            // resolve a greedy or higher-priority alternative. Measure the
            // search itself, excluding reporting and scheduler delays.
            let wall_start = Instant::now();
            let cpu_start = thread_cpu_time();
            matched = advance();
            let elapsed = cpu_start.zip(thread_cpu_time()).map_or_else(
                || wall_start.elapsed(),
                |(start, end)| end.saturating_sub(start),
            );
            time_left = time_left.checked_sub(elapsed).ok_or(ScanLimit::Work)?;
        }
    }
    Ok(())
}

fn thread_cpu_time() -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a writable timespec for the duration of the call.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time) };
    if status != 0 {
        return None;
    }
    Some(Duration::new(
        time.tv_sec.try_into().ok()?,
        time.tv_nsec.try_into().ok()?,
    ))
}

/// Track only what can span lines so incomplete snippets still have headers.
#[derive(Default)]
struct TomlValue {
    depth: usize,
    multiline: Option<u8>,
}

impl TomlValue {
    fn header<'a>(&mut self, line: &'a str) -> Option<&'a str> {
        if self.depth == 0 && self.multiline.is_none() {
            if let Some(name) = toml_section(line.trim()) {
                return Some(name);
            }
            // Ignore unrelated snippet text until a possible assignment.
            if !line.contains('=') {
                return None;
            }
        }
        let mut bytes = line.bytes().peekable();
        let mut assigned = self.depth > 0 || self.multiline.is_some();
        let mut quote = self.multiline;
        while let Some(b) = bytes.next() {
            if let Some(delimiter) = quote {
                if b == b'\\' && delimiter == b'"' {
                    bytes.next();
                } else if b == delimiter {
                    if self.multiline.is_none() {
                        quote = None;
                    } else if triple_quote(&mut bytes, b) {
                        // One or two extra quotes belong to the string.
                        bytes.next_if_eq(&b);
                        bytes.next_if_eq(&b);
                        self.multiline = None;
                        quote = None;
                    }
                }
                continue;
            }
            match b {
                b'#' => break,
                b'=' => assigned = true,
                b'"' | b'\'' => {
                    quote = Some(b);
                    if assigned && triple_quote(&mut bytes, b) {
                        self.multiline = quote;
                    }
                }
                b'[' | b'{' if assigned => self.depth += 1,
                b']' | b'}' => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
        }
        None
    }
}

/// The caller consumed the first quote. A pair alone is an empty string.
fn triple_quote(bytes: &mut std::iter::Peekable<std::str::Bytes<'_>>, quote: u8) -> bool {
    let mut look = bytes.clone();
    if look.next() == Some(quote) && look.next() == Some(quote) {
        *bytes = look;
        return true;
    }
    false
}

/// Recognize the header's closing bracket outside quoted keys. Keep the
/// authored spelling for exact comparisons and for partial TOML snippets.
pub(super) fn toml_section(trimmed: &str) -> Option<&str> {
    let header = trimmed.strip_prefix('[')?;
    let (body, close) = header
        .strip_prefix('[')
        .map_or((header, "]"), |body| (body, "]]"));
    let mut quote = None;
    let mut escaped = false;
    for (i, ch) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            } else if ch == '\\' && delimiter == '"' {
                escaped = true;
            }
        } else if matches!(ch, '"' | '\'') {
            quote = Some(ch);
        } else if ch == ']' {
            let rest = body[i..].strip_prefix(close)?.trim_start();
            let name = body[..i].trim();
            return (!name.is_empty() && (rest.is_empty() || rest.starts_with('#')))
                .then_some(name);
        } else if ch == '#' {
            return None;
        }
    }
    None
}
