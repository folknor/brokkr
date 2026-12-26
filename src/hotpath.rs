//! Hotpath report data: the quantities, functions and threads a
//! hotpath-instrumented binary reports, and the parser of its JSON report.
//! `hotpath_fmt` renders them.
//!
//! brokkr does not depend on the `hotpath` crate directly - it parses the
//! JSON report that hotpath-instrumented binaries write to
//! `HOTPATH_OUTPUT_PATH`. The env vars brokkr sets on the child are
//! `HOTPATH_METRICS_SERVER_OFF=true`, `HOTPATH_OUTPUT_FORMAT=json`, and
//! `HOTPATH_OUTPUT_PATH`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::hotpath_fmt::{HotpathLoss, HotpathView};

/// The dimension carried by a hotpath quantity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuantityKind {
    Duration,
    Bytes,
    Percent,
}

/// A hotpath metric in a canonical unit.
///
/// Signed integer storage is intentional: `mem_diff` can be negative.
///
/// A spelling the parser does not recognise is kept verbatim as
/// [`Quantity::DisplayText`] rather than dropped: the report printed it, so
/// the row shows it. It takes part in no numeric comparison.
#[derive(Clone, Debug, PartialEq)]
pub enum Quantity {
    DurationNs(i64),
    Bytes(i64),
    Percent(f64),
    DisplayText(String),
}

impl Quantity {
    /// Parse the display spelling written by the hotpath JSON reporter. An
    /// empty spelling is no quantity; any other spelling that is not a
    /// recognised number-and-unit is kept as display text.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        Some(Self::parse_numeric(value).unwrap_or_else(|| Self::DisplayText(value.to_owned())))
    }

    fn parse_numeric(value: &str) -> Option<Self> {
        if let Some(number) = value.strip_suffix('%') {
            let number = number.trim().parse::<f64>().ok()?;
            return number.is_finite().then_some(Self::Percent(number));
        }

        let split = value.rfind(char::is_whitespace)?;
        let number = value[..split].trim().parse::<f64>().ok()?;
        if !number.is_finite() {
            return None;
        }
        let unit = value[split..].trim();
        let (kind, scale) = match unit {
            "ns" => (QuantityKind::Duration, 1.0),
            "µs" | "μs" | "us" => (QuantityKind::Duration, 1_000.0),
            "ms" => (QuantityKind::Duration, 1_000_000.0),
            "s" => (QuantityKind::Duration, 1_000_000_000.0),
            "B" => (QuantityKind::Bytes, 1.0),
            "KB" => (QuantityKind::Bytes, 1_024.0),
            "MB" => (QuantityKind::Bytes, 1_048_576.0),
            "GB" => (QuantityKind::Bytes, 1_073_741_824.0),
            "TB" => (QuantityKind::Bytes, 1_099_511_627_776.0),
            _ => return None,
        };
        let value = checked_rounded_i64(number * scale)?;
        match kind {
            QuantityKind::Duration => Some(Self::DurationNs(value)),
            QuantityKind::Bytes => Some(Self::Bytes(value)),
            QuantityKind::Percent => None,
        }
    }

    /// The dimension, `None` for display text.
    pub(crate) fn kind(&self) -> Option<QuantityKind> {
        match self {
            Self::DurationNs(_) => Some(QuantityKind::Duration),
            Self::Bytes(_) => Some(QuantityKind::Bytes),
            Self::Percent(_) => Some(QuantityKind::Percent),
            Self::DisplayText(_) => None,
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn numeric_value(&self) -> Option<f64> {
        match self {
            Self::DurationNs(value) | Self::Bytes(value) => Some(*value as f64),
            Self::Percent(value) => Some(*value),
            Self::DisplayText(_) => None,
        }
    }

    /// Percent change from `baseline`, for two numeric quantities of one
    /// dimension; display text compares to nothing.
    pub(crate) fn relative_change_from(&self, baseline: &Self) -> Option<f64> {
        let kind = self.kind()?;
        if Some(kind) != baseline.kind() {
            return None;
        }
        let old = baseline.numeric_value()?;
        if old.abs() <= f64::EPSILON {
            return None;
        }
        Some((self.numeric_value()? - old) / old * 100.0)
    }
}

fn checked_rounded_i64(value: f64) -> Option<i64> {
    let rounded = value.round();
    // The upper bound is exclusive: i64::MAX rounds to 2^63 as an f64.
    if !rounded.is_finite() || rounded < i64::MIN as f64 || rounded >= -(i64::MIN as f64) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(rounded as i64)
}

impl std::fmt::Display for Quantity {
    #[allow(clippy::cast_precision_loss)]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::DisplayText(ref text) => f.write_str(text),
            Self::DurationNs(value) => {
                let magnitude = value.unsigned_abs();
                let (scaled, unit) = if magnitude < 1_000 {
                    (value as f64, "ns")
                } else if magnitude < 1_000_000 {
                    (value as f64 / 1_000.0, "µs")
                } else if magnitude < 1_000_000_000 {
                    (value as f64 / 1_000_000.0, "ms")
                } else {
                    (value as f64 / 1_000_000_000.0, "s")
                };
                write!(f, "{scaled} {unit}")
            }
            Self::Bytes(value) => {
                let magnitude = value.unsigned_abs();
                let (scaled, unit) = if magnitude < 1_024 {
                    (value as f64, "B")
                } else if magnitude < 1_048_576 {
                    (value as f64 / 1_024.0, "KB")
                } else if magnitude < 1_073_741_824 {
                    (value as f64 / 1_048_576.0, "MB")
                } else {
                    (value as f64 / 1_073_741_824.0, "GB")
                };
                write!(f, "{scaled} {unit}")
            }
            Self::Percent(value) => write!(f, "{value}%"),
        }
    }
}

