//! SQL predicates for literal search across stored invocations and commits.
//! Terms are bound parameters. Column names come from the store's queries.

pub(crate) const LIKE_ESCAPE: &str = "ESCAPE '\\'";

#[derive(Clone, Copy)]
pub(crate) enum Substring {
    /// A literal term, as used by `--grep`.
    Sensitive(usize),
    /// An escaped, wildcard-wrapped LIKE pattern, as used by `--command`.
    AsciiInsensitive(usize),
}

impl Substring {
    pub(crate) fn matches(self, value: &str) -> String {
        match self {
            Self::Sensitive(n) => format!("instr({value}, ?{n}) > 0"),
            Self::AsciiInsensitive(n) => format!("{value} LIKE ?{n} {LIKE_ESCAPE}"),
        }
    }

    pub(crate) fn argv(self, column: &str) -> String {
        let matches = self.matches("arg.value");
        format!("EXISTS (SELECT 1 FROM json_each({column}) AS arg WHERE {matches})")
    }

    /// A column that may hold JSON argv or historical joined text. A JSON
    /// string array is the format recognised by the history renderers too.
    pub(crate) fn argv_or_joined(self, column: &str) -> String {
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

pub(crate) enum CommitPrefix {
    /// The parameter and stored object id are already lowercase.
    Full(usize),
    /// A forward LIKE pattern and the raw lowercase term. Historical rows
    /// may carry an abbreviation of the term, at least four digits wide.
    Legacy { pattern: usize, raw: usize },
}

impl CommitPrefix {
    pub(crate) fn matches(self, column: &str) -> String {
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
