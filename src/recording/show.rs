//! Reduce a prefix of a recording. Count overlapping intervals once within
//! each row and once across all work when finding the gaps.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::store;
use crate::error::DevError;
use crate::output::{ConsoleSession, format_duration};

#[derive(Default, Deserialize, Serialize)]
struct Report {
    version: u32,
    id: String,
    command: String,
    #[serde(default)]
    elapsed_us: u64,
    #[serde(default)]
    lock_us: u64,
    #[serde(default)]
    work_us: u64,
    #[serde(default)]
    unaccounted_us: u64,
    #[serde(default)]
    status: String,
    exit: Option<i32>,
    #[serde(default)]
    lost: u64,
    #[serde(default)]
    totals_us: BTreeMap<String, u64>,
    #[serde(default)]
    spans: Vec<Interval>,
}

#[derive(Deserialize, Serialize)]
struct Interval {
    span: Option<u64>,
    attempt: Option<u64>,
    kind: String,
    #[serde(default)]
    start_us: u64,
    end_us: Option<u64>,
    detail: Value,
}

impl Interval {
    fn duration(&self) -> u64 {
        self.end_us
            .unwrap_or_default()
            .saturating_sub(self.start_us)
    }
    fn name(&self, field: &str) -> &str {
        self.detail[field].as_str().unwrap_or("?")
    }
}

fn read(file: File) -> Result<Report, DevError> {
    let live = file.try_lock_shared().is_err();
    let mut lines = BufReader::new(file.take(store::MAX_RUN + 1024)).lines();
    let mut report: Report = lines
        .next()
        .transpose()?
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|r: &Report| r.version == super::VERSION)
        .ok_or_else(|| DevError::Refused("Unreadable profiling record".into()))?;
    let mut starts: BTreeMap<u64, usize> = BTreeMap::new();
    for line in lines {
        let Ok(row) = serde_json::from_str::<Value>(&line?) else {
            report.lost += 1;
            continue;
        };
        let at = row["at_us"].as_u64().unwrap_or_default();
        report.elapsed_us = report.elapsed_us.max(at);
        if let Some(exit) = row["exit"].as_i64() {
            report.exit = i32::try_from(exit).ok();
            report.lost = report
                .lost
                .saturating_add(row["lost"].as_u64().unwrap_or_default());
            break;
        }
        if let Some(id) = row["end"].as_u64() {
            if let Some(i) = starts.remove(&id) {
                report.spans[i].end_us = Some(at);
            }
            continue;
        }
        let Ok(mut interval) = serde_json::from_value::<Interval>(row) else {
            report.lost += 1;
            continue;
        };
        if let Some(id) = interval.span {
            starts.insert(id, report.spans.len());
            interval.start_us = at;
        }
        report.spans.push(interval);
    }
    report.status = match report.exit {
        Some(0) => "passed",
        Some(130) => "interrupted",
        Some(_) => "failed",
        None if live => "running",
        None => "broke off",
    }
    .to_owned();
    report.summarize();
    Ok(report)
}

#[derive(Default)]
struct Union {
    end: u64,
    total: u64,
}

impl Union {
    fn add(&mut self, start: u64, end: u64) {
        self.total += end.saturating_sub(start.max(self.end));
        self.end = self.end.max(end);
    }
}

impl Report {
    fn summarize(&mut self) {
        self.spans.sort_by_key(|s| s.start_us);
        let mut covered = Union::default();
        let mut sums = BTreeMap::<String, Union>::new();
        for span in &self.spans {
            let Some(end) = span.end_us else { continue };
            let end = end.min(self.elapsed_us);
            let name = match span.kind.as_str() {
                "phase" => format!("phase.{}", span.name("phase")),
                "queued" | "inventory" | "check" | "support" | "unfiltered" | "history_row" => {
                    continue;
                }
                other => other.to_owned(),
            };
            sums.entry(name).or_default().add(span.start_us, end);
            covered.add(span.start_us, end);
        }
        self.totals_us = sums.into_iter().map(|(k, v)| (k, v.total)).collect();
        self.lock_us = self.total("lock");
        self.work_us = self.elapsed_us - self.lock_us;
        self.unaccounted_us = self.elapsed_us - covered.total;
    }

