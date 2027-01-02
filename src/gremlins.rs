//! Gremlin detector for `brokkr check`.
//!
//! Scans tracked and untracked-not-ignored source, config, and doc files
//! (the built-in extensions plus any `[gremlins].include` glob) for invisible
//! or visually deceptive Unicode characters that can come from
//! editors, chat logs, or LLM output and cause subtle bugs. The banned
//! set covers several families:
//!
//! * zero-width / invisible (ZWSP, BOM inside files, word joiner, soft hyphen)
//! * non-breaking spaces (NBSP, narrow NBSP)
//! * bidi marks / overrides / isolates (Trojan Source)
//! * line / paragraph separators
//! * em-dash, en-dash
//! * typographic single and double quotes
//! * emoji / pictographs (Misc Symbols, Dingbats, the emoji planes, and the
//!   stray pictographs in Misc Symbols & Arrows) plus emoji variation selectors
//!
//! Two neighbouring ranges are deliberately spared: the Arrows block
//! (U+2190..=21FF, including U+2192 used as "maps to" in comments and display
//! strings) and box-drawing / geometric shapes (U+2500..=25FF, used for tree
//! and table output).
//!
//! The built-in extension list lives in `globs`. Audit shares `is_candidate`
//! to check extensions and includes before exclusions. All convention scans
//! share the invocation's file inventory. `CodepointSet` holds the
//! allow and ban singletons and ranges.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{CodepointSet, GremlinsConfig};
use crate::error::DevError;

/// One gremlin occurrence.
pub struct Gremlin {
    pub path: Arc<Path>,
    pub line: usize,
    pub column: usize,
    pub codepoint: u32,
    pub name: &'static str,
}

/// Result counters for one gremlin scan, used by the convention status line.
pub(crate) struct GremlinsScan {
    pub violations: Vec<Gremlin>,
    pub files: usize,
    pub fixable: usize,
}

/// Format a gremlin occurrence as a one-liner matching cargo_filter style.
///
/// `src/foo.rs:10:5 U+200B ZERO WIDTH SPACE`
///
/// A raw byte that is not valid UTF-8 has no codepoint, so it prints as the
/// byte itself: `docs/a.md:3:7 byte 0xA0 INVALID UTF-8`.
pub fn format_one(g: &Gremlin) -> String {
    if g.name == INVALID_UTF8 {
        return format!(
            "{}:{}:{} byte 0x{:02X} {}",
            crate::output::path(&g.path),
            g.line,
            g.column,
            g.codepoint,
            g.name,
        );
    }
    format!(
        "{}:{}:{} U+{:04X} {}",
        crate::output::path(&g.path),
        g.line,
        g.column,
        g.codepoint,
        g.name,
    )
}

/// Per-file summary of a `fix` operation.
pub struct FixSummary {
    pub path: PathBuf,
    pub count: usize,
}

/// Rewrite selected files with defined replacements. Append each successful
/// write before visiting another file so the caller can report partial progress.
pub(crate) fn fix(
    tree: &crate::scope::TreeSnapshot,
    config: Option<&GremlinsConfig>,
    completed: &mut Vec<FixSummary>,
    clean: Option<&std::collections::HashSet<&str>>,
) -> Result<(), DevError> {
    let allow = allow_set(config);
    let ban = ban_set(config);
    for rel in tree.files() {
        if !is_selected(rel, config) {
            continue;
        }
        let Some(source) = tree.read_for_edit(rel)? else {
            continue;
        };
        // Still recover and validate the file for editing. Only the
        // character walk depends on the bytes alone for this config.
        if clean.is_some_and(|set| set.contains(blake3::hash(&source.bytes).to_hex().as_str())) {
            continue;
        }
        // Rewriting invalid UTF-8 would mean guessing the file's encoding.
        let Ok(content) = std::str::from_utf8(&source.bytes) else {
            continue;
        };
        // Includes select bytes by path, including valid UTF-8 in data files.
        // There is no binary heuristic in the configured repair scope.
        let (fixed, count) = fix_content(content, &allow, &ban);
        if count > 0 {
            tree.write_edit(rel, source, fixed.into_bytes())?;
            completed.push(FixSummary {
                path: rel.clone(),
                count,
            });
        }
    }
    Ok(())
}

/// The first file [`fix`] would write to: one with a replaceable gremlin, or
/// one whose interrupted repair it would recover. Reads only, and decides by
/// the same selection and the same rewrite as `fix`.
pub(crate) fn pending_repair<'t>(
    tree: &'t crate::scope::TreeSnapshot,
    config: Option<&GremlinsConfig>,
) -> Result<Option<&'t Path>, DevError> {
    let allow = allow_set(config);
    let ban = ban_set(config);
    for rel in tree.files() {
        if !is_selected(rel, config) {
            continue;
        }
        if tree.owes_recovery(rel)? {
            return Ok(Some(rel));
        }
        let Some(bytes) = tree.read_file(rel)? else {
            continue;
        };
        if std::str::from_utf8(&bytes).is_ok_and(|content| fix_content(content, &allow, &ban).1 > 0)
        {
            return Ok(Some(rel));
        }
    }
    Ok(None)
}

