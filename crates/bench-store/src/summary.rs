//! What a listing, a comparison's candidates and an invocation's cells show
//! of a run: a projection of the stored rows, never a document. It leaves
//! out the two texts the store keeps once and every whole read copies, the
//! config and the plan, and all per-child evidence, so its size does not
//! follow what a run captured. A field a view needs is added here rather
//! than read from a whole run.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::StoreError;
use super::document::{BoundParam, Build, PairingClass, RunOutcome, imported};
use super::pairing;
use super::read::{BuildColumns, json, load_params, unreadable};
use super::schedule::{Phase, Placed, Slot};

/// The most runs one read summarizes, so a request's work is bounded by runs.
pub const SUMMARY_RUNS: usize = 256;

/// The encoded size of the answer a read keeps within. A run past it by
/// itself is still answered, alone: a verdict or a failure reason has no bound
/// of its own.
const SUMMARY_BYTES: usize = 8 << 20;

/// One stored run without its evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSummary {
    pub uuid: String,
    pub project: String,
    pub bench: String,
    pub checkout: String,
    pub hostname: String,
    pub commit: String,
    pub dirty: bool,
    /// Whether an imported run's commit resolved, from the first iteration
    /// record that says so, whatever the outcome; `None` when none does, and
    /// for every other run.
    pub commit_resolved: Option<bool>,
    pub started_unix_ms: i64,
    pub brokkr_version: String,
    pub captured_env: BTreeMap<String, String>,
    pub build: Build,
    pub params: BTreeMap<String, BoundParam>,
    pub outcome: RunOutcome,
    pub pairing_key: String,
    /// The procedure of the first iteration that recorded a managed reset.
    pub reset: Option<String>,
    /// `None` unless the run completed.
    pub result: Option<RunResult>,
    pub scheduled: Option<Scheduled>,
}

/// A completed run's result, read from its fastest iteration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunResult {
    /// The measured child's result wall when the iteration marked one, up to
    /// its stop marker if it recorded that, else the block's.
    pub wall_us: i64,
    pub verdict: Option<String>,
    /// The `record.kv` entry the read asked for; `None` when it asked for
    /// none, which is not the same as a run that recorded none.
    pub metric: Option<Metric>,
}

/// What a result's `record.kv` holds under one name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Metric {
    Missing,
    NonNumeric,
    Number(serde_json::Number),
}

/// A run's place in its `--rounds` invocation, the plan by reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scheduled {
    pub invocation: String,
    /// The store's own number for the plan's text. Runs that share it have
    /// one plan. Runs that don't may still have equal plans, since a text is
    /// one spelling of a plan: compare those decoded.
    pub plan: i64,
    pub slot: Slot,
    pub phase: Phase,
}

impl RunSummary {
    /// The stored pairing key's algorithm, when brokkr recognizes its layout.
    pub fn pairing_algorithm(&self) -> Option<&'static str> {
        pairing::Key::decode(&self.pairing_key).algorithm()
    }

    pub fn pairing_class(&self) -> Option<(PairingClass, bool)> {
        pairing::Key::decode(&self.pairing_key).class()
    }

    /// How the stopped walls in the run's result were ended, when its key
    /// records it.
    pub fn stop_procedure(&self) -> Option<String> {
        pairing::Key::decode(&self.pairing_key)
            .stop()
            .map(str::to_owned)
    }

    pub fn pairing_description(&self) -> String {
        pairing::Key::decode(&self.pairing_key).describe()
    }
}

/// The summaries of a leading part of `uuids`, in that order: every one of
/// them unless the read reaches one of its bounds or a uuid the store does
/// not hold. Empty only when the first is unknown, so a reader that asks
/// again from where the answer ended always gets on or learns what vanished.
pub(super) fn summaries(
    conn: &Connection,
    uuids: &[String],
    metric: Option<&str>,
) -> Result<Vec<RunSummary>, StoreError> {
    within(conn, uuids, metric, SUMMARY_BYTES)
}

fn within(
    conn: &Connection,
    uuids: &[String],
    metric: Option<&str>,
    budget: usize,
) -> Result<Vec<RunSummary>, StoreError> {
    // What encloses the runs in the answer, then a separator for each.
    let mut held = r#"{"summaries":[]}"#.len();
    let mut out = Vec::new();
    for uuid in uuids.iter().take(SUMMARY_RUNS) {
        let Some(summary) = load(conn, uuid, metric)? else {
            break;
        };
        // Judged before it is admitted, so one large run never travels with
        // the runs before it.
        held = held.saturating_add(serde_json::to_vec(&summary)?.len() + 1);
        if held > budget && !out.is_empty() {
            break;
        }
        out.push(summary);
        // The next could not be admitted, so it is not read either.
        if held >= budget {
            break;
        }
    }
    Ok(out)
}

