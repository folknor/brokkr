//! ccu-driven phases: `outdated` and `stale`.
//!
//! Shells out to `ccu --json` (the user's check-updates tool) and turns the
//! response into dependency-update and release-age events:
//!
//! - `Outdated` for each check with non-null `severity`
//!   (patch/minor/major) - someone you can upgrade.
//! - `Stale` for each check whose `latest_released_at` is more than
//!   `STALE_DAYS` ago - either you're on the freshest version and it's
//!   old, or you're behind on an old crate. Either way, the project
//!   may not be actively maintained.
//!
//! Schema version pinned at 1 - the JSON contract is the `ccu --json`
//! protocol.
//!
//! Unusable responses skip the phases. Partial responses keep usable rows
//! and report gaps in the relevant phase.

use std::collections::{BTreeSet, HashSet};
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize, Serializer};

use super::DepsEvent;
use super::phase::{Phase, PhaseOutcome};
use crate::error::DevError;
use crate::output;

const TOOL: &str = "ccu";
// `run()` consumes the entries in order, pairing them with its success results
// and emitting skipped outcomes for them on failure.
const PHASES: [Phase; 2] = [Phase::Outdated, Phase::Stale];
/// Wall-clock ceiling on the `ccu` call. It is a network client, and a
/// stalled registry connection otherwise hangs `brokkr deps` indefinitely.
/// Generous on purpose: a large workspace issues one registry query per
/// direct dep. A timeout skips these informational phases.
const CCU_DEADLINE: Duration = Duration::from_secs(120);
const INSTALL_HINT: &str = concat!(
    "not installed; install the check-updates `ccu` tool ",
    "and make it available on PATH"
);
/// Version of the external `ccu --json` protocol that this parser supports.
/// This is an integration contract, not a per-project setting.
const SUPPORTED_SCHEMA: u32 = 1;

/// Fixed policy age: below this, a crate's latest release is "fresh enough".
const STALE_DAYS: i64 = 240;
/// Fixed policy age at which a stale crate is labelled "abandoned".
const ABANDONED_DAYS: i64 = 730;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum OutdatedSeverity {
    Major,
    Minor,
    Patch,
}

impl OutdatedSeverity {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "major" => Some(Self::Major),
            "minor" => Some(Self::Minor),
            "patch" => Some(Self::Patch),
            _ => None,
        }
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Minor => "minor",
            Self::Major => "major",
        }
    }
}

impl Serialize for OutdatedSeverity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum StaleSeverity {
    Abandoned,
    Stale,
}

impl StaleSeverity {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Abandoned => "abandoned",
            Self::Stale => "stale",
        }
    }
}

impl Serialize for StaleSeverity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Serialize)]
pub(super) struct OutdatedEvent {
    #[serde(rename = "crate")]
    pub(super) krate: String,
    /// Version currently resolved in Cargo.lock.
    pub(super) installed: String,
    /// Newest version available on crates.io.
    pub(super) latest: String,
    /// Version selected by ccu and used for its severity classification.
    pub(super) target: String,
    /// `ccu`'s severity classification: `patch`, `minor`, or `major`.
    pub(super) severity: OutdatedSeverity,
    /// Manifest path where this dep is declared (relative to project
    /// root, as `ccu` reports it).
    pub(super) source_file: String,
    /// Line number in that manifest, useful for jump-to.
    pub(super) line_number: u64,
}

#[derive(Serialize)]
pub(super) struct StaleEvent {
    #[serde(rename = "crate")]
    pub(super) krate: String,
    /// Version on the registry whose release date is the basis for
    /// this event (i.e. the latest available, not the installed one).
    pub(super) version: String,
    /// ISO-8601 timestamp, verbatim from ccu / crates.io.
    pub(super) released_at: String,
    /// Days since `released_at` as of the run.
    pub(super) age_days: u64,
    /// Severity follows `STALE_DAYS` and `ABANDONED_DAYS` below.
    pub(super) severity: StaleSeverity,
}

/// Emitted when one or both network phases cannot run.
/// `phase` remains the original primary label; `phases` is the additive
/// list of every phase covered by this tool invocation.
#[derive(Serialize)]
pub(super) struct ToolSkipEvent {
    pub(super) phase: Phase,
    pub(super) tool: &'static str,
    pub(super) reason: String,
    pub(super) phases: Vec<Phase>,
}