fn fix_content(content: &str, allow: &CodepointSet, ban: &CodepointSet) -> (String, usize) {
    let mut out = String::with_capacity(content.len());
    let mut count = 0;
    let mut endings = content.match_indices('\n').peekable();
    let inserted_ending =
        if endings.peek().is_some() && endings.all(|(index, _)| content[..index].ends_with('\r')) {
            "\r\n"
        } else {
            "\n"
        };

    for line in content.split_inclusive('\n') {
        let (body, ending) = if let Some(body) = line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (line, "")
        };

        let mut segment_start = out.len();
        let mut edited = false;
        for c in body.chars() {
            let Some(replacement) = classify(c, allow, ban).and_then(|g| g.replacement) else {
                out.push(c);
                continue;
            };
            count += 1;
            if replacement == "\n" {
                trim_exposed_whitespace(&mut out, segment_start, "");
                out.push_str(inserted_ending);
                segment_start = out.len();
                edited = false;
            } else {
                out.push_str(replacement);
                edited = true;
            }
        }
        if edited {
            // Keep the original space/tab suffix at an existing line ending
            // or EOF. A replacement can expose more whitespace before it.
            let trimmed = body.trim_end_matches([' ', '\t']);
            trim_exposed_whitespace(&mut out, segment_start, &body[trimmed.len()..]);
        }
        out.push_str(ending);
    }
    (out, count)
}

fn trim_exposed_whitespace(out: &mut String, start: usize, preserved: &str) {
    let end = out.len() - preserved.len();
    let kept = out[start..end].trim_end_matches([' ', '\t']).len();
    out.truncate(start + kept);
    out.push_str(preserved);
}

struct Classification {
    name: &'static str,
    replacement: Option<&'static str>,
}

const GREMLINS: &[(char, &str, &str)] = &[
    // Control chars that should never appear in source
    ('\u{0003}', "END OF TEXT", ""),
    ('\u{000B}', "LINE TABULATION", ""),
    // Zero-width / invisible
    ('\u{200B}', "ZERO WIDTH SPACE", ""),
    ('\u{200C}', "ZERO WIDTH NON-JOINER", ""),
    ('\u{200D}', "ZERO WIDTH JOINER", ""),
    ('\u{2060}', "WORD JOINER", ""),
    ('\u{FEFF}', "ZERO WIDTH NO-BREAK SPACE (BOM)", ""),
    // Non-breaking spaces
    ('\u{00A0}', "NO-BREAK SPACE", " "),
    ('\u{202F}', "NARROW NO-BREAK SPACE", " "),
    // Soft hyphen
    ('\u{00AD}', "SOFT HYPHEN", ""),
    // Line / paragraph separators
    ('\u{2028}', "LINE SEPARATOR", "\n"),
    ('\u{2029}', "PARAGRAPH SEPARATOR", "\n"),
    // Bidi marks / overrides / isolates
    ('\u{200E}', "LEFT-TO-RIGHT MARK", ""),
    ('\u{200F}', "RIGHT-TO-LEFT MARK", ""),
    ('\u{202A}', "LEFT-TO-RIGHT EMBEDDING", ""),
    ('\u{202B}', "RIGHT-TO-LEFT EMBEDDING", ""),
    ('\u{202C}', "POP DIRECTIONAL FORMATTING", ""),
    ('\u{202D}', "LEFT-TO-RIGHT OVERRIDE", ""),
    ('\u{202E}', "RIGHT-TO-LEFT OVERRIDE", ""),
    ('\u{2066}', "LEFT-TO-RIGHT ISOLATE", ""),
    ('\u{2067}', "RIGHT-TO-LEFT ISOLATE", ""),
    ('\u{2068}', "FIRST STRONG ISOLATE", ""),
    ('\u{2069}', "POP DIRECTIONAL ISOLATE", ""),
    // Em-dash / en-dash
    ('\u{2013}', "EN DASH", "-"),
    ('\u{2014}', "EM DASH", "-"),
    // Ellipsis
    ('\u{2026}', "HORIZONTAL ELLIPSIS", "..."),
    // Typographic single quotes
    ('\u{2018}', "LEFT SINGLE QUOTATION MARK", "'"),
    ('\u{2019}', "RIGHT SINGLE QUOTATION MARK", "'"),
    ('\u{201A}', "SINGLE LOW-9 QUOTATION MARK", "'"),
    ('\u{201B}', "SINGLE HIGH-REVERSED-9 QUOTATION MARK", "'"),
    // Typographic double quotes
    ('\u{201C}', "LEFT DOUBLE QUOTATION MARK", "\""),
    ('\u{201D}', "RIGHT DOUBLE QUOTATION MARK", "\""),
    ('\u{201E}', "DOUBLE LOW-9 QUOTATION MARK", "\""),
    ('\u{201F}', "DOUBLE HIGH-REVERSED-9 QUOTATION MARK", "\""),
    // Placeholder for removed embedded objects
    ('\u{FFFC}', "OBJECT REPLACEMENT CHARACTER", ""),
];

/// Scan every snapshot file with a scannable extension or matching a
/// `[gremlins].include` glob, skipping any path under a `[gremlins].exclude`
/// directory.
#[cfg(test)]
pub fn scan(
    tree: &crate::scope::TreeSnapshot,
    config: Option<&GremlinsConfig>,
) -> Result<Vec<Gremlin>, DevError> {
    Ok(scan_report(tree, config)?.violations)
}

