//! Loading a stored run back into the document it was published as.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::StoreError;
use super::document::{
    BoundParam, Build, CacheFile, CacheMode, CachePreparation, CaptureOutcome, Child,
    ChildBootInterval, ChildEnding, Clock, Conditions, Delivery, DeviceCounters, Evidence,
    Executable, ExecutableIdentity, HostTrace, HotpathCapture, Iteration, IterationOutcome, Loss,
    Measurement, ParamValue, Reading, Record, Reset, ResolvedBuild, RunDocument, RunOutcome,
    Sample, SinkEnd, StderrCapture, StderrTail,
};
use super::list::StoredRun;
use super::schedule::Plan;
use super::sql_codec::StopFields;

pub(super) fn unreadable(what: &str) -> StoreError {
    StoreError::Failed(format!("stored {what} does not read back"))
}

pub(super) fn json<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    Ok(serde_json::from_str(text)?)
}

fn index(value: i64) -> Result<usize, StoreError> {
    usize::try_from(value).map_err(|_| unreadable("index"))
}

/// The run stored under `uuid`, or `None`.
pub(super) fn load(conn: &Connection, uuid: &str) -> Result<Option<RunDocument>, StoreError> {
    Ok(load_run(conn, uuid)?.map(|run| run.doc))
}

/// The run stored under `uuid` whole, with what the store derived from it.
pub(super) fn load_run(conn: &Connection, uuid: &str) -> Result<Option<StoredRun>, StoreError> {
    let sql = format!(
        "SELECT r.id, r.format, r.project, r.bench, r.checkout, r.hostname, r.git_commit,
                r.dirty, r.subject, r.started_unix_ms, r.brokkr_version, r.argv, r.kernel,
                r.cpu_governor, r.avail_memory_mb, r.captured_env, c.text,
                r.iterations_requested, r.outcome, r.failure, r.config_digest, r.pairing_key,
                r.best_iteration, r.measurement, r.alloc, r.previous_command,
                r.fstrim_timer_unix_ms, r.schedule, p.text, {}
         FROM runs r JOIN configs c ON c.digest = r.config_digest
         LEFT JOIN plans p ON p.id = r.plan
         WHERE r.uuid = ?1",
        BuildColumns::SQL
    );
    let Some((run_id, columns, derived)) = conn
        .query_row(&sql, [uuid], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                run_columns(row)?,
                (
                    row.get::<_, String>(20)?,
                    row.get::<_, String>(21)?,
                    row.get::<_, Option<i64>>(22)?,
                ),
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let RunColumns {
        mut doc,
        json: cols,
        build,
    } = columns.ok_or_else(|| unreadable("run outcome"))?;
    doc.uuid = uuid.to_owned();
    doc.measurement = Measurement::from_columns(&cols.measurement, cols.alloc)
        .ok_or_else(|| unreadable("run measurement"))?;
    doc.argv = json(&cols.argv)?;
    doc.conditions.captured_env = json(&cols.captured_env)?;
    doc.build = build.decode()?;
    doc.conditions.previous_command = cols.previous_command.as_deref().map(json).transpose()?;
    doc.schedule = cols
        .schedule
        .as_deref()
        .map(|schedule| super::schedule::from_stored(schedule, cols.plan.as_deref()))
        .transpose()
        .map_err(|why| unreadable(&format!("run schedule: {why}")))?;
    doc.params = load_params(conn, run_id)?;
    doc.iterations = load_iterations(conn, run_id)?;
    let (config_digest, pairing_key, best) = derived;
    let best_iteration = best.map(index).transpose()?;
    // Readers use this index to select evidence directly. The remote
    // reader applies the same bound before handing a run to those callers.
    if best_iteration.is_some_and(|best| best >= doc.iterations.len()) {
        return Err(unreadable("best iteration"));
    }
    Ok(Some(StoredRun {
        doc,
        config_digest,
        pairing_key,
        best_iteration,
    }))
}

/// The plan `runs.plan` names, or `None`.
pub(super) fn load_plan(conn: &Connection, id: i64) -> Result<Option<Plan>, StoreError> {
    conn.query_row("SELECT text FROM plans WHERE id = ?1", [id], |row| {
        row.get::<_, String>(0)
    })
    .optional()?
    .map(|text| super::schedule::plan_from_stored(&text))
    .transpose()
    .map_err(|why| unreadable(&format!("plan: {why}")))
}

/// A run row's build, shared by the whole read and the summary.
pub(super) struct BuildColumns {
    target: Option<String>,
    profile: String,
    features: String,
    default_features: bool,
    resolved_bin: Option<String>,
    resolved_features: Option<String>,
    artifact: Option<String>,
    lfs_pointers: Option<String>,
    lockfile: Option<String>,
    rustflags: Option<String>,
}

impl BuildColumns {
    /// The columns of `runs r`, in the order [`Self::read`] takes them.
    pub(super) const SQL: &str = "r.target, r.profile, r.features, r.default_features, \
         r.resolved_bin, r.resolved_features, r.artifact, r.lfs_pointers, r.lockfile, r.rustflags";

    /// The columns starting at `first`.
    pub(super) fn read(row: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            target: row.get(first)?,
            profile: row.get(first + 1)?,
            features: row.get(first + 2)?,
            default_features: row.get(first + 3)?,
            resolved_bin: row.get(first + 4)?,
            resolved_features: row.get(first + 5)?,
            artifact: row.get(first + 6)?,
            lfs_pointers: row.get(first + 7)?,
            lockfile: row.get(first + 8)?,
            rustflags: row.get(first + 9)?,
        })
    }

    pub(super) fn decode(self) -> Result<Build, StoreError> {
        Ok(Build {
            target: self.target,
            profile: self.profile,
            features: json(&self.features)?,
            default_features: self.default_features,
            resolved: match (self.resolved_bin, self.resolved_features) {
                (Some(bin), Some(features)) => Some(ResolvedBuild {
                    bin,
                    features: json(&features)?,
                }),
                (None, None) => None,
                _ => return Err(unreadable("resolved build")),
            },
            artifact: self.artifact,
            lfs_pointers: self.lfs_pointers.as_deref().map(json).transpose()?,
            lockfile: self.lockfile.as_deref().map(json).transpose()?,
            rustflags: self.rustflags.as_deref().map(json).transpose()?,
        })
    }
}

