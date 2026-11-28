//! Gremlin detector for `brokkr check`.
//!
//! Scans tracked and untracked-not-ignored source, config, and doc files
//! (the built-in extension list plus any `[gremlins].include` glob) for invisible or visually
//! deceptive Unicode characters that tend to sneak in via copy-paste from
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
//! (U+2190..=21FF, including `→` used as "maps to" in comments and display
//! strings) and box-drawing / geometric shapes (U+2500..=25FF, used for tree
//! and table output).
//!
//! The built-in extension list lives in `globs`. `is_candidate` (extension or include, before exclusion) is
//! shared with `check --audit`'s gremlins findings, `tracked_files` is the
//! file walk every convention scanner shares, and `CodepointSet` holds the
//! allow and ban singletons and ranges.

use std::path::{Path, PathBuf};

use crate::config::{CodepointSet, GremlinsConfig};
use crate::error::DevError;

/// One gremlin occurrence.
pub struct Gremlin {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
    pub codepoint: u32,
    pub name: &'static str,
}

/// Result counters for one gremlin scan, used by the convention status line.
pub(crate) struct GremlinsScan {
    pub violations: Vec<Gremlin>,
    pub files: usize,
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

/// Mechanical replacement for a gremlin char. Empty string means delete.
/// Returns `None` for chars without a built-in replacement and for any char in
/// `allow` (a config-permitted codepoint is left untouched by
/// `--fix-gremlins`). A config `ban` can flag additional scalars that this
/// table cannot rewrite, so the phase's fix hint must not promise every banned
/// character will be rewritten.
fn replacement(c: char, allow: &CodepointSet) -> Option<&'static str> {
    if allow.contains(c) {
        return None;
    }
    Some(match c {
        // Zero-width / invisible / bidi / control noise → delete
        '\u{0003}' | '\u{000B}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}'
        | '\u{FEFF}' | '\u{00AD}' | '\u{200E}' | '\u{200F}' | '\u{202A}' | '\u{202B}'
        | '\u{202C}' | '\u{202D}' | '\u{202E}' | '\u{2066}' | '\u{2067}' | '\u{2068}'
        | '\u{2069}' | '\u{FFFC}' => "",
        // Non-breaking spaces → regular space
        '\u{00A0}' | '\u{202F}' => " ",
        // Line / paragraph separators → newline
        '\u{2028}' | '\u{2029}' => "\n",
        // Em / en dash → hyphen-minus
        '\u{2013}' | '\u{2014}' => "-",
        // Typographic single quotes → ASCII apostrophe
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => "'",
        // Typographic double quotes → ASCII double quote
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => "\"",
        // Status-marker emoji → ASCII checkbox tokens. These carry meaning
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
        // Remaining emoji / pictographs have no ASCII equivalent → delete.
        _ => return pictograph_name(c as u32).map(|_| ""),
    })
}

/// Rewrite every scannable file (tracked or untracked-not-ignored), replacing gremlin chars with their
/// ASCII equivalents (or deleting zero-width / bidi noise). Returns one
/// summary entry per file that was actually modified.
pub fn fix(
    tree: &crate::scope::TreeSnapshot,
    config: Option<&GremlinsConfig>,
) -> Result<Vec<FixSummary>, DevError> {
    let allow = allow_set(config);
    let files = tree.files();
    let mut out = Vec::new();
    for rel in files {
        if !is_selected(rel, config) {
            continue;
        }
        let Some(bytes) = tree.read_file(rel)? else {
            continue;
        };
        // A non-UTF-8 file is left untouched: rewriting it means guessing
        // its encoding, and a wrong guess corrupts every other non-ASCII
        // byte in it. Not silent - `scan` reports each invalid byte, so the
        // gremlins phase still fails until the file is re-encoded by hand.
        let Ok(content) = String::from_utf8(bytes.as_ref().to_vec()) else {
            continue;
        };
        let (fixed, count) = fix_content(&content, &allow);
        if count > 0 {
            tree.write_file(rel, fixed.into_bytes())?;
            out.push(FixSummary {
                path: rel.clone(),
                count,
            });
        }
    }
    Ok(out)
}