pub(crate) fn scan_report(
    tree: &crate::scope::TreeSnapshot,
    config: Option<&GremlinsConfig>,
) -> Result<GremlinsScan, DevError> {
    let allow = allow_set(config);
    let ban = ban_set(config);
    let files = tree.files();
    let mut out = Vec::new();
    let mut scanned = 0usize;
    let mut fixable = 0;
    for rel in files {
        if !is_selected(rel, config) {
            continue;
        }
        let Some(bytes) = tree.read_file(rel)? else {
            continue;
        };
        scanned += 1;
        fixable += scan_bytes(rel, bytes.as_ref(), &mut out, &allow, &ban);
    }
    Ok(GremlinsScan {
        violations: out,
        files: scanned,
        fixable,
    })
}

/// Label for a byte that is not part of any valid UTF-8 sequence. Its
/// `Gremlin::codepoint` carries the raw byte value; [`format_one`] prints it
/// as a byte rather than a `U+` codepoint.
const INVALID_UTF8: &str = "INVALID UTF-8";

/// [`scan_chars`] over raw bytes: valid UTF-8 runs scan as usual, and every
/// byte of an invalid sequence is reported as an [`INVALID_UTF8`] gremlin at
/// its own column, so a legacy-encoded file fails loudly at the exact spot.
/// The input limit bounds reads only. Accept the dense-file memory cost to
/// retain every location for the ordered report, including every bad byte.
/// Returns the number of repairs available for this file. One invalid byte
/// makes the entire file manual repair.
fn scan_bytes(
    rel: &Path,
    bytes: &[u8],
    out: &mut Vec<Gremlin>,
    allow: &CodepointSet,
    ban: &CodepointSet,
) -> usize {
    let mut pos = (1usize, 1usize);
    // Keep individual byte findings without allocating a path per byte.
    let path = Arc::from(rel);
    let mut fixable = 0;
    let mut valid_utf8 = true;
    for chunk in bytes.utf8_chunks() {
        fixable += scan_chars(&path, chunk.valid(), &mut pos, out, allow, ban);
        for &b in chunk.invalid() {
            valid_utf8 = false;
            out.push(Gremlin {
                path: Arc::clone(&path),
                line: pos.0,
                column: pos.1,
                codepoint: u32::from(b),
                name: INVALID_UTF8,
            });
            pos.1 += 1;
        }
    }
    if valid_utf8 { fixable } else { 0 }
}

/// The config's `allow` set, or an empty set when there is no `[gremlins]`.
fn allow_set(config: Option<&GremlinsConfig>) -> CodepointSet {
    config.map(|c| c.allow.clone()).unwrap_or_default()
}

/// The config's `ban` set, or an empty set when there is no `[gremlins]`.
fn ban_set(config: Option<&GremlinsConfig>) -> CodepointSet {
    config.map(|c| c.ban.clone()).unwrap_or_default()
}

#[cfg(test)]
fn scan_content(
    rel: &Path,
    content: &str,
    out: &mut Vec<Gremlin>,
    allow: &CodepointSet,
    ban: &CodepointSet,
) {
    scan_chars(&Arc::from(rel), content, &mut (1, 1), out, allow, ban);
}

/// Scan `content`, continuing from the 1-based `(line, column)` in `pos` and
/// leaving it just past the last char (so [`scan_bytes`] can resume after an
/// invalid run).
fn scan_chars(
    path: &Arc<Path>,
    content: &str,
    pos: &mut (usize, usize),
    out: &mut Vec<Gremlin>,
    allow: &CodepointSet,
    ban: &CodepointSet,
) -> usize {
    let (mut line, mut col) = *pos;
    let mut fixable = 0;
    for c in content.chars() {
        if let Some(gremlin) = classify(c, allow, ban) {
            if gremlin.replacement.is_some() {
                fixable += 1;
            }
            out.push(Gremlin {
                path: Arc::clone(path),
                line,
                column: col,
                codepoint: c as u32,
                name: gremlin.name,
            });
        }
        // Check explicit bans before moving past the line ending. CR
        // shares the current column with LF in a CRLF pair.
        match c {
            '\n' => {
                line += 1;
                col = 1;
            }
            '\r' => {}
            _ => col += 1,
        }
    }
    *pos = (line, col);
    fixable
}

/// Label for a codepoint flagged only because it is in the config `ban` list.
const BANNED_BY_CONFIG: &str = "BANNED CODEPOINT (config `ban`)";

fn classify(c: char, allow: &CodepointSet, ban: &CodepointSet) -> Option<Classification> {
    if allow.contains(c) {
        return None;
    }
    // Printable ASCII and ordinary whitespace have no built-in bans.
    let mut replacement = None;
    let mut name = None;
    if !matches!(c, ' '..='~' | '\t' | '\n' | '\r') {
        if let Some(&(_, name, replacement)) = GREMLINS.iter().find(|row| row.0 == c) {
            return Some(Classification {
                name,
                replacement: Some(replacement),
            });
        }
        name = pictograph_name(c as u32);
        if name.is_some() {
            replacement = Some(pictograph_replacement(c));
        }
    }
    // Explicit bans historically take precedence over the pictograph
    // category label. A pictograph still has its built-in replacement.
    if ban.contains(c) {
        name = Some(BANNED_BY_CONFIG);
    }
    name.map(|name| Classification { name, replacement })
}

