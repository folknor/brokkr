//! Reduce completed intervals. Count overlapping work once in each row,
//! then once across all activities to find the time left inside phases.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use super::Interval;
use serde::{Deserialize, Serialize};

use crate::error::DevError;
use crate::output::{ConsoleSession, format_duration};

#[derive(Deserialize, Serialize)]
struct Report {
    version: u32,
    id: String,
    command: String,
    elapsed_us: u64,
    exit: i32,
    lost: u64,
    #[serde(skip_deserializing)]
    spans: Vec<Interval>,
    #[serde(flatten, skip_deserializing)]
    summary: Summary,
}

#[derive(Default, Serialize)]
struct Summary {
    shared: bool,
    lock_us: u64,
    work_us: u64,
    outside_us: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    unexplained_in_phases_us: Option<u64>,
    totals_us: BTreeMap<String, u64>,
}

#[derive(Default)]
struct Union {
    end: u64,
    total: u64,
}

impl Union {
    fn add(&mut self, s: &Interval) {
        self.total += s.end_us.saturating_sub(s.start_us.max(self.end));
        self.end = self.end.max(s.end_us);
    }
}

fn activity(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "planning" => "Plan-only Cargo calls",
        "check_plan" => "Planning the check",
        "metadata" => "Reading Cargo metadata",
        "store" => "Managing saved builds",
        "listing" => "Listing tests",
        "tests" => "Test runner invocations",
        "nextest" => "Nextest sessions",
        "output" => "Waiting for output after exit",
        "script" => "Project scripts including background work",
        "preflight" => "Checking files before the lock",
        "maintenance" => "Removing leftovers",
        "history" => "Saving command history",
        "cargo" => "Cargo build calls including planning",
        _ => return None,
    })
}

impl Report {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut rows = bytes.split(|&c| c == b'\n');
        let mut report: Self = serde_json::from_slice(rows.next_back()?).ok()?;
        if report.version != super::VERSION {
            return None;
        }
        for row in rows {
            let s: Interval = serde_json::from_slice(row).ok()?;
            if s.start_us > s.end_us || s.end_us > report.elapsed_us {
                return None;
            }
            report.spans.push(s);
        }
        report.spans.sort_by_key(|s| s.start_us);
        report.summary = report.summarize();
        Some(report)
    }

    fn summarize(&self) -> Summary {
        let mut all = Union::default();
        let mut activities = Union::default();
        let mut sums = BTreeMap::<String, Union>::new();
        let mut summary = Summary::default();
        for s in &self.spans {
            let kind = s.kind.as_str();
            summary.shared |= kind == "shared";
            if s.start_us == s.end_us {
                continue;
            }
            let name = if kind == "phase" {
                summary.unexplained_in_phases_us = Some(0);
                format!("phase.{}", s.detail["phase"].as_str().unwrap_or("?"))
            } else if kind == "lock" || activity(kind).is_some() {
                activities.add(s);
                kind.to_owned()
            } else {
                continue;
            };
            all.add(s);
            sums.entry(name).or_default().add(s);
        }
        summary.totals_us = sums.into_iter().map(|(k, v)| (k, v.total)).collect();
        summary.lock_us = summary.totals_us.get("lock").copied().unwrap_or_default();
        summary.work_us = self.elapsed_us - summary.lock_us;
        summary.outside_us = self.elapsed_us - all.total;
        summary.unexplained_in_phases_us = summary
            .unexplained_in_phases_us
            .map(|_| all.total - activities.total);
        summary
    }

    fn render(&self) -> String {
        let s = &self.summary;
        let mut lines = vec![
            format!(
                "{}  command result {}  {}",
                self.command, self.exit, self.id
            ),
            format!(
                "{} elapsed   {} waiting for the lock   {} work",
                time(self.elapsed_us),
                time(s.lock_us),
                time(s.work_us)
            ),
        ];
        if s.shared {
            lines.push(
                "Shared result from another command. Lock wait includes waiting for its result."
                    .into(),
            );
        }
        if self.lost > 0 {
            lines.push(format!(
                "Incomplete observations ({} dropped events)",
                self.lost
            ));
        }
        for phases in [true, false] {
            let mut rows = s
                .totals_us
                .iter()
                .filter_map(|(key, &us)| {
                    let name = if phases {
                        key.strip_prefix("phase.")?
                    } else {
                        activity(key)?
                    };
                    (us >= 1000).then_some((us, name, key))
                })
                .collect::<Vec<_>>();
            rows.sort_unstable_by(|a, b| b.cmp(a));
            if !rows.is_empty() {
                lines.push(
                    if phases {
                        "Check phases (background scripts measured at join)"
                    } else {
                        "Activities (rows can overlap)"
                    }
                    .into(),
                );
            }
            for (us, name, key) in rows {
                let count = self.spans.iter().filter(|i| i.kind == *key).count();
                let suffix = if count > 1 {
                    format!(" ({count})")
                } else {
                    String::new()
                };
                lines.push(format!("{:>9}  {name}{suffix}", time(us)));
            }
        }
        if let Some(a) = self.spans.iter().find(|s| s.kind == "artifacts") {
            lines.push(format!(
                "Reported Cargo artifacts   {} rebuilt, {} reused",
                a.detail["rebuilt"], a.detail["fresh"]
            ));
        }
        if let Some(gap) = s.unexplained_in_phases_us {
            lines.push(format!(
                "{} inside phases without a measured activity",
                time(gap)
            ));
        }
        lines.push(format!(
            "{} outside phases, activities and lock wait",
            time(s.outside_us)
        ));
        lines.join("\n")
    }
}

fn time(us: u64) -> String {
    format_duration(Duration::from_micros(us))
}

/// Accept only the runner's complete, successful timeline for this sample.
pub(crate) fn check(root: &Path, id: &str, run: &str) -> Option<(Vec<Interval>, u64)> {
    let r = Report::parse(&super::store::read(root, Some(id)).ok()?)?;
    (r.id == id
        && r.command == "check"
        && r.exit == 0
        && r.lost == 0
        && !r.summary.shared
        && r.spans.iter().any(|s| {
            s.kind == "check"
                && s.detail["whole"] == true
                && s.detail["scope"] == "full"
                && s.detail["accounting_run"] == run
        }))
    .then_some((
        r.spans,
        r.summary
            .totals_us
            .get("cargo")
            .copied()
            .unwrap_or_default(),
    ))
}

pub(crate) fn show(
    console: &ConsoleSession,
    root: &Path,
    id: Option<&str>,
    json: bool,
) -> Result<(), DevError> {
    let bytes = super::store::read(root, id).map_err(|e| {
        DevError::Refused(format!("Cannot read that recording in this checkout ({e})"))
    })?;
    let report = Report::parse(&bytes)
        .ok_or_else(|| DevError::Refused("Unreadable profiling record".into()))?;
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
    #[test]
    fn parallel_calls_and_hidden_lanes() {
        let report = Report::parse(
            br#"{"kind":"phase","start_us":20,"end_us":90,"detail":{"phase":"test"}}
{"kind":"lane","start_us":10,"end_us":100,"detail":null}
{"kind":"cargo","start_us":41,"end_us":73,"detail":null}
{"kind":"cargo","start_us":32,"end_us":63,"detail":null}
{"version":2,"id":"abc","command":"check","elapsed_us":100,"exit":130,"lost":0}"#,
        )
        .expect("valid recording");
        let s = &report.summary;
        assert_eq!(s.totals_us["cargo"], 41);
        assert_eq!(s.outside_us, 30);
        assert_eq!(s.unexplained_in_phases_us, Some(29));
        assert!(!report.render().contains("interrupted"));
    }
}