/// The JSON-encoded and paired columns of a run row, decoded after the row
/// closure, which cannot return a [`StoreError`].
struct RunJson {
    argv: String,
    captured_env: String,
    measurement: String,
    alloc: bool,
    previous_command: Option<String>,
    schedule: Option<String>,
    plan: Option<String>,
}

struct RunColumns {
    doc: RunDocument,
    json: RunJson,
    build: BuildColumns,
}

/// The run row, its JSON columns left for [`load_run`] to decode; `None` for
/// an outcome and failure that do not agree.
fn run_columns(row: &Row<'_>) -> rusqlite::Result<Option<RunColumns>> {
    let Some(outcome) = RunOutcome::from_columns(&row.get::<_, String>(18)?, row.get(19)?) else {
        return Ok(None);
    };
    let doc = RunDocument {
        format: row.get(1)?,
        uuid: String::new(),
        project: row.get(2)?,
        bench: row.get(3)?,
        checkout: row.get(4)?,
        hostname: row.get(5)?,
        commit: row.get(6)?,
        dirty: row.get(7)?,
        subject: row.get(8)?,
        started_unix_ms: row.get(9)?,
        brokkr_version: row.get(10)?,
        argv: Vec::new(),
        conditions: Conditions {
            kernel: row.get(12)?,
            cpu_governor: row.get(13)?,
            avail_memory_mb: row.get(14)?,
            captured_env: BTreeMap::new(),
            previous_command: None,
            fstrim_timer_unix_ms: row.get(26)?,
        },
        build: Build {
            target: None,
            profile: String::new(),
            features: Vec::new(),
            default_features: true,
            resolved: None,
            artifact: None,
            lfs_pointers: None,
            lockfile: None,
            rustflags: None,
        },
        measurement: Measurement::Timing,
        params: BTreeMap::new(),
        config: row.get(16)?,
        iterations_requested: row.get(17)?,
        outcome,
        iterations: Vec::new(),
        schedule: None,
    };
    Ok(Some(RunColumns {
        doc,
        json: RunJson {
            argv: row.get(11)?,
            captured_env: row.get(15)?,
            measurement: row.get(23)?,
            alloc: row.get(24)?,
            previous_command: row.get(25)?,
            schedule: row.get(27)?,
            plan: row.get(28)?,
        },
        build: BuildColumns::read(row, 29)?,
    }))
}

