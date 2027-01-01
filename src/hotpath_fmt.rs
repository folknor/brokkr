//! Pretty-print hotpath profiling data as column-aligned tables for the
//! script-bench results views.

use crate::output::table::Align;
use std::collections::{BTreeSet, HashMap};
use unicode_width::UnicodeWidthStr as _;

use crate::hotpath::{HotpathData, HotpathFunction, HotpathThread, Percentile, Quantity};

/// Functions shown per section when the caller does not choose.
pub const DEFAULT_TOP: usize = 10;

const MAX_CELL_BYTES: usize = 80;
const MAX_THREADS: usize = 50;
const MAX_PERCENTILES: usize = 16;

#[derive(Clone, Copy, Default)]
pub(crate) struct HotpathLoss {
    pub(crate) sections: usize,
    pub(crate) entries: usize,
}

impl HotpathLoss {
    fn is_empty(self) -> bool {
        self.sections == 0 && self.entries == 0
    }
}

/// The display input: a decoded report and what decoding it dropped.
pub(crate) struct HotpathView<'a> {
    pub(crate) data: &'a HotpathData,
    pub(crate) loss: HotpathLoss,
}

impl<'a> From<&'a HotpathData> for HotpathView<'a> {
    fn from(data: &'a HotpathData) -> Self {
        Self {
            data,
            loss: HotpathLoss::default(),
        }
    }
}

impl<'a> HotpathView<'a> {
    fn function_sections(&mut self) -> [Vec<&'a HotpathFunction>; 2] {
        let mut timing = Vec::new();
        let mut alloc = Vec::new();
        // A data set built outside the parser can hold rows with nothing to
        // show. Filter them here while keeping display-only quantities
        // readable.
        let data = self.data;
        for function in &data.functions {
            if !function.has_display_data() {
                self.loss.entries += 1;
                continue;
            }
            match function.section.as_str() {
                "timing" => timing.push(function),
                "alloc" => alloc.push(function),
                _ => self.loss.entries += 1,
            }
        }
        [timing, alloc]
    }
}

/// Format a hotpath report for display, with counts for unusable evidence.
pub(crate) fn format_hotpath_report<'a>(
    data: impl Into<HotpathView<'a>>,
    top: usize,
) -> Option<String> {
    let mut view = data.into();
    let mut out = String::new();
    for (label, functions) in ["timing", "alloc"]
        .into_iter()
        .zip(view.function_sections())
    {
        if !functions.is_empty() {
            separate(&mut out);
            format_functions_table(&mut out, &functions, label, top);
        }
    }

    let threads = view
        .data
        .threads
        .iter()
        .filter(|thread| thread.has_display_data());
    let valid_threads = threads.clone().count();
    view.loss.entries += view.data.threads.len() - valid_threads;
    let rows: Vec<_> = threads.take(MAX_THREADS).collect();
    let summary = thread_annotation(&view.data.thread_summary);
    if !rows.is_empty() || !summary.is_empty() {
        separate(&mut out);
        out.push_str(&format!("threads{summary}\n"));
        if !rows.is_empty() {
            format_threads_table(&mut out, &rows);
        }
        if valid_threads > rows.len() {
            let omitted = valid_threads - rows.len();
            out.push_str(&format!("{omitted} more thread rows omitted\n"));
        }
    }

    format_loss(&mut out, "hotpath", view.loss);
    (!out.is_empty()).then_some(out)
}

fn separate(out: &mut String) {
    if !out.is_empty() {
        out.push('\n');
    }
}

fn format_loss(out: &mut String, label: &str, loss: HotpathLoss) {
    if !loss.is_empty() {
        separate(out);
        let HotpathLoss { sections, entries } = loss;
        out.push_str(&format!(
            "{label}: skipped malformed data (sections: {sections}, rows: {entries})\n"
        ));
    }
}

