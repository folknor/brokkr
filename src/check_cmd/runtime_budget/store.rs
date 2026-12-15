//! Runtime budget decisions and the project-local, host-keyed timeline.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{Measurements, Outcome, Scope, TestWall, Work, micros};
use crate::clean::layout::ProjectState;
use crate::cli::CheckHistoryCmd;
use crate::error::DevError;
use crate::git::Commit;
use crate::output::{ConsoleSession, format_duration};
use crate::sqlite_store::{Schema, Writable, read_existing, transaction};

const SCHEMA: Schema = Schema {
    name: "check runtime",
    application_id: 0x4252_4354,
    version: 1,
    legacy_version_zero: false,
    legacy: &[],
};
const BASELINE_SAMPLES: i64 = 5;
const MIN_BASELINE_SAMPLES: i64 = 3;
const ADVISORY_PERCENT: u32 = 20;
const ADVISORY_FLOOR_US: u64 = 2_000_000;
const REPORT_LIMIT: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cache {
    Unknown,
    Warm,
    Cold,
    Rebuild,
}

impl Cache {
    fn of(m: &Measurements) -> Self {
        match (m.fresh > 0, m.rebuilt > 0) {
            (false, false) => Self::Unknown,
            (true, false) => Self::Warm,
            (false, true) => Self::Cold,
            (true, true) => Self::Rebuild,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Warm => "warm",
            Self::Cold => "cold",
            Self::Rebuild => "rebuild",
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Comparison {
    baseline_us: Option<u64>,
    baseline_sha: Option<String>,
    relative_limit_us: Option<u64>,
    absolute_limit_us: Option<u64>,
    over: bool,
    failed: bool,
    first_observed_after: Option<String>,
    growth: Vec<String>,
}

struct Baseline {
    wall: u64,
    sha: String,
    measurements: Vec<u8>,
    tests: Vec<u8>,
}

impl Baseline {
    fn evidence(&self) -> Result<(Measurements, Vec<TestWall>), DevError> {
        Ok((
            serde_json::from_slice(&self.measurements)?,
            serde_json::from_slice(&self.tests)?,
        ))
    }
}

struct Series<'a> {
    host: &'a str,
    profile: &'a str,
    cache: Cache,
}

impl Series<'_> {
    fn values(&self) -> [&str; 3] {
        [self.host, self.profile, self.cache.name()]
    }

    fn baseline(&self, conn: &Connection) -> Result<Option<Baseline>, DevError> {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM runs WHERE host = ?1 AND profile = ?2 AND cache = ?3
               AND test_sample IS NOT NULL",
            self.values(),
            |row| row.get(0),
        )?;
        if count < MIN_BASELINE_SAMPLES {
            return Ok(None);
        }
        let (wall, sha, measurements, tests) = conn.query_row(
            "SELECT wall_us, sha, measurements, test_sample FROM runs
             WHERE host = ?1 AND profile = ?2 AND cache = ?3 AND test_sample IS NOT NULL
             ORDER BY wall_us, id DESC LIMIT 1 OFFSET ?4",
            params![self.host, self.profile, self.cache.name(), count / 2],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                ))
            },
        )?;
        Ok(Some(Baseline {
            wall: u64::try_from(wall).unwrap_or_default(),
            sha,
            measurements,
            tests,
        }))
    }

    fn previous_good_commit(&self, conn: &Connection) -> Result<Option<String>, DevError> {
        Ok(conn
            .query_row(
                "SELECT CASE WHEN NOT over_budget THEN sha END FROM runs
             WHERE host = ?1 AND profile = ?2 AND cache = ?3
               AND scope = 'full' AND phase_passed AND clean
             ORDER BY id DESC LIMIT 1",
                self.values(),
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    fn retain_samples(&self, conn: &Connection) -> Result<(), DevError> {
        conn.execute(
            "UPDATE runs SET test_sample = NULL WHERE id IN (
                 SELECT id FROM runs
                 WHERE host = ?1 AND profile = ?2 AND cache = ?3 AND test_sample IS NOT NULL
                 ORDER BY wall_us, id DESC LIMIT -1 OFFSET ?4
             )",
            params![self.host, self.profile, self.cache.name(), BASELINE_SAMPLES],
        )?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record(
    console: &ConsoleSession,
    root: &Path,
    started: SystemTime,
    sha: Option<&Commit>,
    clean: Option<bool>,
    outcome: &Outcome<'_>,
    measurements: &Measurements,
) -> Result<bool, DevError> {
    let host = crate::config::hostname()?;
    let profile = outcome.profile.unwrap_or_default();
    let cache = Cache::of(measurements);
    let wall = micros(outcome.elapsed);
    let series = Series {
        host: &host,
        profile,
        cache,
    };
    let started_s = i64::try_from(
        started
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
    .unwrap_or(i64::MAX);
    let state = ProjectState::new(root);
    state.store_dir(state.root())?;
    let path = state.check_runtime_db();
    check_database_files(&path)?;
    let db = Writable::create(&path)?;
    db.migrate(SCHEMA, create_schema)?;
    let conn = db.connection();
    let eligible = outcome.passed && outcome.scope == Scope::Full;
    let comparable = eligible && cache != Cache::Unknown;
    let baseline = if comparable {
        series.baseline(conn)?
    } else {
        None
    };
    let max = eligible.then(|| absolute_limit(outcome)).flatten();
    let mut assessment = compare(outcome, baseline.as_ref(), max);
    if assessment.over {
        if comparable && clean == Some(true) {
            assessment.first_observed_after = series.previous_good_commit(conn)?;
        }
        let evidence = match baseline.as_ref().map(Baseline::evidence).transpose() {
            Ok(evidence) => evidence,
            Err(error) => {
                console.warn(&format!(
                    "check runtime baseline details could not be read ({error})"
                ));
                None
            }
        };
        assessment.growth = describe_growth(
            measurements,
            evidence
                .as_ref()
                .map(|(before, tests)| (before, tests.as_slice())),
        );
        announce(console, outcome, cache, &assessment, measurements);
    } else if eligible && (max.is_some() || outcome.policy.tolerance_percent.is_some()) {
        let line = match (assessment.absolute_limit_us, assessment.relative_limit_us) {
            (None, None) => "check runtime budget pending a comparable baseline".into(),
            _ => format!(
                "check runtime budget met in {} ({})",
                duration(wall),
                cache.name()
            ),
        };
        console.run_msg(&line);
    }

    let saved = transaction(conn, "BEGIN IMMEDIATE", |conn| -> Result<(), DevError> {
        let sample = (comparable && clean == Some(true) && !assessment.over)
            .then(|| serde_json::to_vec(&measurements.tests))
            .transpose()?;
        conn.execute(
            "INSERT INTO runs
             (started_s, host, profile, cache, scope, sha, clean, phase_passed,
              wall_us, over_budget, measurements, assessment, test_sample)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                started_s,
                host,
                profile,
                cache.name(),
                outcome.scope.name(),
                sha.map(Commit::as_str),
                clean,
                outcome.passed,
                i64::try_from(wall).unwrap_or(i64::MAX),
                assessment.over,
                serde_json::to_vec(measurements)?,
                serde_json::to_vec(&assessment)?,
                sample
            ],
        )?;
        if sample.is_some() {
            series.retain_samples(conn)?;
        }
        Ok(())
    });
    if let Err(error) = saved {
        console.warn(&format!(
            "check runtime history could not be updated ({error})"
        ));
    }
    Ok(assessment.failed)
}

fn create_schema(conn: &Connection, _from: i64) -> Result<(), DevError> {
    conn.execute_batch(
        "CREATE TABLE runs (
            id INTEGER PRIMARY KEY,
            started_s INTEGER NOT NULL,
            host TEXT NOT NULL,
            profile TEXT NOT NULL,
            cache TEXT NOT NULL,
            scope TEXT NOT NULL,
            sha TEXT,
            clean INTEGER,
            phase_passed INTEGER NOT NULL,
            wall_us INTEGER NOT NULL,
            over_budget INTEGER NOT NULL,
            measurements BLOB NOT NULL,
            assessment BLOB NOT NULL,
            test_sample BLOB
         );
         CREATE INDEX runs_host ON runs(host, id DESC);
         CREATE INDEX runs_series ON runs(host, profile, cache, id DESC);
         CREATE INDEX runs_baseline ON runs(host, profile, cache, wall_us, id DESC)
             WHERE test_sample IS NOT NULL;",
    )?;
    Ok(())
}

fn check_database_files(path: &Path) -> Result<(), DevError> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let name = Path::new(&name);
        match fs::symlink_metadata(name) {
            Ok(meta) if meta.is_file() && meta.nlink() == 1 => {}
            Ok(_) => {
                return Err(DevError::Database(format!(
                    "check runtime history requires an unlinked regular file at {}",
                    crate::output::path(name)
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DevError::io_at(
                    "cannot inspect runtime history",
                    name,
                    error,
                ));
            }
        }
    }
    Ok(())
}

fn absolute_limit(outcome: &Outcome<'_>) -> Option<u64> {
    outcome
        .policy
        .max_seconds
        .map(|seconds| u64::from(seconds.get()) * 1_000_000)
}

pub(super) fn absolute(console: &ConsoleSession, outcome: &Outcome<'_>) -> bool {
    if outcome.passed
        && outcome.scope == Scope::Full
        && let Some(limit) = absolute_limit(outcome)
        && micros(outcome.elapsed) > limit
    {
        console.error(&format!(
            "check runtime budget exceeded: {} over the {} absolute limit",
            format_duration(outcome.elapsed),
            duration(limit)
        ));
        return true;
    }
    false
}

fn compare(outcome: &Outcome<'_>, baseline: Option<&Baseline>, max: Option<u64>) -> Comparison {
    let wall = micros(outcome.elapsed);
    let strict = outcome.policy.tolerance_percent;
    let relative = baseline.map(|baseline| {
        let tolerance = baseline
            .wall
            .saturating_mul(u64::from(strict.unwrap_or(ADVISORY_PERCENT)))
            / 100;
        let extra = if strict.is_some() {
            tolerance
        } else {
            tolerance.max(ADVISORY_FLOOR_US)
        };
        baseline.wall.saturating_add(extra)
    });
    let over_absolute = max.is_some_and(|limit| wall > limit);
    let over_relative = relative.is_some_and(|limit| wall > limit);
    Comparison {
        baseline_us: baseline.map(|baseline| baseline.wall),
        baseline_sha: baseline.map(|baseline| baseline.sha.clone()),
        relative_limit_us: relative,
        absolute_limit_us: max,
        over: over_absolute || over_relative,
        failed: over_absolute || (strict.is_some() && over_relative),
        ..Comparison::default()
    }
}

fn duration(us: u64) -> String {
    format_duration(Duration::from_micros(us))
}

fn announce(
    console: &ConsoleSession,
    outcome: &Outcome<'_>,
    cache: Cache,
    assessment: &Comparison,
    measurements: &Measurements,
) {
    let emit = |line: &str| {
        if assessment.failed {
            console.error(line);
        } else {
            console.warn(line);
        }
    };
    let mut parts = vec![format!(
        "check runtime budget exceeded: {} ({})",
        format_duration(outcome.elapsed),
        cache.name()
    )];
    if let Some(limit) = assessment.absolute_limit_us
        && micros(outcome.elapsed) > limit
    {
        parts.push(format!("absolute limit {}", duration(limit)));
    }
    if let (Some(base), Some(limit), Some(sha)) = (
        assessment.baseline_us,
        assessment.relative_limit_us,
        &assessment.baseline_sha,
    ) && micros(outcome.elapsed) > limit
    {
        parts.push(format!(
            "baseline {} at {} with limit {}",
            duration(base),
            crate::git::ShortCommit::from_stored_lossy(sha),
            duration(limit)
        ));
    }
    parts.push(format!(
        "{} fresh and {} rebuilt Cargo artifacts",
        measurements.fresh, measurements.rebuilt
    ));
    emit(&parts.join(", "));
    for line in &assessment.growth {
        emit(line);
    }
    for (label, lane) in &measurements.lanes {
        if let Some(tail) = &lane.tail {
            emit(&tail_line(label, tail));
        }
    }
}

fn total_walls(m: &Measurements) -> BTreeMap<(Work, &str, &str), u64> {
    let mut totals = BTreeMap::new();
    for wall in &m.walls {
        *totals
            .entry((wall.kind, wall.phase.as_str(), wall.label.as_str()))
            .or_default() += wall.micros;
    }
    totals
}

fn describe_growth(
    current: &Measurements,
    baseline: Option<(&Measurements, &[TestWall])>,
) -> Vec<String> {
    let old_walls = baseline
        .map(|(before, _)| total_walls(before))
        .unwrap_or_default();
    let current_walls = total_walls(current);
    let mut lines = Vec::new();
    for kind in [
        Work::Phase,
        Work::Sweep,
        Work::Lane,
        Work::Script,
        Work::Rebuild,
    ] {
        let mut growth: Vec<_> = current_walls
            .iter()
            .filter(|((work, _, _), _)| *work == kind)
            .filter_map(|(key, &wall)| {
                let previous = old_walls.get(key).copied().unwrap_or_default();
                let increase = wall.saturating_sub(previous);
                (increase > 0).then_some((increase, key, wall))
            })
            .collect();
        growth.sort_unstable_by_key(|&(increase, key, _)| (std::cmp::Reverse(increase), key));
        for (increase, (_, phase, label), wall) in growth.into_iter().take(REPORT_LIMIT) {
            let label = work_label(kind, phase, label);
            let delta = if baseline.is_some() {
                format!(", up {}", duration(increase))
            } else {
                String::new()
            };
            lines.push(format!("  {label}: {}{delta}", duration(wall)));
        }
    }

    let count_changes = current.lanes.iter().filter_map(|(label, lane)| {
        let expected = lane.expected?;
        let previous = baseline
            .and_then(|(before, _)| before.lanes.get(label))
            .map_or(Some(0), |before| before.expected)?;
        (baseline.is_some() && expected != previous).then_some((label, previous, expected))
    });
    for (label, previous, expected) in count_changes.take(REPORT_LIMIT) {
        lines.push(format!(
            "  test {label}: {previous} -> {expected} expected executions"
        ));
    }

    let old_tests: HashMap<_, _> = baseline
        .into_iter()
        .flat_map(|(_, tests)| tests)
        .map(|test| (test.key(), test.micros))
        .collect();
    let mut tests: Vec<_> = current
        .tests
        .iter()
        .filter_map(|test| {
            let previous = old_tests.get(&test.key());
            let increase = test
                .micros
                .saturating_sub(previous.copied().unwrap_or_default());
            (increase > 0).then_some((increase, test, previous.is_some()))
        })
        .collect();
    tests.sort_unstable_by_key(|&(increase, test, _)| (std::cmp::Reverse(increase), test.key()));
    for (increase, test, matched) in tests.into_iter().take(REPORT_LIMIT) {
        let delta = match (baseline.is_some(), matched) {
            (true, true) => format!(", up {}", duration(increase)),
            (true, false) => ", newly timed".into(),
            _ => String::new(),
        };
        let resolution = test
            .resolution
            .as_ref()
            .map(|name| format!(" via {name}"))
            .unwrap_or_default();
        lines.push(format!(
            "  test {} {}{resolution} {}: {}{delta}",
            test.lane,
            test.binary,
            test.name,
            duration(test.micros)
        ));
    }
    lines
}

fn work_label(kind: Work, phase: &str, label: &str) -> String {
    if kind == Work::Rebuild {
        format!("{phase} Cargo with rebuilds")
    } else if label.is_empty() {
        phase.to_owned()
    } else {
        format!("{phase} {label}")
    }
}

fn tail_line(label: &str, tail: &super::Tail) -> String {
    format!(
        "  test {label}: last binary {} ran {}, alone for {} with {} of {} lane slots claimed, {} available cores",
        tail.binary,
        duration(tail.binary_us),
        duration(tail.alone_us),
        tail.slots,
        tail.budget,
        tail.cores
    )
}

pub(crate) fn history(
    console: &ConsoleSession,
    root: &Path,
    query: &CheckHistoryCmd,
) -> Result<(), DevError> {
    let state = ProjectState::new(root);
    if !state.existing_store_dir(state.root())? {
        return Ok(console.try_data_stdout("No check runtime history.")?);
    }
    let path = state.check_runtime_db();
    check_database_files(&path)?;
    let Some(conn) = read_existing(&path)? else {
        return Ok(console.try_data_stdout("No check runtime history.")?);
    };
    crate::sqlite_store::pin(&conn)?;
    if SCHEMA.inspect(&conn)?.version == 0 {
        return Ok(console.try_data_stdout("No check runtime history.")?);
    }
    let mut stmt = conn.prepare(
        "SELECT host, started, profile, cache, scope, sha, clean, phase_passed, wall_us,
                measurements, assessment
         FROM (
             SELECT *, datetime(started_s, 'unixepoch') AS started,
                    row_number() OVER (PARTITION BY host ORDER BY id DESC) AS recent
             FROM runs WHERE (?1 IS NULL OR host = ?1)
         )
         WHERE recent <= ?2 ORDER BY host, id",
    )?;
    let mut rows = stmt.query(params![query.host, query.limit.get()])?;
    let mut previous_host = String::new();
    while let Some(row) = rows.next()? {
        let host: String = row.get(0)?;
        if host != previous_host {
            console.try_data_stdout(&host)?;
            previous_host = host;
        }
        let (started, profile, cache, scope): (String, String, String, String) =
            (row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?);
        let sha: Option<String> = row.get(5)?;
        let clean: Option<bool> = row.get(6)?;
        let phase_passed: bool = row.get(7)?;
        let wall = duration(u64::try_from(row.get::<_, i64>(8)?).unwrap_or_default());
        let assessment: Comparison =
            serde_json::from_slice(row.get_ref(10)?.as_blob().map_err(rusqlite::Error::from)?)?;
        let tree = match clean {
            Some(true) => "clean",
            Some(false) => "dirty",
            None => "unknown tree",
        };
        let profile = if profile.is_empty() {
            "default"
        } else {
            &profile
        };
        let verdict = match (phase_passed, assessment.failed, assessment.over) {
            (false, _, _) => "check failed",
            (_, true, _) => "budget failed",
            (_, _, true) => "over budget",
            _ => "phases passed",
        };
        let step = assessment
            .first_observed_after
            .as_ref()
            .map_or_else(String::new, |sha| {
                format!(", first observed regression after {sha}")
            });
        console.try_data_stdout(&format!(
            "  {started} UTC  {wall:>7}  {profile} {scope} {cache}  {} {tree}  {verdict}{step}",
            sha.as_deref().unwrap_or("unknown HEAD"),
        ))?;
        if query.details {
            let measurements =
                serde_json::from_slice(row.get_ref(9)?.as_blob().map_err(rusqlite::Error::from)?)?;
            details(console, &measurements, &assessment)?;
        }
    }
    if previous_host.is_empty() {
        console.try_data_stdout("No check runtime history matches.")?;
    }
    Ok(())
}

fn details(
    console: &ConsoleSession,
    m: &Measurements,
    assessment: &Comparison,
) -> Result<(), DevError> {
    console.try_data_stdout(&format!(
        "    Cargo artifacts: {} fresh, {} rebuilt",
        m.fresh, m.rebuilt
    ))?;
    if let (Some(wall), Some(sha)) = (assessment.baseline_us, &assessment.baseline_sha) {
        console.try_data_stdout(&format!("    baseline {} at {sha}", duration(wall)))?;
    }
    if let Some(run) = &m.accounting_run {
        console.try_data_stdout(&format!("    accounting run {run}"))?;
    }
    for ((kind, phase, label), wall) in total_walls(m) {
        console.try_data_stdout(&format!(
            "    {}: {}",
            work_label(kind, phase, label),
            duration(wall)
        ))?;
    }
    for (label, lane) in &m.lanes {
        let expected = lane
            .expected
            .map(|n| n.to_string())
            .unwrap_or_else(|| "unknown".into());
        console.try_data_stdout(&format!(
            "    {label}: {expected} expected, {} observed, {} timed",
            lane.observed, lane.timed
        ))?;
        if let Some(tail) = &lane.tail {
            console.try_data_stdout(&tail_line(label, tail))?;
        }
    }
    for line in &assessment.growth {
        console.try_data_stdout(line)?;
    }
    Ok(())
}
