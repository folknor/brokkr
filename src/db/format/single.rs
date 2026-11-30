use super::super::types::{KvClass, short_uuid};
use super::super::{Distribution, KvPair, StoredRow, iteration_walls_are_contiguous};
use super::table::{format_wall, format_wall_value};

/// Format a single result row as a standalone labelled block.
///
/// Used for `brokkr results` (bare, no filters) and `brokkr results <uuid>`,
/// where the one-row compact table is noise. Groups fields into four
/// sections:
///
///   1. Identity: uuid, timestamp, commit+subject, command, mode, elapsed, input
///   2. Host/build context: hostname, cargo, kernel, governor, memory, storage
///   3. Invocations: brokkr_args (single line), cli_args (pretty-printed
///      one flag/positional per line with `\` continuation, copy-pasteable)
///   4. Sidecar hint - only when `has_sidecar` is true. Shows the
///      `brokkr sidecar <uuid>` invocation that opens the default
///      phase summary for the row.
///
/// Plus trailing sections for distribution stats and kv pairs when present.
pub fn format_single_result(row: &StoredRow, has_sidecar: bool) -> String {
    let ident = identity_fields(row);
    let host = host_fields(row);
    let env = env_fields(row);
    let invo = invocation_fields(row);
    let extras = extras_fields(row);
    // The sidecar lookup spans both stores. Use the full ID in its command.
    let sidecar: Vec<(String, String)> = if has_sidecar {
        vec![(
            "sidecar".into(),
            format!(
                "brokkr sidecar {} ({})",
                row.uuid,
                crate::sidecar_cmd::view_selector_hint()
            ),
        )]
    } else {
        Vec::new()
    };

    // Label width is computed across every field (including cli_args,
    // which is rendered multi-line but still uses the label column).
    let max_label = [&ident, &host, &env, &invo, &extras, &sidecar]
        .iter()
        .flat_map(|v| v.iter().map(|(l, _)| l.len()))
        .chain(if row.cli_args.is_empty() {
            None
        } else {
            Some("cli_args".len())
        })
        .max()
        .unwrap_or(0);

    let mut out = String::new();

    let render_section = |out: &mut String, sec: &[(String, String)]| {
        if sec.is_empty() {
            return;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        for (l, v) in sec {
            out.push_str(&format!("{l:<max_label$}  {v}\n"));
        }
    };

    render_section(&mut out, &ident);
    render_section(&mut out, &host);
    render_section(&mut out, &env);

    // Invocations: brokkr_args (single-line) + cli_args (multi-line).
    let has_invo = !invo.is_empty() || !row.cli_args.is_empty();
    if has_invo && !out.is_empty() {
        out.push('\n');
    }
    for (l, v) in &invo {
        out.push_str(&format!("{l:<max_label$}  {v}\n"));
    }
    if !row.cli_args.is_empty() {
        let indent = max_label + 2;
        let rendered = format_cli_args_multiline(&row.cli_args, indent);
        out.push_str(&format!("{:<max_label$}  {rendered}\n", "cli_args"));
    }

    render_section(&mut out, &extras);
    render_section(&mut out, &sidecar);

    // Remove trailing newline.
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

fn identity_fields(row: &StoredRow) -> Vec<(String, String)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    if !row.uuid.is_empty() {
        fields.push(("uuid".into(), short_uuid(&row.uuid)));
    }
    if !row.timestamp.is_empty() {
        fields.push(("timestamp".into(), row.timestamp.clone()));
    }
    let c = if row.subject.is_empty() {
        row.commit.to_string()
    } else {
        format!("{} ({})", row.commit, row.subject)
    };
    fields.push(("commit".into(), c));
    if !row.command.is_empty() {
        fields.push(("command".into(), row.command.clone()));
    }
    if !row.mode.is_empty() {
        fields.push(("mode".into(), row.mode.clone()));
    }
    fields.push(("elapsed".into(), format_elapsed_with_iterations(row)));
    if !row.input_file.is_empty() {
        let input = match row.input_mb {
            Some(mb) => format!("{} ({mb:.0} MB)", row.input_file),
            None => row.input_file.clone(),
        };
        fields.push(("input".into(), input));
    }
    fields
}

/// Render `elapsed`, appending the per-iteration walls when the row has more
/// than one - e.g. `9m 52s (best of 3: 592200 / 611400 / 634100 ms)`.
///
/// The walls are listed in execution order, never sorted: a monotonic climb
/// across iterations reads as drift under the run (SLC-cache exhaustion on a
/// scratch-heavy cell), while a slow first iteration followed by fast ones
/// reads as a cold page cache. Sorting would erase the distinction, and those
/// are opposite diagnoses.
///
/// A single iteration adds nothing over `elapsed`, so it stays quiet.
///
/// Each wall is rendered at its own measured precision, including mixed
/// legacy and microsecond samples.
fn format_elapsed_with_iterations(row: &StoredRow) -> String {
    let best = format_wall(row.elapsed);
    if !iteration_walls_are_contiguous(&row.iterations) {
        let walls: Vec<String> = row
            .iterations
            .iter()
            .map(|&(index, wall)| {
                let index = index.map_or_else(|| "?".to_owned(), |index| index.to_string());
                format!("{index}: {}", format_wall(wall))
            })
            .collect();
        return format!("{best} (incomplete iteration walls: {})", walls.join(" / "));
    }
    if row.iterations.len() < 2 {
        return best;
    }
    let walls: Vec<String> = row
        .iterations
        .iter()
        .map(|&(_, wall)| format_wall_value(wall))
        .collect();
    format!(
        "{best} (best of {}: {} ms)",
        row.iterations.len(),
        walls.join(" / ")
    )
}

/// Captured env block - first-class axis for env-gated code paths.
/// Empty for the vast majority of rows (no capture configured before
/// this feature, and `capture_env` is opt-in per brokkr.toml). Rows
/// with captured vars get a dedicated labeled block between the host
/// info and the invocation rather than being buried in generic kv.
fn env_fields(row: &StoredRow) -> Vec<(String, String)> {
    row.captured_env
        .iter()
        .map(|(k, v)| (format!("env {k}"), v.clone()))
        .collect()
}

fn host_fields(row: &StoredRow) -> Vec<(String, String)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    if !row.hostname.is_empty() {
        fields.push(("hostname".into(), row.hostname.clone()));
    }
    match (&row.cargo_profile, row.cargo_features.as_str()) {
        (Some(prof), "") => {
            fields.push(("cargo".into(), prof.label()));
        }
        (Some(prof), feats) => {
            fields.push((
                "cargo".into(),
                format!("{}, features: {feats}", prof.label()),
            ));
        }
        (None, "") => {}
        (None, feats) => {
            fields.push(("cargo".into(), format!("features: {feats}")));
        }
    }
    if !row.kernel.is_empty() {
        fields.push(("kernel".into(), row.kernel.clone()));
    }
    if !row.cpu_governor.is_empty() {
        fields.push(("governor".into(), row.cpu_governor.clone()));
    }
    if let Some(mb) = row.avail_memory_mb {
        fields.push(("memory".into(), format!("{mb} MB")));
    }
    if let Some(mb) = row.peak_rss_mb {
        fields.push(("peak rss".into(), format!("{mb:.1} MB")));
    }
    if !row.storage_notes.is_empty() {
        fields.push(("storage".into(), row.storage_notes.clone()));
    }
    if !row.stop_marker_requested.is_empty() {
        fields.push((
            "stop marker requested".into(),
            row.stop_marker_requested.clone(),
        ));
    }
    if !row.stop_marker.is_empty() {
        fields.push((
            "stop marker".into(),
            format!("killed at \"{}\"", row.stop_marker),
        ));
    }
    if !row.project.is_empty() && row.project != crate::db::types::DEFAULT_PROJECT {
        fields.push(("project".into(), row.project.clone()));
    }
    fields
}