#[derive(Serialize)]
pub(super) struct IncompleteEvent {
    pub(super) phase: Phase,
    pub(super) reason: String,
}

#[derive(Deserialize)]
struct CcuOutput {
    schema_version: u32,
    checks: Vec<CcuCheck>,
    #[serde(default)]
    errors: Vec<CcuError>,
}

#[derive(Deserialize)]
struct CcuError {
    package: String,
    message: String,
}

#[derive(Deserialize)]
struct CcuCheck {
    dependency: CcuDependency,
    installed: Option<String>,
    latest: Option<String>,
    target: Option<String>,
    severity: Option<String>,
    #[serde(default)]
    check_failed: bool,
    latest_released_at: Option<String>,
}

#[derive(Deserialize)]
struct CcuDependency {
    name: String,
    source_file: String,
    line_number: u64,
}

pub(super) fn run(project_root: &Path) -> Result<Vec<PhaseOutcome>, DevError> {
    match try_run(project_root) {
        Ok(parsed) => Ok(outcomes_from_output(parsed, SystemTime::now())),
        Err(_) if crate::shutdown::is_shutdown_requested() => Err(DevError::Interrupted),
        Err(failure) => {
            let (missing, reason) = match failure {
                CcuFailure::Missing => (true, INSTALL_HINT.to_owned()),
                CcuFailure::Failed(reason) => (false, reason),
            };
            let event = tool_skip(&PHASES, &reason);
            let event = if missing {
                DepsEvent::ToolMissing(event)
            } else {
                DepsEvent::ToolFailed(event)
            };
            Ok(vec![
                PhaseOutcome::skipped(Phase::Outdated, reason.clone(), vec![event]),
                PhaseOutcome::skipped(Phase::Stale, reason, Vec::new()),
            ])
        }
    }
}

enum CcuFailure {
    Missing,
    Failed(String),
}

fn tool_skip(phases: &[Phase], reason: &str) -> ToolSkipEvent {
    ToolSkipEvent {
        phase: phases[0],
        tool: TOOL,
        reason: reason.to_owned(),
        phases: phases.to_vec(),
    }
}

fn try_run(project_root: &Path) -> Result<CcuOutput, CcuFailure> {
    let run = match output::run_captured_with_env_and_deadline(
        TOOL,
        &["--json"],
        project_root,
        &[],
        CCU_DEADLINE,
        None,
        crate::shutdown::ChildIsolation::Inherit,
    ) {
        Ok(r) => r,
        Err(DevError::Spawn { error, .. }) if error.kind() == ErrorKind::NotFound => {
            return Err(CcuFailure::Missing);
        }
        Err(err) => return Err(CcuFailure::Failed(format!("failed to run {TOOL}: {err}"))),
    };
    if run.killed_on_deadline() {
        return Err(CcuFailure::Failed(format!(
            "killed after {}s with no answer (network trouble?)",
            CCU_DEADLINE.as_secs()
        )));
    }
    let output = run.captured;
    if !output.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output
            .code()
            .map_or("signal".to_string(), |c| c.to_string());
        let stderr_trimmed = stderr.trim();
        return Err(CcuFailure::Failed(if stderr_trimmed.is_empty() {
            format!("exited with {code}")
        } else {
            format!("exited with {code}: {stderr_trimmed}")
        }));
    }

    parse_output(&output.stdout).map_err(CcuFailure::Failed)
}

fn parse_output(stdout: &[u8]) -> Result<CcuOutput, String> {
    let parsed: CcuOutput = serde_json::from_slice(stdout)
        .map_err(|error| format!("could not parse --json output: {error}"))?;
    if parsed.schema_version != SUPPORTED_SCHEMA {
        return Err(format!(
            "schema_version={} but brokkr expects {SUPPORTED_SCHEMA}",
            parsed.schema_version
        ));
    }
    Ok(parsed)
}

fn outcomes_from_output(parsed: CcuOutput, now: SystemTime) -> Vec<PhaseOutcome> {
    let clock = now_julian_day(now);
    let (outdated, stale) = events_from_output(parsed, clock.as_ref().ok().copied());
    let mut stale = match clock {
        Ok(_) => PhaseOutcome::ran(Phase::Stale, stale),
        Err(reason) => {
            let event = DepsEvent::ToolFailed(tool_skip(&[Phase::Stale], &reason));
            PhaseOutcome::skipped(Phase::Stale, reason, vec![event])
        }
    };
    // Preserve the NDJSON marker after the upgrade results. Incomplete
    // events describe coverage explicitly, including on successful calls.
    stale.events.push(DepsEvent::OutdatedComplete);
    vec![PhaseOutcome::ran(Phase::Outdated, outdated), stale]
}