fn format_functions_table(
    out: &mut String,
    functions: &[&HotpathFunction],
    label: &str,
    top: usize,
) {
    let description = functions
        .first()
        .and_then(|function| function.description.as_deref())
        .unwrap_or_default();
    let description = display_cell(description);
    out.push_str(&format!("{label} - {description}\n"));

    let percentile_keys = detect_percentile_keys(functions);
    let visible = &percentile_keys[..percentile_keys.len().min(MAX_PERCENTILES)];
    let mut headers = ["Function", "Calls", "Avg"].map(str::to_owned).to_vec();
    headers.extend(
        visible
            .iter()
            .map(|key| display_cell(&key.to_string().to_uppercase())),
    );
    headers.extend(["Total", "% Total"].map(str::to_owned));

    let rows: Vec<_> = functions
        .iter()
        .take(if top == 0 { usize::MAX } else { top })
        .map(|function| {
            let mut row = vec![
                display_cell(&function.name),
                function
                    .calls
                    .filter(|n| *n >= 0)
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
                metric_text(function.avg.as_ref()),
            ];
            row.extend(
                visible
                    .iter()
                    .map(|key| metric_text(function.percentiles.get(key))),
            );
            row.push(metric_text(function.total.as_ref()));
            row.push(metric_text(function.percent_total.as_ref()));
            row
        })
        .collect();
    format_table(out, &headers, &rows, 1);

    let omitted = percentile_keys.len() - visible.len();
    if omitted > 0 {
        out.push_str(&format!("{omitted} more percentile columns omitted\n"));
    }
}