    fn total(&self, key: &str) -> u64 {
        self.totals_us.get(key).copied().unwrap_or_default()
    }

    fn render(&self) -> String {
        let mut lines = vec![format!("{}  {}  {}", self.command, self.status, self.id)];
        if self
            .spans
            .iter()
            .any(|s| s.kind == "queued" && s.end_us.is_none())
        {
            lines.push("Lock wait still open at the last event".into());
        } else {
            let suffix = if self.exit.is_none() {
                " to last event"
            } else {
                ""
            };
            lines.push(format!(
                "{} elapsed{suffix}   {} waiting for the lock   {} work",
                time(self.elapsed_us),
                time(self.lock_us),
                time(self.work_us)
            ));
        }
        if self.lost > 0 {
            lines.push(format!(
                "Incomplete timing data ({} missing records)",
                self.lost
            ));
        }
        let mut phases = self
            .totals_us
            .iter()
            .filter_map(|(name, &us)| Some((us, name.strip_prefix("phase.")?)))
            .collect::<Vec<_>>();
        phases.retain(|&(us, _)| us >= 1000);
        phases.sort_unstable_by(|a, b| b.cmp(a));
        if !phases.is_empty() {
            lines.push("Longest parts of the check".into());
            for (us, name) in phases.into_iter().take(5) {
                lines.push(format!("{:>9}  {}", time(us), phase_name(name)));
            }
        }
        self.activities(&mut lines);
        self.longest(&mut lines);
        lines.push(format!("{} unaccounted for", time(self.unaccounted_us)));
        lines.join("\n")
    }

    fn activities(&self, lines: &mut Vec<String>) {
        let mut rows = [
            ("compiler", "Running compilers"),
            ("planning", "Planning Cargo builds"),
            ("inspection", "Planning builds for inspection"),
            ("check_plan", "Planning the check"),
            ("metadata", "Reading Cargo metadata"),
            ("store", "Managing saved builds"),
            ("listing", "Listing tests"),
            ("tests", "Running test programs"),
            ("output", "Waiting for output after exit"),
            ("script", "Running project checks"),
            ("preflight", "Checking files before the lock"),
            ("maintenance", "Removing leftovers"),
            ("history", "Saving command history"),
            ("child", "Running other programs, including Cargo"),
            ("cargo", "Cargo including planning and compilers"),
        ]
        .map(|(k, name)| {
            let us = if k == "child" && self.command == "check" {
                0
            } else {
                self.total(k)
            };
            (us, name, k)
        });
        rows.sort_unstable_by(|a, b| b.cmp(a));
        if rows[0].0 >= 1000 {
            lines.push("Time by activity (rows can overlap)".into());
        }
        for (us, name, kind) in rows.into_iter().filter(|r| r.0 >= 1000).take(8) {
            let count = self
                .spans
                .iter()
                .filter(|s| s.kind == kind && s.end_us.is_some())
                .count();
            let suffix = if count > 1
                && matches!(kind, "cargo" | "compiler" | "tests" | "listing" | "script")
            {
                format!(" ({count} calls)")
            } else {
                String::new()
            };
            lines.push(format!("{:>9}  {name}{suffix}", time(us)));
        }
    }

