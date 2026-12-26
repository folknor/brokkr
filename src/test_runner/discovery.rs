//! Decode one prebuilt harness's listing for focused tests and check inventory.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::Value;

use super::run::ListingRun;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Test,
    Benchmark,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) kind: Kind,
}

#[derive(Clone, Copy)]
pub(crate) enum Format {
    Json,
    JsonOrText,
}

pub(super) fn listing_timeout(wall: Duration) -> String {
    format!("the listing ran past {}s and was killed", wall.as_secs())
}

impl ListingRun {
    fn settled(&self) -> Result<(), String> {
        if self.timed_out {
            return Err(listing_timeout(super::ceilings::LISTING_WALL_TIMEOUT));
        }
        if self.unsettled {
            return Err("the listing's output capture was incomplete".into());
        }
        Ok(())
    }

    /// A custom harness may explicitly refuse the options that select JSON.
    /// Retry only a completed option rejection, before any listing output.
    pub(crate) fn refused_json(&self) -> bool {
        self.settled().is_ok()
            && self.status.code().is_some_and(|code| code != 0)
            && self.stdout.is_empty()
            && std::str::from_utf8(&self.stderr).is_ok_and(|stderr| {
                stderr.lines().any(|line| {
                    matches!(
                        line.trim(),
                        "error: Unrecognized option: 'Z'"
                            | "error: Unrecognized option: 'format'"
                            | "error: unexpected argument '-Z' found"
                    ) || line.starts_with("error: invalid value 'json' for '--format")
                        || line.starts_with("error: \"json\" isn't a valid value for '--format")
                })
            })
    }

    pub(crate) fn decode(&self, format: Format) -> Result<Vec<Entry>, String> {
        self.settled()?;
        if !self.success() {
            return Err(format!(
                "the listing exited unsuccessfully ({})",
                self.status
            ));
        }
        let stdout =
            std::str::from_utf8(&self.stdout).map_err(|_| "the listing was not valid UTF-8")?;
        match json(stdout)? {
            Some(entries) => Ok(entries),
            None if matches!(format, Format::JsonOrText) => text(stdout),
            None => Err("it produced no libtest discovery output".into()),
        }
    }
}

#[derive(Default)]
struct Entries {
    entries: Vec<Entry>,
    names: HashSet<String>,
    tests: u64,
    benchmarks: u64,
}

impl Entries {
    fn push(&mut self, kind: Kind, name: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err("a discovered entry carried no name".into());
        }
        if !self.names.insert(name.to_owned()) {
            return Err(format!("the listing repeated the name {name:?}"));
        }
        match kind {
            Kind::Test => self.tests += 1,
            Kind::Benchmark => self.benchmarks += 1,
        }
        self.entries.push(Entry {
            name: name.to_owned(),
            kind,
        });
        Ok(())
    }
}

#[derive(Default)]
enum Discovery {
    #[default]
    Absent,
    Open,
    Closed,
}

