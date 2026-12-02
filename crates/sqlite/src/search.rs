//! Literal search in SQL: the predicates brokkr's stores build for substring
//! and commit-prefix matches, and the escaped `LIKE` patterns bound to them.
//! Terms are bound parameters; column names come from the caller's queries.
//!
//! `LIKE` treats `%` and `_` in the *pattern* as wildcards, so binding a user
//! term straight into `col LIKE ?||'%'` quietly widens the match: a uuid or
//! commit prefix containing `_` matched any character there, and `--command
//! tags_filter` matched `tags-filter`. Every pattern built here escapes `\`,
//! `%` and `_`, and every `LIKE ?N` bound to one is followed by
//! [`LIKE_ESCAPE`], or the escapes are themselves matched literally.
//!
//! `LIKE` keeps SQLite's ASCII case-insensitivity; [`Substring::Sensitive`]
//! uses `instr` for case-sensitive literal substrings.

/// The clause that must follow `LIKE ?N` whenever `?N` is bound to a pattern
/// from this module.
pub const LIKE_ESCAPE: &str = "ESCAPE '\\'";

fn escape(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for c in term.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Pattern matching any value that starts with `prefix`, literally. An
/// empty prefix is `%`, which matches every row.
pub fn prefix_pattern(prefix: &str) -> String {
    format!("{}%", escape(prefix))
}

/// Pattern matching any value that contains `term`, literally.
pub fn contains_pattern(term: &str) -> String {
    format!("%{}%", escape(term))
}

#[derive(Clone, Copy)]
pub enum Substring {
    /// A literal term, as used by `--grep`.
    Sensitive(usize),
    /// An escaped, wildcard-wrapped LIKE pattern, as used by `--command`.
    AsciiInsensitive(usize),
}

impl Substring {
    pub fn matches(self, value: &str) -> String {
        match self {
            Self::Sensitive(n) => format!("instr({value}, ?{n}) > 0"),
            Self::AsciiInsensitive(n) => format!("{value} LIKE ?{n} {LIKE_ESCAPE}"),
        }
    }

    pub fn argv(self, column: &str) -> String {
        let matches = self.matches("arg.value");
        format!("EXISTS (SELECT 1 FROM json_each({column}) AS arg WHERE {matches})")
    }

    /// A column that may hold JSON argv or historical joined text. A JSON
    /// string array is the format recognised by the history renderers too.
    pub fn argv_or_joined(self, column: &str) -> String {
        let argv = self.argv(column);
        let joined = self.matches(&format!("COALESCE({column}, '')"));
        format!(
            "(CASE WHEN COALESCE(json_valid({column}), 0) = 0 THEN {joined}
                   WHEN json_type({column}) <> 'array' THEN {joined}
                   WHEN EXISTS (SELECT 1 FROM json_each({column}) WHERE type <> 'text')
                       THEN {joined}
                   ELSE {argv} END)"
        )
    }
}

pub enum CommitPrefix {
    /// The parameter and stored object id are already lowercase.
    Full(usize),
    /// A forward LIKE pattern and the raw lowercase term. Historical rows
    /// may carry an abbreviation of the term, at least four digits wide.
    Legacy { pattern: usize, raw: usize },
}

impl CommitPrefix {
    pub fn matches(self, column: &str) -> String {
        match self {
            Self::Full(n) => format!("substr({column}, 1, length(?{n})) = ?{n}"),
            Self::Legacy { pattern, raw } => format!(
                "({column} LIKE ?{pattern} {LIKE_ESCAPE} \
                  OR (length({column}) >= 4 \
                      AND {column} NOT GLOB '*[^0-9a-fA-F]*' \
                      AND substr(?{raw}, 1, length({column})) = lower({column})))"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn matches(value: &str, pattern: &str) -> bool {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.query_row(
            &format!("SELECT ?1 LIKE ?2 {LIKE_ESCAPE}"),
            rusqlite::params![value, pattern],
            |r| r.get::<_, bool>(0),
        )
        .unwrap()
    }

    #[test]
    fn underscore_and_percent_are_literal() {
        assert!(matches("tags_filter", &contains_pattern("s_f")));
        assert!(
            !matches("tags-filter", &contains_pattern("s_f")),
            "_ must not be a wildcard"
        );
        assert!(matches("50%off", &prefix_pattern("50%")));
        assert!(
            !matches("500off", &prefix_pattern("50%")),
            "% must not be a wildcard"
        );
        assert!(
            matches("a\\b", &prefix_pattern("a\\")),
            "the escape char itself is literal"
        );
    }

    #[test]
    fn prefix_anchors_at_start() {
        assert!(matches("abc123", &prefix_pattern("abc")));
        assert!(!matches("xabc123", &prefix_pattern("abc")));
        assert!(matches("xabc123", &contains_pattern("abc")));
    }

    #[test]
    fn keeps_ascii_case_insensitivity() {
        assert!(matches("Tilegen", &contains_pattern("tilegen")));
    }
}