pub(super) fn load_params(
    conn: &Connection,
    run_id: i64,
) -> Result<BTreeMap<String, BoundParam>, StoreError> {
    let mut params = BTreeMap::new();
    let mut headers =
        conn.prepare_cached("SELECT name, many, from_path FROM run_params WHERE run_id = ?1")?;
    let rows = headers.query_map([run_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
    })?;
    for row in rows {
        let (name, many, from) = row?;
        params.insert(
            name,
            BoundParam {
                many,
                from,
                values: Vec::new(),
            },
        );
    }
    let mut values = conn.prepare_cached(
        "SELECT name, key, digest FROM run_param_values WHERE run_id = ?1
         ORDER BY name, position",
    )?;
    let rows = values.query_map([run_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
    })?;
    for row in rows {
        let (name, key, digest) = row?;
        params
            .get_mut(&name)
            .ok_or_else(|| unreadable("param value"))?
            .values
            .push(ParamValue { key, digest });
    }
    Ok(params)
}

fn load_iterations(conn: &Connection, run_id: i64) -> Result<Vec<Iteration>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT idx, outcome, verdict, failure, wall_us, record, host, reset FROM iterations
         WHERE run_id = ?1 ORDER BY idx",
    )?;
    let rows = stmt.query_map([run_id], |row| {
        Ok((
            (
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ),
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<String>>(7)?,
        ))
    })?;
    let mut iterations = Vec::new();
    for row in rows {
        let ((idx, outcome, verdict, failure), wall_us, record, host, reset) = row?;
        let reset: Option<Reset> = reset.as_deref().map(json).transpose()?;
        let mut host: Option<HostTrace> = host.as_deref().map(json).transpose()?;
        if let Some(host) = &mut host {
            host.readings = load_readings(conn, run_id, idx)?;
        }
        if index(idx)? != iterations.len() {
            return Err(unreadable("iteration order"));
        }
        let outcome = IterationOutcome::from_columns(&outcome, verdict, failure)
            .ok_or_else(|| unreadable("iteration outcome"))?;
        iterations.push(Iteration {
            outcome,
            wall_us,
            record: record.as_deref().map(json).transpose()?,
            children: load_children(conn, run_id, idx)?,
            host,
            reset,
        });
    }
    Ok(iterations)
}