fn json(stdout: &str) -> Result<Option<Vec<Entry>>, String> {
    let mut state = Discovery::Absent;
    let mut listed = Entries::default();
    let mut ignored = 0;
    for line in stdout.split_inclusive('\n') {
        let Some((_, record)) = super::libtest_json::trailing_record(line.as_bytes()) else {
            continue;
        };
        let kind = record.get("type").and_then(Value::as_str);
        let event = record.get("event").and_then(Value::as_str);
        if !matches!(kind, Some("suite" | "test" | "benchmark")) {
            continue;
        }
        if !line.ends_with('\n') {
            return Err("a discovery record was cut short before its newline".into());
        }
        match (kind, event, &state) {
            (Some("suite"), Some("discovery"), Discovery::Absent) => state = Discovery::Open,
            (Some("test" | "benchmark"), Some("discovered"), Discovery::Open) => {
                let name = record
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or("a discovered entry carried no name")?;
                let ignore = record
                    .get("ignore")
                    .and_then(Value::as_bool)
                    .ok_or("a discovered entry carried no boolean ignore flag")?;
                let kind = if kind == Some("test") {
                    Kind::Test
                } else {
                    Kind::Benchmark
                };
                listed.push(kind, name)?;
                ignored += u64::from(ignore);
            }
            (Some("suite"), Some("completed"), Discovery::Open) => {
                let count = |key| {
                    record
                        .get(key)
                        .and_then(Value::as_u64)
                        .ok_or_else(|| format!("the discovery summary has no unsigned {key} count"))
                };
                if count("tests")? != listed.tests
                    || count("benchmarks")? != listed.benchmarks
                    || count("total")? != listed.tests + listed.benchmarks
                    || count("ignored")? != ignored
                {
                    return Err("the discovery summary's counts disagree with its entries".into());
                }
                state = Discovery::Closed;
            }
            _ => return Err("an unexpected libtest record arrived during discovery".into()),
        }
    }
    match state {
        Discovery::Absent => Ok(None),
        Discovery::Open => Err("the discovery sequence never completed".into()),
        Discovery::Closed => Ok(Some(listed.entries)),
    }
}

/// Custom harnesses can supply the libtest text format. Each tally closes
/// a group; a name can recur in another group that lists its own rows.
fn text(stdout: &str) -> Result<Vec<Entry>, String> {
    let mut group = Entries::default();
    let mut all = Vec::new();
    let mut closed = false;
    for line in stdout.lines().map(str::trim) {
        if let Some((tests, benchmarks)) = tally(line) {
            if (tests, benchmarks) != (group.tests, group.benchmarks) {
                return Err("the text listing's tally disagrees with its rows".into());
            }
            all.append(&mut group.entries);
            group = Entries::default();
            closed = true;
        } else if let Some(name) = line.strip_suffix(": test") {
            group.push(Kind::Test, name)?;
        } else if let Some(name) = line.strip_suffix(": benchmark") {
            group.push(Kind::Benchmark, name)?;
        }
    }
    if !closed || !group.entries.is_empty() {
        return Err("the text listing has no closing test and benchmark tally".into());
    }
    Ok(all)
}

