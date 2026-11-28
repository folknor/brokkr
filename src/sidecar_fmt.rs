//! Formatting and filtering helpers for `brokkr sidecar`'s timeline and
//! marker views, over [`sidecar::Timeline`]. [`Process`] decides how a
//! stream is bounded; [`HostProjection`] places a bench child's iteration
//! host trace on the child's clock, so the phase summary and `--compare` show
//! each phase's host window. `compare.rs` is `--compare`.

use crate::db;
use crate::error::DevError;
use crate::request::SidecarQuery;
use crate::sidecar;

mod compare;

pub(crate) use compare::{CompareSide, print_compare_timeline};

/// What is known of the process a view reads, which decides how its stream
/// is bounded and rendered (`docs/commands/measure.md`, Script-bench
/// children). A typed run's process is known through its samples alone, and
/// its views keep the output they always had. A script-bench child's
/// interval is known exactly, from its spawn to its stored end, so its
/// timeline closes at `end` on the child's own clock, a phase no sample
/// landed in is still a phase (its resource readings absent, never zero),
/// phase records carry microseconds, and a call's sink end shows without
/// boundaries. `wall_us` stays the measured wall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Process {
    Sampled,
    Child {
        wall_us: i64,
        end: sidecar::ChildEnd,
    },
}

impl Process {
    /// The child's actual wall; `None` for a typed run, whose wall is not
    /// stored with its samples.
    pub(crate) fn wall_us(self) -> Option<i64> {
        match self {
            Self::Sampled => None,
            Self::Child { wall_us, .. } => Some(wall_us),
        }
    }

    fn is_child(self) -> bool {
        matches!(self, Self::Child { .. })
    }

    /// The process stream's timeline over `markers` (that stream's only).
    fn timeline<'a>(
        self,
        markers: &'a [sidecar::Marker],
        samples: &[sidecar::Sample],
    ) -> sidecar::Timeline<'a> {
        match self {
            Self::Sampled => sidecar::Timeline::new(markers, samples),
            Self::Child { end, .. } => sidecar::Timeline::walled(markers, end),
        }
    }
}

/// A script-bench iteration's host trace as seen from one of its children:
/// `child_zero` is the child's clock zero on the trace's boot clock.
#[derive(Clone, Copy)]
pub(crate) struct HostProjection<'a> {
    pub trace: &'a crate::bench::store::HostTrace,
    pub child_zero: crate::boot_clock::BootInstant,
}

impl HostProjection<'_> {
    /// The readings stamped inside a window of the child's clock, and
    /// whether the run's reading budget ran out in its iteration, so the
    /// window may lack later readings. The bounds are child-clock stamps,
    /// decoded from stored markers.
    fn window(&self, from_us: i64, to_us: i64) -> HostWindow {
        use crate::boot_clock::ChildUs;
        let on_trace = |us: i64| self.child_zero.offset_by(ChildUs::decoded(us)).as_us();
        (
            crate::bench::host_trace::window(self.trace, on_trace(from_us), on_trace(to_us)),
            self.trace.capped,
        )
    }
}

/// A phase's host window, and whether its iteration's readings were capped.
pub(crate) type HostWindow = (crate::bench::host_trace::Window, bool);

/// A phase's host window as JSON; derived figures are `null` when the window
/// holds too few readings for them.
fn host_json((w, capped): &HostWindow) -> serde_json::Value {
    serde_json::json!({
        "readings": w.readings,
        "capped": capped,
        "peak_dirty_kb": w.peak_dirty_kb,
        "peak_writeback_kb": w.peak_writeback_kb,
        "peak_in_flight": w.peak_in_flight,
        "device_written_kb": w.written_kb,
        "device_discarded_kb": w.discarded_kb,
        "write_wait_ms": w.write_wait_ms.map(|v| (v * 100.0).round() / 100.0),
    })
}

/// A phase's host window as one human line.
fn host_human((w, capped): &HostWindow) -> String {
    let kb = |v: Option<i64>| v.map_or_else(|| "-".to_owned(), |v| format!("{v}kB"));
    format!(
        "host: readings={}{} peak_dirty={} peak_writeback={} dev_written={} write_wait={} peak_in_flight={}",
        w.readings,
        if *capped { " (capped)" } else { "" },
        kb(w.peak_dirty_kb),
        kb(w.peak_writeback_kb),
        kb(w.written_kb),
        w.write_wait_ms
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.2}ms")),
        w.peak_in_flight
            .map_or_else(|| "-".to_owned(), |v| v.to_string()),
    )
}

/// The provenance line for an abnormal ending, `None` for a clean exit or an
/// intentional stop-marker end.
fn ending_line(ending: &crate::output::Ending) -> Option<String> {
    use crate::output::Ending;
    match ending {
        Ending::Exited(0) | Ending::StopMarker(_) => None,
        Ending::Exited(code) => Some(format!("exit code: {code}")),
        Ending::Signalled(signal) => {
            let name = match signal {
                9 => " SIGKILL (OOM?)",
                11 => " SIGSEGV",
                6 => " SIGABRT",
                _ => "",
            };
            Some(format!("killed by signal {signal}{name}"))
        }
        Ending::Deadline(limit) => Some(format!(
            "killed at its {} deadline",
            crate::output::format_duration(*limit)
        )),
        Ending::Interrupted => Some("interrupted".to_owned()),
        Ending::WaitFailed(why) => Some(format!("could not be waited on: {why}")),
    }
}

fn format_epoch(epoch: i64) -> String {
    epoch.checked_mul(1000).map_or_else(
        || format!("{epoch} s since the epoch"),
        |ms| format!("{} UTC", crate::bench::results::timestamp(ms)),
    )
}

fn sample_span(samples: &[sidecar::Sample]) -> Option<std::time::Duration> {
    let first = samples.first()?.timestamp_us;
    let last = samples.last()?.timestamp_us;
    (last > first).then(|| std::time::Duration::from_micros(last.abs_diff(first)))
}

