//! `[gremlins]`: the gremlin scanner's file selection and codepoint sets.

use std::collections::HashSet;
use std::path::Path;

use serde::Deserialize;

use crate::error::DevError;

/// `[gremlins]` section: tuning for the `brokkr check` gremlin scanner.
///
/// Knobs:
/// - `disable` - skip the gremlin phase entirely (scan and `--fix-gremlins`).
///   The escape hatch for driving a foreign checkout whose Unicode we don't
///   want to police.
/// - `exclude` - directories (relative to the project root) skipped by both
///   the scan and the `--fix-gremlins` rewrite. Intended for vendored content
///   from an outside source that ships its own typographic punctuation, BOMs,
///   and other characters the scanner would otherwise flag. Matching is by
///   path prefix on the git-relative path: `docs/manual` excludes
///   `docs/manual` and everything under `docs/manual/`, but not a sibling
///   `docs/manual-extra`.
/// - `include` - globs (the shared selector syntax of `[header]` and
///   `[[textlint]]`) naming files to scan in addition to the built-in
///   extension list, such as an extensionless `LICENSE`. `exclude` still wins,
///   and `--fix-gremlins` follows the scan, so an included file can be
///   rewritten too.
/// - `allow` - codepoints to un-ban: the scan skips them and `--fix-gremlins`
///   leaves them alone, even though they are in the built-in banned set.
/// - `ban` - codepoints to flag beyond the built-in set. Scan-only: brokkr
///   has no ASCII mapping for an arbitrary codepoint, so `--fix-gremlins`
///   does not rewrite them.
///
/// The parsed `allow`/`ban` sets are built once at config load from
/// `U+XXXX` strings; see [`parse`].
#[derive(Debug, Clone, Default)]
pub struct GremlinsConfig {
    /// Skip the whole gremlin phase when true.
    pub disable: bool,
    /// Directories (project-root-relative) to skip when scanning for
    /// gremlins. Empty / unset means scan everything.
    pub exclude: Vec<String>,
    /// Globs naming files scanned beyond the built-in extension list, as
    /// written (the `--audit` reports each one that matches nothing).
    pub include: Vec<String>,
    /// `include` compiled once at config load, so an invalid glob is a load
    /// error rather than a phase failure.
    pub include_set: globset::GlobSet,
    /// Codepoints removed from the effective banned set (scan skips, fix
    /// leaves alone). Singletons and ranges.
    pub allow: CodepointSet,
    /// Codepoints added to the banned set beyond the built-in list. Detected
    /// by the scan; not auto-rewritten by `--fix-gremlins`. Singletons and
    /// ranges.
    pub ban: CodepointSet,
}

/// A set of Unicode codepoints: individual codepoints plus inclusive ranges.
/// Backs the `[gremlins]` `allow`/`ban` lists, which accept both `U+XXXX`
/// singletons and `U+AAAA..U+BBBB` ranges (both ends inclusive). Ranges are
/// kept as ranges rather than expanded, so banning a whole plane costs a
/// bounds check, not a million-entry set.
#[derive(Debug, Clone, Default)]
pub struct CodepointSet {
    pub singles: HashSet<char>,
    pub ranges: Vec<std::ops::RangeInclusive<u32>>,
}

impl CodepointSet {
    /// Whether `c` is covered by a listed singleton or range.
    pub fn contains(&self, c: char) -> bool {
        if self.singles.contains(&c) {
            return true;
        }
        let cp = c as u32;
        self.ranges.iter().any(|r| r.contains(&cp))
    }
}

impl GremlinsConfig {
    /// True when `rel` (a project-root-relative path) falls under any
    /// excluded directory. A bare match on the directory itself counts,
    /// as does anything beneath it; sibling paths sharing a prefix do not.
    pub fn is_excluded(&self, rel: &Path) -> bool {
        self.exclude
            .iter()
            .any(|entry| Self::matches_exclusion(entry, rel))
    }

    /// Keep the authored leading dot component for both audit and repair.
    pub(crate) fn matches_exclusion(entry: &str, rel: &Path) -> bool {
        rel.starts_with(entry.trim_end_matches('/'))
    }

    /// Git never lists a leading current directory or a parent traversal.
    pub(crate) fn exclusion_issue(entry: &str) -> Option<&'static str> {
        use std::path::Component;
        for part in Path::new(entry).components() {
            match part {
                Component::CurDir => return Some("starts with ./"),
                Component::ParentDir => return Some("contains .."),
                _ => {}
            }
        }
        None
    }
}

/// The `[gremlins]` section exactly as it appears in TOML, before `allow`/`ban`
/// codepoint strings are parsed into char sets.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GremlinsRaw {
    #[serde(default)]
    disable: bool,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    ban: Vec<String>,
}