/// Some pictographs have meaningful ASCII equivalents. The rest are deleted.
fn pictograph_replacement(c: char) -> &'static str {
    match c {
        // Status-marker emoji -> ASCII checkbox tokens. These carry meaning
        // (done / partial / dropped / checked / accepted-declined) so they map
        // to a token rather than being deleted with the rest of the emoji.
        '\u{2705}' | '\u{2611}' | '\u{2713}' => "[x]", // U+2705 U+2611 U+2713 done / checked / accepted
        '\u{26A0}' => "[~]",                           // U+26A0 partial / caution
        '\u{274C}' => "[-]",                           // U+274C dropped / not done
        '\u{2610}' => "[ ]",                           // U+2610 unchecked
        '\u{2717}' | '\u{2715}' => "[ ]",              // U+2717 U+2715 declined / no
        '\u{2714}' => "[x]",                           // U+2714 heavy check / done
        // Dingbat circled digits (three families: negative, sans-serif, and
        // negative sans-serif) transliterate to the digit they depict rather
        // than being deleted like decorative pictographs.
        '\u{2776}' | '\u{2780}' | '\u{278A}' => "1",
        '\u{2777}' | '\u{2781}' | '\u{278B}' => "2",
        '\u{2778}' | '\u{2782}' | '\u{278C}' => "3",
        '\u{2779}' | '\u{2783}' | '\u{278D}' => "4",
        '\u{277A}' | '\u{2784}' | '\u{278E}' => "5",
        '\u{277B}' | '\u{2785}' | '\u{278F}' => "6",
        '\u{277C}' | '\u{2786}' | '\u{2790}' => "7",
        '\u{277D}' | '\u{2787}' | '\u{2791}' => "8",
        '\u{277E}' | '\u{2788}' | '\u{2792}' => "9",
        '\u{277F}' | '\u{2789}' | '\u{2793}' => "10",
        // Heavy math signs -> the ASCII operator they depict.
        '\u{2795}' => "+", // heavy plus
        '\u{2796}' => "-", // heavy minus
        '\u{2797}' => "/", // heavy division
        // Colored circles used as calendar legend, not status.
        '\u{1F535}' => "(blue)",
        '\u{1F7E2}' => "(green)",
        '\u{1F7E1}' => "(yellow)",
        '\u{1F534}' => "(red)",
        _ => "",
    }
}

/// Banned emoji / pictographic ranges, checked after the hand-enumerated
/// `GREMLINS` table misses. Returns a category label - there are far too many
/// codepoints to name each one individually.
///
/// Spared on purpose: the Arrows block (U+2190..=21FF, e.g. U+2192) and
/// box-drawing / geometric shapes (U+2500..=25FF). Both are used legitimately
/// throughout the codebase - U+2192 as "maps to" in comments and formatter
/// output, box-drawing for tree/table rendering - so they fall outside every
/// range below.
fn pictograph_name(cp: u32) -> Option<&'static str> {
    match cp {
        0x2600..=0x26FF => Some("MISCELLANEOUS SYMBOL"),
        0x2700..=0x27BF => Some("DINGBAT"),
        // Stray non-arrow emoji inside Miscellaneous Symbols and Arrows
        // (white/black large square, white medium star, heavy large circle).
        // The arrows sharing this block are spared.
        0x2B1B | 0x2B1C | 0x2B50 | 0x2B55 => Some("GEOMETRIC SYMBOL"),
        0xFE00..=0xFE0F => Some("VARIATION SELECTOR"),
        0x1F000..=0x1FAFF => Some("EMOJI / PICTOGRAPH"),
        _ => None,
    }
}

/// Whether the scan and the repair take `rel`: a [candidate](is_candidate)
/// not under a `[gremlins].exclude` path. Exclusion wins over `include`.
fn is_selected(rel: &Path, config: Option<&GremlinsConfig>) -> bool {
    is_candidate(rel, config) && !config.is_some_and(|c| c.is_excluded(rel))
}

/// Whether `rel` is picked before exclusions apply: a built-in scanned
/// extension, or a `[gremlins].include` glob match. Shared with the `--audit`,
/// which judges each exclude entry against this set - judging it against the
/// selected set would make every effective exclusion look dead.
pub(crate) fn is_candidate(rel: &Path, config: Option<&GremlinsConfig>) -> bool {
    has_scanned_extension(rel) || config.is_some_and(|c| crate::globs::matches(&c.include_set, rel))
}