/// Print run provenance header for sidecar queries.
///
/// Writes to stderr so it never contaminates the raw JSONL stream on
/// stdout (`--samples`, `--markers`, the default phase summary, etc.).
pub(crate) fn print_run_info(
    store: &db::RunStore,
    id: &db::RunId,
    run: Option<usize>,
) -> Result<(), DevError> {
    let Some(info) = store.query_sidecar_run_info(id)? else {
        return Ok(());
    };
    // Only print if we have at least some provenance data.
    if info.run_start_epoch.is_none() && info.binary_path.is_none() {
        return Ok(());
    }

    // Line 1: timestamp, PID, command, mode, dataset.
    if let Some(epoch) = info.run_start_epoch {
        let dt = format_epoch(epoch);
        let mut parts = vec![format!("run {dt}")];
        if let Some(pid) = info.pid {
            parts.push(format!("PID {pid}"));
        }
        if let Some(ref cmd) = info.command {
            parts.push(format!("command: {cmd}"));
        }
        if let Some(ref mode) = info.mode {
            parts.push(format!("mode: {mode}"));
        }
        if let Some(ref dataset) = info.dataset {
            parts.push(format!("dataset: {dataset}"));
        }
        crate::output::sidecar_info(&parts.join("  "));
    }

    let mut parts = Vec::new();
    if let Some(commit) = &info.git_commit {
        parts.push(format!("commit: {commit}"));
    }
    // Each run has its own sample clock. A session-wide span has no meaning.
    if let Some(run) = run
        && let Some(span) = sample_span(&store.query_sidecar_samples(id, Some(run))?)
    {
        let span = crate::output::format_duration(span);
        parts.push(format!("sample span: {span}"));
    }
    if !parts.is_empty() {
        crate::output::sidecar_info(&parts.join("  "));
    }

    // Line 3: how the run ended (only if abnormal).
    if let Some(line) = info.ending.as_ref().and_then(ending_line) {
        crate::output::sidecar_error(&line);
    }

    // Line 4-5: binary path and hash verification.
    if let Some(ref path) = info.binary_path {
        if let Some(ref hash) = info.binary_xxh128 {
            let short: String = hash.chars().take(12).collect();
            crate::output::sidecar_info(&format!("binary: {path} (xxh128: {short}...)"));

            // Check if current binary on disk still matches.
            match crate::preflight::compute_file_digest(std::path::Path::new(path))
                .map(|d| d.to_string())
            {
                Ok(current_hash) => {
                    if current_hash == *hash {
                        crate::output::sidecar_info("current binary xxh128: match");
                    } else {
                        let current_short: String = current_hash.chars().take(12).collect();
                        crate::output::sidecar_warn(&format!(
                            "current binary differs (xxh128: {current_short}...)"
                        ));
                    }
                }
                Err(_) => {
                    crate::output::sidecar_info("current binary: not found (deleted or moved)");
                }
            }
        } else {
            crate::output::sidecar_info(&format!("binary: {path}"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Timeline query helpers
// ---------------------------------------------------------------------------

/// Resolve a phase name to a (start_us, end_us) range from markers.
///
/// Matches by:
/// 1. Exact marker name (e.g. "STAGE2_START" → that marker to the next)
/// 2. Base name (e.g. "STAGE2" → STAGE2_START to STAGE2_END)
/// 3. Substring match on marker name
///
/// The phase resolves inside one stream of one run: the process stream, or
/// `call`'s. A call with known boundaries (`span`, from a library harness's
/// call document) resolves in its phases, the markers up to its return, and
/// its last phase ends there; a marker after the return is the call's tail,
/// not timed work, and is refused as a phase. Without boundaries a call's
/// final marker has no known end, so a phase that resolves to it is an error
/// rather than an interval borrowed from the process end.
pub(crate) fn resolve_phase_range(
    phase: &str,
    markers: &[sidecar::Marker],
    samples: &[sidecar::Sample],
    call: Option<&str>,
    span: Option<&sidecar::CallSpan>,
    process: Process,
) -> Result<(i64, i64), DevError> {
    let stream = stream_markers(markers, call);
    let (phases, tail) = split_call(&stream, span);
    let timeline = match (call, span) {
        (None, _) => process.timeline(&stream, samples),
        (Some(_), Some(span)) => sidecar::Timeline::closed(&phases, span.return_us),
        (Some(_), None) => sidecar::Timeline::open(&stream),
    };
    if timeline.resolve_phase_range(phase).is_none()
        && sidecar::Timeline::open(&tail)
            .resolve_phase_range(phase)
            .is_some()
    {
        return Err(DevError::Config(format!(
            "--phase: '{phase}' matches only markers call '{}' emitted after it returned, its \
             tail, which is not timed call work",
            call.unwrap_or_default()
        )));
    }
    match timeline.resolve_phase_range(phase) {
        Some((start, Some(end))) => Ok((start, end)),
        Some((_, None)) => Err(DevError::Config(format!(
            "--phase: '{phase}' resolves to the last marker of call '{}', which has no \
             known end",
            call.unwrap_or_default()
        ))),
        None => {
            let available = timeline.marker_names();
            Err(DevError::Config(format!(
                "--phase: no marker matching '{phase}'. Available: {available:?}"
            )))
        }
    }
}

/// A call stream's markers split at its return: the phases (stamped up to
/// `return_us`) and the tail (after it). Without boundaries every marker is
/// a phase, as before boundaries were known.
fn split_call(
    stream: &[sidecar::Marker],
    span: Option<&sidecar::CallSpan>,
) -> (Vec<sidecar::Marker>, Vec<sidecar::Marker>) {
    match span {
        Some(span) => stream
            .iter()
            .cloned()
            .partition(|m| m.timestamp_us <= span.return_us),
        None => (stream.to_vec(), Vec::new()),
    }
}

/// What the default summary shows of the call streams of the selected
/// runs: their markers, the boundaries and sink accounts the call documents
/// gave, and the sealing and terminal records that arrived.
pub(crate) struct CallStreams<'a> {
    pub(crate) markers: &'a [sidecar::Marker],
    pub(crate) calls: &'a [sidecar::CallSpan],
    pub(crate) sink_ends: &'a [sidecar::StoredSinkEnd],
}

/// The markers of one stream: the process stream for `None`, else one call's.
pub(crate) fn stream_markers(
    markers: &[sidecar::Marker],
    call: Option<&str>,
) -> Vec<sidecar::Marker> {
    markers
        .iter()
        .filter(|m| m.call.as_deref() == call)
        .cloned()
        .collect()
}

/// `(run, call)` stream keys in first-appearance order.
fn stream_keys<'a>(
    calls: impl Iterator<Item = (usize, Option<&'a str>)>,
) -> Vec<(usize, Option<&'a str>)> {
    let mut keys = Vec::new();
    for key in calls {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// The JSON spelling of a stream: `run` always, `call` only when tagged.
fn stream_fields(obj: &mut serde_json::Value, run_idx: usize, call: Option<&str>) {
    if let Some(map) = obj.as_object_mut() {
        map.insert("run".to_owned(), run_idx.into());
        if let Some(call) = call {
            map.insert("call".to_owned(), call.into());
        }
    }
}

/// A heading for a stream in a human table.
fn stream_heading(run_idx: usize, call: Option<&str>) -> String {
    match call {
        Some(call) => format!("call {call} (run {run_idx})"),
        None => format!("process (run {run_idx})"),
    }
}

/// Parse a time range string like "10.0..82.0" (seconds) into (start_us, end_us).
pub(crate) fn parse_time_range(range: &str) -> Result<(i64, i64), DevError> {
    let (start_str, end_str) = range.split_once("..").ok_or_else(|| {
        DevError::Config(format!(
            "--range: expected 'start..end' in seconds, got '{range}'"
        ))
    })?;

    let start_sec: f64 = start_str.trim().parse().map_err(|_| {
        DevError::Config(format!(
            "--range: cannot parse start '{start_str}' as number"
        ))
    })?;
    let end_sec: f64 = end_str.trim().parse().map_err(|_| {
        DevError::Config(format!("--range: cannot parse end '{end_str}' as number"))
    })?;

    #[allow(clippy::cast_possible_truncation)]
    let start_us = (start_sec * 1_000_000.0) as i64;
    #[allow(clippy::cast_possible_truncation)]
    let end_us = (end_sec * 1_000_000.0) as i64;

    Ok((start_us, end_us))
}

fn unknown_field(flag: &str, field: &str) -> DevError {
    DevError::Config(format!(
        "{flag}: unknown sample field '{field}' (known: {})",
        sidecar::SAMPLE_FIELDS
            .iter()
            .map(|field| field.name)
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

fn is_sample_field(name: &str) -> bool {
    sidecar::SAMPLE_FIELDS
        .iter()
        .any(|field| field.name == name)
}

/// Reject a malformed `--where`, or an unknown field in `--where`/`--fields`/
/// `--stat`, before any output. Each of these used to fail open: a condition
/// that did not parse was skipped (every sample printed), a `--where` on an
/// unknown field filtered everything out, and an unknown `--fields` entry was
/// dropped from the projection - all three indistinguishable from a real
/// answer.
pub(crate) fn validate_timeline_args(q: &SidecarQuery) -> Result<(), DevError> {
    if let Some(ref cond) = q.where_cond {
        parse_where_cond(cond)?;
    }
    for f in &q.fields {
        if f != "t" && !is_sample_field(f) {
            return Err(unknown_field("--fields", f));
        }
    }
    if let Some(ref f) = q.stat
        && !is_sample_field(f)
    {
        return Err(unknown_field("--stat", f));
    }
    Ok(())
}

/// Parse a --where condition like "majflt>0" or "anon>100000".
///
/// Returns (field, op, threshold). Supported ops: >, <, >=, <=, ==, !=.
fn parse_where_cond(cond: &str) -> Result<(&str, &str, i64), DevError> {
    // Try two-char operators first, then single-char.
    for op in &[">=", "<=", "==", "!=", ">", "<"] {
        if let Some(pos) = cond.find(op) {
            let field = cond[..pos].trim();
            let val_str = cond[pos + op.len()..].trim();
            let val: i64 = val_str.parse().map_err(|_| {
                DevError::Config(format!("--where: cannot parse '{val_str}' as integer"))
            })?;
            if !is_sample_field(field) {
                return Err(unknown_field("--where", field));
            }
            return Ok((field, op, val));
        }
    }
    Err(DevError::Config(format!(
        "--where: invalid condition '{cond}' (expected e.g. 'majflt>0')"
    )))
}

/// Apply --where, --every, --head, --tail filters to a sample list, as the
/// positions of the samples kept, so a caller can carry something beside
/// each sample (a script-bench child's iteration). A malformed `--where` is
/// an error, never a skipped filter.
pub(crate) fn timeline_filter_indices(
    samples: &[sidecar::Sample],
    q: &SidecarQuery,
) -> Result<Vec<usize>, DevError> {
    let mut result: Vec<usize> = (0..samples.len()).collect();

    // --where filter
    if let Some(ref cond) = q.where_cond {
        let (field, op, threshold) = parse_where_cond(cond)?;
        result.retain(|&i| {
            let s = &samples[i];
            if let Some(val) = s.field_value(field) {
                match op {
                    ">" => val > threshold,
                    "<" => val < threshold,
                    ">=" => val >= threshold,
                    "<=" => val <= threshold,
                    "==" => val == threshold,
                    "!=" => val != threshold,
                    _ => true,
                }
            } else {
                false
            }
        });
    }

    // --every N (downsample)
    if let Some(n) = q.every
        && n > 1
    {
        result = result.into_iter().step_by(n).collect();
    }

    // --tail N (take last N before head, so --tail 100 --head 10 = last 100 then first 10 of those)
    if let Some(n) = q.tail {
        let len = result.len();
        if n < len {
            result = result.split_off(len - n);
        }
    }

    // --head N
    if let Some(n) = q.head {
        result.truncate(n);
    }

    Ok(result)
}

/// Print min/max/avg/p50/p95 for a field across the given samples.
#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
pub(crate) fn print_field_stat(samples: &[&sidecar::Sample], field: &str) -> Result<(), DevError> {
    let mut values: Vec<i64> = samples
        .iter()
        .filter_map(|s| s.field_value(field))
        .collect();

    if values.is_empty() {
        return Err(DevError::Config(format!(
            "unknown field '{field}' or no samples"
        )));
    }

    values.sort_unstable();
    let n = values.len();

    let avg = field_mean(&values);
    let min = values[0];
    let max = values[n - 1];

    println!("field    {field}");
    println!("samples  {n}");
    println!("min      {min}");
    println!("max      {max}");
    println!("avg      {avg:.1}");
    println!("p50      {}", sidecar::linear_percentile(&values, 50));
    println!("p95      {}", sidecar::linear_percentile(&values, 95));
    Ok(())
}

// The caller supplies at least one value. Keep the sum exact before rounding.
#[allow(clippy::cast_precision_loss)]
fn field_mean(values: &[i64]) -> f64 {
    values.iter().copied().map(i128::from).sum::<i128>() as f64 / values.len() as f64
}

/// Format a sample as JSONL, optionally projecting only selected fields.
///
/// `t` is output as fractional seconds (e.g. `1.234`) not microseconds.
/// When `fields` is `None`, all fields are output. When `Some`, only the
/// listed fields are included (plus `t` is always included). `run` names the
/// sample's iteration for a script-bench child (`"run"` after `t`, under any
/// projection); a typed sample carries none, as it never has.
pub(crate) fn sidecar_sample_json_projected(
    s: &sidecar::Sample,
    fields: Option<&Vec<String>>,
    run: Option<usize>,
) -> String {
    // t is always fractional seconds.
    #[allow(clippy::cast_precision_loss)]
    let t_sec = s.timestamp_us as f64 / 1_000_000.0;

    let capacity = fields.map_or(sidecar::SAMPLE_FIELDS.len(), Vec::len) + 1;
    let mut parts = Vec::with_capacity(capacity);
    parts.push(format!("\"t\":{t_sec:.3}"));
    if let Some(run) = run {
        parts.push(format!("\"run\":{run}"));
    }
    match fields {
        None => {
            // `i` is a selectable field, but the unprojected sample has
            // never carried it.
            for field in sidecar::SAMPLE_FIELDS
                .iter()
                .filter(|field| field.name != "i")
            {
                if let Some(value) = s.field_value(field.name) {
                    parts.push(format!("\"{}\":{value}", field.name));
                }
            }
        }
        Some(field_list) => {
            for field in field_list {
                if field == "t" {
                    continue;
                }
                if let Some(value) = s.field_value(field) {
                    parts.push(format!("\"{field}\":{value}"));
                }
            }
        }
    }
    format!("{{{}}}", parts.join(","))
}

/// Format a sidecar marker as a compact JSON object (single line).
/// `t` is fractional seconds.
///
/// The name comes from the child's FIFO, so it is untrusted text: it is
/// encoded by serde_json, which escapes every control character. The old
/// hand-rolled escape covered only `\\`, `"` and `\n`, so a tab or any other
/// control byte in a marker name produced invalid JSONL. `t` stays
/// hand-formatted to keep its fixed three decimals.
pub(crate) fn sidecar_marker_json(m: &sidecar::Marker) -> String {
    #[allow(clippy::cast_precision_loss)]
    let t_sec = m.timestamp_us as f64 / 1_000_000.0;
    let name = serde_json::Value::String(m.name.clone());
    let call = m.call.as_ref().map_or_else(String::new, |call| {
        format!(",\"call\":{}", serde_json::Value::String(call.clone()))
    });
    format!(
        "{{\"i\":{},\"t\":{t_sec:.3},\"name\":{name},\"run\":{}{call}}}",
        m.marker_idx, m.run_idx
    )
}

/// Each call stream of the selected runs (any call that has boundaries,
/// markers or sink records), by time. No resource columns: the samples are
/// process-wide and say nothing a call owns. With boundaries (a library
/// call document's), a `call` record first gives them, the call's wall, its
/// sink's own account and the terminal record that arrived (or none), and
/// the phases are the markers up to the return, the last ending there; the
/// markers after it are the tail, points. Without boundaries a call's final
/// interval has no known end (`end_us: null`, `-` in the table). For a
/// script-bench child ([`Process::Child`]) a call without boundaries whose
/// sink ends arrived also gets a `call_sink` record (the terminal that
/// arrived, or `null`, and the sealing count), since its drop account is
/// evidence no boundary is needed to report; a typed run keeps its output.
#[allow(clippy::print_stdout, clippy::too_many_lines)] // Data output; preserve its bytes and stdout stream.
pub(crate) fn print_call_timelines(streams: &CallStreams<'_>, process: Process, human: bool) {
    let CallStreams {
        markers,
        calls,
        sink_ends,
    } = streams;
    let keys = stream_keys(
        calls
            .iter()
            .map(|s| (s.run_idx, Some(s.call.as_str())))
            .chain(
                markers
                    .iter()
                    .filter(|m| m.call.is_some())
                    .map(|m| (m.run_idx, m.call.as_deref())),
            )
            .chain(sink_ends.iter().map(|s| (s.run_idx, Some(s.call.as_str())))),
    );
    for (run_idx, call) in keys {
        let stream: Vec<sidecar::Marker> = markers
            .iter()
            .filter(|m| m.run_idx == run_idx && m.call.as_deref() == call)
            .cloned()
            .collect();
        let span = calls
            .iter()
            .find(|s| s.run_idx == run_idx && Some(s.call.as_str()) == call);
        let ends: Vec<&sidecar::StoredSinkEnd> = sink_ends
            .iter()
            .filter(|s| s.run_idx == run_idx && Some(s.call.as_str()) == call)
            .collect();
        let sealing = ends
            .iter()
            .filter(|s| matches!(s.kind, sidecar::SinkEndKind::Sealing { .. }))
            .count();
        let terminal = ends.iter().rev().find_map(|s| match &s.kind {
            sidecar::SinkEndKind::Terminal { end, drops } => Some((end.name(), *drops)),
            sidecar::SinkEndKind::Sealing { .. } => None,
        });
        let (phases, tail) = split_call(&stream, span);
        let segments = match span {
            Some(span) => sidecar::Timeline::closed(&phases, span.return_us).segments(),
            None => sidecar::Timeline::open(&stream).segments(),
        };
        let observed = terminal.map_or_else(
            || "none observed".to_owned(),
            |(end, drops)| format!("{end} drops={drops}"),
        );
        let sink_without_span = span.is_none() && !ends.is_empty() && process.is_child();
        if human {
            println!();
            println!("{}", stream_heading(run_idx, call));
            if let Some(span) = span {
                println!(
                    "  wall {}ms (entry {}ms, return {}ms, sealed {}ms); stream {} drops={} by \
                     its account, terminal {observed}, {sealing} sealing emissions",
                    span.return_us.saturating_sub(span.entry_us) / 1_000,
                    span.entry_us / 1_000,
                    span.return_us / 1_000,
                    span.seal_us / 1_000,
                    span.stream_state,
                    span.stream_drops,
                );
            } else if sink_without_span {
                println!("  no boundaries; terminal {observed}, {sealing} sealing emissions");
            }
            for s in &segments {
                let end = s
                    .end_us
                    .map_or_else(|| "-".to_owned(), |end| format!("{}ms", end / 1_000));
                let dur = s.end_us.map_or_else(
                    || "-".to_owned(),
                    |end| format!("{}ms", end.saturating_sub(s.start_us) / 1_000),
                );
                println!(
                    "  {:<30} {:>9}ms {end:>11} {dur:>11}",
                    s.name,
                    s.start_us / 1_000
                );
            }
            for m in &tail {
                println!("  {:<30} {:>9}ms (tail)", m.name, m.timestamp_us / 1_000);
            }
            continue;
        }
        if let Some(span) = span {
            let mut obj = serde_json::json!({
                "type": "call",
                "entry_us": span.entry_us,
                "return_us": span.return_us,
                "seal_us": span.seal_us,
                "wall_us": span.return_us.saturating_sub(span.entry_us),
                "stream": {"state": span.stream_state, "drops": span.stream_drops.to_string()},
                "terminal": terminal.map(|(end, drops)| {
                    serde_json::json!({"state": end, "drops": drops.to_string()})
                }),
                "sealing": sealing,
            });
            stream_fields(&mut obj, run_idx, call);
            println!("{obj}");
        } else if sink_without_span {
            let mut obj = serde_json::json!({
                "type": "call_sink",
                "terminal": terminal.map(|(end, drops)| {
                    serde_json::json!({"state": end, "drops": drops.to_string()})
                }),
                "sealing": sealing,
            });
            stream_fields(&mut obj, run_idx, call);
            println!("{obj}");
        }
        for m in &tail {
            let mut obj = serde_json::json!({
                "type": "call_tail",
                "name": m.name,
                "t_us": m.timestamp_us,
            });
            stream_fields(&mut obj, run_idx, call);
            println!("{obj}");
        }
        for s in &segments {
            let mut obj = serde_json::json!({
                "type": "call_phase",
                "name": s.name,
                "start_us": s.start_us,
                "end_us": s.end_us,
                "duration_ms": s.end_us.map(|end| end.saturating_sub(s.start_us) / 1_000),
            });
            stream_fields(&mut obj, run_idx, call);
            println!("{obj}");
        }
    }
}

/// Print per-phase summary table from sidecar samples and markers.
///
/// Each marker defines a phase boundary. The phase runs from the marker's
/// timestamp up to (but not including) the next marker's timestamp. The
/// last phase runs to the final sample. Shows duration, peak RSS, peak
/// anon RSS, and disk I/O deltas per phase.
///
/// If there are no markers, treats the entire run as a single phase.
/// Aggregated metrics for a single phase. Computed once by
/// `compute_phase_summary`, consumed by both the JSONL and human-table
/// renderers so the two paths stay in lockstep.
struct PhaseSummary {
    name: String,
    start_us: i64,
    end_us: i64,
    duration_ms: i64,
    samples: usize,
    /// Fields below are 0 when `samples == 0` (phase too short to land a
    /// sample at the 100ms cadence). Consumers treat `samples == 0` as the
    /// "no measurement" signal rather than sniffing for zero values.
    peak_rss_kb: i64,
    peak_anon_kb: i64,
    /// Largest single-sample major-fault delta observed in the phase.
    /// Zero when the phase has fewer than two in-phase samples (the
    /// delta is computed across consecutive filter-passing samples
    /// only, so the first contributes nothing).
    peak_majflt: i64,
    disk_read_kb: i64,
    disk_write_kb: i64,
    sample_span_us: i64,
    cpu_delta_jiffies: i64,
    /// Per-phase utime / stime split. `cpu_delta_jiffies` above is
    /// still the combined total (retained for compatibility with the
    /// pre-split `avg_cores` rendering); these two break it down so
    /// consumers can compute user_cores vs kernel_cores.
    utime_delta_jiffies: i64,
    stime_delta_jiffies: i64,
    /// Full per-phase deltas for page faults and context switches.
    /// `peak_majflt` above captures single-sample spikes; these are
    /// the cumulative totals across the whole phase.
    majflt_delta: i64,
    minflt_delta: i64,
    vol_cs_delta: i64,
    nonvol_cs_delta: i64,
    /// Max thread count observed across in-phase samples. Zero when
    /// `samples == 0`.
    peak_threads: i64,
}

/// Running first/last accumulator for a per-phase scalar field
/// pulled from `/proc`. `first` is set on the first in-phase sample,
/// `last` tracks every subsequent one. Delta is `last - first` clamped
/// to zero because historical samples can regress when the process exits
/// between /proc reads. Saturate at the upper bound of the rendered i64.
#[derive(Default)]
struct Running {
    first: Option<i64>,
    last: i64,
}

impl Running {
    fn observe(&mut self, v: i64) {
        if self.first.is_none() {
            self.first = Some(v);
        }
        self.last = v;
    }
    fn delta(&self) -> i64 {
        self.last
            .saturating_sub(self.first.unwrap_or(self.last))
            .max(0)
    }
}

fn compute_phase_summary(
    name: &str,
    start_us: i64,
    end_us: i64,
    samples: &[sidecar::Sample],
) -> PhaseSummary {
    let mut peak_rss: i64 = 0;
    let mut peak_anon: i64 = 0;
    let mut peak_majflt: i64 = 0;
    let mut peak_threads: i64 = 0;
    let mut prev_majflt: Option<i64> = None;
    let mut rd = Running::default();
    let mut wr = Running::default();
    let mut utime = Running::default();
    let mut stime = Running::default();
    let mut minflt = Running::default();
    let mut majflt_cum = Running::default();
    let mut vol_cs = Running::default();
    let mut nonvol_cs = Running::default();
    let mut ts = Running::default();
    let mut count: usize = 0;

    // Keep the same half-open interval as `--phase` filtering. A sample
    // stamped i64::MAX lies beyond any measured run and has no representable
    // exclusive successor. Special-casing it here would split those views.
    for s in samples
        .iter()
        .filter(|s| s.timestamp_us >= start_us && s.timestamp_us < end_us)
    {
        peak_rss = peak_rss.max(s.rss_kb);
        peak_anon = peak_anon.max(s.anon_kb);
        peak_threads = peak_threads.max(s.num_threads);
        if let Some(prev) = prev_majflt {
            peak_majflt = peak_majflt.max(s.majflt.saturating_sub(prev));
        }
        prev_majflt = Some(s.majflt);
        rd.observe(s.read_bytes);
        wr.observe(s.write_bytes);
        utime.observe(s.utime);
        stime.observe(s.stime);
        minflt.observe(s.minflt);
        majflt_cum.observe(s.majflt);
        vol_cs.observe(s.vol_cs);
        nonvol_cs.observe(s.nonvol_cs);
        ts.observe(s.timestamp_us);
        count += 1;
    }

    let utime_delta = utime.delta();
    let stime_delta = stime.delta();
    PhaseSummary {
        name: name.to_owned(),
        start_us,
        end_us,
        duration_ms: end_us.saturating_sub(start_us) / 1_000,
        samples: count,
        peak_rss_kb: peak_rss,
        peak_anon_kb: peak_anon,
        peak_majflt,
        disk_read_kb: rd.delta() / 1024,
        disk_write_kb: wr.delta() / 1024,
        sample_span_us: ts.delta(),
        cpu_delta_jiffies: utime_delta.saturating_add(stime_delta),
        utime_delta_jiffies: utime_delta,
        stime_delta_jiffies: stime_delta,
        majflt_delta: majflt_cum.delta(),
        minflt_delta: minflt.delta(),
        vol_cs_delta: vol_cs.delta(),
        nonvol_cs_delta: nonvol_cs.delta(),
        peak_threads,
    }
}

/// Print the per-phase summary. `human = true` renders the fixed-width
/// table; the default is JSONL - one summary object then one phase object
/// per line - designed for machine/LLM consumption.
pub(crate) fn print_phase_summary(
    samples: &[sidecar::Sample],
    markers: &[sidecar::Marker],
    process: Process,
    host: Option<HostProjection<'_>>,
    human: bool,
) {
    // Shared with `--compare`: each marker opens a segment ending at the next
    // marker, regardless of its name.
    let phases = build_phases(markers, samples, process);
    let clk_tck = clk_tck_per_second();

    let summaries: Vec<PhaseSummary> = phases
        .iter()
        .map(|(name, start, end)| compute_phase_summary(name, *start, *end, samples))
        .collect();
    let hosts: Vec<Option<HostWindow>> = phases
        .iter()
        .map(|(_, start, end)| host.map(|h| h.window(*start, *end)))
        .collect();

    if human {
        print_phase_summary_human(&summaries, &hosts, process, clk_tck);
    } else {
        print_phase_summary_jsonl(&summaries, &hosts, samples, process, clk_tck);
    }
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_phase_summary_human(
    summaries: &[PhaseSummary],
    hosts: &[Option<HostWindow>],
    process: Process,
    clk_tck: i64,
) {
    println!(
        "{:<24} {:>8} {:>10} {:>10} {:>10} {:>12} {:>12} {:>10}",
        "Phase",
        "Duration",
        "Peak RSS",
        "Peak Anon",
        "Peak Mflt",
        "Disk Read",
        "Disk Write",
        "Avg Cores",
    );

    for (s, host) in summaries.iter().zip(hosts) {
        let host_line = || {
            if let Some(w) = host {
                println!("{:<24}   {}", "", host_human(w));
            }
        };
        if s.samples == 0 {
            // Phase is shorter than the 100ms sampling interval or landed
            // between two sample ticks. No /proc data to show, so a typed
            // run skips the row entirely - the JSONL form keeps the
            // zero-sample record for tooling that wants it. A script-bench
            // child's phases are bounded exactly, so the phase is still
            // shown, its readings absent.
            if process.is_child() {
                println!(
                    "{:<24} {:>6}ms {:>10} {:>10} {:>10} {:>12} {:>12} {:>10}",
                    s.name, s.duration_ms, "-", "-", "-", "-", "-", "-",
                );
                host_line();
            }
            continue;
        }
        let avg_cores = avg_cores_str(s.cpu_delta_jiffies, s.sample_span_us, clk_tck);
        println!(
            "{:<24} {:>6}ms {:>7} kB {:>7} kB {:>10} {:>9} kB {:>9} kB {:>10}",
            s.name,
            s.duration_ms,
            s.peak_rss_kb,
            s.peak_anon_kb,
            s.peak_majflt,
            s.disk_read_kb,
            s.disk_write_kb,
            avg_cores,
        );
        // Continuation line: user/kernel core split + fault/ctxt deltas +
        // peak thread count. Kept indented to read as a per-phase
        // detail, not a separate phase. Field labels are inline so
        // grep-style inspection stays workable.
        let user_cores = avg_cores_str(s.utime_delta_jiffies, s.sample_span_us, clk_tck);
        let kernel_cores = avg_cores_str(s.stime_delta_jiffies, s.sample_span_us, clk_tck);
        println!(
            "{:<24}   user={user_cores} kern={kernel_cores} majflt={} minflt={} vol_cs={} nonvol_cs={} peak_threads={}",
            "", s.majflt_delta, s.minflt_delta, s.vol_cs_delta, s.nonvol_cs_delta, s.peak_threads,
        );
        host_line();
    }
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_phase_summary_jsonl(
    summaries: &[PhaseSummary],
    hosts: &[Option<HostWindow>],
    samples: &[sidecar::Sample],
    process: Process,
    clk_tck: i64,
) {
    // Top-level summary record: how many phases, total wall time, peak
    // thread count observed across the whole run. Always emitted first so
    // a streaming parser can allocate based on `phases`. For typed rows,
    // keep the legacy `wall_ms` key for JSONL consumers. Its value is the
    // sample span. For bench children it reports the actual wall, and peak
    // thread count is unknown without samples.
    let header = match process.wall_us() {
        None => {
            let wall_ms = samples
                .first()
                .zip(samples.last())
                .map(|(a, b)| b.timestamp_us.saturating_sub(a.timestamp_us) / 1_000)
                .unwrap_or(0);
            let peak_threads = samples.iter().map(|s| s.num_threads).max().unwrap_or(0);
            serde_json::json!({
                "type": "summary",
                "phases": summaries.len(),
                "wall_ms": wall_ms,
                "peak_threads": peak_threads,
            })
        }
        Some(wall_us) => serde_json::json!({
            "type": "summary",
            "phases": summaries.len(),
            "wall_ms": wall_us / 1_000,
            "wall_us": wall_us,
            "samples": samples.len(),
            "peak_threads": samples.iter().map(|s| s.num_threads).max(),
        }),
    };
    println!("{header}");

    for (s, host) in summaries.iter().zip(hosts) {
        // `avg_cores` is `null` (not 0) when we couldn't measure - zero is
        // ambiguous with "truly idle". Same for the memory/io fields, which
        // we simply omit when samples == 0.
        let obj = if s.samples == 0 {
            serde_json::json!({
                "type": "phase",
                "name": s.name,
                "start_us": s.start_us,
                "duration_ms": s.duration_ms,
                "samples": 0,
                "avg_cores": serde_json::Value::Null,
            })
        } else {
            let avg_cores = avg_cores_f64(s.cpu_delta_jiffies, s.sample_span_us, clk_tck);
            let user_cores = avg_cores_f64(s.utime_delta_jiffies, s.sample_span_us, clk_tck);
            let kernel_cores = avg_cores_f64(s.stime_delta_jiffies, s.sample_span_us, clk_tck);
            serde_json::json!({
                "type": "phase",
                "name": s.name,
                "start_us": s.start_us,
                "duration_ms": s.duration_ms,
                "samples": s.samples,
                "peak_rss_kb": s.peak_rss_kb,
                "peak_anon_kb": s.peak_anon_kb,
                "peak_majflt": s.peak_majflt,
                "disk_read_kb": s.disk_read_kb,
                "disk_write_kb": s.disk_write_kb,
                "sample_span_us": s.sample_span_us,
                "cpu_delta_jiffies": s.cpu_delta_jiffies,
                "avg_cores": avg_cores,
                "user_cores": user_cores,
                "kernel_cores": kernel_cores,
                "majflt_delta": s.majflt_delta,
                "minflt_delta": s.minflt_delta,
                "vol_cs_delta": s.vol_cs_delta,
                "nonvol_cs_delta": s.nonvol_cs_delta,
                "peak_threads": s.peak_threads,
            })
        };
        let mut obj = obj;
        if process.is_child()
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("end_us".to_owned(), s.end_us.into());
            map.insert(
                "duration_us".to_owned(),
                s.end_us.saturating_sub(s.start_us).into(),
            );
            if let Some(w) = host {
                map.insert("host".to_owned(), host_json(w));
            }
        }
        println!("{obj}");
    }
}

/// Render `_START`/`_END` pair timings. Starts without a later end are open
/// spans; markers unused by a span remain standalone points.
///
/// JSONL stays one object per span - it's the machine-readable view and must
/// remain lossless. The `--human` table collapses repeated span names into one
/// aggregate row each, the same way [`print_phase_summary`] drops zero-sample
/// phases from the table while keeping them in JSONL: the table is for reading,
/// and a few hundred rows of 0-3 ms spans is not readable.
///
/// Pairing and collapsing happen inside each `(run, call)` stream: a START in
/// one call never pairs with another call's END, and a once-per-run phase seen
/// under `--run all` is one span per run, not a repeated event. Same-name
/// spans overlapping inside one stream still pair by the next-unmatched-END
/// convention; that is deterministic, not an identification of which
/// operation ended.
#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
pub(crate) fn print_marker_durations(markers: &[sidecar::Marker], human: bool) {
    let keys = stream_keys(markers.iter().map(|m| (m.run_idx, m.call.as_deref())));
    let headed = keys.len() > 1 || keys.iter().any(|(_, call)| call.is_some());
    for (n, (run_idx, call)) in keys.into_iter().enumerate() {
        let stream: Vec<sidecar::Marker> = markers
            .iter()
            .filter(|m| m.run_idx == run_idx && m.call.as_deref() == call)
            .cloned()
            .collect();
        let timeline = sidecar::Timeline::open(&stream);
        let (spans, standalone) = timeline.durations();
        if human {
            if headed {
                if n > 0 {
                    println!();
                }
                println!("{}", stream_heading(run_idx, call));
            }
            print_marker_durations_human(&spans, &standalone, true);
        } else {
            print_marker_durations_jsonl(&spans, &standalone, run_idx, call);
        }
    }
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_marker_durations_jsonl(
    pairs: &[sidecar::TimelineSpan],
    standalone: &[&sidecar::Marker],
    run_idx: usize,
    call: Option<&str>,
) {
    for span in pairs {
        let mut obj = serde_json::json!({
            "type": "phase",
            "name": span.name,
            "start_us": span.start_us,
            "end_us": span.end_us,
            "duration_ms": span.end_us.saturating_sub(span.start_us) / 1_000,
        });
        stream_fields(&mut obj, run_idx, call);
        println!("{obj}");
    }
    for m in standalone {
        let mut obj = serde_json::json!({
            "type": "standalone",
            "name": m.name,
            "timestamp_us": m.timestamp_us,
        });
        stream_fields(&mut obj, run_idx, call);
        println!("{obj}");
    }
}

/// Span names partitioned by how often each was seen, plus the spans themselves.
///
/// `singles` and `repeats` both preserve first-appearance order.
struct DurationGroups<'a> {
    /// Names seen exactly once - phase boundaries, rendered as table rows.
    singles: Vec<&'a str>,
    /// Names seen more than once - events, rendered as one aggregate row each.
    repeats: Vec<&'a str>,
    spans: std::collections::HashMap<&'a str, Vec<(i64, i64)>>,
}

/// Split span names into those seen once and those that repeat.
///
/// A name emitted once per run is a phase boundary and belongs in the table.
/// A name emitted hundreds of times is an event, and printing one row each
/// buries the handful of phase rows the reader came for - a few hundred
/// `WAIT_P2_SEND` spans of 0-3 ms turn an 8-line answer into a 153 KB dump.
/// Both are legitimate `_START`/`_END` pairs, so the split is on observed
/// cardinality, not on any naming convention: nothing here knows what `WAIT_`
/// means, and a future high-frequency span gets collapsed for free.
fn group_duration_pairs(pairs: &[sidecar::TimelineSpan]) -> DurationGroups<'_> {
    let mut order: Vec<&str> = Vec::new();
    let mut spans: std::collections::HashMap<&str, Vec<(i64, i64)>> =
        std::collections::HashMap::new();
    for span in pairs {
        if !spans.contains_key(span.name.as_str()) {
            order.push(span.name.as_str());
        }
        spans
            .entry(span.name.as_str())
            .or_default()
            .push((span.start_us, span.end_us));
    }
    let singles: Vec<&str> = order
        .iter()
        .copied()
        .filter(|n| spans.get(n).is_some_and(|v| v.len() == 1))
        .collect();
    let repeats: Vec<&str> = order
        .iter()
        .copied()
        .filter(|n| spans.get(n).is_some_and(|v| v.len() > 1))
        .collect();
    DurationGroups {
        singles,
        repeats,
        spans,
    }
}

/// One aggregate line per repeated span name, slowest total first.
///
/// `--stalls` remains the right view for accumulated blocking time (it rolls
/// up `*_wait_ns` counters); this is only here so that a run which emits
/// high-frequency spans as markers still has a readable `--durations` table.
#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_repeated_spans(groups: &DurationGroups<'_>, had_singles: bool) {
    if groups.repeats.is_empty() {
        return;
    }
    if had_singles {
        println!();
    }
    println!("Repeated spans (collapsed; see --stalls for accumulated wait time):");

    // Accumulate in microseconds and only convert for display. Truncating each
    // span to whole milliseconds first would silently discard sub-millisecond
    // time, and these spans are routinely 0-3 ms: 500 spans of 900us each
    // would report a total of 0ms rather than 450ms - precisely backwards for
    // a view whose job is to show where the time went.
    struct Agg<'a> {
        name: &'a str,
        count: usize,
        total_us: i64,
        min_us: i64,
        max_us: i64,
    }

    let mut aggs: Vec<Agg<'_>> = Vec::new();
    for &name in &groups.repeats {
        let Some(spans) = groups.spans.get(name) else {
            continue;
        };
        let mut total_us = 0i64;
        let mut min_us = i64::MAX;
        let mut max_us = 0i64;
        for (start_us, end_us) in spans {
            let dur_us = end_us.saturating_sub(*start_us);
            total_us = total_us.saturating_add(dur_us);
            min_us = min_us.min(dur_us);
            max_us = max_us.max(dur_us);
        }
        aggs.push(Agg {
            name,
            count: spans.len(),
            total_us,
            min_us: if spans.is_empty() { 0 } else { min_us },
            max_us,
        });
    }
    aggs.sort_by_key(|a| std::cmp::Reverse(a.total_us));

    #[allow(clippy::cast_precision_loss)]
    for agg in &aggs {
        let avg_ms = agg.total_us as f64 / agg.count as f64 / 1_000.0;
        let label = format!("{} x{}", agg.name, agg.count);
        print!(
            "  {label:<38} total {:>9.1}ms  min {:>6.1}ms  avg {:>7.1}ms  max {:>6.1}ms",
            agg.total_us as f64 / 1_000.0,
            agg.min_us as f64 / 1_000.0,
            avg_ms,
            agg.max_us as f64 / 1_000.0
        );
        println!();
    }
}

/// One `Phase / Start / End / Duration` row.
#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_duration_row(name: &str, start_us: i64, end_us: i64) {
    let start_ms = start_us / 1_000;
    let dur_ms = end_us.saturating_sub(start_us) / 1_000;
    let end_ms = end_us / 1_000;
    println!("{name:<32} {start_ms:>9}ms {end_ms:>9}ms {dur_ms:>9}ms");
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_marker_durations_human(
    pairs: &[sidecar::TimelineSpan],
    standalone: &[&sidecar::Marker],
    collapse: bool,
) {
    let groups = group_duration_pairs(pairs);
    // Nothing to gain from the collapsed layout when no name actually repeats.
    let collapsing = collapse && !groups.repeats.is_empty();

    let rows_shown = if collapsing {
        !groups.singles.is_empty()
    } else {
        !pairs.is_empty()
    };

    if rows_shown {
        println!(
            "{:<32} {:>12} {:>12} {:>12}",
            "Phase", "Start", "End", "Duration"
        );
        println!("{}", "-".repeat(71));
    }

    if collapsing {
        for name in &groups.singles {
            // Each singleton name has exactly one span by construction.
            let Some((start_us, end_us)) = groups.spans.get(name).and_then(|v| v.first()) else {
                continue;
            };
            print_duration_row(name, *start_us, *end_us);
        }
        print_repeated_spans(&groups, rows_shown);
    } else {
        for span in pairs {
            print_duration_row(&span.name, span.start_us, span.end_us);
        }
    }

    if !standalone.is_empty() {
        if !pairs.is_empty() {
            println!();
        }
        println!("Standalone markers:");
        for m in standalone {
            let ms = m.timestamp_us / 1_000;
            println!("  {:<32} {:>9}ms", m.name, ms);
        }
    }
}

struct PhaseStats {
    /// Samples inside the phase; with none, every reading below is absent,
    /// not zero.
    samples: usize,
    peak_anon: i64,
    disk_read_kb: i64,
    /// CPU jiffies accumulated between the first and last sample inside the
    /// phase. Paired with `sample_span_us` for `avg_cores_str`.
    cpu_delta_jiffies: i64,
    /// Wall-clock microseconds from the first to the last sample inside the
    /// phase. Zero if fewer than two samples landed in the phase.
    sample_span_us: i64,
}

/// `sysconf(_SC_CLK_TCK)` - jiffies per second used to decode
/// `/proc/<pid>/stat`'s `utime`/`stime`. Always 100 on typical Linux
/// x86_64, but the kernel can be built with 250, 300, or 1000; read it
/// at runtime so we stay correct on arbitrary hosts.
fn clk_tck_per_second() -> i64 {
    // SAFETY: `sysconf` is a plain C function with no aliasing or
    // memory-safety implications. Returns -1 if the name isn't
    // supported; we clamp to 100 (the usual default) in that case.
    let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if v <= 0 { 100 } else { v }
}

/// Format the average-cores-used figure over a phase. Takes the CPU
/// jiffy delta (the sum of independently clamped user and system deltas),
/// the wall-time delta in microseconds, and the system's clock-tick
/// frequency. Returns a short string like `"3.1"` or `"-"` when the
/// phase is too short for a stable measurement.
fn avg_cores_str(cpu_delta_jiffies: i64, wall_us: i64, clk_tck: i64) -> String {
    avg_cores_f64(cpu_delta_jiffies, wall_us, clk_tck)
        .map_or_else(|| "-".to_owned(), |c| format!("{c:.1}"))
}

/// Numeric core of `avg_cores_str`. Returns `None` when the sample span is
/// too short (or degenerate) to give a stable reading - callers pick how
/// to render: "-" for the table, `null` for JSON.
///
/// Result is rounded to 2 decimal places so JSON consumers aren't staring
/// at f64 precision artefacts like `0.36274423029811576`.
fn avg_cores_f64(cpu_delta_jiffies: i64, wall_us: i64, clk_tck: i64) -> Option<f64> {
    if wall_us <= 0 || clk_tck <= 0 || cpu_delta_jiffies < 0 {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let cpu_secs = cpu_delta_jiffies as f64 / clk_tck as f64;
    #[allow(clippy::cast_precision_loss)]
    let wall_secs = wall_us as f64 / 1_000_000.0;
    Some(((cpu_secs / wall_secs) * 100.0).round() / 100.0)
}

fn phase_stats(samples: &[sidecar::Sample], start_us: i64, end_us: i64) -> PhaseStats {
    let summary = compute_phase_summary("", start_us, end_us, samples);
    PhaseStats {
        samples: summary.samples,
        peak_anon: summary.peak_anon_kb,
        disk_read_kb: summary.disk_read_kb,
        cpu_delta_jiffies: summary.cpu_delta_jiffies,
        sample_span_us: summary.sample_span_us,
    }
}

/// Build the phase-oriented projection of the process stream: inter-marker
/// segments, or one `(all)` segment for a markerless sampled run. Call
/// streams never enter it - their markers interleave and would cut the
/// process phases at another call's boundaries.
fn build_phases(
    markers: &[sidecar::Marker],
    samples: &[sidecar::Sample],
    process: Process,
) -> Vec<(String, i64, i64)> {
    let stream = stream_markers(markers, None);
    process
        .timeline(&stream, samples)
        .segments()
        .into_iter()
        // The process timeline always has a final boundary.
        .map(|segment| {
            let end = segment.end_us.unwrap_or(segment.start_us);
            (segment.name, segment.start_us, end)
        })
        .collect()
}

/// Roll up cumulative `*_wait_ns` counters into per-category blocking time and
/// render as total ms and a fraction when the run wall is known.
/// `*_wait_ns` counters are the stall-accounting channel; markers are reserved for the small set of
/// true phase boundaries (a stall span in the marker stream breaks every
/// phase-oriented view at once, since each marker is treated as a boundary).
///
/// Each `*_wait_ns` counter is strictly monotonic (an atomic add per blocking
/// event), so the category total is the MAX observed value per name - the same
/// clamp-on-regress reasoning used for cumulative `/proc` counters. The
/// category is the name with `_wait_ns` stripped.
///
/// The `% of wall` column can and does exceed 100%: for a counter accumulated
/// across concurrent threads, `wait_ns / wall` is the average number of threads
/// blocked in that category at any instant (e.g. 430% ~= 4.3 threads parked in
/// decode-send). Single-threaded waits (a reader parked on a channel) read as
/// clean sub-100% fractions.
///
/// Runs with no `*_wait_ns` counters print a pointer to the conventions
/// section so users don't confuse "nothing instrumented" with "no stalls."
/// Reduce raw `*_wait_ns` counter points to per-category totals. Each counter
/// is strictly monotonic, so the total is the MAX value observed per name
/// (robust to a final partial read the same way cumulative `/proc` deltas are
/// clamped). The category is the name with `_wait_ns` stripped; non-`_wait_ns`
/// counters are ignored.
fn stall_totals_ns(counters: &[sidecar::Counter]) -> std::collections::BTreeMap<String, i64> {
    let mut totals_ns = std::collections::BTreeMap::new();
    for c in counters {
        let Some(category) = c.name.strip_suffix("_wait_ns") else {
            continue;
        };
        let entry = totals_ns.entry(category.to_owned()).or_insert(0);
        *entry = (*entry).max(c.value);
    }
    totals_ns
}

/// Stalls of one run, one table per stream. Process rows with a recorded wall
/// carry `% of wall`. A call with known boundaries uses its own wall (return
/// minus entry); any other call row prints the observed total only, since the
/// process wall would understate a short call. The observed maximum is a
/// best-effort reading of the stream, not the call's authoritative total.
pub(crate) fn print_stalls(
    counters: &[sidecar::Counter],
    wall_us: Option<i64>,
    calls: &[sidecar::CallSpan],
    human: bool,
) {
    let keys = stream_keys(counters.iter().map(|c| (c.run_idx, c.call.as_deref())));
    let streams: Vec<_> = keys
        .into_iter()
        .filter_map(|(run_idx, call)| {
            let stream: Vec<sidecar::Counter> = counters
                .iter()
                .filter(|c| c.run_idx == run_idx && c.call.as_deref() == call)
                .cloned()
                .collect();
            let totals = stall_totals_ns(&stream);
            (!totals.is_empty()).then_some((run_idx, call, totals))
        })
        .collect();

    if streams.is_empty() {
        crate::output::result_msg(
            "no *_wait_ns counters in this run - see the \"Sidecar conventions\" \
             section of brokkr's README for the stall-attribution convention",
        );
        return;
    }

    let headed = streams.len() > 1 || streams.iter().any(|(_, call, _)| call.is_some());
    for (n, (run_idx, call, totals_ns)) in streams.iter().enumerate() {
        let wall = match call {
            None => wall_us,
            Some(call) => calls
                .iter()
                .find(|s| s.run_idx == *run_idx && s.call == *call)
                .and_then(|s| s.return_us.checked_sub(s.entry_us)),
        };
        if human {
            if headed {
                if n > 0 {
                    print_blank_line();
                }
                print_heading(&stream_heading(*run_idx, *call));
            }
            print_stalls_human(totals_ns, wall);
        } else {
            print_stalls_jsonl(totals_ns, wall, *run_idx, *call);
        }
    }
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_blank_line() {
    println!();
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_heading(heading: &str) {
    println!("{heading}");
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_stalls_human(totals_ns: &std::collections::BTreeMap<String, i64>, wall_us: Option<i64>) {
    match wall_us {
        Some(_) => {
            println!("{:<28} {:>12} {:>10}", "Category", "Total", "% of wall");
            println!("{}", "-".repeat(52));
        }
        None => {
            println!("{:<28} {:>12}", "Category", "Total");
            println!("{}", "-".repeat(41));
        }
    }
    let mut entries: Vec<(&String, &i64)> = totals_ns.iter().collect();
    entries.sort_by(|a, b| b.1.cmp(a.1));
    for (cat, total_ns) in entries {
        let total_str = format!("{}ms", total_ns / 1_000_000);
        match wall_us {
            Some(wall_us) => {
                let pct = wall_pct(*total_ns, wall_us);
                let pct_str = pct.map_or_else(|| "-".to_owned(), |p| format!("{p:.2}%"));
                println!("{cat:<28} {total_str:>12} {pct_str:>10}");
            }
            None => println!("{cat:<28} {total_str:>12}"),
        }
    }
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
fn print_stalls_jsonl(
    totals_ns: &std::collections::BTreeMap<String, i64>,
    wall_us: Option<i64>,
    run_idx: usize,
    call: Option<&str>,
) {
    for (cat, total_ns) in totals_ns {
        let mut obj = match wall_us {
            Some(wall_us) => serde_json::json!({
                "type": "stall",
                "category": cat,
                "total_ms": total_ns / 1_000_000,
                "total_ns": total_ns,
                "wall_us": wall_us,
                "wall_fraction": wall_pct(*total_ns, wall_us).map(|p| p / 100.0),
            }),
            None => serde_json::json!({
                "type": "stall",
                "category": cat,
                "total_ms": total_ns / 1_000_000,
                "total_ns": total_ns,
            }),
        };
        stream_fields(&mut obj, run_idx, call);
        println!("{obj}");
    }
}

/// Percent of wall-clock a cumulative `*_wait_ns` total represents. `total_ns`
/// is nanoseconds, `wall_us` microseconds - converted to a like-units ratio.
/// Can exceed 100 for counters accumulated across concurrent threads.
#[allow(clippy::cast_precision_loss)]
fn wall_pct(total_ns: i64, wall_us: i64) -> Option<f64> {
    if wall_us <= 0 {
        return None;
    }
    let wall_ns = wall_us as f64 * 1_000.0;
    Some(total_ns as f64 / wall_ns * 100.0)
}

/// Print START/END marker pairs with duration + peak RSS and majflt from samples.
/// Print counters as a simple list.
#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
pub(crate) fn print_counters(counters: &[sidecar::Counter], human: bool) {
    if human {
        let runs = counters.first().map(|first| first.run_idx);
        let several_runs = counters.iter().any(|c| Some(c.run_idx) != runs);
        for c in counters {
            #[allow(clippy::cast_precision_loss)]
            let t_sec = c.timestamp_us as f64 / 1_000_000.0;
            let run = if several_runs {
                format!("run={} ", c.run_idx)
            } else {
                String::new()
            };
            match &c.call {
                Some(call) => println!("{run}t={t_sec:<10.3} [{call}] {}={}", c.name, c.value),
                None => println!("{run}t={t_sec:<10.3} {}={}", c.name, c.value),
            }
        }
        return;
    }
    for c in counters {
        #[allow(clippy::cast_precision_loss)]
        let t_sec = c.timestamp_us as f64 / 1_000_000.0;
        let mut obj = serde_json::json!({
            "t": t_sec,
            "name": c.name,
            "value": c.value,
        });
        stream_fields(&mut obj, c.run_idx, c.call.as_deref());
        println!("{obj}");
    }
}

#[cfg(test)]
mod timeline_arg_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn provenance_timestamps_use_utc() {
        assert_eq!(format_epoch(-1), "1969-12-31 23:59:59 UTC");
        assert_eq!(
            format_epoch(i64::MAX),
            "9223372036854775807 s since the epoch"
        );
    }

    #[test]
    fn sample_span_preserves_subsecond_intervals() {
        let first = sidecar::Sample {
            timestamp_us: 20_000,
            ..zero_sample()
        };
        let last = sidecar::Sample {
            timestamp_us: 420_000,
            ..zero_sample()
        };
        assert_eq!(sample_span(&[]), None);
        assert_eq!(sample_span(std::slice::from_ref(&first)), None);
        assert_eq!(
            sample_span(&[first, last]),
            Some(std::time::Duration::from_millis(400))
        );
    }

    pub(super) fn zero_sample() -> sidecar::Sample {
        sidecar::Sample {
            sample_idx: 0,
            timestamp_us: 0,
            rss_kb: 0,
            anon_kb: 0,
            file_kb: 0,
            shmem_kb: 0,
            swap_kb: 0,
            vm_hwm_kb: 0,
            vsize_kb: 0,
            utime: 0,
            stime: 0,
            num_threads: 0,
            minflt: 0,
            majflt: 0,
            rchar: 0,
            wchar: 0,
            read_bytes: 0,
            write_bytes: 0,
            cancelled_write_bytes: 0,
            syscr: 0,
            syscw: 0,
            vol_cs: 0,
            nonvol_cs: 0,
        }
    }

    #[test]
    fn comparison_uses_independently_clamped_cpu_deltas() {
        let samples = [
            sidecar::Sample {
                utime: 30,
                stime: 3,
                ..zero_sample()
            },
            sidecar::Sample {
                timestamp_us: 100_000,
                utime: 2,
                stime: 8,
                ..zero_sample()
            },
        ];
        let summary = compute_phase_summary("work", 0, 100_001, &samples);
        let compare = phase_stats(&samples, 0, 100_001);
        assert_eq!(summary.utime_delta_jiffies, 0);
        assert_eq!(summary.stime_delta_jiffies, 5);
        assert_eq!(summary.cpu_delta_jiffies, 5);
        assert_eq!(compare.cpu_delta_jiffies, 5);
        assert_eq!(compare.sample_span_us, 100_000);
    }

    #[test]
    fn phase_arithmetic_saturates_at_the_rendered_integer_limit() {
        let samples = [
            sidecar::Sample {
                timestamp_us: i64::MIN,
                utime: i64::MIN,
                majflt: i64::MIN,
                ..zero_sample()
            },
            sidecar::Sample {
                timestamp_us: i64::MAX - 1,
                utime: i64::MAX,
                stime: 1,
                majflt: i64::MAX,
                ..zero_sample()
            },
        ];
        let summary = compute_phase_summary("work", i64::MIN, i64::MAX, &samples);
        assert_eq!(summary.sample_span_us, i64::MAX);
        assert_eq!(summary.cpu_delta_jiffies, i64::MAX);
        assert_eq!(summary.peak_majflt, i64::MAX);
    }

    #[test]
    fn sampled_timeline_caps_its_exclusive_end_at_the_timestamp_limit() {
        let samples = [
            sidecar::Sample {
                timestamp_us: i64::MAX - 1,
                anon_kb: 20,
                ..zero_sample()
            },
            sidecar::Sample {
                timestamp_us: i64::MAX,
                anon_kb: 30,
                ..zero_sample()
            },
        ];
        let phases = build_phases(&[], &samples, Process::Sampled);
        assert_eq!(phases, [("(all)".to_owned(), i64::MAX - 1, i64::MAX)]);
        let (name, start, end) = &phases[0];
        let summary = compute_phase_summary(name, *start, *end, &samples);
        let compare = phase_stats(&samples, *start, *end);
        assert_eq!((summary.samples, summary.peak_anon_kb), (1, 20));
        assert_eq!((compare.samples, compare.peak_anon), (1, 20));
    }

    #[test]
    fn field_stats_handle_full_width_signed_samples() {
        assert!((field_mean(&[i64::MAX, i64::MAX]) - 2.0_f64.powi(63)).abs() < f64::EPSILON);
        assert!((field_mean(&[i64::MIN, i64::MAX]) + 0.5).abs() < f64::EPSILON);
        assert_eq!(sidecar::linear_percentile(&[i64::MIN, 0], 50), i64::MIN / 2);
    }

    // The shared field table drives both validation and value lookup.
    #[test]
    fn field_list_matches_accessor() {
        let s = zero_sample();
        for f in sidecar::SAMPLE_FIELDS {
            assert!(
                s.field_value(f.name).is_some(),
                "{} listed but not answered",
                f.name
            );
        }
        assert!(s.field_value("nope").is_none());
    }

    #[test]
    fn where_rejects_malformed_and_unknown() {
        assert!(parse_where_cond("majflt>0").is_ok());
        assert!(parse_where_cond("majflt").is_err(), "no operator");
        assert!(
            parse_where_cond("majflt>x").is_err(),
            "non-integer threshold"
        );
        assert!(parse_where_cond("majflts>0").is_err(), "unknown field");
    }

    #[test]
    fn marker_json_escapes_control_characters() {
        let m = sidecar::Marker {
            marker_idx: 3,
            timestamp_us: 1_500_000,
            name: String::from("A\tB\u{1}\"q\"\\\n"),
            run_idx: 2,
            call: Some("c-1".to_owned()),
        };
        let line = sidecar_marker_json(&m);
        let v: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        assert_eq!(v["name"], m.name.as_str());
        assert_eq!(v["i"], 3);
        assert_eq!(v["run"], 2);
        assert_eq!(v["call"], "c-1");
        assert!(
            line.contains("\"t\":1.500"),
            "t keeps three decimals: {line}"
        );
    }
}

#[cfg(test)]
mod stall_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn counter(name: &str, value: i64) -> sidecar::Counter {
        sidecar::Counter {
            timestamp_us: 0,
            name: name.to_owned(),
            value,
            run_idx: 0,
            call: None,
        }
    }

    #[test]
    fn rolls_up_max_per_name_and_strips_suffix() {
        // Monotonic counter emitted repeatedly: the total is the MAX, not the
        // sum of the emitted points.
        let counters = vec![
            counter("sort_chunk_write_wait_ns", 100),
            counter("sort_chunk_write_wait_ns", 250),
            counter("sort_chunk_write_wait_ns", 563_000_000),
            counter("assemble_partition_batch_wait_ns", 1_868_000_000),
            counter("tiles_written", 42), // not a wait counter -> ignored
        ];
        let totals = stall_totals_ns(&counters);
        assert_eq!(totals.len(), 2, "non-wait counters must be ignored");
        assert_eq!(totals["sort_chunk_write"], 563_000_000, "max, not sum");
        assert_eq!(totals["assemble_partition_batch"], 1_868_000_000);
    }

    #[test]
    fn wall_pct_exceeds_100_for_concurrent_waits() {
        // 77s cumulative decode-wait over an 18s wall ~= 4.3 threads parked.
        let pct = wall_pct(77_000_000_000, 18_000_000).unwrap();
        assert!(pct > 400.0 && pct < 440.0, "got {pct}");
        // Single-thread wait reads as a clean sub-100% fraction.
        let single = wall_pct(1_800_000_000, 18_000_000).unwrap();
        assert!((single - 10.0).abs() < 0.01, "got {single}");
    }

    #[test]
    fn a_call_with_boundaries_closes_its_last_phase_at_return_and_refuses_its_tail() {
        let marker = |idx: i32, ts: i64, name: &str| sidecar::Marker {
            marker_idx: idx,
            timestamp_us: ts,
            name: name.to_owned(),
            run_idx: 0,
            call: Some("a".to_owned()),
        };
        let markers = vec![
            marker(0, 10, "READ"),
            marker(1, 40, "WRITE"),
            marker(2, 90, "CLEANUP"),
        ];
        let span = sidecar::CallSpan {
            call: "a".to_owned(),
            entry_us: 5,
            return_us: 60,
            seal_us: 100,
            stream_state: "sealed".to_owned(),
            stream_drops: 0,
            run_idx: 0,
        };
        let sampled = Process::Sampled;
        assert_eq!(
            resolve_phase_range("WRITE", &markers, &[], Some("a"), Some(&span), sampled).unwrap(),
            (40, 60)
        );
        let tail = resolve_phase_range("CLEANUP", &markers, &[], Some("a"), Some(&span), sampled)
            .unwrap_err()
            .to_string();
        assert!(tail.contains("after it returned"), "{tail}");
        // Without boundaries the last marker still has no known end.
        assert!(resolve_phase_range("CLEANUP", &markers, &[], Some("a"), None, sampled).is_err());
        assert_eq!(
            resolve_phase_range("WRITE", &markers, &[], Some("a"), None, sampled).unwrap(),
            (40, 90)
        );
        // A known child wall bounds no call stream: its last marker still
        // has no known end.
        assert!(
            resolve_phase_range(
                "CLEANUP",
                &markers,
                &[],
                Some("a"),
                None,
                Process::Child {
                    wall_us: 1_000,
                    end: sidecar::ChildEnd::Wall(1_000),
                }
            )
            .is_err()
        );
    }

    #[test]
    fn wall_pct_guards_zero_wall() {
        assert!(wall_pct(1_000, 0).is_none());
    }

    #[test]
    fn empty_when_no_wait_counters() {
        let counters = vec![counter("tiles_written", 42)];
        assert!(stall_totals_ns(&counters).is_empty());
    }
}