fn events_from_output(parsed: CcuOutput, now_jdn: Option<i64>) -> (Vec<DepsEvent>, Vec<DepsEvent>) {
    let mut outdated = Vec::new();
    let mut stale = Vec::new();
    let mut seen_outdated = HashSet::new();
    let mut seen_stale = HashSet::new();
    let mut outdated_gaps = BTreeSet::new();
    let mut stale_gaps = BTreeSet::new();
    for error in parsed.errors {
        let reason = format!("{}: {}", error.package, error.message);
        outdated_gaps.insert(reason.clone());
        stale_gaps.insert(reason);
    }
    for check in parsed.checks {
        let name = check.dependency.name.clone();
        let Some(latest) = check.latest.filter(|_| !check.check_failed) else {
            let reason = format!("{name}: no registry version returned");
            outdated_gaps.insert(reason.clone());
            stale_gaps.insert(reason);
            continue;
        };

        match upgrade_event(
            check.dependency,
            &latest,
            check.installed,
            check.target,
            check.severity.as_deref(),
        ) {
            Ok(Some(event))
                if seen_outdated.insert((
                    event.krate.clone(),
                    event.installed.clone(),
                    event.latest.clone(),
                    event.target.clone(),
                )) =>
            {
                outdated.push(DepsEvent::Outdated(event));
            }
            Err(reason) => {
                outdated_gaps.insert(reason);
            }
            Ok(_) => {}
        }

        if let Some(now_jdn) = now_jdn {
            let dated_release = check
                .latest_released_at
                .and_then(|date| age_days_from(&date, now_jdn).map(|age_days| (date, age_days)));
            match dated_release {
                Some((released_at, age_days)) => {
                    if let Some(severity) = classify_age(age_days)
                        && seen_stale.insert((name.clone(), latest.clone()))
                    {
                        stale.push(DepsEvent::Stale(StaleEvent {
                            krate: name,
                            version: latest,
                            released_at,
                            age_days: u64::try_from(age_days).unwrap_or(0),
                            severity,
                        }));
                    }
                }
                None => {
                    stale_gaps.insert(format!("{name}: release date unavailable for {latest}"));
                }
            }
        }
    }
    for (phase, gaps, events) in [
        (Phase::Outdated, outdated_gaps, &mut outdated),
        (Phase::Stale, stale_gaps, &mut stale),
    ] {
        events.extend(
            gaps.into_iter()
                .map(|reason| DepsEvent::CcuIncomplete(IncompleteEvent { phase, reason })),
        );
    }
    (outdated, stale)
}

fn upgrade_event(
    dependency: CcuDependency,
    latest: &str,
    installed: Option<String>,
    target: Option<String>,
    severity: Option<&str>,
) -> Result<Option<OutdatedEvent>, String> {
    let CcuDependency {
        name,
        source_file,
        line_number,
    } = dependency;
    let Some(installed) = installed else {
        // A declaration may be legitimate without a locked baseline.
        return Err(format!(
            "{name}: registry latest {latest}, installed version unavailable"
        ));
    };
    let Some(severity) = severity else {
        return if installed == latest {
            Ok(None)
        } else {
            Err(format!(
                "{name}: installed {installed}, registry latest {latest}, no upgrade classification"
            ))
        };
    };
    let Some(classification) = OutdatedSeverity::parse(severity) else {
        return Err(format!(
            "{name}: installed {installed}, registry latest {latest}, unknown severity {severity:?}"
        ));
    };
    let Some(target) = target else {
        return Err(format!(
            "{name}: installed {installed}, registry latest {latest}, upgrade target unavailable"
        ));
    };
    Ok(Some(OutdatedEvent {
        krate: name,
        installed,
        latest: latest.to_owned(),
        target,
        severity: classification,
        source_file,
        line_number,
    }))
}

fn classify_age(age_days: i64) -> Option<StaleSeverity> {
    if age_days >= ABANDONED_DAYS {
        Some(StaleSeverity::Abandoned)
    } else if age_days >= STALE_DAYS {
        Some(StaleSeverity::Stale)
    } else {
        None
    }
}