    fn longest(&self, lines: &mut Vec<String>) {
        if let Some(check) = self.spans.iter().find(|s| s.kind == "check")
            && (check.detail["fresh"] != 0 || check.detail["rebuilt"] != 0)
        {
            lines.push(format!(
                "{} outputs rebuilt, {} reused",
                check.detail["rebuilt"], check.detail["fresh"]
            ));
        }
        for (kind, label) in [
            ("program", "test program"),
            ("compiler", "compile"),
            ("script", "script"),
        ] {
            if let Some(s) = self
                .spans
                .iter()
                .filter(|s| s.kind == kind && s.duration() >= 100_000)
                .max_by_key(|s| s.duration())
            {
                let name = match kind {
                    "program" => format!("{} in {}", s.name("program"), s.name("lane")),
                    "compiler" => format!("{}/{}", s.name("package"), s.name("target")),
                    _ => s.name("label").to_string(),
                };
                lines.push(format!(
                    "Longest {label}   {}  {}",
                    time(s.duration()),
                    short(&name)
                ));
            }
        }
    }
}

fn short(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(50).collect()
}

fn time(us: u64) -> String {
    format_duration(Duration::from_micros(us))
}

fn phase_name(name: &str) -> &str {
    match name {
        "gremlins" => "Checking file contents",
        "dependency_rules" => "Checking dependency rules",
        "publish_cycle" => "Checking publication order",
        "textlint" => "Checking text rules",
        "fixture_lint" => "Checking test fixtures",
        "header" => "Checking file headers",
        "manifest" => "Checking manifests",
        "bench" => "Checking benchmarks",
        "clippy" => "Checking Rust code with Clippy",
        "rustdoc" => "Checking documentation",
        "member_check" => "Checking packages separately",
        "prepare" => "Building and preparing tests",
        "test" => "Test runs",
        "script_check" => "Project scripts",
        "coverage" => "Checking which tests ran",
        _ => name,
    }
}

pub(crate) fn show(
    console: &ConsoleSession,
    root: &Path,
    id: Option<&str>,
    json: bool,
) -> Result<(), DevError> {
    let file = store::find(root, id).map_err(|e| {
        DevError::Refused(format!("Cannot find that recording in this checkout ({e})"))
    })?;
    let report = read(file)?;
    let text = if json {
        serde_json::to_string(&report).map_err(|e| DevError::Internal(e.to_string()))?
    } else {
        report.render()
    };
    console.try_data_stdout(&text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::SCRATCH;

    #[test]
    fn parallel_compilers_and_nested_work_count_once() -> Result<(), DevError> {
        let root = SCRATCH.dir("profiling", "overlap");
        let file = root.join("record");
        std::fs::write(
            &file,
            r#"{"command":"check","version":1,"id":"example"}
{"kind":"lock","start_us":5,"end_us":25,"at_us":26,"detail":null}
{"span":1,"kind":"cargo","at_us":30,"detail":null}
{"end":1,"at_us":80}
{"kind":"compiler","attempt":1,"start_us":41,"end_us":73,"detail":null}
{"kind":"compiler","attempt":1,"start_us":32,"end_us":63,"detail":null}
{"exit":1,"at_us":100}
"#,
        )?;
        let report = read(File::open(file)?)?;
        assert_eq!(report.status, "failed");
        assert_eq!(report.lock_us, 20);
        assert_eq!(report.work_us, 80);
        assert_eq!(report.total("compiler"), 41);
        assert_eq!(report.unaccounted_us, 30);
        Ok(())
    }

    #[test]
    fn a_torn_tail_keeps_finished_intervals_and_open_starts() -> Result<(), DevError> {
        let root = SCRATCH.dir("profiling", "interrupted");
        let path = root.join("record");
        std::fs::write(
            &path,
            r#"{"command":"check","version":1,"id":"example"}
{"span":1,"kind":"listing","at_us":10,"detail":null}
{"end":1,"at_us":20}
{"span":2,"kind":"tests","at_us":25,"detail":null}
{"end":"#,
        )?;
        let file = File::open(&path)?;
        file.lock()?;
        assert_eq!(read(File::open(&path)?)?.status, "running");
        drop(file);
        let report = read(File::open(&path)?)?;
        assert_eq!(report.status, "broke off");
        assert_eq!(report.lost, 1);
        assert_eq!(report.total("listing"), 10);
        assert_eq!(report.spans[1].end_us, None);
        Ok(())
    }
}
