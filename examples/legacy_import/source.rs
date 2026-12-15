//! Reading the staged legacy stores, whatever schema version each is at:
//! every query takes the columns and tables a file actually has.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use brokkr_bench_store::{Record, Sample, SinkEnd};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value};

pub type Row = Map<String, Value>;

/// One staged file: `research/HOST/PROJECT/NAME.db`.
pub struct Staged {
    pub host: String,
    pub project: String,
    pub version: i64,
    pub conn: Connection,
}

impl Staged {
    pub fn open(path: &Path, host: &str, project: &str) -> Result<Self, String> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        let version = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self {
            host: host.to_owned(),
            project: project.to_owned(),
            version,
            conn,
        })
    }

    pub fn label(&self) -> String {
        format!("{}/{}", self.host, self.project)
    }

    pub fn has_table(&self, name: &str) -> bool {
        self.conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [name],
                |r| r.get::<_, i64>(0),
            )
            .is_ok_and(|n| n > 0)
    }

    /// Every row a query returns, as column name to JSON value.
    pub fn rows(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Row>, String> {
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| format!("{}: {e}: {sql}", self.label()))?;
        let names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
        let mut query = stmt
            .query(params)
            .map_err(|e| format!("{}: {e}", self.label()))?;
        let mut out = Vec::new();
        while let Some(row) = query.next().map_err(|e| format!("{}: {e}", self.label()))? {
            let mut map = Map::new();
            for (idx, name) in names.iter().enumerate() {
                let value = row.get_ref(idx).map_err(|e| e.to_string())?;
                map.insert(name.clone(), json(value));
            }
            out.push(map);
        }
        Ok(out)
    }
}

fn json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => i.into(),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(format!("blob of {} bytes", b.len())),
    }
}