/// Returns days between `now` and the date encoded in `released_at`.
/// Accepts any ISO-8601-like string whose first 10 characters are
/// `YYYY-MM-DD`; the rest (time, fraction, timezone offset) is
/// ignored - day granularity is plenty for the 240-day age threshold.
fn age_days_from(released_at: &str, now_jdn: i64) -> Option<i64> {
    let (y, mo, d) = parse_iso_date(released_at)?;
    Some(now_jdn - julian_day(y, mo, d))
}

fn parse_iso_date(s: &str) -> Option<(i32, u32, u32)> {
    let bytes = s.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = std::str::from_utf8(&bytes[0..4]).ok()?.parse().ok()?;
    let month = std::str::from_utf8(&bytes[5..7]).ok()?.parse().ok()?;
    let day = std::str::from_utf8(&bytes[8..10]).ok()?.parse().ok()?;
    Some((year, month, day))
}

/// Julian Day Number for a Gregorian date. Subtracting two JDNs gives
/// the day difference - no calendar math needed in the caller.
/// Formula from Richards (2013), via the Wikipedia "Julian day" article.
fn julian_day(y: i32, mo: u32, d: u32) -> i64 {
    let a = (14i64 - mo as i64) / 12;
    let yy = y as i64 + 4800 - a;
    let mm = mo as i64 + 12 * a - 3;
    d as i64 + (153 * mm + 2) / 5 + 365 * yy + yy / 4 - yy / 100 + yy / 400 - 32045
}