/// A percentile in the inclusive range 0 to 100. `total_cmp` keeps fractional
/// percentiles such as 99.9 in numeric order as map keys.
#[derive(Clone, Copy, Debug)]
pub struct Percentile(f64);

impl Percentile {
    pub fn new(value: f64) -> Option<Self> {
        (value.is_finite() && (0.0..=100.0).contains(&value)).then_some(Self(if value == 0.0 {
            0.0
        } else {
            value
        }))
    }

    pub(crate) fn parse_key(key: &str) -> Option<Self> {
        Self::new(key.strip_prefix('p')?.parse().ok()?)
    }
}

impl PartialEq for Percentile {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0).is_eq()
    }
}

impl Eq for Percentile {}

impl PartialOrd for Percentile {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Percentile {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl std::fmt::Display for Percentile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "p{}", self.0)
    }
}

/// A single function row from hotpath profiling.
#[derive(Clone)]
pub struct HotpathFunction {
    pub section: String,
    pub description: Option<std::sync::Arc<str>>,
    /// The function's position in its section of the report.
    #[cfg_attr(not(test), allow(dead_code))]
    pub ordinal: i64,
    pub name: String,
    pub calls: Option<i64>,
    pub avg: Option<Quantity>,
    pub total: Option<Quantity>,
    pub percent_total: Option<Quantity>,
    pub percentiles: BTreeMap<Percentile, Quantity>,
}

/// A single thread row from hotpath profiling.
#[derive(Clone)]
pub struct HotpathThread {
    pub name: String,
    pub status: Option<String>,
    pub cpu_percent: Option<Quantity>,
    pub cpu_percent_max: Option<Quantity>,
    pub cpu_percent_avg: Option<Quantity>,
    pub alloc_bytes: Option<Quantity>,
    pub dealloc_bytes: Option<Quantity>,
    pub mem_diff: Option<Quantity>,
}

/// Structured hotpath profiling data (functions + threads).
#[derive(Clone)]
pub struct HotpathData {
    pub functions: Vec<HotpathFunction>,
    pub threads: Vec<HotpathThread>,
    /// The threads section's process-wide totals, as `(key, text)` in the
    /// report's spelling: `rss_bytes`, `total_alloc_bytes`,
    /// `total_dealloc_bytes` and `alloc_dealloc_diff`.
    pub thread_summary: Vec<(String, String)>,
}

/// A decoded bench report. Loss is derived from the report at read time.
pub struct ParsedHotpath {
    data: HotpathData,
    loss: HotpathLoss,
}

impl<'a> From<&'a ParsedHotpath> for HotpathView<'a> {
    fn from(report: &'a ParsedHotpath) -> Self {
        Self {
            data: &report.data,
            loss: report.loss,
        }
    }
}