fn load(
    conn: &Connection,
    uuid: &str,
    metric: Option<&str>,
) -> Result<Option<RunSummary>, StoreError> {
    // `->` answers JSON text for every type, where `json_extract` would turn
    // a wide unsigned integer into a float and a boolean into an integer.
    let sql = format!(
        "SELECT r.id, r.project, r.bench, r.checkout, r.hostname, r.git_commit, r.dirty,
                r.started_unix_ms, r.brokkr_version, r.captured_env, r.outcome, r.failure,
                r.pairing_key, r.best_iteration IS NOT NULL, r.schedule, r.plan,
                best.idx IS NOT NULL, best.verdict,
                COALESCE((SELECT COALESCE(c.stop_wall_us, c.wall_us) FROM children c
                          WHERE c.run_id = r.id AND c.iteration = r.best_iteration
                                AND c.measured = 1
                          ORDER BY c.idx LIMIT 1), best.wall_us),
                CASE WHEN ?2 THEN best.record -> '$.kv' END,
                (SELECT json_extract(i.reset, '$.procedure') FROM iterations i
                 WHERE i.run_id = r.id AND i.reset IS NOT NULL ORDER BY i.idx LIMIT 1),
                {}
         FROM runs r LEFT JOIN iterations best
              ON best.run_id = r.id AND best.idx = r.best_iteration
         WHERE r.uuid = ?1",
        BuildColumns::SQL
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(rusqlite::params![uuid, metric.is_some()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let outcome = RunOutcome::from_columns(&row.get::<_, String>(10)?, row.get(11)?)
        .ok_or_else(|| unreadable("run outcome"))?;
    let result = if row.get(13)? {
        // The two together: the iteration's row, and a wall in it.
        let (true, Some(wall_us)) = (row.get(16)?, row.get(18)?) else {
            return Err(unreadable("best iteration"));
        };
        let kv: Option<String> = row.get(19)?;
        Some(RunResult {
            wall_us,
            verdict: row.get(17)?,
            metric: metric.map(|name| entry(kv.as_deref(), name)).transpose()?,
        })
    } else {
        None
    };
    let scheduled = match row.get::<_, Option<String>>(14)? {
        None => None,
        Some(schedule) => {
            let placed: Placed = json(&schedule)?;
            Some(Scheduled {
                invocation: placed.invocation,
                plan: row
                    .get::<_, Option<i64>>(15)?
                    .ok_or_else(|| unreadable("run plan"))?,
                slot: placed.slot,
                phase: placed.phase,
            })
        }
    };
    let run_id: i64 = row.get(0)?;
    let brokkr_version: String = row.get(8)?;
    Ok(Some(RunSummary {
        uuid: uuid.to_owned(),
        project: row.get(1)?,
        bench: row.get(2)?,
        checkout: row.get(3)?,
        hostname: row.get(4)?,
        commit: row.get(5)?,
        dirty: row.get(6)?,
        commit_resolved: if imported(&brokkr_version) {
            commit_resolved(conn, run_id)?
        } else {
            None
        },
        started_unix_ms: row.get(7)?,
        brokkr_version,
        captured_env: json(&row.get::<_, String>(9)?)?,
        build: BuildColumns::read(row, 21)?.decode()?,
        params: load_params(conn, run_id)?,
        outcome,
        pairing_key: row.get(12)?,
        reset: row.get(20)?,
        result,
        scheduled,
    }))
}

/// Read apart, since it takes parsing the records of every iteration.
fn commit_resolved(conn: &Connection, run_id: i64) -> Result<Option<bool>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT json_extract(record, '$.legacy.commit_resolved') FROM iterations
         WHERE run_id = ?1
               AND json_type(record, '$.legacy.commit_resolved') IN ('true', 'false')
         ORDER BY idx LIMIT 1",
    )?;
    Ok(stmt.query_row([run_id], |row| row.get(0)).optional()?)
}

/// What `kv`, the record's entry of that name as JSON, holds under `name`,
/// one literal key.
fn entry(kv: Option<&str>, name: &str) -> Result<Metric, StoreError> {
    let Some(kv) = kv else {
        return Ok(Metric::Missing);
    };
    let kv: serde_json::Value = json(kv)?;
    Ok(match kv.get(name) {
        None => Metric::Missing,
        Some(serde_json::Value::Number(number)) => Metric::Number(number.clone()),
        Some(_) => Metric::NonNumeric,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::{Store, store_tests::document};

    /// A read stops before the run that would pass the size it may hold,
    /// answers that run alone when it is asked first, and takes no more runs
    /// than its count.
    #[test]
    fn a_read_stops_at_its_size_and_its_count() {
        let path = crate::SCRATCH
            .dir("bench_store", "summary_bounds")
            .join("bench.db");
        let mut store = Store::open(&path).unwrap();
        let mut uuids = Vec::new();
        for (tail, reason) in [(1, 10), (2, 10), (3, 50_000), (4, 10)] {
            let mut doc = document(&format!("{tail:032x}"));
            doc.outcome = RunOutcome::Failed {
                reason: "x".repeat(reason),
            };
            store.publish(&doc).unwrap();
            uuids.push(doc.uuid);
        }
        let read = |uuids: &[String]| {
            let runs = within(&store.conn, uuids, None, 20_000).unwrap();
            runs.into_iter().map(|run| run.uuid).collect::<Vec<_>>()
        };
        assert_eq!(read(&uuids), uuids[..2]);
        assert_eq!(read(&uuids[2..]), uuids[2..3]);
        assert_eq!(read(&uuids[3..]), uuids[3..]);
        // The bound is the answer as it is sent.
        let two = store.summaries(&uuids[..2], None).unwrap();
        let sent = serde_json::to_vec(&crate::wire::Answer::Summaries(two)).unwrap();
        let count = |budget| {
            within(&store.conn, &uuids[..2], None, budget)
                .unwrap()
                .len()
        };
        assert_eq!((count(sent.len() + 1), count(sent.len() - 1)), (2, 1));
        let many = vec![uuids[0].clone(); SUMMARY_RUNS + 1];
        let runs = within(&store.conn, &many, None, usize::MAX).unwrap();
        assert_eq!(runs.len(), SUMMARY_RUNS);
    }
}