/// Collect all percentile keys present in the section, in numeric order.
fn detect_percentile_keys(functions: &[&HotpathFunction]) -> Vec<Percentile> {
    functions
        .iter()
        .flat_map(|function| function.percentiles.keys().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn format_threads_table(out: &mut String, threads: &[&HotpathThread]) {
    let has_alloc = threads.iter().any(|thread| {
        thread.alloc_bytes.is_some() || thread.dealloc_bytes.is_some() || thread.mem_diff.is_some()
    });
    let mut headers = ["Thread", "Status", "CPU%", "Max%", "Avg%"]
        .map(str::to_owned)
        .to_vec();
    if has_alloc {
        headers.extend(["Alloc", "Dealloc", "Diff"].map(str::to_owned));
    }
    let rows: Vec<_> = threads
        .iter()
        .map(|thread| {
            let mut row = vec![
                display_cell(&thread.name),
                display_cell(thread.status.as_deref().unwrap_or_default()),
                quantity_or(thread.cpu_percent.as_ref(), "-"),
                quantity_or(thread.cpu_percent_max.as_ref(), "-"),
                quantity_or(thread.cpu_percent_avg.as_ref(), "-"),
            ];
            if has_alloc {
                row.extend([
                    quantity_or(thread.alloc_bytes.as_ref(), "-"),
                    quantity_or(thread.dealloc_bytes.as_ref(), "-"),
                    quantity_or(thread.mem_diff.as_ref(), "-"),
                ]);
            }
            row
        })
        .collect();
    format_table(out, &headers, &rows, 2);
}

fn thread_annotation(summary: &[(String, String)]) -> String {
    let mut parts = Vec::new();
    for (key, label) in [
        ("rss_bytes", "RSS"),
        ("total_alloc_bytes", "Alloc"),
        ("total_dealloc_bytes", "Dealloc"),
        ("alloc_dealloc_diff", "Diff"),
    ] {
        if let Some((_, text)) = summary.iter().find(|(name, _)| name == key) {
            let value = display_cell(text);
            if !value.trim().is_empty() {
                parts.push(format!("{label}: {value}"));
            }
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

fn metric_text(metric: Option<&Quantity>) -> String {
    quantity_or(metric, "")
}

fn quantity_or(metric: Option<&Quantity>, missing: &str) -> String {
    match metric {
        Some(Quantity::DisplayText(text)) => display_cell(text),
        Some(metric) => display_cell(&metric.to_string()),
        None => missing.to_owned(),
    }
}

/// Bound the displayed spelling without changing the identity used for joins.
fn display_cell(text: &str) -> String {
    let (prefix, suffix) = if text.len() > MAX_CELL_BYTES {
        let boundary = text.floor_char_boundary(MAX_CELL_BYTES - 3);
        (&text[..boundary], "...")
    } else {
        (text, "")
    };
    let mut cell: String = prefix
        .chars()
        .map(|ch| match ch {
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => '?',
            ch if ch.is_control() => '?',
            ch => ch,
        })
        .collect();
    cell.push_str(suffix);
    cell
}

/// Align cells by terminal width.
fn format_table(out: &mut String, headers: &[String], rows: &[Vec<String>], left_columns: usize) {
    let mut widths: Vec<_> = headers.iter().map(|header| header.width()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    for row in std::iter::once(headers).chain(rows.iter().map(Vec::as_slice)) {
        for (index, (cell, &width)) in row.iter().zip(&widths).enumerate() {
            if index > 0 {
                out.push_str("  ");
            }
            let align = if index < left_columns {
                Align::Left
            } else {
                Align::Right
            };
            out.push_str(&align.pad(cell, width));
        }
        out.push('\n');
    }
}

/// Format a side-by-side diff of two hotpath reports.
pub(crate) fn format_hotpath_diff<'a>(
    data_a: impl Into<HotpathView<'a>>,
    data_b: impl Into<HotpathView<'a>>,
    top: usize,
) -> Option<String> {
    let mut a = data_a.into();
    let mut b = data_b.into();
    let [timing_a, alloc_a] = a.function_sections();
    let [timing_b, alloc_b] = b.function_sections();

    let mut out = String::new();
    for (label, side_a, side_b) in [("timing", timing_a, timing_b), ("alloc", alloc_a, alloc_b)] {
        let section = format_section_diff(label, &side_a, &side_b, top);
        if !section.is_empty() {
            separate(&mut out);
            out.push_str(&section);
        }
    }
    format_loss(&mut out, "hotpath A", a.loss);
    format_loss(&mut out, "hotpath B", b.loss);
    (!out.is_empty()).then_some(out)
}

#[derive(Default)]
struct FunctionTotal<'a> {
    entries: usize,
    first_total: Option<&'a Quantity>,
}

impl FunctionTotal<'_> {
    fn display(&self) -> String {
        if self.entries > 1 {
            format!("{} entries", self.entries)
        } else {
            quantity_or(self.first_total, "--")
        }
    }
}

fn format_section_diff(
    label: &str,
    data_a: &[&HotpathFunction],
    data_b: &[&HotpathFunction],
    top: usize,
) -> String {
    let mut totals: HashMap<&str, [FunctionTotal<'_>; 2]> = HashMap::new();
    let mut names = Vec::new();
    for (side, functions) in [data_a, data_b].into_iter().enumerate() {
        for function in functions
            .iter()
            .filter(|function| function.has_display_data())
        {
            let name = function.name.as_str();
            let pair = totals.entry(name).or_insert_with(|| {
                names.push(name);
                Default::default()
            });
            let total = &mut pair[side];
            total.entries += 1;
            if total.entries == 1 {
                total.first_total = function.total.as_ref();
            }
        }
    }

    let rows: Vec<_> = names
        .into_iter()
        .filter_map(|name| diff_row(name, totals.get(name)?))
        .take(if top == 0 { usize::MAX } else { top })
        .collect();
    if rows.is_empty() {
        return String::new();
    }

    let desc_a = data_a.first().and_then(|f| f.description.as_deref());
    let desc_b = data_b.first().and_then(|f| f.description.as_deref());
    let description = display_cell(desc_a.or(desc_b).unwrap_or_default());
    let mut out = format!("{label} - {description}\n");
    let headers = ["Function", "Total A", "Total B", "Change"].map(str::to_owned);
    format_table(&mut out, &headers, &rows, 1);
    out
}

fn diff_row(name: &str, [a, b]: &[FunctionTotal<'_>; 2]) -> Option<Vec<String>> {
    // IDs in JSON are assigned within the profiled process. Report order
    // also changes with the measurements. A repeated name cannot be paired
    // reliably, so give each name one row and disclose its multiplicity.
    let change = if a.entries > 1 || b.entries > 1 {
        "ambiguous".to_owned()
    } else if a.first_total.is_none() && b.first_total.is_none() {
        return None;
    } else if (a.entries, b.entries) == (1, 1)
        && (a.first_total.is_none() || b.first_total.is_none())
    {
        "--".to_owned()
    } else {
        format_change_str(a.first_total, b.first_total)
    };
    Some(vec![display_cell(name), a.display(), b.display(), change]) // display-contract: formatted profile values
}

/// Format a change string comparing two metric values.
///
/// Returns a percentage like "+1.0%" or "-3.2%". Incompatible dimensions,
/// a zero baseline, or absent values have no meaningful relative change.
fn format_change_str(a: Option<&Quantity>, b: Option<&Quantity>) -> String {
    match (a, b) {
        (Some(old), Some(new)) => new
            .relative_change_from(old)
            .filter(|percent| percent.is_finite())
            .map_or_else(
                || "--".to_owned(),
                |percent| display_cell(&format!("{percent:+.1}%")),
            ),
        (Some(_), None) => "(gone)".to_string(),
        (None, Some(_)) => "(new)".to_string(),
        (None, None) => "--".to_string(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        clippy::too_many_arguments,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::float_cmp,
        clippy::approx_constant,
        clippy::needless_pass_by_value,
        clippy::let_underscore_must_use,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn table_pads_both_sides_by_terminal_width() {
        let mut out = String::new();
        format_table(
            &mut out,
            &["ab".into(), "cd".into()],
            &[vec!["\u{754c}".into(), "e\u{301}".into()]],
            1,
        );
        assert_eq!(out, "ab  cd\n\u{754c}   e\u{301}\n");
    }

    fn q(value: &str) -> Quantity {
        Quantity::parse(value).expect("valid metric")
    }

    fn p(value: &str) -> Percentile {
        Percentile::parse_key(value).expect("valid percentile")
    }

    #[test]
    fn typed_metric_display_and_relative_change() {
        assert_eq!(q("500 ns"), Quantity::DurationNs(500));
        assert_eq!(q("2 KB"), Quantity::Bytes(2048));
        assert_eq!(q("99.2%"), Quantity::Percent(99.2));
        assert_eq!(
            format_change_str(Some(&q("500 ms")), Some(&q("1 s"))),
            "+100.0%"
        );
        assert_eq!(
            format_change_str(Some(&q("1 KB")), Some(&q("2 KB"))),
            "+100.0%"
        );
        assert_eq!(format_change_str(Some(&q("1 KB")), Some(&q("2 ms"))), "--");
    }

    // -----------------------------------------------------------------------
    // format_change_str
    // -----------------------------------------------------------------------

    #[test]
    fn format_change_str_normal_increase() {
        let result = format_change_str(Some(&q("100 ms")), Some(&q("110 ms")));
        assert_eq!(result, "+10.0%", "110ms vs 100ms should be +10.0%");
    }

    #[test]
    fn format_change_str_normal_decrease() {
        let result = format_change_str(Some(&q("200 ms")), Some(&q("180 ms")));
        assert_eq!(result, "-10.0%", "180ms vs 200ms should be -10.0%");
    }

    #[test]
    fn format_change_str_no_change() {
        let result = format_change_str(Some(&q("50 ms")), Some(&q("50 ms")));
        assert_eq!(result, "+0.0%", "same value should be +0.0%");
    }

    #[test]
    fn format_change_str_cross_unit() {
        // 1 s = 1000 ms. Going from 500 ms to 1 s is a +100% change.
        let result = format_change_str(Some(&q("500 ms")), Some(&q("1 s")));
        assert_eq!(result, "+100.0%", "500ms -> 1s should be +100.0%");
    }

    #[test]
    fn format_change_str_gone() {
        let result = format_change_str(Some(&q("100 ms")), None);
        assert_eq!(result, "(gone)", "present -> absent should be (gone)");
    }

    #[test]
    fn format_change_str_new() {
        let result = format_change_str(None, Some(&q("100 ms")));
        assert_eq!(result, "(new)", "absent -> present should be (new)");
    }

    #[test]
    fn format_change_str_both_none() {
        let result = format_change_str(None, None);
        assert_eq!(result, "--", "both absent should be --");
    }

    #[test]
    fn format_change_str_rejects_mismatched_quantity_kinds_a() {
        let result = format_change_str(Some(&q("100 B")), Some(&q("100 ms")));
        assert_eq!(result, "--", "different dimensions should yield --");
    }

    #[test]
    fn format_change_str_rejects_mismatched_quantity_kinds_b() {
        let result = format_change_str(Some(&q("100 ms")), Some(&q("100 B")));
        assert_eq!(result, "--", "different dimensions should yield --");
    }

    #[test]
    fn format_change_str_rejects_mismatched_quantity_kinds() {
        let result = format_change_str(Some(&q("1 B")), Some(&q("1 ms")));
        assert_eq!(result, "--", "different dimensions should yield --");
    }

    #[test]
    fn format_change_str_near_zero_baseline() {
        // Baseline is essentially zero (below f64::EPSILON).
        // The guard `fa.abs() > f64::EPSILON` should prevent division by near-zero.
        let result = format_change_str(Some(&q("0 ms")), Some(&q("100 ms")));
        assert_eq!(
            result, "--",
            "zero baseline should yield -- to avoid division by zero"
        );
    }

    #[test]
    fn format_change_str_byte_units() {
        // 1 KB = 1024 B, 2 KB = 2048 B -> +100%
        let result = format_change_str(Some(&q("1 KB")), Some(&q("2 KB")));
        assert_eq!(result, "+100.0%", "1KB -> 2KB should be +100.0%");
    }

    // -----------------------------------------------------------------------
    // detect_percentile_keys
    // -----------------------------------------------------------------------

    fn make_fn(
        name: &str,
        p50: Option<&str>,
        p95: Option<&str>,
        p99: Option<&str>,
    ) -> HotpathFunction {
        HotpathFunction {
            section: "timing".to_string(),
            description: None,
            ordinal: 0,
            name: name.to_string(),
            calls: Some(1),
            avg: Some(q("1 ms")),
            total: Some(q("1 ms")),
            percent_total: Some(q("100%")),
            percentiles: [("p50", p50), ("p95", p95), ("p99", p99)]
                .into_iter()
                .filter_map(|(key, value)| Some((Percentile::parse_key(key)?, q(value?))))
                .collect(),
        }
    }

    #[test]
    fn detect_percentile_keys_standard() {
        let funcs = vec![make_fn(
            "foo",
            Some("0.9 ms"),
            Some("1.5 ms"),
            Some("2.0 ms"),
        )];
        let refs: Vec<&HotpathFunction> = funcs.iter().collect();
        let keys = detect_percentile_keys(&refs);
        assert_eq!(
            keys,
            vec![p("p50"), p("p95"), p("p99")],
            "should find p50, p95, p99 in numeric order"
        );
    }

    #[test]
    fn detect_percentile_keys_only_p50() {
        let funcs = vec![make_fn("bar", Some("0.5 ms"), None, None)];
        let refs: Vec<&HotpathFunction> = funcs.iter().collect();
        let keys = detect_percentile_keys(&refs);
        assert_eq!(keys, vec![p("p50")], "should find only p50");
    }

    #[test]
    fn detect_percentile_keys_no_percentiles() {
        let funcs = vec![make_fn("baz", None, None, None)];
        let refs: Vec<&HotpathFunction> = funcs.iter().collect();
        let keys = detect_percentile_keys(&refs);
        assert!(
            keys.is_empty(),
            "no percentile keys should return empty vec"
        );
    }

    #[test]
    fn detect_percentile_keys_empty_data() {
        let refs: Vec<&HotpathFunction> = Vec::new();
        let keys = detect_percentile_keys(&refs);
        assert!(keys.is_empty(), "empty data should return empty vec");
    }

    #[test]
    fn detect_percentile_keys_mixed_across_entries() {
        // p50 on first entry, p99 on second - both should be detected.
        let funcs = vec![
            make_fn("a", Some("1 ms"), None, None),
            make_fn("b", None, None, Some("3 ms")),
        ];
        let refs: Vec<&HotpathFunction> = funcs.iter().collect();
        let keys = detect_percentile_keys(&refs);
        assert_eq!(
            keys,
            vec![p("p50"), p("p99")],
            "should detect p50 from first and p99 from second"
        );
    }

    #[test]
    fn detect_percentile_keys_p95_and_p99_only() {
        let funcs = vec![make_fn("fn", None, Some("2 ms"), Some("5 ms"))];
        let refs: Vec<&HotpathFunction> = funcs.iter().collect();
        let keys = detect_percentile_keys(&refs);
        assert_eq!(
            keys,
            vec![p("p95"), p("p99")],
            "should find p95 and p99 without p50"
        );
    }

    // -----------------------------------------------------------------------
    // format_hotpath_report -- --top truncation
    // -----------------------------------------------------------------------

    fn make_timing_data(n: usize) -> HotpathData {
        let functions: Vec<HotpathFunction> = (0..n)
            .map(|i| HotpathFunction {
                section: "timing".to_string(),
                description: Some("wall clock".into()),
                ordinal: i as i64,
                name: format!("fn_{i}"),
                calls: Some((i + 1) as i64),
                avg: Some(q(&format!("{} ms", i + 1))),
                total: Some(q(&format!("{} ms", (i + 1) * 10))),
                percent_total: Some(q(&format!("{}%", 100 / n))),
                percentiles: std::collections::BTreeMap::new(),
            })
            .collect();
        HotpathData {
            functions,
            threads: Vec::new(),
            thread_summary: Vec::new(),
        }
    }

    #[test]
    fn format_hotpath_report_top_zero_shows_all() {
        let data = make_timing_data(5);
        let output = format_hotpath_report(&data, 0).unwrap();
        // Count data rows (all lines minus the header line and column header line).
        let lines: Vec<&str> = output.lines().collect();
        // Line 0: "timing - wall clock"
        // Line 1: column headers
        // Lines 2..6: data rows
        assert_eq!(
            lines.len(),
            7,
            "top=0 should show all 5 data rows + 2 header lines"
        );
    }

    #[test]
    fn format_hotpath_report_top_limits_rows() {
        let data = make_timing_data(10);
        let output = format_hotpath_report(&data, 3).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        // 2 header lines + 3 data rows = 5 lines total
        assert_eq!(
            lines.len(),
            5,
            "top=3 should show 3 data rows + 2 header lines"
        );
        assert!(lines[2].contains("fn_0"), "first data row should be fn_0");
        assert!(lines[4].contains("fn_2"), "last data row should be fn_2");
        assert!(!output.contains("fn_3"), "fn_3 should be truncated");
    }

    #[test]
    fn format_hotpath_report_top_larger_than_data() {
        let data = make_timing_data(3);
        let output = format_hotpath_report(&data, 100).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(
            lines.len(),
            5,
            "top=100 with 3 entries should show all 3 + 2 headers"
        );
    }

    #[test]
    fn format_hotpath_report_returns_none_for_empty_data() {
        let data = HotpathData {
            functions: Vec::new(),
            threads: Vec::new(),
            thread_summary: Vec::new(),
        };
        assert!(
            format_hotpath_report(&data, 0).is_none(),
            "empty data -> None"
        );
    }

    // -----------------------------------------------------------------------
    // format_section_diff
    // -----------------------------------------------------------------------

    fn make_diff_fn(name: &str, total: &str) -> HotpathFunction {
        HotpathFunction {
            section: "timing".to_string(),
            description: Some("wall clock".into()),
            ordinal: 0,
            name: name.to_string(),
            calls: None,
            avg: None,
            total: Some(q(total)),
            percent_total: None,
            percentiles: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn format_section_diff_matched_functions() {
        let data_a = vec![
            make_diff_fn("alpha", "100 ms"),
            make_diff_fn("beta", "200 ms"),
        ];
        let data_b = vec![
            make_diff_fn("alpha", "110 ms"),
            make_diff_fn("beta", "180 ms"),
        ];
        let refs_a: Vec<&HotpathFunction> = data_a.iter().collect();
        let refs_b: Vec<&HotpathFunction> = data_b.iter().collect();
        let result = format_section_diff("timing", &refs_a, &refs_b, 0);
        assert!(
            result.contains("alpha"),
            "output should contain matched fn 'alpha'"
        );
        assert!(
            result.contains("beta"),
            "output should contain matched fn 'beta'"
        );
        assert!(
            result.contains("+10.0%"),
            "alpha 100->110 should show +10.0%"
        );
        assert!(
            result.contains("-10.0%"),
            "beta 200->180 should show -10.0%"
        );
    }

    #[test]
    fn format_section_diff_unmatched_functions() {
        let data_a = vec![make_diff_fn("only_in_a", "50 ms")];
        let data_b = vec![make_diff_fn("only_in_b", "75 ms")];
        let refs_a: Vec<&HotpathFunction> = data_a.iter().collect();
        let refs_b: Vec<&HotpathFunction> = data_b.iter().collect();
        let result = format_section_diff("timing", &refs_a, &refs_b, 0);
        assert!(
            result.contains("only_in_a"),
            "should contain function only in A"
        );
        assert!(
            result.contains("only_in_b"),
            "should contain function only in B"
        );
        // only_in_a is present in A but absent in B -> (gone)
        assert!(
            result.contains("(gone)"),
            "function only in A should show (gone)"
        );
        // only_in_b is absent in A but present in B -> (new)
        assert!(
            result.contains("(new)"),
            "function only in B should show (new)"
        );
    }

    #[test]
    fn format_section_diff_ordering_a_first_then_new_in_b() {
        let data_a = vec![
            make_diff_fn("second", "20 ms"),
            make_diff_fn("first", "10 ms"),
        ];
        let data_b = vec![
            make_diff_fn("newcomer", "30 ms"),
            make_diff_fn("first", "11 ms"),
        ];
        let refs_a: Vec<&HotpathFunction> = data_a.iter().collect();
        let refs_b: Vec<&HotpathFunction> = data_b.iter().collect();
        let result = format_section_diff("t", &refs_a, &refs_b, 0);
        let lines: Vec<&str> = result.lines().collect();
        // Lines: header, col headers, then data rows in order: second, first, newcomer
        let data_lines: Vec<&&str> = lines.iter().skip(2).collect();
        assert!(
            data_lines[0].starts_with("second"),
            "A's ordering should come first: got {}",
            data_lines[0]
        );
        assert!(
            data_lines[1].starts_with("first"),
            "A's ordering should come first: got {}",
            data_lines[1]
        );
        assert!(
            data_lines[2].starts_with("newcomer"),
            "new-in-B should come after A's entries: got {}",
            data_lines[2]
        );
    }

    #[test]
    fn format_section_diff_top_truncation() {
        let data_a = vec![
            make_diff_fn("a", "1 ms"),
            make_diff_fn("b", "2 ms"),
            make_diff_fn("c", "3 ms"),
            make_diff_fn("d", "4 ms"),
        ];
        let data_b = vec![
            make_diff_fn("a", "1.1 ms"),
            make_diff_fn("b", "2.2 ms"),
            make_diff_fn("c", "3.3 ms"),
            make_diff_fn("d", "4.4 ms"),
            make_diff_fn("e", "5.5 ms"),
        ];
        let refs_a: Vec<&HotpathFunction> = data_a.iter().collect();
        let refs_b: Vec<&HotpathFunction> = data_b.iter().collect();
        let result = format_section_diff("t", &refs_a, &refs_b, 2);
        let lines: Vec<&str> = result.lines().collect();
        // 1 header + 1 col header + 2 data rows = 4
        assert_eq!(
            lines.len(),
            4,
            "top=2 should yield 4 lines total, got {}",
            lines.len()
        );
        assert!(
            !result.contains("\"c\"") && !result.contains("  c  "),
            "c should be truncated"
        );
        assert!(!result.contains("  d  "), "d should be truncated");
        assert!(!result.contains("  e  "), "e should be truncated");
    }

    #[test]
    fn format_section_diff_both_sides_empty() {
        let refs_a: Vec<&HotpathFunction> = Vec::new();
        let refs_b: Vec<&HotpathFunction> = Vec::new();
        let result = format_section_diff("t", &refs_a, &refs_b, 0);
        assert!(
            result.is_empty(),
            "both sides empty should yield empty string"
        );
    }

    #[test]
    fn format_section_diff_one_side_empty() {
        let data_b = vec![make_diff_fn("fn1", "10 ms")];
        let refs_a: Vec<&HotpathFunction> = Vec::new();
        let refs_b: Vec<&HotpathFunction> = data_b.iter().collect();
        let result = format_section_diff("t", &refs_a, &refs_b, 0);
        assert!(result.contains("fn1"), "function from B side should appear");
        assert!(
            result.contains("(new)"),
            "function absent from A should show (new)"
        );
        assert!(result.contains("--"), "A's total should be placeholder --");
    }

    #[test]
    fn format_section_diff_description_fallback() {
        // desc_a is preferred; when missing, desc_b is used.
        let mut fn_a = make_diff_fn("f", "1 ms");
        fn_a.description = None;
        let mut fn_b = make_diff_fn("f", "1 ms");
        fn_b.description = Some("fallback desc".into());
        let data_a = vec![fn_a];
        let data_b = vec![fn_b];
        let refs_a: Vec<&HotpathFunction> = data_a.iter().collect();
        let refs_b: Vec<&HotpathFunction> = data_b.iter().collect();
        let result = format_section_diff("timing", &refs_a, &refs_b, 0);
        assert!(
            result.contains("fallback desc"),
            "should fall back to B's description"
        );
    }

    #[test]
    fn format_section_diff_empty_named_entries_skipped() {
        // Entries with empty name should be excluded from the union.
        let data_a = vec![make_diff_fn("", "1 ms"), make_diff_fn("real", "2 ms")];
        let refs_a: Vec<&HotpathFunction> = data_a.iter().collect();
        let result = format_section_diff("t", &refs_a, &refs_a, 0);
        let data_lines: Vec<&str> = result.lines().skip(2).collect();
        assert_eq!(
            data_lines.len(),
            1,
            "empty-name entry should be excluded, leaving 1 row"
        );
        assert!(
            data_lines[0].starts_with("real"),
            "only 'real' should appear"
        );
    }

    #[test]
    fn duplicate_names_use_one_diff_row_and_keep_the_next_function_under_top() {
        let data_a = [
            make_diff_fn("decode", "1 ms"),
            make_diff_fn("decode", "9 ms"),
            make_diff_fn("encode", "10 ms"),
        ];
        let data_b = [
            make_diff_fn("decode", "2 ms"),
            make_diff_fn("encode", "12 ms"),
            make_diff_fn("write", "6 ms"),
            make_diff_fn("write", "5 ms"),
        ];
        let a: Vec<_> = data_a.iter().collect();
        let b: Vec<_> = data_b.iter().collect();
        let output = format_section_diff("timing", &a, &b, 2);
        let rows: Vec<_> = output.lines().skip(2).collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with("decode"));
        assert!(rows[0].contains("2 entries"));
        assert!(rows[0].contains("2 ms"));
        assert!(rows[0].ends_with("ambiguous"));
        assert!(rows[1].starts_with("encode"));
        assert!(rows[1].ends_with("+20.0%"));

        let all = format_section_diff("timing", &a, &b, 0);
        let rows: Vec<_> = all.lines().skip(2).collect();
        assert_eq!(rows.len(), 3);
        assert!(rows[2].starts_with("write"));
        assert!(rows[2].ends_with("ambiguous"));
    }

    #[test]
    fn uses_the_full_name_even_when_display_labels_are_truncated_identically() {
        let prefix = "a".repeat(MAX_CELL_BYTES);
        let a = make_diff_fn(&format!("{prefix}one"), "1 ms");
        let b = make_diff_fn(&format!("{prefix}two"), "2 ms");
        assert_eq!(display_cell(&a.name), display_cell(&b.name));
        let output = format_section_diff("timing", &[&a], &[&b], 0);
        let rows: Vec<_> = output.lines().skip(2).collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].ends_with("(gone)"));
        assert!(rows[1].ends_with("(new)"));
    }

    #[test]
    fn a_function_with_missing_total_is_present_and_has_no_delta() {
        let mut a = make_diff_fn("decode", "1 ms");
        a.total = None;
        a.calls = Some(7);
        let b = make_diff_fn("decode", "2 ms");
        let output = format_section_diff("timing", &[&a], &[&b], 0);
        let row = output.lines().nth(2).expect("comparison row");
        assert!(row.ends_with("--"));
        assert!(!output.contains("(new)"));
        assert!(format_section_diff("timing", &[&a], &[&a], 0).is_empty());
    }

    #[test]
    fn bounds_threads_and_rendered_cells_and_keeps_legacy_display_values() {
        // 76 bytes before the multibyte character exercise the UTF-8 cut.
        let long_name = format!("bad\n\x1b{}\u{754c}tail", "a".repeat(71));
        let long_value = "v".repeat(MAX_CELL_BYTES * 2);
        let mut data = make_timing_data(1);
        data.functions[0].description = Some(long_value.clone().into());
        data.functions[0].calls = None;
        data.functions[0].avg = None;
        data.functions[0].total = Some(Quantity::DisplayText("1.2ms".to_owned()));
        data.functions[0].percent_total = None;
        data.threads = (0..=MAX_THREADS)
            .map(|i| HotpathThread {
                name: if i == 0 {
                    long_name.clone()
                } else {
                    format!("worker_{i}")
                },
                status: Some(long_value.clone()),
                cpu_percent: None,
                cpu_percent_max: None,
                cpu_percent_avg: None,
                alloc_bytes: None,
                dealloc_bytes: Some(q("8 B")),
                mem_diff: None,
            })
            .collect();
        data.thread_summary
            .push(("rss_bytes".to_owned(), long_value.clone()));

        let shown = format_hotpath_report(&data, 0).expect("legacy report");
        assert!(shown.contains("1.2ms"));
        assert!(shown.contains("Dealloc"));
        assert!(shown.contains("8 B"));
        assert!(shown.contains("bad??"));
        assert!(!shown.contains('\x1b'));
        assert!(!shown.contains(&long_value));
        assert!(!shown.contains(&format!("worker_{MAX_THREADS}")));
        assert!(shown.contains("1 more thread rows omitted"));
        assert_eq!(shown.lines().count(), MAX_THREADS + 7);
        assert_eq!(
            display_cell(&long_name),
            format!("bad??{}...", "a".repeat(71))
        );
    }

    #[test]
    fn bounds_percentile_columns_at_the_first_keys_in_numeric_order() {
        let mut data = make_timing_data(1);
        for key in (1..=MAX_PERCENTILES + 1).rev() {
            data.functions[0]
                .percentiles
                .insert(p(&format!("p{key}")), q("1 ms"));
        }
        let shown = format_hotpath_report(&data, 0).expect("report");
        let header = shown.lines().nth(1).expect("table header");
        assert!(header.split_ascii_whitespace().any(|column| column == "P1"));
        assert!(!header.contains(&format!("P{}", MAX_PERCENTILES + 1)));
        assert!(shown.contains("1 more percentile columns omitted"));
    }
}