/// Read the hotpath sections of a bench capture or script record.
pub fn hotpath_data_from_json(extra: &Value) -> Option<ParsedHotpath> {
    let obj = extra.as_object()?;
    let mut report = ParsedHotpath {
        data: HotpathData {
            functions: Vec::new(),
            threads: Vec::new(),
            thread_summary: Vec::new(),
        },
        loss: HotpathLoss::default(),
    };

    for (key, section, kind) in [
        ("functions_timing", "timing", QuantityKind::Duration),
        ("functions_alloc", "alloc", QuantityKind::Bytes),
    ] {
        if let Some(value) = obj.get(key) {
            parse_functions_section(value, section, kind, &mut report);
        }
    }
    if let Some(value) = obj.get("threads") {
        parse_threads_section(value, &mut report);
    }

    // With no usable data, let callers use their existing unreadable-report
    // output. Keep the loss counts when there is a partial report to show.
    (!report.data.functions.is_empty()
        || !report.data.threads.is_empty()
        || !report.data.thread_summary.is_empty())
    .then_some(report)
}

fn parse_functions_section(
    value: &Value,
    section: &str,
    kind: QuantityKind,
    report: &mut ParsedHotpath,
) {
    let Some(obj) = value.as_object() else {
        report.loss.sections += 1;
        return;
    };
    let Some(entries) = obj.get("data").and_then(Value::as_array) else {
        report.loss.sections += 1;
        return;
    };
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(std::sync::Arc::<str>::from);
    for (ordinal, entry) in entries.iter().enumerate() {
        if let Some(function) = parse_function(entry, ordinal, section, &description, kind) {
            report.data.functions.push(function);
        } else {
            report.loss.entries += 1;
        }
    }
}

fn parse_function(
    entry: &Value,
    ordinal: usize,
    section: &str,
    description: &Option<std::sync::Arc<str>>,
    kind: QuantityKind,
) -> Option<HotpathFunction> {
    let name = string_field(entry, "name")?;
    let function = HotpathFunction {
        section: section.to_owned(),
        description: description.clone(),
        ordinal: i64::try_from(ordinal).ok()?,
        name: name.to_owned(),
        calls: entry
            .get("calls")
            .and_then(Value::as_i64)
            .filter(|n| *n >= 0),
        avg: metric(entry, "avg", kind),
        total: metric(entry, "total", kind),
        percent_total: metric(entry, "percent_total", QuantityKind::Percent),
        percentiles: entry
            .as_object()?
            .iter()
            .filter_map(|(key, value)| {
                Some((Percentile::parse_key(key)?, parse_metric(value, kind)?))
            })
            .collect(),
    };
    let scalar_metrics = [&function.avg, &function.total, &function.percent_total];
    (function.calls.is_some()
        || scalar_metrics
            .iter()
            .filter_map(|q| q.as_ref())
            .any(is_numeric)
        || function.percentiles.values().any(is_numeric))
    .then_some(function)
}

fn parse_threads_section(value: &Value, report: &mut ParsedHotpath) {
    let Some(obj) = value.as_object() else {
        report.loss.sections += 1;
        return;
    };
    report.data.thread_summary = thread_summary(obj);
    let Some(data) = obj.get("data") else {
        return;
    };
    let Some(entries) = data.as_array() else {
        report.loss.sections += 1;
        return;
    };
    for entry in entries {
        if let Some(thread) = parse_thread(entry) {
            report.data.threads.push(thread);
        } else {
            report.loss.entries += 1;
        }
    }
}

fn thread_summary(obj: &Map<String, Value>) -> Vec<(String, String)> {
    [
        "rss_bytes",
        "total_alloc_bytes",
        "total_dealloc_bytes",
        "alloc_dealloc_diff",
    ]
    .into_iter()
    .filter_map(|key| {
        let text = obj.get(key)?.as_str()?;
        (!text.trim().is_empty()).then(|| (key.to_owned(), text.to_owned()))
    })
    .collect()
}

