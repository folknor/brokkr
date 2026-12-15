//! Building one bench-store document from a legacy run or an orphan capture.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Command;

use brokkr_bench_store::{
    BoundParam, Build, Child, ChildEnding, Clock, Conditions, DOCUMENT_FORMAT, Evidence, Iteration,
    IterationOutcome, Loss, Measurement, ParamValue, Record, ResolvedBuild, RunDocument,
    RunOutcome, SidecarCounts,
};
use serde_json::{Map, Value, json};

use crate::source::{Capture, ResultRun, Row, RunEvidence, int, text};

pub const IMPORTED_ON: &str = "2026-12-11";
const RESULTS_VERSION: &str = "legacy-import (results.db)";
const SIDECAR_VERSION: &str = "legacy-import (sidecar.db)";
const ORPHAN_REASON: &str = "legacy sidecar capture with no results.db row";
const UNKNOWN_ENDING: &str = "ending unknown: legacy import; the source recorded none";

fn config(source: &str) -> String {
    format!(
        "# brokkr-config-v1\n\
         # Imported from the retired per-project {source} on {IMPORTED_ON}.\n\
         [legacy]\n\
         description = \"Imported from the retired results.db and sidecar.db on {IMPORTED_ON}: \
         walls as the typed harness recorded them, no script, conditions as recorded. \
         The original rows are in each iteration's record under legacy.\"\n\
         source = \"{source}\"\n"
    )
}

/// Full shas for the short ones legacy rows store, per project repository.
pub struct Git {
    programs: PathBuf,
    cache: HashMap<(String, String), Option<String>>,
}

impl Git {
    pub fn new(programs: PathBuf) -> Self {
        Self {
            programs,
            cache: HashMap::new(),
        }
    }

    /// The full sha, or the stored prefix right-padded with zeros when no
    /// repository resolves it (the record keeps the original).
    fn resolve(&mut self, project: &str, short: &str) -> (String, bool) {
        let short = short.trim().to_ascii_lowercase();
        let key = (project.to_owned(), short.clone());
        let found = self
            .cache
            .entry(key)
            .or_insert_with(|| {
                if short.is_empty() || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                let out = Command::new("git")
                    .arg("-C")
                    .arg(self.programs.join(project))
                    .args(["rev-parse", "--verify", "--quiet"])
                    .arg(format!("{short}^{{commit}}"))
                    .output()
                    .ok()?;
                let full = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                (out.status.success() && full.len() == 40).then_some(full)
            })
            .clone();
        match found {
            Some(full) => (full, true),
            None => {
                let mut padded: String = short
                    .chars()
                    .filter(char::is_ascii_hexdigit)
                    .take(40)
                    .collect();
                while padded.len() < 40 {
                    padded.push('0');
                }
                (padded, false)
            }
        }
    }
}

/// `YYYY-MM-DD HH:MM:SS`, UTC, to unix milliseconds.
pub fn parse_timestamp(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = text.split_once([' ', 'T'])?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut t = time
        .trim_end_matches('Z')
        .split(':')
        .map(|p| p.parse::<f64>().ok());
    let (hh, mm, ss) = (t.next()??, t.next()??, t.next().flatten().unwrap_or(0.0));
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days as f64 * 86_400.0 + hh * 3600.0 + mm * 60.0 + ss;
    Some((secs * 1000.0).round() as i64)
}

fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_owned()
}

fn bench_name(prefix: &str, command: &str, mode: Option<&str>) -> String {
    let mut name = format!("{prefix}{}", slug(command));
    if let Some(mode) = mode.filter(|m| *m != "bench") {
        name.push('-');
        name.push_str(&slug(mode));
    }
    name
}

fn plain(value: String) -> BoundParam {
    BoundParam {
        many: false,
        from: None,
        values: vec![ParamValue {
            key: value,
            digest: None,
        }],
    }
}

/// The legacy uuid when it is already a run uuid, else a stable one derived
/// from the row's identity.
pub fn run_uuid(raw: Option<&str>, identity: &str) -> String {
    if let Some(raw) = raw {
        let lower = raw.trim().to_ascii_lowercase().replace('-', "");
        if brokkr_bench_store::valid_uuid(&lower) {
            return lower;
        }
    }
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(identity.as_bytes()))
}