fn tally(line: &str) -> Option<(u64, u64)> {
    let (tests, benches) = line.split_once(", ")?;
    let counted = |part: &str, noun: &str, plural: &str| {
        let (n, word) = part.split_once(' ')?;
        let n = n.parse::<u64>().ok()?;
        (word == noun || word == plural).then_some(n)
    };
    Some((
        counted(tests, "test", "tests")?,
        counted(benches, "benchmark", "benchmarks")?,
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn stream(lines: &[&str]) -> String {
        format!("{}\n", lines.join("\n"))
    }

    const OPEN: &str = r#"{ "type": "suite", "event": "discovery" }"#;

    fn entry(kind: &str, name: &str, ignore: bool) -> String {
        format!(
            r#"{{ "type": "{kind}", "event": "discovered", "name": "{name}", "ignore": {ignore}, "ignore_message": "", "source_path": "src/lib.rs", "start_line": 1, "start_col": 1, "end_line": 1, "end_col": 2 }}"#
        )
    }

    fn close(tests: u64, benches: u64, ignored: u64) -> String {
        format!(
            r#"{{ "type": "suite", "event": "completed", "tests": {tests}, "benchmarks": {benches}, "total": {}, "ignored": {ignored} }}"#,
            tests + benches
        )
    }

    #[test]
    fn a_complete_listing_yields_tests_benchmarks_and_ignored_alike() {
        let s = stream(&[
            OPEN,
            &entry("test", "a::one", false),
            &entry("test", "a::two", true),
            &entry("benchmark", "b::bench", false),
            &close(2, 1, 1),
        ]);
        let names: Vec<String> = json(&s)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert_eq!(names, vec!["a::one", "a::two", "b::bench"]);
    }

    // An empty harness is a real, empty listing - bracketed and counted.
    #[test]
    fn an_empty_listing_is_still_a_listing() {
        assert_eq!(
            json(&stream(&[OPEN, &close(0, 0, 0)])).unwrap(),
            Some(Vec::new())
        );
    }

    // The cases terse output cannot tell apart from a smaller real listing.
    #[test]
    fn silence_truncation_and_miscounts_are_errors_not_empty_listings() {
        assert_eq!(json("").unwrap(), None);
        assert_eq!(json("my own harness ran\n").unwrap(), None);
        let truncated = stream(&[OPEN, &entry("test", "a::one", false)]);
        assert!(json(&truncated).unwrap_err().contains("never completed"));
        let miscounted = stream(&[OPEN, &entry("test", "a::one", false), &close(2, 0, 0)]);
        assert!(json(&miscounted).unwrap_err().contains("disagree"));
    }

    // A static constructor printing to stdout does not invalidate a listing
    // whose bracket and counts are intact.
    #[test]
    fn constructor_noise_around_a_complete_listing_is_passed_over() {
        let s = stream(&[
            "logger initialised",
            OPEN,
            &entry("test", "a::one", false),
            &close(1, 0, 0),
        ]);
        assert_eq!(json(&s).unwrap().unwrap().len(), 1);
    }

    #[test]
    fn json_discovery_rejects_duplicate_names_and_missing_ignore() {
        let test = entry("test", "a", false);
        let bench = entry("benchmark", "a", false);
        let duplicate = stream(&[OPEN, &test, &bench, &close(1, 1, 0)]);
        assert!(json(&duplicate).unwrap_err().contains("repeated"));
        let missing = stream(&[
            OPEN,
            r#"{"type":"test","event":"discovered","name":"a"}"#,
            &close(1, 0, 0),
        ]);
        assert!(json(&missing).unwrap_err().contains("ignore"));
    }

    #[test]
    fn capture_failure_precedes_protocol_decoding_and_json_retry() {
        use std::os::unix::process::ExitStatusExt as _;

        let mut run = ListingRun {
            status: std::process::ExitStatus::from_raw(101 << 8),
            timed_out: true,
            unsettled: true,
            stdout: Vec::new(),
            stderr: b"error: unexpected argument '-Z' found\n".to_vec(),
        };
        assert!(
            run.decode(Format::JsonOrText)
                .unwrap_err()
                .contains("was killed")
        );
        assert!(!run.refused_json());
        run.timed_out = false;
        assert!(
            run.decode(Format::JsonOrText)
                .unwrap_err()
                .contains("capture was incomplete")
        );
        assert!(!run.refused_json());
        run.unsettled = false;
        assert!(run.refused_json());
        run.stdout.push(b'!');
        assert!(!run.refused_json());
        run.status = std::process::ExitStatus::from_raw(0);
        run.stdout[0] = 0xff;
        assert!(
            run.decode(Format::JsonOrText)
                .unwrap_err()
                .contains("UTF-8")
        );
    }

    #[test]
    fn custom_text_tallies_close_each_group() {
        let seen =
            text("a: test\n1 test, 0 benchmarks\na: test\nb: benchmark\n1 test, 1 benchmark\n")
                .unwrap();
        assert_eq!(seen[0], seen[1]);
        assert_eq!(seen[2].kind, Kind::Benchmark);
        for broken in [
            "",
            "a: test\n",
            "a: test\n2 tests, 0 benchmarks\n",
            "0 tests, 0 benchmarks\na: test\n",
            "a: test\na: benchmark\n1 test, 1 benchmark\n",
            "18446744073709551615 tests, 0 benchmarks\n1 test, 0 benchmarks\n",
        ] {
            assert!(text(broken).is_err(), "{broken}");
        }
        assert!(text("0 tests, 0 benchmarks\n").unwrap().is_empty());
    }
}
