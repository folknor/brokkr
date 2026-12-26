//! An imported run's record as `--compare` reads it. The import copied whole
//! rows of the retired results database under `legacy`, so two such records
//! differ in every row's database ids, and a metric is a row named by its
//! `key`. The ids are set aside and counted, so they never take the place of
//! a measurement, and `legacy.kv` becomes a table by key.
//!
//! Everything here goes by the old schema's own columns at their own places.
//! A metric may well be named `id`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value as Json};

/// Each database id taken out of a record, by where it was.
type RowIds = BTreeMap<String, Json>;

fn take_from(row: &mut Json, at: &str, columns: &[&str], ids: &mut RowIds) {
    let Some(row) = row.as_object_mut() else {
        return;
    };
    for column in columns {
        if let Some(id) = row.remove(*column) {
            ids.insert(format!("{at}.{column}"), id);
        }
    }
}

/// [`take_from`] every row of `parent[table]`, then `each` on the row.
fn take_rows(
    parent: &mut Map<String, Json>,
    at: &str,
    table: &str,
    columns: &[&str],
    ids: &mut RowIds,
    each: impl Fn(&mut Map<String, Json>, &str, &mut RowIds),
) {
    let Some(rows) = parent.get_mut(table).and_then(Json::as_array_mut) else {
        return;
    };
    for (i, row) in rows.iter_mut().enumerate() {
        let at = format!("{at}.{table}[{i}]");
        take_from(row, &at, columns, ids);
        if let Some(row) = row.as_object_mut() {
            each(row, &at, ids);
        }
    }
}

fn take_ids(legacy: &mut Map<String, Json>) -> RowIds {
    let mut ids = RowIds::new();
    let none = |_: &mut Map<String, Json>, _: &str, _: &mut RowIds| {};
    if let Some(row) = legacy.get_mut("row") {
        take_from(row, "row", &["id"], &mut ids);
    }
    for table in ["kv", "distribution", "iterations"] {
        take_rows(legacy, "", table, &["run_id"], &mut ids, none);
    }
    let Some(hotpath) = legacy.get_mut("hotpath").and_then(Json::as_object_mut) else {
        return ids;
    };
    for (table, metrics, parent) in [
        (
            "hotpath_functions",
            &["hotpath_function_metrics", "hotpath_function_percentiles"][..],
            "function_id",
        ),
        (
            "hotpath_threads",
            &["hotpath_thread_metrics"][..],
            "thread_id",
        ),
    ] {
        let each = |row: &mut Map<String, Json>, at: &str, ids: &mut RowIds| {
            for metric in metrics {
                take_rows(row, at, metric, &[parent], ids, none);
            }
        };
        take_rows(hotpath, "", table, &["id", "run_id"], &mut ids, each);
    }
    ids
}

/// Whether every row of `legacy.kv` has a string `key` of its own, as the old
/// table's primary key had it. A record without the list has no row to doubt.
fn keyed(legacy: &Map<String, Json>) -> bool {
    let Some(kv) = legacy.get("kv") else {
        return true;
    };
    let mut seen = BTreeSet::new();
    kv.as_array().is_some_and(|rows| {
        rows.iter()
            .all(|row| row["key"].as_str().is_some_and(|key| seen.insert(key)))
    })
}

/// `legacy.kv`'s rows as a table by their `key`. The old table gave them no
/// order, so none is kept.
fn by_key(legacy: &mut Map<String, Json>) {
    let Some(kv) = legacy.get_mut("kv") else {
        return;
    };
    let Json::Array(rows) = kv.take() else {
        return;
    };
    let named = rows.into_iter().filter_map(|mut row| {
        let Json::String(key) = row.as_object_mut()?.remove("key")? else {
            return None;
        };
        Some((key, row))
    });
    *kv = Json::Object(named.collect());
}

/// Rewrite the records of a pair, `None` for a side no import made, and
/// return at how many places the old database's row ids differ.
pub(super) fn prepare(sides: [Option<&mut Map<String, Json>>; 2]) -> usize {
    let mut legacy = sides.map(|record| record?.get_mut("legacy")?.as_object_mut());
    let [a, b] = legacy.each_mut().map(|side| {
        side.as_mut()
            .map(|legacy| take_ids(legacy))
            .unwrap_or_default()
    });
    // Both sides or neither, since a table and a list have no common paths.
    if legacy.iter().flatten().all(|legacy| keyed(legacy)) {
        legacy.into_iter().flatten().for_each(by_key);
    }

    let places: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    places
        .into_iter()
        .filter(|at| a.get(*at) != b.get(*at))
        .count()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use serde_json::json;

    fn map(value: &Json) -> Map<String, Json> {
        value.as_object().unwrap().clone()
    }

    /// Only the known id columns are ids, whatever a metric is named.
    #[test]
    fn ids_are_set_aside_by_their_place_and_metrics_go_by_key() {
        let legacy = |id: i64, nodes: i64, reversed: bool| {
            let mut kv = vec![
                json!({"key": "id", "run_id": id, "value_int": 7}),
                json!({"key": "nodes", "run_id": id, "value_int": nodes}),
            ];
            if reversed {
                kv.reverse();
            }
            map(&json!({"legacy": {
                "row": {"id": id, "mode": "bench"},
                "kv": kv,
                "iterations": [{"run_id": id, "run_idx": 0}],
                "hotpath": {"hotpath_functions": [{"id": id, "run_id": id, "name": "f",
                    "hotpath_function_metrics": [{"function_id": id, "metric": "avg"}]}]},
            }}))
        };
        let (mut a, mut b) = (legacy(1, 100, false), legacy(2, 90, true));
        assert_eq!(prepare([Some(&mut a), Some(&mut b)]), 7);
        assert_eq!(
            a["legacy"]["kv"],
            json!({"id": {"value_int": 7}, "nodes": {"value_int": 100}})
        );
        assert_eq!(b["legacy"]["kv"]["nodes"], json!({"value_int": 90}));
        assert_eq!(a["legacy"]["row"], json!({"mode": "bench"}));
        assert_eq!(a["legacy"]["hotpath"], b["legacy"]["hotpath"]);
        assert_eq!(a["legacy"]["iterations"], json!([{"run_idx": 0}]));

        // One imported side alone: every id is on one side only.
        let (mut a, mut b) = (legacy(1, 100, false), legacy(2, 90, false));
        assert_eq!(prepare([Some(&mut a), None]), 7);
        assert!(a["legacy"]["kv"].is_object());
        assert_eq!(prepare([None, Some(&mut b)]), 7);
    }

    #[test]
    fn rows_without_a_key_of_their_own_keep_both_sides_lists() {
        let rows = |kv: Json| map(&json!({ "legacy": { "kv": kv } }));
        for doubted in [
            json!([{"key": "nodes"}, {"key": "nodes"}]),
            json!([{"value_int": 1}]),
            json!([{"key": 7}]),
            json!([7]),
            json!("nodes"),
        ] {
            let mut a = rows(doubted.clone());
            let mut b = rows(json!([{"key": "nodes"}]));
            assert_eq!(prepare([Some(&mut a), Some(&mut b)]), 0);
            assert_eq!(a["legacy"]["kv"], doubted);
            assert_eq!(b["legacy"]["kv"], json!([{"key": "nodes"}]));
        }
    }
}