/// An iteration's periodic host readings, by ordinal.
fn load_readings(
    conn: &Connection,
    run_id: i64,
    iteration: i64,
) -> Result<Vec<Reading>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT ordinal, at_us, dirty_kb, writeback_kb, sectors_written, writes_completed,
                write_ticks_ms, in_flight, sectors_discarded
         FROM host_readings WHERE run_id = ?1 AND iteration = ?2 ORDER BY ordinal",
    )?;
    let rows = stmt.query_map(params![run_id, iteration], |row| {
        let sectors_written: Option<i64> = row.get(4)?;
        let device = match sectors_written {
            None => None,
            Some(sectors_written) => Some(DeviceCounters {
                sectors_written,
                writes_completed: row.get(5)?,
                write_ticks_ms: row.get(6)?,
                in_flight: row.get(7)?,
                sectors_discarded: row.get(8)?,
            }),
        };
        Ok((
            row.get::<_, i64>(0)?,
            Reading {
                at_us: row.get(1)?,
                dirty_kb: row.get(2)?,
                writeback_kb: row.get(3)?,
                device,
            },
        ))
    })?;
    let mut readings = Vec::new();
    for row in rows {
        let (ordinal, reading) = row?;
        if index(ordinal)? != readings.len() {
            return Err(unreadable("host reading order"));
        }
        readings.push(reading);
    }
    Ok(readings)
}

/// A child row's columns, decoded after the row closure.
struct ChildRow {
    id: i64,
    idx: i64,
    program: String,
    argv: String,
    env: String,
    pid: Option<u32>,
    origin_offset_us: i64,
    wall_us: i64,
    ending: (String, Option<i64>, Option<String>),
    loss: Loss,
    clock: Clock,
    calls_seen: String,
    calls_overflowed: bool,
    measured: bool,
    boot: (Option<i64>, Option<i64>),
    cpu_tick_hz: Option<NonZeroU32>,
    stop: StopFields<String>,
    delivery: Option<String>,
}

/// A non-negative count column; a negative one does not read back.
fn count(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let raw: i64 = row.get(column)?;
    u64::try_from(raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Integer, e.into())
    })
}

fn child_row(row: &Row<'_>) -> rusqlite::Result<ChildRow> {
    Ok(ChildRow {
        id: row.get(0)?,
        idx: row.get(1)?,
        program: row.get(2)?,
        argv: row.get(3)?,
        env: row.get(4)?,
        pid: row.get(5)?,
        origin_offset_us: row.get(6)?,
        wall_us: row.get(7)?,
        ending: (row.get(8)?, row.get(9)?, row.get(10)?),
        loss: Loss {
            rejected_lines: count(row, 11)?,
            fifo_unread: row.get(12)?,
            records_capped: row.get(13)?,
            samples_capped: row.get(14)?,
            output_truncated: row.get(15)?,
        },
        clock: Clock {
            outliers: count(row, 16)?,
            min_us: row.get(17)?,
        },
        calls_seen: row.get(18)?,
        calls_overflowed: row.get(19)?,
        measured: row.get(20)?,
        boot: (row.get(21)?, row.get(22)?),
        cpu_tick_hz: row.get(23)?,
        stop: (row.get(24)?, row.get(25)?, row.get(26)?),
        delivery: row.get(27)?,
    })
}

fn load_children(conn: &Connection, run_id: i64, iteration: i64) -> Result<Vec<Child>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, idx, program, argv, env, pid, origin_offset_us, wall_us, ending_kind,
                ending_value, ending_text, rejected_lines, fifo_unread, records_capped,
                samples_capped, output_truncated, clock_outliers, clock_outlier_min_us,
                calls_seen, calls_overflowed, measured, boot_launch_us, boot_interval_us,
                cpu_tick_hz, stop_procedure, stop_wall_us, stop_boot_us, delivery
         FROM children WHERE run_id = ?1 AND iteration = ?2 ORDER BY idx",
    )?;
    let rows = stmt
        .query_map(params![run_id, iteration], child_row)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut children = Vec::with_capacity(rows.len());
    for row in rows {
        if index(row.idx)? != children.len() {
            return Err(unreadable("child order"));
        }
        children.push(Child {
            program: row.program,
            argv: json(&row.argv)?,
            env: json(&row.env)?,
            pid: row.pid,
            origin_offset_us: row.origin_offset_us,
            wall_us: row.wall_us,
            ending: ChildEnding::from_columns(row.ending, row.stop)
                .ok_or_else(|| unreadable("child ending"))?,
            evidence: Evidence {
                samples: load_samples(conn, row.id)?,
                cpu_tick_hz: row.cpu_tick_hz,
                records: load_records(conn, row.id)?,
                loss: row.loss,
                clock: row.clock,
                calls_seen: json(&row.calls_seen)?,
                calls_overflowed: row.calls_overflowed,
                delivery: load_delivery(row.delivery.as_deref())?,
            },
            hotpath: load_capture(conn, row.id)?,
            executable: load_executable(conn, row.id)?,
            stderr: load_stderr(conn, row.id)?,
            measured: row.measured,
            cache: load_cache(conn, row.id, row.origin_offset_us)?,
            boot: match row.boot {
                (Some(launch_us), interval_us) => Some(ChildBootInterval {
                    launch_us,
                    interval_us,
                }),
                (None, None) => None,
                (None, Some(_)) => return Err(unreadable("child boot interval")),
            },
        });
    }
    Ok(children)
}