/// Parse the optional `[gremlins]` section from the root table.
///
/// Validates each `exclude` entry (no empty strings - a blank prefix would
/// match every path and silently disable the whole scan - and no absolute
/// paths), compiles the `include` globs, and parses `allow`/`ban` `U+XXXX`
/// codepoints into char sets. A codepoint listed in both is allowed - `allow`
/// wins at scan time, so allow-listing exceptions to a banned range is the
/// intended usage.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<GremlinsConfig>, DevError> {
    let Some(value) = table.get("gremlins") else {
        return Ok(None);
    };
    let raw: GremlinsRaw = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("gremlins: {e}")))?;
    for entry in &raw.exclude {
        if entry.trim().is_empty() {
            return Err(DevError::Config(
                "[gremlins].exclude contains an empty string - a blank prefix \
                 would skip every file. List the directories to exclude."
                    .into(),
            ));
        }
        if Path::new(entry).is_absolute() {
            return Err(DevError::Config(format!(
                "[gremlins].exclude entry {entry:?} is absolute; exclusions are \
                 project-root-relative directories."
            )));
        }
        // `.` / `./` (any path whose only components are the current-dir marker)
        // passes the empty/absolute gates but matches nothing at scan time:
        // `is_excluded` compares `rel.starts_with(".")`, false for every real
        // path. Reject it rather than let it silently exclude the whole tree of
        // nothing.
        let all_curdir = Path::new(entry)
            .components()
            .all(|c| c == std::path::Component::CurDir);
        if all_curdir {
            return Err(DevError::Config(format!(
                "[gremlins].exclude entry {entry:?} normalizes to the current \
                 directory and would exclude nothing. List the directories to \
                 exclude (relative to the project root)."
            )));
        }
    }

    // Compiled here, after composition, so an invalid glob is a load error
    // naming the key, as `[header]` paths are.
    let include_set = crate::globs::build_set(&raw.include, "[gremlins].include")?;
    let allow = parse_codepoint_set("allow", &raw.allow)?;
    let ban = parse_codepoint_set("ban", &raw.ban)?;
    // A codepoint appearing in both `allow` and `ban` is NOT an error: the
    // classifier resolves `allow` before `ban` (allow wins over
    // everything), so `ban = ["U+2000..U+206F"]` + `allow = ["U+2011"]` - ban a
    // block, keep one character - is the canonical, semantically-valid form.
    // Rejecting the overlap here would be stricter than the runtime it guards.

    Ok(Some(GremlinsConfig {
        disable: raw.disable,
        exclude: raw.exclude,
        include: raw.include,
        include_set,
        allow,
        ban,
    }))
}

/// Parse a `[gremlins]` `allow`/`ban` list into a [`CodepointSet`]. Each entry
/// is either a `U+XXXX` singleton or a `U+AAAA..U+BBBB` range (both ends
/// inclusive; `..=` is also accepted).
fn parse_codepoint_set(field: &str, entries: &[String]) -> Result<CodepointSet, DevError> {
    let mut out = CodepointSet::default();
    for entry in entries {
        if entry.contains("..") {
            let range = parse_codepoint_range(entry)
                .map_err(|msg| DevError::Config(format!("[gremlins].{field}: {msg}")))?;
            out.ranges.push(range);
        } else {
            let c = parse_codepoint(entry)
                .map_err(|msg| DevError::Config(format!("[gremlins].{field}: {msg}")))?;
            out.singles.insert(c);
        }
    }
    Ok(out)
}

/// Parse a `U+AAAA..U+BBBB` (or `..=`) codepoint range. Both ends inclusive;
/// the low end must not exceed the high end.
fn parse_codepoint_range(s: &str) -> Result<std::ops::RangeInclusive<u32>, String> {
    let t = s.trim();
    let (lo_s, hi_s) = t
        .split_once("..=")
        .or_else(|| t.split_once(".."))
        .ok_or_else(|| format!("{t:?}: malformed range, expected U+AAAA..U+BBBB"))?;
    let lo = parse_codepoint(lo_s)? as u32;
    let hi = parse_codepoint(hi_s)? as u32;
    if lo > hi {
        return Err(format!(
            "{t:?}: range start U+{lo:04X} is greater than end U+{hi:04X}"
        ));
    }
    Ok(lo..=hi)
}