fn parse_thread(entry: &Value) -> Option<HotpathThread> {
    let name = string_field(entry, "name")?;
    let thread = HotpathThread {
        name: name.to_owned(),
        status: string_field(entry, "status").map(str::to_owned),
        cpu_percent: metric(entry, "cpu_percent", QuantityKind::Percent),
        cpu_percent_max: metric(entry, "cpu_percent_max", QuantityKind::Percent),
        cpu_percent_avg: metric(entry, "cpu_percent_avg", QuantityKind::Percent),
        alloc_bytes: metric(entry, "alloc_bytes", QuantityKind::Bytes),
        dealloc_bytes: metric(entry, "dealloc_bytes", QuantityKind::Bytes),
        mem_diff: metric(entry, "mem_diff", QuantityKind::Bytes),
    };
    // Hotpath can report a thread's state before it has CPU measurements.
    let has_state = thread.status.is_some()
        && entry
            .get("os_tid")
            .and_then(Value::as_u64)
            .is_some_and(|id| id > 0);
    (has_state || thread.metrics().into_iter().flatten().any(is_numeric)).then_some(thread)
}

impl HotpathFunction {
    pub(crate) fn has_display_data(&self) -> bool {
        !self.name.trim().is_empty()
            && (self.calls.is_some_and(|n| n >= 0)
                || self.avg.is_some()
                || self.total.is_some()
                || self.percent_total.is_some()
                || !self.percentiles.is_empty())
    }
}

impl HotpathThread {
    fn metrics(&self) -> [Option<&Quantity>; 6] {
        [
            self.cpu_percent.as_ref(),
            self.cpu_percent_max.as_ref(),
            self.cpu_percent_avg.as_ref(),
            self.alloc_bytes.as_ref(),
            self.dealloc_bytes.as_ref(),
            self.mem_diff.as_ref(),
        ]
    }

    pub(crate) fn has_display_data(&self) -> bool {
        !self.name.trim().is_empty()
            && (self.status.as_deref().is_some_and(|s| !s.trim().is_empty())
                || self.metrics().into_iter().any(|metric| metric.is_some()))
    }
}

fn string_field<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

fn metric(entry: &Value, key: &str, kind: QuantityKind) -> Option<Quantity> {
    parse_metric(entry.get(key)?, kind)
}

fn parse_metric(value: &Value, kind: QuantityKind) -> Option<Quantity> {
    let text = value.as_str()?;
    let quantity = Quantity::parse(text)?;
    // Keep the reported spelling for older render-only values, including
    // allocation counts and sampling placeholders. They supply no numeric
    // evidence by themselves and must never be used for a delta.
    if quantity.kind().is_some_and(|actual| actual != kind) {
        return Some(Quantity::DisplayText(text.trim().to_owned()));
    }
    Some(quantity)
}