fn fix_content(content: &str, allow: &CodepointSet) -> (String, usize) {
    let mut out = String::with_capacity(content.len());
    let mut count = 0usize;
    // Track the current line so a deletion that empties the tail of a line does
    // not leave trailing whitespace behind (which fails `git diff --check` and
    // trailing-whitespace hooks). We rstrip only lines we actually edited, and
    // only strip spaces/tabs - never the `\r` of a CRLF ending or mid-line runs.
    let mut line_start = 0usize;
    let mut line_edited = false;
    for c in content.chars() {
        if c == '\n' {
            if line_edited {
                // Preserve a CRLF `\r` while stripping spaces/tabs before it.
                let had_cr = out.ends_with('\r');
                if had_cr {
                    out.pop();
                }
                rstrip_line_tail(&mut out, line_start);
                if had_cr {
                    out.push('\r');
                }
            }
            out.push('\n');
            line_start = out.len();
            line_edited = false;
            continue;
        }
        // Fast path: printable ASCII, tab and CR never need fixing.
        let cp = c as u32;
        if (0x20..0x7F).contains(&cp) || cp == 0x09 || cp == 0x0D {
            out.push(c);
            continue;
        }
        if let Some(r) = replacement(c, allow) {
            count += 1;
            if r == "\n" {
                // A line/paragraph separator (U+2028/U+2029) transliterates to a
                // newline. Treat it as a real line boundary - the current line
                // was edited by the replacement, so rstrip it, then reset the
                // per-line tracking - otherwise the next (unedited) line would
                // inherit `line_edited` and be wrongly rstripped.
                rstrip_line_tail(&mut out, line_start);
                out.push('\n');
                line_start = out.len();
                line_edited = false;
            } else {
                out.push_str(r);
                line_edited = true;
            }
        } else {
            out.push(c);
        }
    }
    // Final line with no trailing newline.
    if line_edited {
        rstrip_line_tail(&mut out, line_start);
    }
    (out, count)
}

/// Truncate trailing spaces/tabs from the current line (the tail of `out`
/// starting at `line_start`), leaving any `\r` and mid-line whitespace intact.
fn rstrip_line_tail(out: &mut String, line_start: usize) {
    let kept = out[line_start..].trim_end_matches([' ', '\t']).len();
    out.truncate(line_start + kept);
}

const GREMLINS: &[(char, &str)] = &[
    // Control chars that should never appear in source
    ('\u{0003}', "END OF TEXT"),
    ('\u{000B}', "LINE TABULATION"),
    // Zero-width / invisible
    ('\u{200B}', "ZERO WIDTH SPACE"),
    ('\u{200C}', "ZERO WIDTH NON-JOINER"),
    ('\u{200D}', "ZERO WIDTH JOINER"),
    ('\u{2060}', "WORD JOINER"),
    ('\u{FEFF}', "ZERO WIDTH NO-BREAK SPACE (BOM)"),
    // Non-breaking spaces
    ('\u{00A0}', "NO-BREAK SPACE"),
    ('\u{202F}', "NARROW NO-BREAK SPACE"),
    // Soft hyphen
    ('\u{00AD}', "SOFT HYPHEN"),
    // Line / paragraph separators
    ('\u{2028}', "LINE SEPARATOR"),
    ('\u{2029}', "PARAGRAPH SEPARATOR"),
    // Bidi marks / overrides / isolates
    ('\u{200E}', "LEFT-TO-RIGHT MARK"),
    ('\u{200F}', "RIGHT-TO-LEFT MARK"),
    ('\u{202A}', "LEFT-TO-RIGHT EMBEDDING"),
    ('\u{202B}', "RIGHT-TO-LEFT EMBEDDING"),
    ('\u{202C}', "POP DIRECTIONAL FORMATTING"),
    ('\u{202D}', "LEFT-TO-RIGHT OVERRIDE"),
    ('\u{202E}', "RIGHT-TO-LEFT OVERRIDE"),
    ('\u{2066}', "LEFT-TO-RIGHT ISOLATE"),
    ('\u{2067}', "RIGHT-TO-LEFT ISOLATE"),
    ('\u{2068}', "FIRST STRONG ISOLATE"),
    ('\u{2069}', "POP DIRECTIONAL ISOLATE"),
    // Em-dash / en-dash
    ('\u{2013}', "EN DASH"),
    ('\u{2014}', "EM DASH"),
    // Typographic single quotes
    ('\u{2018}', "LEFT SINGLE QUOTATION MARK"),
    ('\u{2019}', "RIGHT SINGLE QUOTATION MARK"),
    ('\u{201A}', "SINGLE LOW-9 QUOTATION MARK"),
    ('\u{201B}', "SINGLE HIGH-REVERSED-9 QUOTATION MARK"),
    // Typographic double quotes
    ('\u{201C}', "LEFT DOUBLE QUOTATION MARK"),
    ('\u{201D}', "RIGHT DOUBLE QUOTATION MARK"),
    ('\u{201E}', "DOUBLE LOW-9 QUOTATION MARK"),
    ('\u{201F}', "DOUBLE HIGH-REVERSED-9 QUOTATION MARK"),
    // Placeholder for removed embedded objects
    ('\u{FFFC}', "OBJECT REPLACEMENT CHARACTER"),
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
    for rel in files {
        if !is_selected(rel, config) {
            continue;
        }
        let Some(bytes) = tree.read_file(rel)? else {
            continue;
        };
        scanned += 1;
        scan_bytes(rel, bytes.as_ref(), &mut out, &allow, &ban);
    }
    Ok(GremlinsScan {
        violations: out,
        files: scanned,
    })
}