fn now_julian_day(now: SystemTime) -> Result<i64, String> {
    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock is before the Unix epoch".to_string())?
        .as_secs();
    // 2440588 is the JDN of 1970-01-01. as_secs() returns u64;
    // dividing by 86400 brings it well within i64 range for any
    // sane wall-clock value.
    Ok(2440588 + i64::try_from(now_secs / 86400).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn schema_one_requires_checks() {
        assert!(parse_output(br#"{"schema_version":1}"#).is_err());
        assert!(parse_output(br#"{"schema_version":1,"checks":[]}"#).is_ok());
    }

    #[test]
    fn incomplete_upgrade_rows_do_not_hide_stale_or_known_upgrades() {
        let parsed = parse_output(
            br#"{
            "schema_version": 1,
            "checks": [
                {"dependency": {"name": "unknown", "source_file": "Cargo.toml", "line_number": 1},
                 "installed": "1.0.0", "latest": "2.0.0", "severity": "future_kind",
                 "latest_released_at": "1970-01-01"},
                {"dependency": {"name": "unlocked", "source_file": "Cargo.toml", "line_number": 2},
                 "installed": null, "latest": "3.0.0"},
                {"dependency": {"name": "failed", "source_file": "Cargo.toml", "line_number": 3},
                 "latest": null, "check_failed": true},
                {"dependency": {"name": "valid", "source_file": "Cargo.toml", "line_number": 4},
                 "installed": "1.0.0", "latest": "2.0.0", "target": "2.0.0", "severity": "major"}
            ]
        }"#,
        )
        .unwrap();

        let (outdated, stale) = events_from_output(parsed, Some(julian_day(2023, 1, 1)));
        assert_eq!(outdated.len(), 4);
        assert!(matches!(&outdated[0], DepsEvent::Outdated(event) if event.krate == "valid"));
        assert!(outdated.iter().any(|event| {
            matches!(event, DepsEvent::CcuIncomplete(gap) if gap.reason.contains("latest 3.0.0"))
        }));
        assert!(matches!(&stale[0], DepsEvent::Stale(event) if event.krate == "unknown"));
    }

    #[test]
    fn upgrade_targets_stay_distinct_from_each_other_and_registry_latest() {
        let parsed = parse_output(
            br#"{
            "schema_version": 1,
            "checks": [
                {"dependency": {"name": "sample", "source_file": "Cargo.toml", "line_number": 1},
                 "installed": "1.0.0", "latest": "3.0.0", "target": "1.0.1", "severity": "patch",
                 "latest_released_at": "1970-01-01"},
                {"dependency": {"name": "sample", "source_file": "Cargo.toml", "line_number": 2},
                 "installed": "1.0.0", "latest": "3.0.0", "target": "1.1.0", "severity": "minor",
                 "latest_released_at": "1970-01-01"},
                {"dependency": {"name": "missing", "source_file": "Cargo.toml", "line_number": 3},
                 "installed": "1.0.0", "latest": "3.0.0", "severity": "major",
                 "latest_released_at": "1970-01-01"}
            ]
        }"#,
        )
        .unwrap();
        let (outdated, stale) = events_from_output(parsed, Some(julian_day(2023, 1, 1)));
        for (event, target, severity) in [
            (&outdated[0], "1.0.1", "patch"),
            (&outdated[1], "1.1.0", "minor"),
        ] {
            let value = serde_json::to_value(event).unwrap();
            assert_eq!(value["target"], target);
            assert_eq!(value["latest"], "3.0.0");
            assert_eq!(value["severity"], severity);
        }
        assert!(matches!(&outdated[2], DepsEvent::CcuIncomplete(gap)
            if gap.reason.contains("upgrade target unavailable")));
        assert_eq!(stale.len(), 2);
        assert!(
            stale.iter().all(|event| {
                matches!(event, DepsEvent::Stale(event) if event.version == "3.0.0")
            })
        );
    }

    #[test]
    fn pre_epoch_clock_skips_only_stale() {
        let parsed = parse_output(br#"{"schema_version":1,"checks":[]}"#).unwrap();
        let outcomes = outcomes_from_output(parsed, UNIX_EPOCH - Duration::from_secs(1));
        assert!(outcomes[0].did_run());
        assert!(!outcomes[1].did_run());
        assert!(matches!(
            outcomes[1].events.first(),
            Some(DepsEvent::ToolFailed(_))
        ));
    }

    #[test]
    fn parses_iso_with_offset() {
        assert_eq!(
            parse_iso_date("2024-11-12T18:34:21.123456+00:00"),
            Some((2024, 11, 12))
        );
    }

    #[test]
    fn parses_iso_with_zulu() {
        assert_eq!(parse_iso_date("2023-04-15T07:00:00Z"), Some((2023, 4, 15)));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_iso_date("nope").is_none());
        assert!(parse_iso_date("2023/04/15").is_none());
    }

    #[test]
    fn julian_day_matches_known_values() {
        // 1970-01-01 = JDN 2440588
        assert_eq!(julian_day(1970, 1, 1), 2440588);
        // 2000-01-01 = JDN 2451545
        assert_eq!(julian_day(2000, 1, 1), 2451545);
        // One year later
        assert_eq!(julian_day(2001, 1, 1) - julian_day(2000, 1, 1), 366);
    }

    #[test]
    fn classify_thresholds() {
        assert_eq!(classify_age(239), None);
        assert_eq!(classify_age(240), Some(StaleSeverity::Stale));
        assert_eq!(classify_age(729), Some(StaleSeverity::Stale));
        assert_eq!(classify_age(730), Some(StaleSeverity::Abandoned));
        assert_eq!(classify_age(3000), Some(StaleSeverity::Abandoned));
    }

    #[test]
    fn julian_day_uses_injected_time_and_rejects_pre_epoch() {
        let epoch = UNIX_EPOCH;
        assert_eq!(now_julian_day(epoch).unwrap(), 2440588);
        assert_eq!(
            now_julian_day(epoch + Duration::from_secs(86400)).unwrap(),
            2440589
        );
        assert!(now_julian_day(epoch - Duration::from_secs(1)).is_err());
    }

    #[test]
    fn output_conversion_deduplicates_findings_and_keeps_the_completion_marker() {
        let check = || CcuCheck {
            dependency: CcuDependency {
                name: "sample".into(),
                source_file: "Cargo.toml".into(),
                line_number: 7,
            },
            installed: Some("1.0.0".into()),
            latest: Some("2.0.0".into()),
            target: Some("2.0.0".into()),
            severity: Some("major".into()),
            check_failed: false,
            latest_released_at: Some("2020-01-01T00:00:00Z".into()),
        };
        let parsed = CcuOutput {
            schema_version: SUPPORTED_SCHEMA,
            checks: vec![check(), check()],
            errors: Vec::new(),
        };
        let outcomes =
            outcomes_from_output(parsed, UNIX_EPOCH + Duration::from_secs(1_672_531_200));
        assert_eq!(outcomes[0].events.len(), 1);
        assert_eq!(outcomes[1].events.len(), 2);
        assert!(matches!(
            outcomes[1].events.last(),
            Some(DepsEvent::OutdatedComplete)
        ));
    }
}