fn is_numeric(quantity: &Quantity) -> bool {
    quantity.kind().is_some()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::{Quantity, hotpath_data_from_json};

    #[test]
    fn returns_none_when_no_hotpath_sections_exist() {
        let json = serde_json::json!({
            "unrelated": "value",
        });
        assert!(hotpath_data_from_json(&json).is_none());
    }

    #[test]
    fn retained_rows_share_the_section_description() {
        let json = serde_json::json!({
            "functions_timing": {
                "description": "x".repeat(4096),
                "data": [null, {"name": "a", "calls": 1}, {"name": "b", "calls": 1}]
            }
        });
        let rows = hotpath_data_from_json(&json)
            .expect("report")
            .data
            .functions;
        assert_eq!(rows.len(), 2);
        assert!(std::sync::Arc::ptr_eq(
            rows[0].description.as_ref().expect("first"),
            rows[1].description.as_ref().expect("second"),
        ));
    }

    #[test]
    fn parses_timing_and_alloc_and_threads() {
        let json = serde_json::json!({
            "functions_timing": {
                "description": "timing section",
                "data": [
                    {
                        "name": "decode",
                        "calls": 12,
                        "avg": "2 ms",
                        "total": "24 ms",
                        "percent_total": "40%",
                        "p50": "1.8 ms",
                        "p95": "3.0 ms",
                        "p99": "3.8 ms"
                    }
                ]
            },
            "functions_alloc": {
                "description": "alloc section",
                "data": [
                    {
                        "name": "decode",
                        "calls": 12,
                        "avg": "1 KB",
                        "total": "12 KB",
                        "percent_total": "30%",
                        "p50": "0.8 KB",
                        "p95": "1.5 KB",
                        "p99": "2.0 KB"
                    }
                ]
            },
            "threads": {
                "rss_bytes": "1000",
                "alloc_dealloc_diff": "300",
                "data": [
                    {
                        "name": "worker-0",
                        "status": "running",
                        "cpu_percent": "55.0%",
                        "cpu_percent_max": "80.0%",
                        "cpu_percent_avg": "42.0%",
                        "alloc_bytes": "5 MB",
                        "dealloc_bytes": "4 MB",
                        "mem_diff": "1 MB"
                    }
                ]
            }
        });

        let parsed = hotpath_data_from_json(&json).expect("hotpath").data;
        assert_eq!(parsed.functions.len(), 2);
        assert_eq!(parsed.functions[0].section, "timing");
        assert_eq!(parsed.functions[1].section, "alloc");
        assert_eq!(parsed.threads.len(), 1);
        assert_eq!(parsed.threads[0].name, "worker-0");
        assert!(
            parsed
                .thread_summary
                .iter()
                .any(|(key, _)| key == "rss_bytes")
        );
        assert!(
            parsed
                .thread_summary
                .iter()
                .any(|(key, _)| key == "alloc_dealloc_diff")
        );
    }

    #[test]
    fn returns_none_when_sections_are_present_but_empty() {
        let json = serde_json::json!({
            "functions_timing": { "data": [] },
            "threads": { "data": [] }
        });
        assert!(hotpath_data_from_json(&json).is_none());
    }

    #[test]
    fn drops_malformed_rows_and_counts_them_in_a_partial_report() {
        let json = serde_json::json!({
            "functions_timing": { "data": [
                null,
                {"total": "3 ms"},
                {"name": " \t", "calls": 1},
                {"name": "no_metrics", "calls": -1},
                {"name": "wrong_dimension", "total": "4 B"},
                {"name": "invalid_spelling", "total": "many ms"},
                {"name": "calls_only", "calls": 0, "total": "N/A"},
                {"name": "percentile_only", "p99.9": "5 ns"}
            ] },
            "functions_alloc": { "data": false },
            "threads": { "data": [
                {"name": "name_only"},
                {"cpu_percent": "30%"},
                {"name": "wrong_cpu_dimension", "cpu_percent": "7 ms"},
                {"name": "first_sample", "status": "Sleeping", "os_tid": 4},
                {"name": "worker", "mem_diff": "-8 B"}
            ] }
        });
        let parsed = hotpath_data_from_json(&json).expect("partial report");
        assert_eq!(parsed.loss.sections, 1);
        assert_eq!(parsed.loss.entries, 9);
        let [calls, percentile] = parsed.data.functions.as_slice() else {
            panic!("expected two functions");
        };
        assert_eq!(calls.name, "calls_only");
        assert_eq!(calls.calls, Some(0));
        assert_eq!(calls.total, Some(Quantity::DisplayText("N/A".to_owned())));
        assert_eq!(percentile.ordinal, 7);
        assert_eq!(
            percentile.percentiles.values().next(),
            Some(&Quantity::DurationNs(5))
        );
        assert_eq!(parsed.data.threads.len(), 2);
        assert_eq!(parsed.data.threads[0].name, "first_sample");
        assert_eq!(parsed.data.threads[1].mem_diff, Some(Quantity::Bytes(-8)));

        let shown = crate::hotpath_fmt::format_hotpath_report(&parsed, 0).expect("report");
        assert!(shown.contains("skipped malformed data (sections: 1, rows: 9)"));
        assert!(!shown.contains("name_only"));
        let diff = crate::hotpath_fmt::format_hotpath_diff(&parsed, &parsed, 0).expect("diff");
        assert!(diff.contains("hotpath A: skipped malformed data (sections: 1, rows: 9)"));
        assert!(diff.contains("hotpath B: skipped malformed data (sections: 1, rows: 9)"));
    }

    #[test]
    fn keeps_the_unreadable_fallback_and_recognizes_a_thread_summary_on_its_own() {
        let malformed = serde_json::json!({"functions_timing": {"data": [null, {}]}});
        assert!(hotpath_data_from_json(&malformed).is_none());

        let summary = serde_json::json!({"threads": {"rss_bytes": "20 MB", "data": []}});
        let parsed = hotpath_data_from_json(&summary).expect("summary");
        let shown = crate::hotpath_fmt::format_hotpath_report(&parsed, 0).expect("report");
        assert_eq!(shown, "threads (RSS: 20 MB)\n");
    }
}