fn load_delivery(text: Option<&str>) -> Result<Option<Delivery>, StoreError> {
    let delivery: Option<Delivery> = text.map(json).transpose()?;
    if let Some(delivery) = &delivery {
        delivery
            .validate()
            .map_err(|_| unreadable("child delivery"))?;
    }
    Ok(delivery)
}

fn load_cache(
    conn: &Connection,
    child_id: i64,
    origin_offset_us: i64,
) -> Result<Option<CachePreparation>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT procedure, scan_from_us, scan_to_us FROM child_cache WHERE child_id = ?1",
    )?;
    let Some((procedure, scan_from_us, scan_to_us)) = stmt
        .query_row([child_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let mut files_stmt = conn.prepare_cached(
        "SELECT ordinal, mode, bytes, resident FROM child_cache_file
         WHERE child_id = ?1 ORDER BY ordinal",
    )?;
    let rows = files_stmt
        .query_map([child_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut paths_stmt = conn.prepare_cached(
        "SELECT path FROM child_cache_path WHERE child_id = ?1 AND file = ?2 ORDER BY ordinal",
    )?;
    let count = |n: i64| u64::try_from(n).map_err(|_| unreadable("child cache"));
    let mut files = Vec::with_capacity(rows.len());
    for (ordinal, mode, bytes, resident) in rows {
        if index(ordinal)? != files.len() {
            return Err(unreadable("child cache order"));
        }
        let mode = CacheMode::parse(&mode).ok_or_else(|| unreadable("child cache mode"))?;
        let paths = paths_stmt
            .query_map(params![child_id, ordinal], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        files.push(CacheFile {
            paths,
            mode,
            bytes: count(bytes)?,
            resident: count(resident)?,
        });
    }
    let cache = CachePreparation {
        procedure,
        scan_from_us,
        scan_to_us,
        files,
    };
    cache
        .validate(origin_offset_us)
        .map_err(|_| unreadable("child cache"))?;
    Ok(Some(cache))
}

fn load_executable(conn: &Connection, child_id: i64) -> Result<Option<Executable>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, digest, digest_error FROM child_executable WHERE child_id = ?1",
    )?;
    let row = stmt
        .query_row([child_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .optional()?;
    let Some((path, digest, error)) = row else {
        return Ok(None);
    };
    let identity = match (digest, error) {
        (Some(digest), None) => ExecutableIdentity::Digest { digest },
        (None, Some(reason)) => ExecutableIdentity::Unread { reason },
        _ => return Err(unreadable("child executable")),
    };
    Ok(Some(Executable { path, identity }))
}

fn load_stderr(conn: &Connection, child_id: i64) -> Result<Option<StderrCapture>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT released, bytes, status, text, raw, cut, reason FROM child_stderr
         WHERE child_id = ?1",
    )?;
    let row = stmt
        .query_row([child_id], |row| {
            Ok((
                row.get::<_, bool>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<bool>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })
        .optional()?;
    let Some((released, bytes, status, text, raw, cut, reason)) = row else {
        return Ok(None);
    };
    let count = |n: Option<i64>| {
        n.map(u64::try_from)
            .transpose()
            .map_err(|_| unreadable("child stderr"))
    };
    let tail = match (status.as_str(), text, count(raw)?, cut, reason) {
        ("kept", Some(text), Some(raw), Some(cut), None) => StderrTail::Kept { text, raw, cut },
        ("over_budget", None, None, None, None) => StderrTail::OverBudget,
        ("unreadable", None, None, None, Some(reason)) => StderrTail::Unreadable { reason },
        _ => return Err(unreadable("child stderr")),
    };
    let bytes = count(bytes)?;
    Ok(Some(StderrCapture {
        released,
        bytes,
        tail,
    }))
}

fn load_capture(conn: &Connection, child_id: i64) -> Result<Option<HotpathCapture>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT stage, occurrence, status, reason, report FROM child_hotpath
         WHERE child_id = ?1",
    )?;
    let row = stmt
        .query_row([child_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .optional()?;
    let Some((stage, occurrence, status, reason, report)) = row else {
        return Ok(None);
    };
    let outcome = CaptureOutcome::from_columns(&status, reason, report)?;
    Ok(Some(HotpathCapture {
        stage,
        occurrence,
        outcome,
    }))
}

fn load_samples(conn: &Connection, child_id: i64) -> Result<Vec<Sample>, StoreError> {
    let sql = format!(
        "SELECT sample_idx, {} FROM samples WHERE child_id = ?1 ORDER BY sample_idx",
        Sample::COLUMNS.join(", ")
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map([child_id], |row| {
        Ok((row.get::<_, i64>(0)?, Sample::from_row(row, 1)?))
    })?;
    let mut samples = Vec::new();
    for row in rows {
        let (idx, sample) = row?;
        if index(idx)? != samples.len() {
            return Err(unreadable("sample order"));
        }
        samples.push(sample);
    }
    Ok(samples)
}

/// Every record kind, merged back into the one arrival order by position.
fn load_records(conn: &Connection, child_id: i64) -> Result<Vec<Record>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT record_idx, 'marker', timestamp_us, call_id, name, NULL, NULL, NULL
           FROM markers WHERE child_id = ?1
         UNION ALL
         SELECT record_idx, 'counter', timestamp_us, call_id, name, value, NULL, NULL
           FROM counters WHERE child_id = ?1
         UNION ALL
         SELECT record_idx, kind, timestamp_us, call_id, name, value, end_state, drops
           FROM sink_records WHERE child_id = ?1
         ORDER BY 1",
    )?;
    let rows = stmt.query_map([child_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<String>>(7)?,
        ))
    })?;
    let mut records = Vec::new();
    for row in rows {
        let (idx, kind, timestamp_us, call, name, value, end, drops) = row?;
        if index(idx)? != records.len() {
            return Err(unreadable("record order"));
        }
        let record = match (kind.as_str(), call, name, value) {
            ("marker", call, Some(name), None) => Record::Marker {
                timestamp_us,
                call,
                name,
            },
            ("counter", call, Some(name), Some(value)) => Record::Counter {
                timestamp_us,
                call,
                name,
                value,
            },
            ("sealing", Some(call), Some(name), Some(value)) => Record::Sealing {
                timestamp_us,
                call,
                name,
                value,
            },
            ("terminal", Some(call), None, None) => Record::Terminal {
                timestamp_us,
                call,
                end: end
                    .as_deref()
                    .and_then(SinkEnd::parse)
                    .ok_or_else(|| unreadable("sink end"))?,
                drops: drops
                    .as_deref()
                    .and_then(|d| d.parse().ok())
                    .ok_or_else(|| unreadable("sink drops"))?,
            },
            _ => return Err(unreadable("record")),
        };
        records.push(record);
    }
    Ok(records)
}