fn has_scanned_extension(rel: &Path) -> bool {
    let Some(ext) = rel.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    crate::globs::is_scanned_extension(ext)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic
    )]
    use super::*;

    fn scan_str(s: &str) -> Vec<Gremlin> {
        let mut out = Vec::new();
        scan_content(
            Path::new("t.rs"),
            s,
            &mut out,
            &CodepointSet::default(),
            &CodepointSet::default(),
        );
        out
    }

    /// `fix_content` with no `allow` overrides - the default banned set.
    fn fix_str(s: &str) -> (String, usize) {
        fix_content(s, &CodepointSet::default(), &CodepointSet::default())
    }

    #[test]
    fn clean_ascii_finds_nothing() {
        let out = scan_str("fn main() {\n    println!(\"ok\");\n}\n");
        assert!(out.is_empty());
    }

    #[test]
    fn every_builtin_gremlin_has_a_fix_replacement() {
        let empty = CodepointSet::default();
        for &(character, name, replacement) in GREMLINS {
            let classification = classify(character, &empty, &empty).unwrap();
            assert_eq!(classification.name, name);
            assert_eq!(classification.replacement, Some(replacement));
        }
    }

    #[test]
    fn scan_walks_git_files_and_reads_their_contents() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "gremlins", "scan_tree");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "// source \u{2014} note\n").unwrap();

        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let found = scan(&tree, None).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path.as_ref(), Path::new("src/lib.rs"));
        assert_eq!(found[0].name, "EM DASH");
    }

    #[test]
    fn crlf_does_not_inflate_column() {
        // B9: a `\r` before LF used to count as a column character,
        // so a gremlin on a CRLF line was reported with column = N+1
        // compared to what every editor shows. Now `\r` is skipped.
        let out = scan_str("ok \u{2014}\r\nnext\r\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 1);
        assert_eq!(out[0].column, 4);
    }

    #[test]
    fn explicit_newline_bans_preserve_positions_and_allow_overrides() {
        let mut ban = CodepointSet::default();
        ban.singles.insert('\r');
        ban.singles.insert('\n');
        let mut allow = CodepointSet::default();
        let mut out = Vec::new();
        let path = Path::new("t.rs");
        scan_content(path, "ok\r\nx\n", &mut out, &allow, &ban);
        let positions: Vec<_> = out
            .iter()
            .map(|g| (g.codepoint, g.line, g.column))
            .collect();
        assert_eq!(positions, [(13, 1, 3), (10, 1, 3), (10, 2, 2)]);

        allow.singles.insert('\n');
        out.clear();
        scan_content(path, "ok\r\nx\n", &mut out, &allow, &ban);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 13);
    }

    #[test]
    fn detects_em_dash() {
        let out = scan_str("// foo \u{2014} bar\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x2014);
        assert_eq!(out[0].name, "EM DASH");
        assert_eq!(out[0].line, 1);
    }

    #[test]
    fn detects_smart_quote() {
        let out = scan_str("let s = \u{201C}hi\u{201D};\n");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "LEFT DOUBLE QUOTATION MARK");
        assert_eq!(out[1].name, "RIGHT DOUBLE QUOTATION MARK");
    }

    #[test]
    fn detects_zero_width_space() {
        let out = scan_str("abc\u{200B}def\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x200B);
        assert_eq!(out[0].column, 4);
    }

    #[test]
    fn detects_nbsp() {
        let out = scan_str("foo\u{00A0}bar\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x00A0);
    }

    #[test]
    fn raw_latin1_nbsp_is_reported_not_skipped() {
        // A Latin-1 file: 0xA0 is an NBSP there but not valid UTF-8. It used
        // to fail `read_to_string` and make the whole file invisible.
        let mut out = Vec::new();
        let bytes = b"ok\nfoo\xA0bar \xE2\x80\x94\n";
        let fixable = scan_bytes(
            Path::new("n.md"),
            bytes,
            &mut out,
            &CodepointSet::default(),
            &CodepointSet::default(),
        );
        assert_eq!(out.len(), 2);
        assert_eq!(fixable, 0);
        assert!(Arc::ptr_eq(&out[0].path, &out[1].path));
        assert_eq!((out[0].line, out[0].column), (2, 4));
        assert_eq!(out[0].name, INVALID_UTF8);
        assert_eq!(out[0].codepoint, 0xA0);
        assert_eq!(format_one(&out[0]), "n.md:2:4 byte 0xA0 INVALID UTF-8");
        // Scanning resumes after the invalid byte with columns intact.
        assert_eq!((out[1].line, out[1].column), (2, 9));
        assert_eq!(out[1].name, "EM DASH");
    }

    #[test]
    fn unreadable_in_scope_file_is_an_error_but_a_deleted_one_is_not() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::scope::test_git_tree(console, "gremlins", "unreadable");
        let tree = crate::scope::TreeSnapshot::load(console, &dir).unwrap();
        // A directory with a scannable name cannot be read as a file.
        let as_dir = dir.join("odd.md");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert!(tree.read_file(Path::new("odd.md")).is_err());
        assert!(tree.read_file(Path::new("gone.md")).unwrap().is_none());
    }

    #[test]
    fn line_and_column_tracking() {
        let out = scan_str("ok\n\u{2014}second\n  \u{2014}third\n");
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].line, out[0].column), (2, 1));
        assert_eq!((out[1].line, out[1].column), (3, 3));
    }

    #[test]
    fn detects_end_of_text_control() {
        let out = scan_str("abc\u{0003}def\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x0003);
        assert_eq!(out[0].name, "END OF TEXT");
    }

    #[test]
    fn detects_line_tabulation() {
        let out = scan_str("abc\u{000B}def\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x000B);
        assert_eq!(out[0].name, "LINE TABULATION");
    }

    #[test]
    fn detects_object_replacement() {
        let out = scan_str("stub \u{FFFC} here\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0xFFFC);
        assert_eq!(out[0].name, "OBJECT REPLACEMENT CHARACTER");
    }

    #[test]
    fn bidi_override_detected() {
        let out = scan_str("let evil = \u{202E}reversed\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "RIGHT-TO-LEFT OVERRIDE");
    }

    #[test]
    fn format_one_matches_expected_shape() {
        let g = Gremlin {
            path: Arc::from(Path::new("src/foo.rs")),
            line: 10,
            column: 5,
            codepoint: 0x200B,
            name: "ZERO WIDTH SPACE",
        };
        assert_eq!(format_one(&g), "src/foo.rs:10:5 U+200B ZERO WIDTH SPACE");
    }

    #[test]
    fn fix_content_rewrites_known_gremlins() {
        let (fixed, count) = fix_str("x\u{2014}y \u{201C}hi\u{201D} \u{00A0}end\u{200B}\n");
        assert_eq!(count, 5);
        assert_eq!(fixed, "x-y \"hi\"  end\n");
    }

    #[test]
    fn fix_content_maps_status_emoji_to_tokens() {
        // The eight status markers (U+2705 U+26A0 U+274C U+2611 U+2610
        // U+2713 U+2717 U+2715) map to ASCII tokens; U+26A0 carries a
        // trailing U+FE0F variation selector that is still deleted, so it
        // collapses cleanly to "[~]".
        let (fixed, count) = fix_str(
            "\u{2705} \u{26A0}\u{FE0F} \u{274C} \u{2611} \u{2610} \u{2713} \u{2717} \u{2715}\n",
        );
        assert_eq!(count, 9);
        assert_eq!(fixed, "[x] [~] [-] [x] [ ] [x] [ ] [ ]\n");
    }

    #[test]
    fn fix_content_maps_calendar_circles() {
        let (fixed, count) = fix_str("\u{1F535}\u{1F7E2}\u{1F7E1}\u{1F534}\n");
        assert_eq!(count, 4);
        assert_eq!(fixed, "(blue)(green)(yellow)(red)\n");
    }

    #[test]
    fn fix_content_is_noop_when_clean() {
        let (fixed, count) = fix_str("fn main() {\n    println!(\"ok\");\n}\n");
        assert_eq!(count, 0);
        assert_eq!(fixed, "fn main() {\n    println!(\"ok\");\n}\n");
    }

    #[test]
    fn fix_content_preserves_unrelated_unicode() {
        let (fixed, count) = fix_str("// café\n");
        assert_eq!(count, 0);
        assert_eq!(fixed, "// café\n");
    }

    #[test]
    fn builtin_extensions_select_without_config() {
        let selected = |p: &str| is_selected(Path::new(p), None);
        assert!(selected("src/foo.rs"));
        assert!(selected("Cargo.toml"));
        assert!(selected("README.md"));
        assert!(selected("README.MD"));
        assert!(selected("guide.markdown"));
        assert!(selected("x.js"));
        assert!(selected("y.sh"));
        assert!(selected("scripts/check.py"));
        assert!(selected("config.yml"));
        assert!(selected("config.yaml"));
        assert!(!selected("foo.html"));
        assert!(!selected("Cargo.lock"));
        assert!(!selected("no_ext"));
    }

    fn include_config(include: &[&str], exclude: &[&str]) -> GremlinsConfig {
        let include: Vec<String> = include.iter().map(|s| (*s).to_owned()).collect();
        GremlinsConfig {
            include_set: crate::globs::build_set(&include, "[gremlins].include").unwrap(),
            include,
            exclude: exclude.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn include_adds_files_and_exclude_still_wins() {
        let cfg = include_config(&["LICENSE", "**/*.txt"], &["vendor"]);
        let selected = |p: &str| is_selected(Path::new(p), Some(&cfg));
        assert!(selected("LICENSE"));
        assert!(selected("notes/a.txt"));
        assert!(selected("src/lib.rs"));
        // Shared selector syntax: a bare name is anchored at the root.
        assert!(!selected("sub/LICENSE"));
        assert!(!selected("Cargo.lock"));
        // Exclusion wins over include, and over the built-in list.
        assert!(!selected("vendor/x.txt"));
        assert!(!selected("vendor/lib.rs"));
        // The audit's candidate set is taken before exclusion.
        assert!(is_candidate(Path::new("vendor/x.txt"), Some(&cfg)));
    }

    #[test]
    fn scan_and_fix_follow_include() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "gremlins", "include_tree");
        std::fs::write(root.join("LICENSE"), "MIT \u{2014} see below\n").unwrap();
        std::fs::write(root.join("NOTICE"), "untouched \u{2014}\n").unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/LICENSE"), "vendored \u{2014}\n").unwrap();
        let cfg = include_config(&["LICENSE", "vendor/LICENSE"], &["vendor"]);

        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let found = scan(&tree, Some(&cfg)).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path.as_ref(), Path::new("LICENSE"));
        // Without the include the extensionless file is not scanned.
        assert!(scan(&tree, None).unwrap().is_empty());

        let mut fixed = Vec::new();
        fix(&tree, Some(&cfg), &mut fixed, None).unwrap();
        assert_eq!(fixed.len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("LICENSE")).unwrap(),
            "MIT - see below\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("NOTICE")).unwrap(),
            "untouched \u{2014}\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("vendor/LICENSE")).unwrap(),
            "vendored \u{2014}\n"
        );
    }

    #[test]
    fn fix_keeps_summaries_when_a_later_read_fails() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "gremlins", "partial_fix");
        for rel in ["first.md", "second.md"] {
            std::fs::write(root.join(rel), "\u{2014}\n").unwrap();
        }
        crate::git::run(
            console,
            &root,
            "add",
            ["add", "--force", "--", "first.md", "second.md"],
        )
        .unwrap();
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let [first, second] = tree.files() else {
            panic!("expected two files");
        };
        std::fs::remove_file(root.join(second)).unwrap();
        std::fs::create_dir(root.join(second)).unwrap();

        let mut completed = Vec::new();
        assert!(fix(&tree, None, &mut completed, None).is_err());
        assert_eq!(completed.len(), 1);
        assert_eq!(&completed[0].path, first);
        assert_eq!(completed[0].count, 1);
        assert_eq!(std::fs::read(root.join(first)).unwrap(), b"-\n");
    }

    #[test]
    fn detects_warning_sign_misc_symbol() {
        let out = scan_str("// danger \u{26A0} ahead\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x26A0);
        assert_eq!(out[0].name, "MISCELLANEOUS SYMBOL");
    }

    #[test]
    fn detects_dingbat_check_and_cross() {
        let out = scan_str("\u{2705} ok \u{274C} no\n");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].codepoint, 0x2705);
        assert_eq!(out[1].codepoint, 0x274C);
        assert!(out.iter().all(|g| g.name == "DINGBAT"));
    }

    #[test]
    fn detects_emoji_plane() {
        let out = scan_str("ship it \u{1F680}\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x1F680);
        assert_eq!(out[0].name, "EMOJI / PICTOGRAPH");
    }

    #[test]
    fn detects_variation_selector() {
        let out = scan_str("warn\u{FE0F}\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0xFE0F);
        assert_eq!(out[0].name, "VARIATION SELECTOR");
    }

    #[test]
    fn detects_stray_2b_star() {
        let out = scan_str("rated \u{2B50}\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x2B50);
        assert_eq!(out[0].name, "GEOMETRIC SYMBOL");
    }

    #[test]
    fn arrows_are_spared() {
        // The Arrows block (incl. U+2192) is used as "maps to" throughout the
        // codebase and its formatter output; it must not be flagged.
        let out = scan_str("// v1 \u{2192} v2, a \u{2190} b, c \u{21D2} d\n");
        assert!(out.is_empty());
    }

    #[test]
    fn box_drawing_is_spared() {
        // Tree/table rendering relies on box-drawing; U+2500..=25FF stays legal.
        let out = scan_str("\u{250C}\u{2500}\u{2510}\n\u{2514}\u{2500}\u{2518}\n");
        assert!(out.is_empty());
    }

    #[test]
    fn fix_deletes_emoji_and_pictographs() {
        // A non-status emoji (U+1F680) has no ASCII equivalent and is
        // deleted; the status marker U+2705 now maps to a token, its
        // U+FE0F is deleted.
        let (fixed, count) = fix_str("done \u{2705}\u{FE0F} ship \u{1F680} ok\n");
        assert_eq!(count, 3);
        assert_eq!(fixed, "done [x] ship  ok\n");
    }

    #[test]
    fn fix_rstrips_trailing_whitespace_left_by_a_deletion() {
        // Deleting a trailing emoji must not leave the preceding space behind
        // (else `git diff --check` / trailing-whitespace hooks fail).
        let (fixed, count) = fix_str("// note \u{1F680}\n");
        assert_eq!(count, 1);
        assert_eq!(fixed, "// note\n");

        // CRLF endings survive: strip the space, keep the `\r`.
        let (fixed, count) = fix_str("// note \u{1F680}\r\n");
        assert_eq!(count, 1);
        assert_eq!(fixed, "// note\r\n");

        // Final line with no trailing newline is handled too.
        let (fixed, count) = fix_str("tail \u{1F680}");
        assert_eq!(count, 1);
        assert_eq!(fixed, "tail");

        // Mid-line whitespace exposed by a deletion is NOT touched.
        let (fixed, count) = fix_str("a \u{1F680} b\n");
        assert_eq!(count, 1);
        assert_eq!(fixed, "a  b\n");

        // A line we did not edit keeps its pre-existing trailing whitespace.
        let (fixed, count) = fix_str("clean   \n");
        assert_eq!(count, 0);
        assert_eq!(fixed, "clean   \n");
    }

    #[test]
    fn fix_separator_does_not_leak_line_tracking() {
        // A U+2028 line separator transliterates to a newline. The edited line
        // before it is rstripped; the following UNEDITED line keeps its trailing
        // whitespace (no leak of line_edited across the injected boundary).
        assert_eq!(
            fix_str("foo   \u{2028}clean   \n"),
            ("foo\nclean   \n".to_owned(), 1)
        );
    }

    #[test]
    fn fix_preserves_existing_whitespace_and_inserts_crlf_in_crlf_files() {
        let input = "a\u{2014}b  \r\nc \u{200B} \t\r\nd\u{2028}e\u{2029}f\r\n";
        assert_eq!(
            fix_str(input),
            ("a-b  \r\nc \t\r\nd\r\ne\r\nf\r\n".to_owned(), 4)
        );
        assert_eq!(fix_str("a\r\nb\u{2028}c\n"), ("a\r\nb\nc\n".to_owned(), 1));
    }

    #[test]
    fn ellipsis_is_banned_and_fixed_to_three_dots() {
        let out = scan_str("// wait\u{2026}\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x2026);
        assert_eq!(
            fix_str("cut \u{2026} here\u{2026}\n"),
            ("cut ... here...\n".to_owned(), 2)
        );
    }

    #[test]
    fn fix_transliterates_sane_pictographs() {
        // Dingbat circled digits -> their digit, across all three families.
        assert_eq!(fix_str("step \u{2777}\n"), ("step 2\n".to_owned(), 1)); // U+2777 neg-circled 2
        assert_eq!(fix_str("\u{2789} items\n"), ("10 items\n".to_owned(), 1)); // U+2789 sans-serif circled 10
        assert_eq!(fix_str("\u{278A} first\n"), ("1 first\n".to_owned(), 1)); // U+278A neg-sans-serif 1
        // Heavy math signs -> the ASCII operator.
        assert_eq!(fix_str("a \u{2795} b\n"), ("a + b\n".to_owned(), 1)); // U+2795 heavy plus
        // Heavy check joins the done/checked family.
        assert_eq!(fix_str("\u{2714} ok\n"), ("[x] ok\n".to_owned(), 1)); // U+2714 heavy check
        // A decorative emoji still has no ASCII form -> deleted (category C),
        // and the trailing space it left is rstripped.
        assert_eq!(fix_str("boom \u{1F680}\n"), ("boom\n".to_owned(), 1)); // U+1F680 rocket
    }

    #[test]
    fn fix_preserves_arrows_and_box_drawing() {
        let input = "a \u{2192} b \u{250C}\u{2500}\u{2518}\n";
        let (fixed, count) = fix_str(input);
        assert_eq!(count, 0);
        assert_eq!(fixed, input);
    }

    #[test]
    fn allow_unbans_a_default_gremlin() {
        // U+2019 (right single quote) is a built-in gremlin; `allow` exempts it
        // from both the scan and the fix.
        let allow = CodepointSet {
            singles: ['\u{2019}'].into_iter().collect(),
            ranges: Vec::new(),
        };
        let ban = CodepointSet::default();
        let mut out = Vec::new();
        scan_content(Path::new("t.rs"), "it\u{2019}s\n", &mut out, &allow, &ban);
        assert!(out.is_empty(), "allowed U+2019 must not be flagged");
        let (fixed, count) = fix_content("it\u{2019}s\n", &allow, &ban);
        assert_eq!(count, 0, "allowed char must not be rewritten");
        assert_eq!(fixed, "it\u{2019}s\n");
    }

    #[test]
    fn ban_flags_an_extra_codepoint_but_fix_leaves_it() {
        // U+2011 (non-breaking hyphen) is NOT in the built-in set; `ban` flags
        // it. The fix has no ASCII mapping for it, so it is left in place.
        let allow = CodepointSet::default();
        let ban = CodepointSet {
            singles: ['\u{2011}'].into_iter().collect(),
            ranges: Vec::new(),
        };
        let mut out = Vec::new();
        scan_content(
            Path::new("t.rs"),
            "non\u{2011}break\n",
            &mut out,
            &allow,
            &ban,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x2011);
        assert_eq!(out[0].name, BANNED_BY_CONFIG);
        let (fixed, count) = fix_content("non\u{2011}break\n", &allow, &ban);
        assert_eq!(count, 0);
        assert_eq!(fixed, "non\u{2011}break\n");
    }

    #[test]
    fn banning_a_builtin_gremlin_keeps_its_real_name() {
        // U+2019 (right single quote) is a built-in gremlin. Listing it in `ban`
        // too must not downgrade the label to the generic ban text - the
        // specific name wins, matching what the repair rewrites.
        let allow = CodepointSet::default();
        let ban = CodepointSet {
            singles: ['\u{2019}'].into_iter().collect(),
            ranges: Vec::new(),
        };
        let mut out = Vec::new();
        scan_content(Path::new("t.rs"), "it\u{2019}s\n", &mut out, &allow, &ban);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].codepoint, 0x2019);
        assert_eq!(out[0].name, "RIGHT SINGLE QUOTATION MARK");
        assert_ne!(out[0].name, BANNED_BY_CONFIG);
    }

    #[test]
    fn scan_distinguishes_config_only_bans_from_fixable_pictographs() {
        let allow = CodepointSet::default();
        let ban = CodepointSet {
            singles: ['x', '\u{26A0}'].into_iter().collect(),
            ranges: Vec::new(),
        };
        let mut out = Vec::new();
        let content = "x \u{26A0}\n";
        let fixable = scan_bytes(
            Path::new("t.rs"),
            content.as_bytes(),
            &mut out,
            &allow,
            &ban,
        );
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|finding| finding.name == BANNED_BY_CONFIG));
        assert_eq!(fixable, 1);
        assert_eq!(
            fix_content(content, &allow, &ban),
            ("x [~]\n".to_owned(), 1)
        );
    }
}