pub fn text(row: &Row, key: &str) -> Option<String> {
    match row.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn int(row: &Row, key: &str) -> Option<i64> {
    match row.get(key)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Every `research/HOST/PROJECT/NAME` present.
pub fn staged_files(research: &Path, name: &str) -> Vec<(PathBuf, String, String)> {
    let mut out = Vec::new();
    let Ok(hosts) = std::fs::read_dir(research) else {
        return out;
    };
    let mut hosts: Vec<_> = hosts.filter_map(Result::ok).map(|e| e.path()).collect();
    hosts.sort();
    for host in hosts.into_iter().filter(|p| p.is_dir()) {
        let Ok(projects) = std::fs::read_dir(&host) else {
            continue;
        };
        let mut projects: Vec<_> = projects.filter_map(Result::ok).map(|e| e.path()).collect();
        projects.sort();
        for project in projects {
            let file = project.join(name);
            if file.is_file() {
                out.push((
                    file,
                    host.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    project
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                ));
            }
        }
    }
    out
}

/// A results.db run and what hangs off it.
pub struct ResultRun {
    pub row: Row,
    pub kv: Vec<Row>,
    pub distribution: Vec<Row>,
    pub iterations: Vec<Row>,
    pub hotpath: Value,
}

pub fn result_run(file: &Staged, row: Row) -> Result<ResultRun, String> {
    let id = int(&row, "id").ok_or("a runs row without an id")?;
    let table = |name: &str| -> Result<Vec<Row>, String> {
        if file.has_table(name) {
            file.rows(&format!("SELECT * FROM {name} WHERE run_id = ?1"), [id])
        } else {
            Ok(Vec::new())
        }
    };
    let kv = table("run_kv")?;
    let distribution = table("run_distribution")?;
    let mut iterations = table("run_iterations")?;
    iterations.sort_by_key(|r| int(r, "run_idx"));
    let mut hotpath = Map::new();
    for (name, child, key) in [
        (
            "hotpath_functions",
            ["hotpath_function_metrics", "hotpath_function_percentiles"],
            "function_id",
        ),
        (
            "hotpath_threads",
            ["hotpath_thread_metrics", ""],
            "thread_id",
        ),
    ] {
        let mut parents = table(name)?;
        parents.sort_by_key(|r| (int(r, "ordinal"), int(r, "id")));
        for parent in &mut parents {
            let Some(pid) = int(parent, "id") else {
                continue;
            };
            for sub in child.iter().filter(|s| !s.is_empty() && file.has_table(s)) {
                let rows = file.rows(&format!("SELECT * FROM {sub} WHERE {key} = ?1"), [pid])?;
                if !rows.is_empty() {
                    parent.insert(
                        (*sub).to_owned(),
                        Value::Array(rows.into_iter().map(Value::Object).collect()),
                    );
                }
            }
        }
        if !parents.is_empty() {
            hotpath.insert(
                name.to_owned(),
                Value::Array(parents.into_iter().map(Value::Object).collect()),
            );
        }
    }
    Ok(ResultRun {
        row,
        kv,
        distribution,
        iterations,
        hotpath: Value::Object(hotpath),
    })
}

/// One sidecar capture session: its meta row and each run index's evidence.
pub struct Capture {
    pub meta: Option<Row>,
    pub runs: BTreeMap<i64, RunEvidence>,
}

pub struct RunEvidence {
    pub samples: Vec<Sample>,
    /// In arrival order as far as the source can say: by `record_idx`
    /// where every record has one, else by stamp.
    pub records: Vec<Record>,
    pub call_ids: BTreeSet<String>,
    pub calls: Vec<Row>,
    pub summary: Option<Row>,
}

const SIDECAR_TABLES: [&str; 7] = [
    "sidecar_samples",
    "sidecar_markers",
    "sidecar_counters",
    "sidecar_sink_records",
    "sidecar_calls",
    "sidecar_summary",
    "sidecar_meta",
];

/// Every capture uuid a sidecar file holds evidence for, with its sample
/// count, so the copy with the most evidence can be chosen.
pub fn capture_index(file: &Staged) -> Result<HashMap<String, i64>, String> {
    let mut out: HashMap<String, i64> = HashMap::new();
    for table in SIDECAR_TABLES.iter().filter(|t| file.has_table(t)) {
        for row in file.rows(&format!("SELECT DISTINCT result_uuid FROM {table}"), [])? {
            if let Some(uuid) = text(&row, "result_uuid") {
                out.entry(uuid).or_insert(0);
            }
        }
    }
    if file.has_table("sidecar_samples") {
        for row in file.rows(
            "SELECT result_uuid, count(*) AS n FROM sidecar_samples GROUP BY result_uuid",
            [],
        )? {
            if let (Some(uuid), Some(n)) = (text(&row, "result_uuid"), int(&row, "n")) {
                out.insert(uuid, n);
            }
        }
    }
    Ok(out)
}

pub fn capture(file: &Staged, uuid: &str) -> Result<Capture, String> {
    let meta = if file.has_table("sidecar_meta") {
        file.rows("SELECT * FROM sidecar_meta WHERE result_uuid = ?1", [uuid])?
            .into_iter()
            .next()
    } else {
        None
    };
    let mut runs: BTreeMap<i64, RunEvidence> = BTreeMap::new();
    let by_run = |table: &str, order: &str| -> Result<Vec<Row>, String> {
        if file.has_table(table) {
            file.rows(
                &format!("SELECT * FROM {table} WHERE result_uuid = ?1 ORDER BY run_idx, {order}"),
                [uuid],
            )
        } else {
            Ok(Vec::new())
        }
    };

    for row in by_run("sidecar_samples", "sample_idx")? {
        let idx = int(&row, "run_idx").unwrap_or(0);
        let mut map = Map::new();
        for column in Sample::COLUMNS {
            map.insert((*column).to_owned(), int(&row, column).unwrap_or(0).into());
        }
        let sample: Sample =
            serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())?;
        evidence(&mut runs, idx).samples.push(sample);
    }

    // (run, record_idx, stamp, ordinal, record)
    let mut tagged: Vec<(i64, Option<i64>, i64, usize, Record)> = Vec::new();
    for row in by_run("sidecar_markers", "marker_idx")? {
        let Some(name) = text(&row, "name") else {
            continue;
        };
        tagged.push((
            int(&row, "run_idx").unwrap_or(0),
            int(&row, "record_idx"),
            int(&row, "timestamp_us").unwrap_or(0),
            tagged.len(),
            Record::Marker {
                timestamp_us: int(&row, "timestamp_us").unwrap_or(0),
                call: text(&row, "call_id"),
                name,
            },
        ));
    }
    for row in by_run("sidecar_counters", "timestamp_us")? {
        let (Some(name), Some(value)) = (text(&row, "name"), int(&row, "value")) else {
            continue;
        };
        tagged.push((
            int(&row, "run_idx").unwrap_or(0),
            int(&row, "record_idx"),
            int(&row, "timestamp_us").unwrap_or(0),
            tagged.len(),
            Record::Counter {
                timestamp_us: int(&row, "timestamp_us").unwrap_or(0),
                call: text(&row, "call_id"),
                name,
                value,
            },
        ));
    }
    for row in by_run("sidecar_sink_records", "record_idx")? {
        let stamp = int(&row, "timestamp_us").unwrap_or(0);
        let Some(call) = text(&row, "call_id") else {
            continue;
        };
        let record = match text(&row, "kind").as_deref() {
            Some("sealing") => {
                let (Some(name), Some(value)) = (text(&row, "name"), int(&row, "value")) else {
                    continue;
                };
                Record::Sealing {
                    timestamp_us: stamp,
                    call,
                    name,
                    value,
                }
            }
            Some("terminal") => {
                let end = match text(&row, "end_state").as_deref() {
                    Some("sealed") => SinkEnd::Sealed,
                    Some("failed") => SinkEnd::Failed,
                    _ => continue,
                };
                Record::Terminal {
                    timestamp_us: stamp,
                    call,
                    end,
                    drops: text(&row, "drops")
                        .and_then(|d| d.parse().ok())
                        .unwrap_or(0),
                }
            }
            _ => continue,
        };
        tagged.push((
            int(&row, "run_idx").unwrap_or(0),
            int(&row, "record_idx"),
            stamp,
            tagged.len(),
            record,
        ));
    }
    let every_indexed = tagged.iter().all(|t| t.1.is_some());
    if every_indexed {
        tagged.sort_by_key(|t| (t.0, t.1, t.3));
    } else {
        tagged.sort_by_key(|t| (t.0, t.2, t.3));
    }
    for (idx, _, _, _, record) in tagged {
        let run = evidence(&mut runs, idx);
        if let Some(call) = record_call(&record) {
            run.call_ids.insert(call.to_owned());
        }
        run.records.push(record);
    }

    for row in by_run("sidecar_calls", "call_id")? {
        let run = evidence(&mut runs, int(&row, "run_idx").unwrap_or(0));
        if let Some(call) = text(&row, "call_id") {
            run.call_ids.insert(call);
        }
        run.calls.push(row);
    }
    for row in by_run("sidecar_summary", "run_idx")? {
        let idx = int(&row, "run_idx").unwrap_or(0);
        evidence(&mut runs, idx).summary = Some(row);
    }
    Ok(Capture { meta, runs })
}

fn evidence(runs: &mut BTreeMap<i64, RunEvidence>, idx: i64) -> &mut RunEvidence {
    runs.entry(idx).or_insert_with(|| RunEvidence {
        samples: Vec::new(),
        records: Vec::new(),
        call_ids: BTreeSet::new(),
        calls: Vec::new(),
        summary: None,
    })
}

pub fn record_call(record: &Record) -> Option<&str> {
    match record {
        Record::Marker { call, .. } | Record::Counter { call, .. } => call.as_deref(),
        Record::Sealing { call, .. } | Record::Terminal { call, .. } => Some(call),
    }
}