fn artifact(meta: Option<&Row>, uuid: &str) -> String {
    meta.and_then(|m| text(m, "binary_xxh128"))
        .map(|d| d.to_ascii_lowercase())
        .filter(|d| brokkr_bench_store::valid_uuid(d))
        .unwrap_or_else(|| {
            format!(
                "{:032x}",
                xxhash_rust::xxh3::xxh3_128(format!("legacy:{uuid}").as_bytes())
            )
        })
}

fn ending(meta: Option<&Row>) -> Option<ChildEnding> {
    let meta = meta?;
    if let Some(raw) = text(meta, "ending") {
        let (kind, rest) = raw.split_once(':').unwrap_or((raw.as_str(), ""));
        return Some(match kind {
            "exited" => ChildEnding::Exited {
                code: rest.parse().ok()?,
            },
            "signalled" | "signal" => ChildEnding::Signalled {
                signal: rest.parse().ok()?,
            },
            "stop_marker" => ChildEnding::StopMarker {
                marker: rest.to_owned(),
            },
            "interrupted" => ChildEnding::Interrupted,
            _ => return None,
        });
    }
    int(meta, "exit_code")
        .and_then(|c| i32::try_from(c).ok())
        .map(|code| ChildEnding::Exited { code })
}

fn stride<T>(items: Vec<(usize, T)>, cap: usize) -> (Vec<(usize, T)>, bool) {
    if items.len() <= cap {
        return (items, false);
    }
    if cap == 0 {
        return (Vec::new(), true);
    }
    let len = items.len();
    let keep: BTreeSet<usize> = (0..cap).map(|i| i * len / cap).collect();
    (
        items
            .into_iter()
            .enumerate()
            .filter(|(i, _)| keep.contains(i))
            .map(|(_, item)| item)
            .collect(),
        true,
    )
}

/// One child's evidence held to its share of the run-wide budget: terminals
/// and the stop marker kept first, the rest thinned evenly.
fn evidence(run: &RunEvidence, share: &SidecarCounts, stop: Option<&str>) -> Evidence {
    let (samples, samples_capped) = stride(
        run.samples.iter().cloned().enumerate().collect(),
        share.samples,
    );
    let mut priority = Vec::new();
    let mut markers = Vec::new();
    let mut counters = Vec::new();
    for (pos, record) in run.records.iter().enumerate() {
        match record {
            Record::Terminal { .. } => priority.push((pos, ())),
            Record::Marker { name, .. } if Some(name.as_str()) == stop => priority.push((pos, ())),
            Record::Marker { .. } => markers.push((pos, ())),
            Record::Counter { .. } | Record::Sealing { .. } => counters.push((pos, ())),
        }
    }
    let (priority, cut_priority) = stride(priority, share.markers);
    let (markers, cut_markers) = stride(markers, share.markers - priority.len());
    let (counters, cut_counters) = stride(counters, share.counters);
    let kept: BTreeSet<usize> = priority
        .iter()
        .chain(&markers)
        .chain(&counters)
        .map(|(pos, ())| *pos)
        .collect();
    let records = run
        .records
        .iter()
        .enumerate()
        .filter(|(pos, _)| kept.contains(pos))
        .map(|(_, r)| r.clone())
        .collect();
    let calls_overflowed = run.call_ids.len() > share.call_ids;
    let calls_seen = run.call_ids.iter().take(share.call_ids).cloned().collect();
    let summary = run.summary.as_ref();
    let outliers = summary.and_then(|s| int(s, "clock_outliers")).unwrap_or(0);
    let min_us = summary.and_then(|s| int(s, "clock_outlier_min_us"));
    let clock = match (outliers, min_us) {
        (n, Some(min)) if n > 0 => Clock {
            outliers: n.unsigned_abs(),
            min_us: Some(min),
        },
        _ => Clock {
            outliers: 0,
            min_us: None,
        },
    };
    Evidence {
        samples: samples.into_iter().map(|(_, s)| s).collect(),
        cpu_tick_hz: None,
        records,
        loss: Loss {
            rejected_lines: 0,
            fifo_unread: false,
            records_capped: cut_priority || cut_markers || cut_counters,
            samples_capped,
            output_truncated: summary
                .and_then(|s| int(s, "capture_truncated"))
                .unwrap_or(0)
                != 0,
        },
        clock,
        calls_seen,
        calls_overflowed,
    }
}