/// Parse one `U+XXXX` token into a `char`. Accepts a case-insensitive `U+`
/// prefix followed by 1-6 hex digits. Rejects anything else so the config
/// itself stays ASCII (no literal, possibly-invisible gremlin characters in
/// `brokkr.toml`).
fn parse_codepoint(s: &str) -> Result<char, String> {
    let t = s.trim();
    let hex = t
        .strip_prefix("U+")
        .or_else(|| t.strip_prefix("u+"))
        .ok_or_else(|| format!("{t:?} must be a codepoint in U+XXXX form, e.g. \"U+2011\""))?;
    if hex.is_empty() || hex.len() > 6 {
        return Err(format!("{t:?}: expected 1-6 hex digits after `U+`"));
    }
    let cp =
        u32::from_str_radix(hex, 16).map_err(|_| format!("{t:?}: {hex:?} is not hexadecimal"))?;
    char::from_u32(cp)
        .ok_or_else(|| format!("{t:?}: U+{cp:04X} is not a valid Unicode scalar value"))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::needless_pass_by_value,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn gremlins_exclude_matches_dir_prefix() {
        let cfg = GremlinsConfig {
            exclude: vec!["docs/manual".to_owned(), "vendor/".to_owned()],
            ..Default::default()
        };
        // The directory itself and anything beneath it are excluded.
        assert!(cfg.is_excluded(Path::new("docs/manual")));
        assert!(cfg.is_excluded(Path::new("docs/manual/ch1.md")));
        assert!(cfg.is_excluded(Path::new("vendor/lib/foo.rs")));
        // A sibling sharing a textual prefix is not.
        assert!(!cfg.is_excluded(Path::new("docs/manual-extra/x.md")));
        assert!(!cfg.is_excluded(Path::new("src/main.rs")));
    }

    #[test]
    fn parse_gremlins_rejects_empty_and_absolute() {
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nexclude = [\"\"]\n").unwrap();
        assert!(parse(&table).is_err());

        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nexclude = [\"/abs/path\"]\n").unwrap();
        assert!(parse(&table).is_err());

        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nexclude = [\"docs/manual\"]\n").unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(cfg.exclude, vec!["docs/manual".to_owned()]);
    }

    #[test]
    fn parse_gremlins_include_compiles_globs() {
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\ninclude = [\"LICENSE\", \"**/*.txt\"]\n").unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(
            cfg.include,
            vec!["LICENSE".to_owned(), "**/*.txt".to_owned()]
        );
        assert!(cfg.include_set.is_match("LICENSE"));
        assert!(cfg.include_set.is_match("docs/a.txt"));
        assert!(!cfg.include_set.is_match("NOTICE"));

        // An invalid glob is a load error naming the key.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\ninclude = [\"a[\"]\n").unwrap();
        let err = parse(&table).unwrap_err().to_string();
        assert!(err.contains("[gremlins].include"), "{err}");

        // Absent include selects nothing extra.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\ndisable = false\n").unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert!(cfg.include.is_empty());
        assert!(!cfg.include_set.is_match("LICENSE"));
    }

    #[test]
    fn parse_gremlins_disable_allow_ban() {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[gremlins]\ndisable = true\nallow = [\"U+2019\"]\nban = [\"u+2011\"]\n",
        )
        .unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert!(cfg.disable);
        assert!(cfg.allow.contains('\u{2019}'));
        // Case-insensitive `u+` prefix accepted.
        assert!(cfg.ban.contains('\u{2011}'));
    }

    #[test]
    fn parse_gremlins_ban_range() {
        // The whole Cyrillic block, inclusive of both ends.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nban = [\"U+0400..U+04FF\"]\n").unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert!(cfg.ban.contains('\u{0400}'));
        assert!(cfg.ban.contains('\u{04FF}'));
        assert!(cfg.ban.contains('\u{0450}'));
        assert!(!cfg.ban.contains('\u{03FF}'));
        assert!(!cfg.ban.contains('\u{0500}'));
    }

    #[test]
    fn parse_gremlins_rejects_reversed_range_but_allows_range_singleton_overlap() {
        // Reversed bounds are still a hard error.
        let bad: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nban = [\"U+04FF..U+0400\"]\n").unwrap();
        assert!(parse(&bad).is_err());
        // A singleton in `allow` that falls inside a `ban` range is now VALID:
        // `allow` wins over `ban` at scan time, so config load must accept it
        // (this is the canonical "ban a block, allow-list exceptions" config).
        let overlap: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nallow = [\"U+0450\"]\nban = [\"U+0400..U+04FF\"]\n")
                .unwrap();
        let cfg = parse(&overlap).unwrap().unwrap();
        assert!(cfg.allow.contains('\u{0450}'));
        assert!(cfg.ban.contains('\u{0450}'));
    }

    #[test]
    fn parse_gremlins_rejects_bad_codepoint_but_allows_overlap() {
        // Not U+XXXX form.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nban = [\"2011\"]\n").unwrap();
        assert!(parse(&table).is_err());

        // Non-hex.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nallow = [\"U+ZZZZ\"]\n").unwrap();
        assert!(parse(&table).is_err());

        // A codepoint in both lists is accepted: `allow` wins at scan time,
        // so this is not a contradiction the parser should reject.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[gremlins]\nallow = [\"U+2011\"]\nban = [\"U+2011\"]\n").unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert!(cfg.allow.contains('\u{2011}'));
        assert!(cfg.ban.contains('\u{2011}'));
    }
}
