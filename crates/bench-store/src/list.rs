//! The listing queries a reader asks of the store: which runs a filter
//! selects, in one total order, and each selected run with what the store
//! derived from it. Here rather than in the reader, so a results server
//! answers the same queries from the same SQL.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::StoreError;
use super::document::RunDocument;
use super::marks::{self, MarkView, Revision};
use brokkr_sqlite::search::{CommitPrefix, Substring};

/// The exact shape and ordered keys of a bound param.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParamMatch {
    Scalar(String),
    Collection(Vec<String>),
}

/// Which runs a listing selects. Every condition ANDs; an empty filter
/// selects every run of the project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFilter {
    /// The project the runs belong to; required, so one project's history
    /// never leaks into another's.
    pub project: String,
    /// The run uuid starts with this, ASCII case ignored.
    pub uuid_prefix: Option<String>,
    /// The full commit sha starts with this, ASCII case ignored.
    pub commit_prefix: Option<String>,
    /// The bench's resolved name (the end of its rename chain) contains this
    /// literally, ASCII case ignored.
    pub bench: Option<String>,
    /// A captured environment variable with exactly this value.
    pub env: Vec<(String, String)>,
    /// A bound param with exactly this shape and these ordered keys.
    pub params: Vec<(String, ParamMatch)>,
    /// Each term appears literally in the run's invocation: an element of
    /// brokkr's argv, an element of any child's argv, a child's environment
    /// addition or a captured variable as `NAME=VALUE`.
    pub grep: Vec<String>,
    /// No term appears anywhere in the invocation.
    pub grep_v: Vec<String>,
    /// Only runs with a result (outcome `completed`).
    pub with_result: bool,
    /// Only runs of a clean tree.
    pub clean: bool,
    /// Hidden runs (invalidated, or under a retired name) too; without it
    /// they are left out.
    pub hidden: bool,
    /// The run belongs to the `--rounds` invocation whose id starts with
    /// this, ASCII case ignored.
    pub invocation_prefix: Option<String>,
}

/// What a selection found, and the revision and marks it was made at: a
/// reader resolves every run it shows against `marks`, and pins a second
/// selection to `revision` so the two see one history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub uuids: Vec<String>,
    pub revision: Revision,
    pub marks: MarkView,
}

/// One stored run with what the store derived from it. A summary has
/// `children_loaded` false and leaves every iteration's `children` empty
/// regardless of which children ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredRun {
    pub doc: RunDocument,
    pub config_digest: String,
    pub pairing_key: String,
    /// The result's iteration; `None` unless the run completed.
    pub best_iteration: Option<usize>,
    pub children_loaded: bool,
}

impl StoredRun {
    /// The stored pairing key's algorithm, when brokkr recognizes its layout.
    pub fn pairing_algorithm(&self) -> Option<&'static str> {
        super::pairing::Key::decode(&self.pairing_key).algorithm()
    }

    pub fn pairing_class(&self) -> Option<(super::PairingClass, bool)> {
        super::pairing::Key::decode(&self.pairing_key).class()
    }

    pub fn pairing_description(&self) -> String {
        super::pairing::Key::decode(&self.pairing_key).describe()
    }
}

/// One `--grep` term's match: true when the term appears in any invocation
/// source. Binds one parameter, numbered `n`.
fn grep_expr(n: usize) -> String {
    let term = Substring::Sensitive(n);
    let brokkr = term.argv("runs.argv");
    let child = term.argv("c.argv");
    let env = term.matches("e.key || '=' || e.value");
    format!(
        "({brokkr}
          OR EXISTS (SELECT 1 FROM json_each(runs.captured_env) e WHERE {env})
          OR EXISTS (SELECT 1 FROM children c WHERE c.run_id = runs.id AND {child})
          OR EXISTS (SELECT 1 FROM children c, json_each(c.env) e
                     WHERE c.run_id = runs.id AND {env}))"
    )
}

/// The uuids `filter` selects at revision `at` (the current one when
/// `None`), newest first: by start time, then uuid, one total order whatever
/// order the runs were published in. The revision, the marks and the runs
/// are read in one snapshot.
pub(super) fn select(
    conn: &Connection,
    filter: &RunFilter,
    at: Option<Revision>,
) -> Result<Selection, StoreError> {
    // Select returns the complete UUID set for lookup counts and pairing.
    // The reader caps display and loads children only for the view it needs.
    // Omitted prefixes deliberately select across the project. Present
    // prefixes are literal strings, including those that match no identifier.
    // A deferred transaction: its first read fixes the snapshot every later
    // read here shares. Dropped, it rolls back, on every path.
    let tx = conn.unchecked_transaction()?;
    let revision = marks::pinned(&tx, at)?;
    let view = marks::view(&tx, &filter.project, revision.marks)?;
    let candidates = candidates(&tx, filter, revision.runs)?;
    drop(tx);
    let needle = filter.bench.as_ref().map(|b| b.to_ascii_lowercase());
    let uuids = candidates
        .into_iter()
        .filter(|(uuid, bench)| {
            needle
                .as_ref()
                .is_none_or(|n| view.name(bench).to_ascii_lowercase().contains(n.as_str()))
                && (filter.hidden || !view.hidden(uuid, bench))
        })
        .map(|(uuid, _)| uuid)
        .collect();
    Ok(Selection {
        uuids,
        revision,
        marks: view,
    })
}