/// Label for a byte that is not part of any valid UTF-8 sequence. Its
/// `Gremlin::codepoint` carries the raw byte value; [`format_one`] prints it
/// as a byte rather than a `U+` codepoint.
const INVALID_UTF8: &str = "INVALID UTF-8";

/// [`scan_chars`] over raw bytes: valid UTF-8 runs scan as usual, and every
/// byte of an invalid sequence is reported as an [`INVALID_UTF8`] gremlin at
/// its own column, so a legacy-encoded file fails loudly at the exact spot.
fn scan_bytes(
    rel: &Path,
    bytes: &[u8],
    out: &mut Vec<Gremlin>,
    allow: &CodepointSet,
    ban: &CodepointSet,
) {
    let mut pos = (1usize, 1usize);
    for chunk in bytes.utf8_chunks() {
        scan_chars(rel, chunk.valid(), &mut pos, out, allow, ban);
        for &b in chunk.invalid() {
            out.push(Gremlin {
                path: rel.to_path_buf(),
                line: pos.0,
                column: pos.1,
                codepoint: u32::from(b),
                name: INVALID_UTF8,
            });
            pos.1 += 1;
        }
    }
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
    scan_chars(rel, content, &mut (1, 1), out, allow, ban);
}

/// Scan `content`, continuing from the 1-based `(line, column)` in `pos` and
/// leaving it just past the last char (so [`scan_bytes`] can resume after an
/// invalid run).
fn scan_chars(
    rel: &Path,
    content: &str,
    pos: &mut (usize, usize),
    out: &mut Vec<Gremlin>,
    allow: &CodepointSet,
    ban: &CodepointSet,
) {
    let (mut line, mut col) = *pos;
    for c in content.chars() {
        if let Some(name) = gremlin_name(c, allow, ban) {
            out.push(Gremlin {
                path: rel.to_path_buf(),
                line,
                column: col,
                codepoint: c as u32,
                name,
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
}

/// Label for a codepoint flagged only because it is in the config `ban` list.
const BANNED_BY_CONFIG: &str = "BANNED CODEPOINT (config `ban`)";

fn gremlin_name(c: char, allow: &CodepointSet, ban: &CodepointSet) -> Option<&'static str> {
    // Config `allow` wins over everything: a permitted codepoint is never a
    // gremlin, even if it is in the built-in set.
    if allow.contains(c) {
        return None;
    }
    // Fast path: printable ASCII plus tab/LF/CR are the overwhelmingly common
    // case and are never built-in gremlins. They can still be `ban`ned, so the
    // ban check below runs before we clear them; the built-in-table lookup is
    // skipped for them purely as a performance guard (no ASCII char is in the
    // table). Low-range control chars (U+0003, U+000B) are not on the fast path.
    let cp = c as u32;
    let ascii_ok = (0x20..0x7F).contains(&cp) || cp == 0x09 || cp == 0x0A || cp == 0x0D;
    if !ascii_ok {
        // A built-in gremlin keeps its real, specific name even when config
        // `ban` also lists it - report that name, not the generic ban label, so
        // the scan label matches what `--fix-gremlins` rewrites. Hence this
        // lookup precedes the `ban` check below.
        for (g, name) in GREMLINS {
            if *g == c {
                return Some(name);
            }
        }
    }
    // Config `ban` flags a codepoint the built-in set does not - checked before
    // the ASCII fast path clears a char so even an out-of-place ASCII char can
    // be banned.
    if ban.contains(c) {
        return Some(BANNED_BY_CONFIG);
    }
    if ascii_ok {
        return None;
    }
    pictograph_name(cp)
}

/// Banned emoji / pictographic ranges, checked after the hand-enumerated
/// `GREMLINS` table misses. Returns a category label - there are far too many
/// codepoints to name each one individually.
///
/// Spared on purpose: the Arrows block (U+2190..=21FF, e.g. `→`) and
/// box-drawing / geometric shapes (U+2500..=25FF). Both are used legitimately
/// throughout the codebase - `→` as "maps to" in comments and formatter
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

/// Whether the scan and `--fix-gremlins` take `rel`: a [candidate](is_candidate)
/// not under a `[gremlins].exclude` directory. Exclusion wins over `include`.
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

/// Tracked plus untracked-not-ignored files, via `git ls-files`.
pub(crate) fn tracked_files(project_root: &Path) -> Result<Vec<PathBuf>, DevError> {
    let output = crate::output::child::command_output(
        crate::process::spawn::ChildPolicy::plain_command("git")
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .current_dir(project_root),
    )
    .map_err(|error| DevError::Spawn {
        program: "git ls-files".into(),
        error,
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(DevError::Subprocess {
            program: "git ls-files".into(),
            ending: crate::error::ProcessEnding::from_status(&output.status),
            stderr,
        });
    }
    let mut files = Vec::new();
    for raw in output.stdout.split(|b| *b == 0) {
        if raw.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(raw).map_err(|_| {
            // The shared scanners cannot safely classify or report a path
            // they cannot represent. Refuse the walk instead of silently
            // omitting a possibly scannable file.
            DevError::Verify(format!(
                "git ls-files returned a non-UTF-8 path ({}); refusing to skip it",
                raw.escape_ascii(),
            ))
        })?;
        files.push(PathBuf::from(s));
    }
    Ok(files)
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
        fix_content(s, &CodepointSet::default())
    }

    #[test]
    fn clean_ascii_finds_nothing() {
        let out = scan_str("fn main() {\n    println!(\"ok\");\n}\n");
        assert!(out.is_empty());
    }

    #[test]
    fn every_builtin_gremlin_has_a_fix_replacement() {
        let allow = CodepointSet::default();
        for (character, name) in GREMLINS {
            assert!(
                replacement(*character, &allow).is_some(),
                "{name} (U+{:04X}) has no replacement",
                *character as u32
            );
        }
    }

    #[test]
    fn scan_walks_git_files_and_reads_their_contents() {
        let root = crate::scope::test_git_tree("gremlins", "scan_tree");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "// source \u{2014} note\n").unwrap();

        let tree = crate::scope::TreeSnapshot::load(&root).unwrap();
        let found = scan(&tree, None).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, PathBuf::from("src/lib.rs"));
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
        scan_bytes(
            Path::new("n.md"),
            bytes,
            &mut out,
            &CodepointSet::default(),
            &CodepointSet::default(),
        );
        assert_eq!(out.len(), 2);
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
        let dir = crate::scope::test_git_tree("gremlins", "unreadable");
        let tree = crate::scope::TreeSnapshot::load(&dir).unwrap();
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
            path: PathBuf::from("src/foo.rs"),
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
        let root = crate::scope::test_git_tree("gremlins", "include_tree");
        std::fs::write(root.join("LICENSE"), "MIT \u{2014} see below\n").unwrap();
        std::fs::write(root.join("NOTICE"), "untouched \u{2014}\n").unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/LICENSE"), "vendored \u{2014}\n").unwrap();
        let cfg = include_config(&["LICENSE", "vendor/LICENSE"], &["vendor"]);

        let tree = crate::scope::TreeSnapshot::load(&root).unwrap();
        let found = scan(&tree, Some(&cfg)).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, PathBuf::from("LICENSE"));
        // Without the include the extensionless file is not scanned.
        assert!(scan(&tree, None).unwrap().is_empty());

        let fixed = fix(&tree, Some(&cfg)).unwrap();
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
        let (fixed, count) = fix_content("it\u{2019}s\n", &allow);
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
        let (fixed, count) = fix_content("non\u{2011}break\n", &allow);
        assert_eq!(count, 0);
        assert_eq!(fixed, "non\u{2011}break\n");
    }

    #[test]
    fn banning_a_builtin_gremlin_keeps_its_real_name() {
        // U+2019 (right single quote) is a built-in gremlin. Listing it in `ban`
        // too must not downgrade the label to the generic ban text - the
        // specific name wins, matching what `--fix-gremlins` rewrites.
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
}