fn invocation_fields(row: &StoredRow) -> Vec<(String, String)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    if !row.brokkr_args.is_empty() {
        fields.push(("brokkr_args".into(), row.brokkr_args.clone()));
    }
    // cli_args is rendered specially (multi-line) by the caller - not
    // included here.
    fields
}

fn extras_fields(row: &StoredRow) -> Vec<(String, String)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    if let Some(ref dist) = row.distribution {
        fields.extend(distribution_fields(dist));
    }
    let mut meta_kv: Vec<&KvPair> = row
        .kv
        .iter()
        .filter(|kv| kv.class() == KvClass::Metadata)
        .collect();
    meta_kv.sort_by_key(|kv| &kv.key);
    for kv in &meta_kv {
        let label = kv.class().suffix(&kv.key).replace('_', " ");
        fields.push((label, kv.value.to_string()));
    }
    let mut runtime_kv: Vec<&KvPair> = row
        .kv
        .iter()
        .filter(|kv| matches!(kv.class(), KvClass::Counter | KvClass::Predecessor))
        .collect();
    runtime_kv.sort_by_key(|kv| &kv.key);
    for kv in &runtime_kv {
        let label = kv.key.replace('_', " ");
        fields.push((label, kv.value.to_string()));
    }
    // The build the row measured, in the order brokkr recorded it (compiler,
    // rustflags, inputs, the unit's resolved profile), labelled `build ...`.
    for kv in row.kv.iter().filter(|kv| kv.class() == KvClass::Provenance) {
        let label = format!("build {}", kv.class().suffix(&kv.key).replace('_', " "));
        fields.push((label, kv.value.to_string()));
    }
    fields
}

/// The `samples`/`min`/`p50`/`p95`/`max` fields of a distribution, each at its
/// measured precision. Shared with the details block so both views render the
/// same run identically.
pub(super) fn distribution_fields(dist: &Distribution) -> Vec<(String, String)> {
    vec![
        ("samples".into(), dist.samples.to_string()),
        ("min".into(), format_wall(dist.min)),
        ("p50".into(), format_wall(dist.p50)),
        ("p95".into(), format_wall(dist.p95)),
        ("max".into(), format_wall(dist.max)),
    ]
}

/// Pretty-print a cli_args string as multi-line for the single-result
/// view. Pairs `--flag value` on a single line, emits each (flag or
/// positional) on its own line after the first, with `\` continuation
/// so the output copy-pastes into a shell.
fn format_cli_args_multiline(cli_args: &str, indent: usize) -> String {
    let tokens: Vec<&str> = cli_args.split_whitespace().collect();
    if tokens.is_empty() {
        return String::new();
    }

    // Group `-f value` pairs onto the same line. Positionals and
    // boolean flags stay alone.
    let mut chunks: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok.starts_with('-') && i + 1 < tokens.len() && !tokens[i + 1].starts_with('-') {
            chunks.push(format!("{tok} {}", tokens[i + 1]));
            i += 2;
        } else {
            chunks.push(tok.to_owned());
            i += 1;
        }
    }

    if chunks.len() == 1 {
        return chunks.into_iter().next().unwrap_or_default();
    }

    let indent_str = " ".repeat(indent);
    let mut out = String::new();
    for (n, chunk) in chunks.iter().enumerate() {
        if n == 0 {
            out.push_str(chunk);
        } else {
            out.push_str(" \\\n");
            out.push_str(&indent_str);
            out.push_str(chunk);
        }
    }
    out
}