/// The `(uuid, bench)` of every run up to row `through` the SQL clauses
/// select, in the total order; the bench name and visibility are judged by
/// the caller against the marks.
fn candidates(
    conn: &Connection,
    filter: &RunFilter,
    through: i64,
) -> Result<Vec<(String, String)>, StoreError> {
    let mut params: Vec<String> = vec![filter.project.clone(), through.to_string()];
    let mut clauses: Vec<String> = vec![
        "project = ?1".to_owned(),
        "id <= CAST(?2 AS INTEGER)".to_owned(),
    ];
    let bind = |params: &mut Vec<String>, value: String| {
        params.push(value);
        params.len()
    };
    if let Some(prefix) = &filter.uuid_prefix {
        let n = bind(&mut params, prefix.to_ascii_lowercase());
        clauses.push(format!("substr(uuid, 1, length(?{n})) = ?{n}"));
    }
    if let Some(prefix) = &filter.invocation_prefix {
        let n = bind(&mut params, prefix.to_ascii_lowercase());
        clauses.push(format!(
            "invocation IS NOT NULL AND substr(invocation, 1, length(?{n})) = ?{n}"
        ));
    }
    if let Some(prefix) = &filter.commit_prefix {
        let n = bind(&mut params, prefix.to_ascii_lowercase());
        clauses.push(CommitPrefix::Full(n).matches("git_commit"));
    }
    for (name, value) in &filter.env {
        let k = bind(&mut params, name.clone());
        let v = bind(&mut params, value.clone());
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM json_each(runs.captured_env) e
                     WHERE e.key = ?{k} AND e.type = 'text' AND e.value = ?{v})"
        ));
    }
    for (name, value) in &filter.params {
        let k = bind(&mut params, name.clone());
        let (many, keys) = match value {
            ParamMatch::Scalar(key) => (0, std::slice::from_ref(key)),
            ParamMatch::Collection(keys) => (1, keys.as_slice()),
        };
        // Both encoders emit compact JSON strings. The array preserves key
        // boundaries and order, including commas and empty keys.
        let v = bind(&mut params, serde_json::to_string(keys)?);
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM run_params p WHERE p.run_id = runs.id AND p.name = ?{k}
                     AND p.many = {many}
                     AND (SELECT json_group_array(v.key ORDER BY v.position)
                          FROM run_param_values v
                          WHERE v.run_id = p.run_id AND v.name = p.name) = ?{v})"
        ));
    }
    for term in &filter.grep {
        let n = bind(&mut params, term.clone());
        clauses.push(grep_expr(n));
    }
    for term in &filter.grep_v {
        let n = bind(&mut params, term.clone());
        clauses.push(format!("NOT {}", grep_expr(n)));
    }
    if filter.with_result {
        let completed = super::RunOutcome::Completed.columns().0;
        let n = bind(&mut params, completed.to_owned());
        clauses.push(format!("outcome = ?{n}"));
    }
    if filter.clean {
        clauses.push("dirty = 0".to_owned());
    }
    let sql = format!(
        "SELECT uuid, bench FROM runs WHERE {} ORDER BY started_unix_ms DESC, uuid DESC",
        clauses.join(" AND ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<Vec<(String, String)>, _>>()?;
    Ok(rows)
}

/// Whether the project has any stored run, whatever its outcome.
pub(super) fn has_runs(conn: &Connection, project: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE project = ?1)",
        [project],
        |row| row.get(0),
    )?)
}

/// Runs of projects other than `project` whose uuid starts with `prefix`,
/// as `(uuid, project)`, newest first.
pub(super) fn elsewhere(
    conn: &Connection,
    project: &str,
    prefix: &str,
) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT uuid, project FROM runs
         WHERE project <> ?1 AND substr(uuid, 1, length(?2)) = ?2
         ORDER BY started_unix_ms DESC, uuid DESC",
    )?;
    let rows = stmt
        .query_map([project, &prefix.to_ascii_lowercase()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}
