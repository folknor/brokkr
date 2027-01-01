//! The project-local, host-keyed runtime timeline: what a run stores, the good
//! runs its baseline is drawn from, and `check-history`. `judge` decides.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use super::judge::{BASELINE_SAMPLES, Comparison, Sample, Shared, absolute_limit, compare};
use super::{Measurements, Outcome, Scope, TestWall, Work, micros};
use crate::clean::layout::ProjectState;
use crate::cli::CheckHistoryCmd;
use crate::error::DevError;
use crate::git::Commit;
use crate::output::{ConsoleSession, format_duration};
use crate::sqlite_store::{Schema, Writable, read_existing, transaction};

pub(super) const SCHEMA: Schema = Schema {
    name: "check runtime",
    application_id: 0x4252_4354,
    version: 1,
    legacy_version_zero: false,
    legacy: &[],
};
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

struct Series<'a> {
    host: &'a str,
    profile: &'a str,
    cache: Cache,
}

impl Series<'_> {
    fn values(&self) -> [&str; 3] {
        [self.host, self.profile, self.cache.name()]
    }

    /// The latest good warm runs, newest first.
    fn samples(&self, conn: &Connection) -> Result<Vec<Sample>, DevError> {
        let mut stmt = conn.prepare(
            "SELECT wall_us, sha, measurements, test_sample, id FROM runs
             WHERE host = ?1 AND profile = ?2 AND cache = ?3 AND test_sample IS NOT NULL
             ORDER BY id DESC LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![
            self.host,
            self.profile,
            self.cache.name(),
            BASELINE_SAMPLES
        ])?;
        let mut samples = Vec::new();
        while let Some(row) = rows.next()? {
            samples.push(Sample {
                wall: stored_wall(row.get(4)?, row.get(0)?)?,
                sha: row.get(1)?,
                measurements: serde_json::from_slice(&row.get::<_, Vec<u8>>(2)?)?,
                tests: serde_json::from_slice(&row.get::<_, Vec<u8>>(3)?)?,
            });
        }
        Ok(samples)
    }

    /// Whether the full run before this one was over its limit too.
    fn previous_over(&self, conn: &Connection) -> Result<bool, DevError> {
        Ok(conn
            .query_row(
                "SELECT over_budget FROM runs
             WHERE host = ?1 AND profile = ?2 AND cache = ?3
               AND scope = 'full' AND phase_passed
             ORDER BY id DESC LIMIT 1",
                self.values(),
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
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

    /// Keep the per-test times of the latest good warm runs only.
    fn retain_samples(&self, conn: &Connection) -> Result<(), DevError> {
        conn.execute(
            "UPDATE runs SET test_sample = NULL
             WHERE host = ?1 AND profile = ?2 AND test_sample IS NOT NULL
               AND id NOT IN (
                 SELECT id FROM runs
                 WHERE host = ?1 AND profile = ?2 AND cache = ?3 AND test_sample IS NOT NULL
                 ORDER BY id DESC LIMIT ?4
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
    // How long a rebuild takes depends on how much it rebuilt, so only warm
    // runs are compared with each other.
    let comparable = eligible && cache == Cache::Warm;
    let samples = if comparable && outcome.policy.is_some() {
        series.samples(conn).unwrap_or_else(|error| {
            console.warn(&format!(
                "check runtime baseline could not be read ({error})"
            ));
            Vec::new()
        })
    } else {
        Vec::new()
    };
    let mut assessment = if eligible {
        compare(outcome, measurements, &samples)
    } else {
        Comparison::default()
    };
    if assessment.over {
        if comparable && clean == Some(true) {
            assessment.first_observed_after = series.previous_good_commit(conn)?;
        }
        assessment.growth = describe_growth(
            measurements,
            samples
                .first()
                .map(|latest| (&latest.measurements, latest.tests.as_slice())),
        );
    }
    // One slow run can be a loaded host, so the advice waits for a second.
    let repeated = assessment.over && !assessment.failed && series.previous_over(conn)?;
    if eligible {
        announce(console, outcome, cache, &assessment, repeated);
    }

    let saved = transaction(conn, "BEGIN IMMEDIATE", |conn| -> Result<(), DevError> {
        let sample = (comparable && clean == Some(true))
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

/// A stored wall time. `record` never writes a negative one, so reading it as
/// zero would pass a damaged row off as an instant run and pull the baseline
/// down.
fn stored_wall(id: i64, us: i64) -> Result<u64, DevError> {
    u64::try_from(us).map_err(|_| {
        DevError::Database(format!(
            "check runtime history run {id} has an invalid wall time of {us} microseconds"
        ))
    })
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

pub(super) fn duration(us: u64) -> String {
    format_duration(Duration::from_micros(us))
}

/// Say how a full run was judged. A project without a policy hears nothing.
fn announce(
    console: &ConsoleSession,
    outcome: &Outcome<'_>,
    cache: Cache,
    assessment: &Comparison,
    repeated: bool,
) {
    let Some(policy) = outcome.policy else {
        return;
    };
    if assessment.failed {
        console.error(&overrun_line(outcome, cache, assessment));
    } else if assessment.over {
        if repeated {
            console.warn(&overrun_line(outcome, cache, assessment));
        }
    } else if policy.max_seconds.is_some() || policy.tolerance_percent.is_some() {
        let line = if assessment.judged() {
            format!(
                "check runtime budget met in {} ({})",
                format_duration(outcome.elapsed),
                cache.name()
            )
        } else if cache == Cache::Warm {
            "check runtime budget pending a comparable baseline".into()
        } else {
            format!(
                "check runtime budget not applied: only warm runs are compared, and this one was {}",
                cache.name()
            )
        };
        console.run_msg(&line);
    }
}

/// The one line an overrun prints. The breakdown is in the history.
fn overrun_line(outcome: &Outcome<'_>, cache: Cache, assessment: &Comparison) -> String {
    let wall = micros(outcome.elapsed);
    let mut parts = vec![format!(
        "check runtime budget exceeded: {} ({})",
        duration(wall),
        cache.name()
    )];
    if let Some(limit) = assessment.absolute_limit_us
        && wall > limit
    {
        parts.push(format!("absolute limit {}", duration(limit)));
    }
    if let (Some(base), Some(limit), Some(sha)) = (
        assessment.baseline_us,
        assessment.relative_limit_us,
        &assessment.baseline_sha,
    ) && wall > limit
    {
        parts.push(format!(
            "baseline {} at {} with limit {}",
            duration(base),
            crate::git::ShortCommit::from_stored_lossy(sha),
            duration(limit)
        ));
    }
    parts.extend(
        assessment
            .shared
            .iter()
            .filter(|shared| shared.over())
            .map(Shared::describe),
    );
    format!("{}. See brokkr check-history --details", parts.join(", "))
}

pub(super) fn total_walls(m: &Measurements) -> BTreeMap<(Work, &str, &str), u64> {
    let mut totals = BTreeMap::new();
    for wall in &m.walls {
        *totals
            .entry((wall.kind, wall.phase.as_str(), wall.label.as_str()))
            .or_default() += wall.micros;
    }
    totals
}

/// How a wall is said to have grown. Work the baseline never timed ranks by its
/// whole wall, but has no earlier time it could be up from.
fn growth_suffix(compared: bool, timed_before: bool, increase: u64) -> String {
    match (compared, timed_before) {
        (true, true) => format!(", up {}", duration(increase)),
        (true, false) => ", newly timed".into(),
        (false, _) => String::new(),
    }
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
                let previous = old_walls.get(key).copied();
                let increase = wall.saturating_sub(previous.unwrap_or_default());
                (increase > 0).then_some((increase, key, wall, previous.is_some()))
            })
            .collect();
        growth.sort_unstable_by_key(|&(increase, key, ..)| (std::cmp::Reverse(increase), key));
        for (increase, (_, phase, label), wall, matched) in growth.into_iter().take(REPORT_LIMIT) {
            let label = work_label(kind, phase, label);
            let delta = growth_suffix(baseline.is_some(), matched, increase);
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
        let delta = growth_suffix(baseline.is_some(), matched, increase);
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
        "  test {label}: last binary {} ran {}, alone in lane for {} with {} of {} lane slots claimed, {} available cores",
        tail.binary,
        duration(tail.binary_us),
        duration(tail.alone_us),
        tail.slots,
        tail.budget,
        tail.cores
    )
}

fn read_runs(root: &Path, wait: bool) -> Result<Option<Connection>, DevError> {
    let state = ProjectState::new(root);
    if !state.existing_store_dir(state.root())? {
        return Ok(None);
    }
    let path = state.check_runtime_db();
    check_database_files(&path)?;
    if !wait {
        // SQLite can create -wal and -shm even on a read-only connection.
        // Only inspect rollback-mode histories (both header versions 1).
        use crate::fs_probe::{LeafSymlinks, open_regular};
        use std::os::unix::fs::FileExt as _;
        let Ok(Some((file, _))) = open_regular(&path, LeafSymlinks::Reject) else {
            return Ok(None);
        };
        let mut versions = [0; 2];
        file.read_exact_at(&mut versions, 18)?;
        if versions != [1, 1] {
            return Ok(None);
        }
    }
    let Some(conn) = read_existing(&path)? else {
        return Ok(None);
    };
    if !wait {
        conn.busy_timeout(Duration::ZERO)?;
    }
    crate::sqlite_store::pin(&conn)?;
    if SCHEMA.inspect(&conn)?.version == 0 {
        return Ok(None);
    }
    Ok(Some(conn))
}

/// The most recent complete check that rebuilt every observed unit.
pub(crate) fn last_cold(root: &Path, host: &str) -> Result<Option<u64>, DevError> {
    let Some(conn) = read_runs(root, false)? else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT id, wall_us FROM runs WHERE host = ?1 AND cache = 'cold'
         AND scope = 'full' AND phase_passed ORDER BY id DESC LIMIT 1",
        [host],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .map(|(id, us)| stored_wall(id, us))
    .transpose()
}

pub(crate) fn history(
    console: &ConsoleSession,
    root: &Path,
    query: &CheckHistoryCmd,
) -> Result<(), DevError> {
    let Some(conn) = read_runs(root, true)? else {
        return Ok(console.try_data_stdout("No check runtime history.")?);
    };
    let mut stmt = conn.prepare(
        "SELECT host, started, profile, cache, scope, sha, clean, phase_passed, wall_us,
                measurements, assessment, id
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
        let wall = duration(stored_wall(row.get(11)?, row.get(8)?)?);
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
    for shared in &assessment.shared {
        console.try_data_stdout(&format!("    {}", shared.describe()))?;
    }
    if assessment.tests_delta != 0 {
        console.try_data_stdout(&format!(
            "    {:+} timed tests since the last good run",
            assessment.tests_delta
        ))?;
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
            "    {label}: {expected} expected, {} observed, {} timed{}",
            lane.observed,
            lane.timed,
            lane.binaries
                .map(|n| format!(" in {n} binaries"))
                .unwrap_or_default()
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn tail_only_measures_time_alone_in_its_lane() {
        let line = tail_line(
            "one",
            &super::super::Tail {
                binary: "pkg/test".into(),
                binary_us: 112_000,
                alone_us: 112_000,
                slots: 1,
                budget: 2,
                cores: 4,
            },
        );
        assert!(line.contains("alone in lane for 112ms"), "{line}");
    }

    fn insert(conn: &Connection, id: i64, cache: &str, over: bool) {
        conn.execute(
            "INSERT INTO runs (id, started_s, host, profile, cache, scope, sha, clean,
                 phase_passed, wall_us, over_budget, measurements, assessment, test_sample)
             VALUES (?1, 0, 'h', 'p', ?2, 'full', 'sha', 1, 1, ?3, ?4, ?5, x'7b7d', x'5b5d')",
            params![
                id,
                cache,
                id * 1_000,
                over,
                serde_json::to_vec(&Measurements::default()).unwrap()
            ],
        )
        .unwrap();
    }

    #[test]
    fn last_cold_requires_this_host_and_all_phases() {
        let root = crate::test_scratch::SCRATCH.dir("runtime", "cold");
        assert_eq!(last_cold(&root, "h").unwrap(), None);
        let state = ProjectState::new(&root);
        assert!(!state.root().exists());
        state.store_dir(state.root()).unwrap();
        let db = Writable::create(&state.check_runtime_db()).unwrap();
        db.migrate(SCHEMA, create_schema).unwrap();
        let conn = db.connection();
        for id in 1..=5 {
            insert(conn, id, "cold", false);
        }
        insert(conn, 6, "rebuild", false);
        conn.execute_batch(
            "UPDATE runs SET scope = 'partial' WHERE id = 3;
            UPDATE runs SET phase_passed = 0 WHERE id = 4;
            UPDATE runs SET host = 'other' WHERE id = 5;",
        )
        .unwrap();
        assert_eq!(last_cold(&root, "h").unwrap(), Some(2000));
        assert_eq!(last_cold(&root, "missing").unwrap(), None);

        conn.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        drop(db);
        assert_eq!(last_cold(&root, "h").unwrap(), None);
        assert_eq!(fs::read_dir(state.root()).unwrap().count(), 1);
    }

    /// The baseline follows the latest runs, slower ones included.
    #[test]
    fn the_latest_warm_runs_are_the_samples() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn, 0).unwrap();
        let series = Series {
            host: "h",
            profile: "p",
            cache: Cache::Warm,
        };
        assert!(!series.previous_over(&conn).unwrap());
        insert(&conn, 1, "cold", false);
        for id in 2..=8 {
            insert(&conn, id, "warm", id == 8);
        }
        series.retain_samples(&conn).unwrap();
        let walls: Vec<_> = series
            .samples(&conn)
            .unwrap()
            .iter()
            .map(|sample| sample.wall)
            .collect();
        assert_eq!(walls, [8_000, 7_000, 6_000, 5_000, 4_000]);
        assert!(series.previous_over(&conn).unwrap());
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM runs WHERE test_sample IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, 5, "older and cold samples are dropped");
    }

    #[test]
    fn a_negative_stored_wall_is_refused() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn, 0).unwrap();
        insert(&conn, 7, "warm", false);
        conn.execute("UPDATE runs SET wall_us = -1", []).unwrap();
        let series = Series {
            host: "h",
            profile: "p",
            cache: Cache::Warm,
        };
        let error = series.samples(&conn).err().unwrap().to_string();
        assert!(error.contains("run 7 has an invalid wall time"), "{error}");
    }

    /// A phase the baseline never timed is new, not up from zero.
    #[test]
    fn growth_tells_new_work_from_slower_work() {
        let walls = |walls: &[(&str, u64)]| Measurements {
            walls: walls
                .iter()
                .map(|&(phase, micros)| super::super::Wall {
                    kind: Work::Phase,
                    phase: phase.into(),
                    label: String::new(),
                    micros,
                })
                .collect(),
            ..Measurements::default()
        };
        let before = walls(&[("test", 1_000_000)]);
        let now = walls(&[("test", 3_000_000), ("rustdoc", 5_000_000)]);
        let line = |phase: &str, wall, delta: &str| format!("  {phase}: {}{delta}", duration(wall));
        assert_eq!(
            describe_growth(&now, Some((&before, &[]))),
            [
                line("rustdoc", 5_000_000, ", newly timed"),
                line("test", 3_000_000, &format!(", up {}", duration(2_000_000))),
            ]
        );
        assert_eq!(
            describe_growth(&now, None),
            [line("rustdoc", 5_000_000, ""), line("test", 3_000_000, "")]
        );
    }

    /// Rows stored before a field existed still read.
    #[test]
    fn an_old_assessment_still_reads() {
        let old = r#"{"baseline_us":1,"baseline_sha":"a","relative_limit_us":2,
            "absolute_limit_us":null,"over":true,"failed":false,
            "first_observed_after":null,"growth":[]}"#;
        let read: Comparison = serde_json::from_str(old).unwrap();
        assert!(read.over && read.shared.is_empty());
    }
}