fn share(children: usize) -> SidecarCounts {
    let n = children.max(1);
    let run = SidecarCounts::RUN;
    SidecarCounts {
        samples: run.samples / n,
        markers: run.markers / n,
        counters: run.counters / n,
        call_ids: run.call_ids / n,
    }
}

fn last_stamp(run: &RunEvidence) -> i64 {
    let samples = run.samples.iter().map(|s| s.timestamp_us);
    let records = run.records.iter().map(|r| match r {
        Record::Marker { timestamp_us, .. }
        | Record::Counter { timestamp_us, .. }
        | Record::Sealing { timestamp_us, .. }
        | Record::Terminal { timestamp_us, .. } => *timestamp_us,
    });
    samples.chain(records).max().unwrap_or(0).max(0)
}

struct ChildPlan<'a> {
    run_idx: i64,
    run: &'a RunEvidence,
    wall_us: i64,
}

fn children(
    capture: &Capture,
    plans: &[Option<ChildPlan<'_>>],
    program: &str,
    argv: &[String],
) -> Vec<Vec<Child>> {
    let meta = capture.meta.as_ref();
    let count = plans.iter().flatten().count();
    let share = share(count);
    let session_ending = ending(meta);
    let clean = matches!(session_ending, Some(ChildEnding::Exited { code: 0 }));
    let last = capture.runs.keys().next_back().copied();
    let single = capture.runs.len() == 1;
    let stop = match &session_ending {
        Some(ChildEnding::StopMarker { marker }) => Some(marker.clone()),
        _ => None,
    };
    plans
        .iter()
        .map(|plan| {
            let Some(plan) = plan else { return Vec::new() };
            let ending = if clean || single || Some(plan.run_idx) == last {
                session_ending.clone()
            } else {
                None
            }
            .unwrap_or(ChildEnding::WaitFailed {
                reason: UNKNOWN_ENDING.to_owned(),
            });
            vec![Child {
                program: program.to_owned(),
                argv: argv.to_vec(),
                env: BTreeMap::new(),
                pid: if single {
                    meta.and_then(|m| int(m, "pid"))
                        .and_then(|p| u32::try_from(p).ok())
                } else {
                    None
                },
                origin_offset_us: 0,
                wall_us: plan.wall_us,
                ending,
                evidence: evidence(plan.run, &share, stop.as_deref()),
                hotpath: None,
                executable: None,
                stderr: None,
                measured: false,
                cache: None,
                boot: None,
            }]
        })
        .collect()
}

fn sidecar_json(capture: Option<&Capture>, run_idx: Option<i64>) -> Value {
    let Some(capture) = capture else {
        return Value::Null;
    };
    let run = run_idx.and_then(|i| capture.runs.get(&i));
    json!({
        "meta": capture.meta,
        "run_idx": run_idx,
        "summary": run.and_then(|r| r.summary.clone()),
        "calls": run.map(|r| r.calls.clone()),
        "samples_stored": run.map(|r| r.samples.len()),
        "records_stored": run.map(|r| r.records.len()),
    })
}

fn split_args(raw: Option<String>) -> Vec<String> {
    let Some(raw) = raw else { return Vec::new() };
    if raw.trim_start().starts_with('[')
        && let Ok(list) = serde_json::from_str::<Vec<String>>(&raw)
    {
        return list;
    }
    raw.split_whitespace().map(str::to_owned).collect()
}

/// A results.db run, with the capture that shares its uuid if any.
pub fn from_result(
    uuid: &str,
    run: &ResultRun,
    capture: Option<&Capture>,
    git: &mut Git,
    dir_project: &str,
) -> Result<RunDocument, String> {
    let row = &run.row;
    let uuid = uuid.to_owned();
    let project = text(row, "project").unwrap_or_else(|| dir_project.to_owned());
    let command = text(row, "command").ok_or("a run with no command")?;
    let mode = text(row, "mode").or_else(|| text(row, "variant"));
    let timestamp = text(row, "timestamp").ok_or("a run with no timestamp")?;
    let started =
        parse_timestamp(&timestamp).ok_or_else(|| format!("unparsed timestamp {timestamp:?}"))?;
    let raw_commit = text(row, "commit").unwrap_or_default();
    let dirty = raw_commit.contains("dirty");
    let short = raw_commit.split(['-', '+']).next().unwrap_or_default();
    let (commit, resolved) = git.resolve(&project, short);

    let row_wall = int(row, "elapsed_us")
        .or_else(|| int(row, "elapsed_ms").map(|ms| ms * 1000))
        .ok_or("a run with no wall")?
        .max(0);

    let mut env = BTreeMap::new();
    for kv in &run.kv {
        if let Some(key) = text(kv, "key").and_then(|k| k.strip_prefix("env.").map(str::to_owned)) {
            let value = text(kv, "value_text")
                .or_else(|| text(kv, "value_int"))
                .or_else(|| text(kv, "value_real"))
                .unwrap_or_default();
            env.insert(key, value);
        }
    }

    let mut params = BTreeMap::new();
    if let Some(mode) = &mode {
        params.insert("mode".to_owned(), plain(mode.clone()));
    }
    if let Some(input) = text(row, "input_file") {
        params.insert("input".to_owned(), plain(input));
    }
    let arm = text(row, "arm_key")
        .or_else(|| text(row, "brokkr_args"))
        .or_else(|| text(row, "cli_args"));
    if let Some(arm) = arm {
        params.insert("arm".to_owned(), plain(arm));
    }
    let profile = text(row, "cargo_profile");
    params.insert(
        "profile".to_owned(),
        plain(profile.clone().unwrap_or_else(|| format!("unknown:{uuid}"))),
    );
    if let Some(features) = text(row, "cargo_features") {
        params.insert("features".to_owned(), plain(features));
    }
    if !env.is_empty() {
        let joined = env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        params.insert("env".to_owned(), plain(joined));
    }

    // The series, unless its first minimum is not the recorded wall: then
    // one aggregate iteration carries the recorded wall.
    let series: Vec<(i64, i64)> = run
        .iterations
        .iter()
        .filter_map(|it| {
            let wall =
                int(it, "elapsed_us").or_else(|| int(it, "elapsed_ms").map(|ms| ms * 1000))?;
            Some((int(it, "run_idx").unwrap_or(0), wall.max(0)))
        })
        .collect();
    let series_min = series.iter().map(|(_, w)| *w).min();
    let use_series = !series.is_empty() && series_min == Some(row_wall);

    let legacy = json!({
        "source": "results.db",
        "imported": IMPORTED_ON,
        "commit_resolved": resolved,
        "row": row,
        "kv": run.kv,
        "distribution": run.distribution,
        "iterations": run.iterations,
        "hotpath": run.hotpath,
    });
    let record = |run_idx: Option<i64>, aggregate: bool| -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("legacy".to_owned(), legacy.clone());
        map.insert(
            "legacy_iteration".to_owned(),
            if aggregate {
                json!("aggregate")
            } else {
                json!(run_idx)
            },
        );
        map.insert("legacy_sidecar".to_owned(), sidecar_json(capture, run_idx));
        map
    };

    let program = capture
        .and_then(|c| c.meta.as_ref())
        .and_then(|m| text(m, "binary_path"))
        .unwrap_or_else(|| command.clone());
    let child_argv = split_args(text(row, "cli_args"));

    let (walls, mapping): (Vec<(Option<i64>, i64)>, bool) = if use_series {
        (series.iter().map(|(i, w)| (Some(*i), *w)).collect(), false)
    } else {
        let idx = capture.and_then(|c| {
            let best = c.meta.as_ref().and_then(|m| int(m, "best_run_idx"));
            match best {
                Some(b) if c.runs.contains_key(&b) => Some(b),
                _ if c.runs.len() == 1 => c.runs.keys().next().copied(),
                _ => None,
            }
        });
        (vec![(idx, row_wall)], true)
    };
    let plans: Vec<Option<ChildPlan<'_>>> = walls
        .iter()
        .map(|(idx, wall)| {
            let idx = (*idx)?;
            let run = capture?.runs.get(&idx)?;
            Some(ChildPlan {
                run_idx: idx,
                run,
                wall_us: *wall,
            })
        })
        .collect();
    let kids = capture.map_or_else(
        || vec![Vec::new(); walls.len()],
        |c| children(c, &plans, &program, &child_argv),
    );
    let iterations: Vec<Iteration> = walls
        .iter()
        .zip(kids)
        .map(|((idx, wall), children)| Iteration {
            outcome: IterationOutcome::Completed { verdict: None },
            wall_us: Some(*wall),
            record: Some(record(*idx, mapping)),
            children,
            host: None,
            reset: None,
        })
        .collect();

    let features: Vec<String> = text(row, "cargo_features")
        .map(|f| {
            f.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(RunDocument {
        format: DOCUMENT_FORMAT,
        uuid: uuid.clone(),
        project: project.clone(),
        bench: bench_name("legacy-", &command, mode.as_deref()),
        checkout: format!("/home/folk/Programs/{project}"),
        hostname: text(row, "hostname").unwrap_or_else(|| "unknown".to_owned()),
        commit,
        dirty,
        subject: text(row, "subject"),
        started_unix_ms: started,
        brokkr_version: RESULTS_VERSION.to_owned(),
        argv: split_args(text(row, "brokkr_args")),
        conditions: Conditions {
            kernel: text(row, "kernel"),
            cpu_governor: text(row, "cpu_governor"),
            avail_memory_mb: int(row, "avail_memory_mb"),
            captured_env: env,
            previous_command: None,
            fstrim_timer_unix_ms: None,
        },
        build: Build {
            target: None,
            profile: profile.unwrap_or_else(|| "unknown".to_owned()),
            features: features.clone(),
            default_features: true,
            resolved: Some(ResolvedBuild {
                bin: project,
                features,
            }),
            artifact: Some(artifact(capture.and_then(|c| c.meta.as_ref()), &uuid)),
            lfs_pointers: None,
            lockfile: None,
            rustflags: None,
        },
        measurement: Measurement::Timing,
        params,
        config: config("results.db"),
        iterations_requested: u32::try_from(iterations.len()).unwrap_or(1),
        outcome: RunOutcome::Completed,
        iterations,
        schedule: None,
    })
}

/// The project a capture's binary path names, else the directory's.
fn capture_project(meta: Option<&Row>, dir_project: &str) -> String {
    let path = meta
        .and_then(|m| text(m, "binary_path"))
        .unwrap_or_default();
    if let Some((_, rest)) = path.split_once("/Programs/")
        && let Some(name) = rest.split('/').next().filter(|n| !n.is_empty())
    {
        // A --commit worktree: .brokkr-worktree-PROJECT-SHA.
        if let Some(worktree) = name.strip_prefix(".brokkr-worktree-")
            && let Some((project, _)) = worktree.rsplit_once('-')
        {
            return project.to_owned();
        }
        return name.to_owned();
    }
    if let Some((_, rest)) = path.split_once("/worktrees/")
        && let Some((name, _)) = rest.split('/').next().and_then(|n| n.rsplit_once('-'))
    {
        return name.to_owned();
    }
    dir_project.to_owned()
}

/// A capture with no results.db row: a failed run that keeps its evidence,
/// has no result and pairs with nothing. `None` when it carries no date.
pub fn from_capture(
    uuid: &str,
    capture: &Capture,
    git: &mut Git,
    host: &str,
    dir_project: &str,
    projects: &[String],
) -> Result<Option<RunDocument>, String> {
    let meta = capture.meta.as_ref();
    let Some(epoch) = meta.and_then(|m| int(m, "run_start_epoch")) else {
        return Ok(None);
    };
    let guess = capture_project(meta, dir_project);
    let command = meta
        .and_then(|m| text(m, "command"))
        .unwrap_or_else(|| "unknown".to_owned());
    let command_name = command
        .split_whitespace()
        .next()
        .unwrap_or("unknown")
        .rsplit('/')
        .next()
        .unwrap_or("unknown")
        .to_owned();
    let mode = meta.and_then(|m| text(m, "mode"));
    let short = meta.and_then(|m| text(m, "git_commit")).unwrap_or_default();
    // The binary's path can name the wrong checkout (a build run from
    // another project's tree): the project is the one whose repository
    // knows the commit, the guess first.
    let mut project = guess.clone();
    let (mut commit, mut resolved) = git.resolve(&guess, &short);
    if !resolved {
        for candidate in projects.iter().filter(|p| **p != guess) {
            let (full, ok) = git.resolve(candidate, &short);
            if ok {
                project.clone_from(candidate);
                commit = full;
                resolved = true;
                break;
            }
        }
    }
    let uuid = run_uuid(Some(uuid), &format!("sidecar|{host}|{uuid}"));

    let mut params = BTreeMap::new();
    if let Some(mode) = &mode {
        params.insert("mode".to_owned(), plain(mode.clone()));
    }
    if let Some(dataset) = meta.and_then(|m| text(m, "dataset")) {
        params.insert("input".to_owned(), plain(dataset));
    }
    params.insert("profile".to_owned(), plain(format!("unknown:{uuid}")));

    let program = meta
        .and_then(|m| text(m, "binary_path"))
        .unwrap_or_else(|| command.clone());
    let plans: Vec<Option<ChildPlan<'_>>> = capture
        .runs
        .iter()
        .map(|(idx, run)| {
            Some(ChildPlan {
                run_idx: *idx,
                run,
                wall_us: last_stamp(run),
            })
        })
        .collect();
    let kids = children(
        capture,
        &plans,
        &program,
        &split_args(Some(command.clone())),
    );
    let iterations: Vec<Iteration> = capture
        .runs
        .keys()
        .zip(kids)
        .map(|(idx, children)| {
            let mut record = Map::new();
            record.insert(
                "legacy".to_owned(),
                json!({ "source": "sidecar.db", "imported": IMPORTED_ON, "host": host, "commit_resolved": resolved }),
            );
            record.insert("legacy_iteration".to_owned(), json!(idx));
            record.insert("legacy_sidecar".to_owned(), sidecar_json(Some(capture), Some(*idx)));
            Iteration {
                outcome: IterationOutcome::Failed {
                    reason: ORPHAN_REASON.to_owned(),
                },
                wall_us: None,
                record: Some(record),
                children,
                host: None,
                reset: None,
            }
        })
        .collect();
    Ok(Some(RunDocument {
        format: DOCUMENT_FORMAT,
        uuid,
        project: project.clone(),
        bench: bench_name("legacy-sidecar-", &command_name, mode.as_deref()),
        checkout: format!("/home/folk/Programs/{project}"),
        hostname: host.to_owned(),
        commit,
        dirty: false,
        subject: None,
        started_unix_ms: epoch.saturating_mul(1000),
        brokkr_version: SIDECAR_VERSION.to_owned(),
        argv: Vec::new(),
        conditions: Conditions {
            kernel: None,
            cpu_governor: None,
            avail_memory_mb: None,
            captured_env: BTreeMap::new(),
            previous_command: None,
            fstrim_timer_unix_ms: None,
        },
        build: Build {
            target: None,
            profile: "unknown".to_owned(),
            features: Vec::new(),
            default_features: true,
            resolved: None,
            artifact: None,
            lfs_pointers: None,
            lockfile: None,
            rustflags: None,
        },
        measurement: Measurement::Timing,
        params,
        config: config("sidecar.db"),
        iterations_requested: u32::try_from(iterations.len().max(1)).unwrap_or(1),
        outcome: RunOutcome::Failed {
            reason: ORPHAN_REASON.to_owned(),
        },
        iterations,
        schedule: None,
    }))
}
