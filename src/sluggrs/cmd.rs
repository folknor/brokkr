//! Command dispatch for sluggrs visual snapshot testing.

use std::fs::File;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use crate::build;
use crate::cli::VisualArgs;
use crate::config::project_config::sluggrs::{SluggrsConfig, SluggrsSnapshot};
use crate::error::DevError;
use crate::git;
use crate::output;
use crate::visual::db::{SnapshotBaseline, SnapshotRender};
use crate::visual::engine::{self, Subject, SubjectItem, SummaryOptions};
use crate::visual::{compare, status};

use super::db::SnapshotDb;

fn open_db(project_root: &Path) -> Result<SnapshotDb, DevError> {
    engine::open_visual_db(project_root, SnapshotDb::open)
}

fn open_db_read_only(project_root: &Path) -> Result<SnapshotDb, DevError> {
    engine::open_visual_db(project_root, SnapshotDb::open_read_only)
}

struct SnapshotOutcome {
    pixel_diff_pct: Option<f64>,
    status: status::Status,
}

impl SubjectItem for SluggrsSnapshot {
    const KIND: &'static str = "snapshot";

    fn id(&self) -> &str {
        &self.id
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn format_pct(v: Option<f64>, decimals: usize) -> String {
    engine::format_pct(v, decimals)
}

fn print_table_header() {
    engine::print_result_header("Snapshot", false, output::sluggrs_msg);
}

fn snapshots_dir(project_root: &Path) -> PathBuf {
    project_root.join("snapshots")
}

fn snapshot_dir(project_root: &Path, id: impl AsRef<Path>) -> PathBuf {
    snapshots_dir(project_root).join(id)
}

/// The durable approved image path, shared by rendering, approval, and git's
/// measurement-cleanliness exemption.
fn approved_baseline_path(project_root: &Path, id: impl AsRef<Path>) -> PathBuf {
    snapshot_dir(project_root, id).join("approved.png")
}

/// Recognise approved images and their staging files for measurement
/// cleanliness. Keep the path bytes intact for non-UTF-8 directory names.
pub(crate) fn is_approved_baseline(path: &Path) -> bool {
    let Some(id) = path.parent().and_then(Path::file_name) else {
        return false;
    };
    let approved = approved_baseline_path(Path::new(""), Path::new(id));
    // Staged::stable leaves this sibling after a kill. Count it as generated
    // so the cleanliness check allows the next approval to replace it.
    path == approved || path == approved.with_file_name(".approved.png.partial")
}

fn resolve_snapshot<'a>(
    config: &'a SluggrsConfig,
    id: &str,
) -> Result<&'a SluggrsSnapshot, DevError> {
    engine::resolve_prefix(&config.snapshots, id)
}

fn read_image(path: &Path) -> Result<Option<Vec<u8>>, DevError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let limit = compare::MAX_ENCODED_PNG_BYTES;
    let too_large = || {
        DevError::Verify(format!(
            "PNG {} exceeds the {limit}-byte file limit",
            output::path(path)
        ))
    };
    if file.metadata()?.len() > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    let read = (&mut file).take(limit).read_to_end(&mut bytes)?;
    if read as u64 == limit {
        match file.read_exact(&mut [0]) {
            Ok(()) => return Err(too_large()),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(bytes))
}

fn image_digest(bytes: &[u8]) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes))
}

// The PNG carries this record through Git without a copy of the local visual DB.
const APPROVAL_TEXT: &str = "brokkr-sluggrs-approval-v1";

fn approval_fingerprint(snapshot_id: &str, image: &compare::DecodedPng) -> String {
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    hash.update(&image.width.to_be_bytes());
    hash.update(&image.height.to_be_bytes());
    hash.update(&image.rgba);
    hash.update(snapshot_id.as_bytes());
    format!("{:032x}", hash.digest128())
}

fn encode_approval(
    snapshot_id: &str,
    commit: &str,
    image: &compare::DecodedPng,
) -> Result<Vec<u8>, DevError> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let record = format!("{commit} {}", approval_fingerprint(snapshot_id, image));
    let encode = || -> Result<(), png::EncodingError> {
        encoder.add_text_chunk(APPROVAL_TEXT.into(), record)?;
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&image.rgba)?;
        writer.finish()
    };
    encode().map_err(|error| DevError::Verify(format!("cannot encode approved.png: {error}")))?;
    Ok(bytes)
}

fn read_baseline(
    db: &SnapshotDb,
    snapshot_id: &str,
    path: &Path,
) -> Result<Option<(compare::DecodedPng, f64)>, DevError> {
    let bytes = read_image(path)?;
    if let Some(bytes) = bytes {
        // Legacy scores have no historical fingerprint. Ordinary reads keep
        // their pairs usable. Approval only pins the old bytes for replacement.
        let digest = image_digest(&bytes);
        let image = compare::decode_png_reader(Cursor::new(bytes), path)?;
        if let Some(record) = image
            .text
            .iter()
            .find(|chunk| chunk.keyword == APPROVAL_TEXT)
        {
            let expected = approval_fingerprint(snapshot_id, &image);
            if record
                .text
                .split_once(' ')
                .is_some_and(|(commit, fingerprint)| !commit.is_empty() && fingerprint == expected)
            {
                return Ok(Some((image, 0.0)));
            }
        } else if let SnapshotBaseline::Approved(score) = db.baseline(snapshot_id, Some(&digest))? {
            return Ok(Some((image, score)));
        }
    } else if db.baseline(snapshot_id, None)? == SnapshotBaseline::Missing {
        return Ok(None);
    }
    Err(DevError::Verify(format!(
        "{snapshot_id} has unmatched approval metadata and approved.png. Restore the matching baseline."
    )))
}

fn read_baseline_for_run(
    db: &SnapshotDb,
    snapshot_id: &str,
    path: &Path,
) -> Result<Option<(compare::DecodedPng, f64)>, DevError> {
    let baseline = read_baseline(db, snapshot_id, path)?;
    if let Some((image, _)) = &baseline
        && image
            .text
            .iter()
            .any(|chunk| chunk.keyword == APPROVAL_TEXT)
        && let Err(error) = db.remember_publication(snapshot_id)
    {
        output::warn(&format!(
            "could not remember the published baseline for '{snapshot_id}': {error}"
        ));
    }
    Ok(baseline)
}

fn validate_output(
    snapshot_id: &str,
    render: Option<&SnapshotRender>,
    bytes: &[u8],
) -> Result<(), DevError> {
    if render.is_some_and(|render| render.output_digest == image_digest(bytes)) {
        Ok(())
    } else {
        Err(DevError::Verify(format!(
            "output.png does not match the latest completed render of '{snapshot_id}' - \
             rerun `brokkr visual {snapshot_id}`"
        )))
    }
}

fn resolve_snapshots<'a>(
    config: &'a SluggrsConfig,
    snapshot_id: Option<&str>,
    all: bool,
) -> Result<Vec<&'a SluggrsSnapshot>, DevError> {
    // `--all` used to win silently over an ID.
    if all && snapshot_id.is_some() {
        return Err(DevError::Config(
            "give a snapshot ID or --all, not both".into(),
        ));
    }
    if all {
        Ok(config.snapshots.iter().collect())
    } else if let Some(id) = snapshot_id {
        Ok(vec![resolve_snapshot(config, id)?])
    } else {
        Err(DevError::Config("specify a snapshot ID or --all".into()))
    }
}

fn build_snapshot_binary(build_root: &Path) -> Result<PathBuf, DevError> {
    let config = build::BuildConfig {
        package: None,
        bin: None,
        example: Some("snapshot".into()),
        features: Vec::new(),
        default_features: true,
        all_features: false,
        profile: crate::build::RustProfile::Release,
    };
    build::cargo_build(&config, build_root).map(|artifact| artifact.path)
}

/// The renderer's current protocol is a JSON record on stdout. Ordinary log
/// lines, including unrelated JSON, do not identify a renderer.
fn parse_snapshot_metadata(stdout: &[u8]) -> Result<SnapshotMeta, DevError> {
    let mut metadata = None;
    for line in stdout.split(|&byte| byte == b'\n') {
        if !line.trim_ascii_start().starts_with(b"{") {
            continue;
        }
        let Ok(candidate) = serde_json::from_slice::<SnapshotMeta>(line) else {
            continue;
        };
        if candidate.adapter.trim().is_empty() || candidate.backend.trim().is_empty() {
            return Err(DevError::Verify(
                "snapshot renderer emitted empty adapter or backend".into(),
            ));
        }
        if metadata.replace(candidate).is_some() {
            return Err(DevError::Verify(
                "snapshot renderer emitted multiple metadata records".into(),
            ));
        }
    }
    // Repairing invalid JSON here would guess where an unescaped adapter
    // name ends. The renderer is responsible for serializing the record.
    metadata.ok_or_else(|| {
        DevError::Verify("snapshot renderer did not emit valid adapter and backend metadata".into())
    })
}

#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
struct SnapshotMeta {
    adapter: String,
    backend: String,
}

fn print_render_diagnostics(snapshot_id: &str, stderr: &[u8], stdout: &[u8]) {
    output::sluggrs_msg(&format!(
        "  ERROR: rendering snapshot '{snapshot_id}' failed"
    ));
    let stderr = String::from_utf8_lossy(stderr);
    if stderr.trim().is_empty() {
        output::sluggrs_msg("    renderer produced no stderr output");
    } else {
        output::sluggrs_msg("    stderr:");
        for line in stderr.lines() {
            output::sluggrs_msg(&format!("      {line}"));
        }
    }
    let stdout = String::from_utf8_lossy(stdout);
    if !stdout.trim().is_empty() {
        output::sluggrs_msg("    stdout:");
        for line in stdout.lines() {
            output::sluggrs_msg(&format!("      {line}"));
        }
    }
}

// ---------------------------------------------------------------------------
// Per-snapshot test
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn run_snapshot(
    binary: &Path,
    snapshot: &SluggrsSnapshot,
    config: &SluggrsConfig,
    project_root: &Path,
    db: &SnapshotDb,
    run_id: &str,
) -> Result<SnapshotOutcome, DevError> {
    let snap_dir = snapshot_dir(project_root, &snapshot.id);
    std::fs::create_dir_all(&snap_dir)?;

    let output_png = snap_dir.join("output.png");
    let approved_png = approved_baseline_path(project_root, &snapshot.id);
    let diff_png = snap_dir.join("diff.png");

    let width_str = config.width.to_string();
    let height_str = config.height.to_string();
    let output_str = output_png.display().to_string();
    let binary_str = binary.display().to_string();

    let mut args: Vec<&str> = vec![
        "--id",
        &snapshot.id,
        "--output",
        &output_str,
        "--width",
        &width_str,
        "--height",
        &height_str,
    ];

    // The renderer owns font reads and distinguishes required fonts from
    // optional ones it can skip. Its errors become per-snapshot results.
    let font_strs: Vec<String> = snapshot
        .fonts
        .iter()
        .map(|f| project_root.join(f).display().to_string())
        .collect();
    for font in &font_strs {
        args.push("--font");
        args.push(font);
    }

    // Pass optional font paths.
    let opt_font_strs: Vec<String> = snapshot
        .optional_fonts
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|f| project_root.join(f).display().to_string())
        .collect();
    for font in &opt_font_strs {
        args.push("--optional-font");
        args.push(font);
    }

    // Remove the previous output so a renderer that writes nothing cannot
    // have its run record stamped with a leftover image.
    for stale in [&output_png, &diff_png] {
        match std::fs::remove_file(stale) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }

    output::sluggrs_msg(&format!("  rendering {}", snapshot.id));

    let captured = output::run_captured(&binary_str, &args, project_root)?;

    let error_outcome = || -> Result<SnapshotOutcome, DevError> {
        db.insert_result(run_id, &snapshot.id, None, status::Status::Error)?;
        Ok(SnapshotOutcome {
            pixel_diff_pct: None,
            status: status::Status::Error,
        })
    };

    if !captured.success() {
        print_render_diagnostics(&snapshot.id, &captured.stderr, &captured.stdout);
        return error_outcome();
    }

    let meta = match parse_snapshot_metadata(&captured.stdout) {
        Ok(meta) => meta,
        Err(error) => {
            output::sluggrs_msg(&format!("  ERROR: {} ({error})", snapshot.id));
            return error_outcome();
        }
    };
    let bytes = match read_image(&output_png) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            output::sluggrs_msg(&format!("  ERROR: {} (output.png is missing)", snapshot.id));
            return error_outcome();
        }
        Err(error) => {
            output::sluggrs_msg(&format!(
                "  ERROR: {} (cannot read output.png: {error})",
                snapshot.id
            ));
            return error_outcome();
        }
    };
    let output_digest = image_digest(&bytes);
    let image = match compare::decode_png_reader(Cursor::new(bytes), &output_png) {
        Ok(image) => image,
        Err(error) => {
            output::sluggrs_msg(&format!("  ERROR: {} ({error})", snapshot.id));
            return error_outcome();
        }
    };

    let policy = config.comparison_policy();
    let comparison = (|| -> Result<_, DevError> {
        let Some((baseline, approved)) = read_baseline_for_run(db, &snapshot.id, &approved_png)?
        else {
            return Ok(None);
        };
        let pixels =
            compare::compare_decoded(&image, &baseline, &diff_png, policy.pixel_fuzz_percent)?;
        Ok(Some((pixels.diff_pct, approved)))
    })();

    let (pixel_diff_pct, status) = match comparison {
        Ok(Some((diff, approved))) => {
            let status = status::determine_status(&status::StatusInput {
                pixel_diff_pct: diff,
                element_match_pct: None,
                thresholds: status::ComparisonThresholds {
                    pixel: config.pixel_diff_threshold,
                    element: None,
                    regression_tolerance: policy.regression_tolerance,
                },
                expected_fail: false,
                approved: status::ApprovedScores {
                    pixel: Some(approved),
                    element: None,
                },
            });
            (Some(diff), status)
        }
        Ok(None) => {
            output::sluggrs_msg(&format!(
                "    no approved baseline for {} - run `brokkr approve {}`",
                snapshot.id, snapshot.id
            ));
            (None, status::Status::NoBaseline)
        }
        Err(error) => {
            output::sluggrs_msg(&format!("  ERROR: {} ({error})", snapshot.id));
            (None, status::Status::Error)
        }
    };

    db.insert_render(
        run_id,
        &snapshot.id,
        pixel_diff_pct,
        status,
        &SnapshotRender {
            output_digest,
            adapter: meta.adapter,
            backend: meta.backend,
        },
    )?;
    Ok(SnapshotOutcome {
        pixel_diff_pct,
        status,
    })
}

struct SnapshotRunner<'a> {
    binary: &'a Path,
    config: &'a SluggrsConfig,
    project_root: &'a Path,
    db: &'a SnapshotDb,
    run_id: &'a str,
}

impl Subject for SnapshotRunner<'_> {
    type Item = SluggrsSnapshot;
    type Outcome = SnapshotOutcome;

    fn run_item(&mut self, snapshot: &Self::Item) -> Result<Self::Outcome, DevError> {
        run_snapshot(
            self.binary,
            snapshot,
            self.config,
            self.project_root,
            self.db,
            self.run_id,
        )
    }

    fn status(outcome: &Self::Outcome) -> status::Status {
        outcome.status
    }

    fn print_result(&mut self, snapshot: &Self::Item, outcome: &Self::Outcome) {
        let pixels = engine::format_pct(outcome.pixel_diff_pct, 1);
        output::sluggrs_msg(&format!(
            "  {:<25} {:<9} {}",
            snapshot.id, pixels, outcome.status,
        ));
    }

    fn finish(&mut self, tally: &status::StatusTally) -> Result<(), DevError> {
        self.db.mark_run_complete(self.run_id)?;
        engine::print_run_summary(
            tally,
            &SummaryOptions {
                divider_width: 50,
                show_unexpected_passes: false,
                no_baseline_hint: Some("  approve new snapshots with `brokkr approve --all`"),
            },
            output::sluggrs_msg,
        )
    }
}

// ---------------------------------------------------------------------------
// Test command
// ---------------------------------------------------------------------------

/// `project_root` is the config dir (snapshots, the visual store); `build_root` is
/// the code tree cargo and git run in - they differ only under the
/// one-level-up layout.
pub(crate) fn test(
    project_root: &Path,
    build_root: &Path,
    included_config_files: &[PathBuf],
    sluggrs_config: &SluggrsConfig,
    args: &VisualArgs,
) -> Result<(), DevError> {
    let db = open_db(project_root)?;
    let git_info = git::collect_with_config_paths(build_root, included_config_files)?;
    let snapshots = resolve_snapshots(sluggrs_config, args.fixture.as_deref(), args.all)?;

    let binary = build_snapshot_binary(build_root)?;

    let run_id = crate::db::generate_uuid()?;
    let short_id = crate::db::short_uuid(&run_id);
    let dirty = !git_info.is_clean;

    db.insert_run(&run_id, git_info.commit.as_str(), dirty, None)?;

    let dirty_label = if dirty { ", dirty" } else { "" };
    output::sluggrs_msg(&format!(
        "SNAPSHOT TEST RESULTS  (run {short_id}, commit {}{dirty_label})",
        git_info.commit,
    ));
    output::sluggrs_msg("");
    print_table_header();

    let mut runner = SnapshotRunner {
        binary: &binary,
        config: sluggrs_config,
        project_root,
        db: &db,
        run_id: &run_id,
    };
    engine::run(&mut runner, &snapshots)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// List command
// ---------------------------------------------------------------------------

pub(crate) fn list(project_root: &Path, sluggrs_config: &SluggrsConfig) -> Result<(), DevError> {
    let db = open_db_read_only(project_root)?;

    output::sluggrs_msg(&format!(
        "  {:<25} {:<40} {}",
        "ID", "Description", "Approved",
    ));
    output::sluggrs_msg(&format!("  {}", "\u{2500}".repeat(75)));

    for snapshot in &sluggrs_config.snapshots {
        let path = approved_baseline_path(project_root, &snapshot.id);
        let approved = match read_baseline(&db, &snapshot.id, &path) {
            Ok(Some((_, score))) => format!("{score:.1}%"),
            Ok(None) => "\u{2014}".into(),
            Err(_) => "ERROR".into(),
        };
        output::sluggrs_msg(&format!(
            "  {:<25} {:<40} {}",
            snapshot.id, snapshot.description, approved,
        ));
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Approve command
// ---------------------------------------------------------------------------

/// `build_root` is the code tree whose cleanliness and commit the approval
/// is pinned to; `project_root` holds the snapshots and the visual store.
pub(crate) fn approve(
    project_root: &Path,
    build_root: &Path,
    included_config_files: &[PathBuf],
    sluggrs_config: &SluggrsConfig,
    snapshot_id: &str,
) -> Result<(), DevError> {
    let git_info = engine::collect_clean_approval("sluggrs", build_root, included_config_files)?;

    let db = open_db(project_root)?;
    let snapshot = resolve_snapshot(sluggrs_config, snapshot_id)?;

    let snap_dir = snapshot_dir(project_root, &snapshot.id);
    let output_png = snap_dir.join("output.png");
    let approved_png = approved_baseline_path(project_root, &snapshot.id);

    let result = db
        .latest_result_for_snapshot(&snapshot.id)?
        .ok_or_else(|| {
            DevError::Verify(format!(
                "no completed result for snapshot '{}'. Rerun it before approval.",
                snapshot.id
            ))
        })?;
    if result.status == status::Status::Error {
        return Err(DevError::Verify(format!(
            "latest completed result for '{}' is ERROR - fix it and rerun the snapshot",
            snapshot.id
        )));
    }
    let run = db.run_summary(&result.run_id)?;
    engine::validate_approval_origin(
        "sluggrs",
        &result.run_id,
        run.as_ref(),
        git_info.commit.as_str(),
    )?;

    let bytes = read_image(&output_png)?.ok_or_else(|| {
        DevError::Verify(format!(
            "no output.png for snapshot '{}'. Rerun it before approval.",
            snapshot.id
        ))
    })?;
    let render = db.render(&result.run_id, &snapshot.id)?;
    validate_output(&snapshot.id, render.as_ref(), &bytes)?;
    let image = compare::decode_png_reader(Cursor::new(bytes), &output_png)?;
    let bytes = encode_approval(&snapshot.id, git_info.commit.as_str(), &image)?;
    let previous_digest = read_image(&approved_png)?.and_then(|bytes| {
        let image = compare::decode_png_reader(Cursor::new(&bytes), &approved_png).ok()?;
        // An embedded record supersedes the legacy row. Pin only the image
        // that actually needed the legacy row for its approval.
        (!image
            .text
            .iter()
            .any(|chunk| chunk.keyword == APPROVAL_TEXT))
        .then(|| image_digest(&bytes))
    });

    let staged = crate::atomic_write::Staged::stable(&approved_png)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged.tmp_path())?
        .write_all(&bytes)?;
    // The rename publishes pixels and approval metadata together. SQLite
    // tracks whether a missing file should be reported as a deleted baseline.
    // A pending row and an absent PNG cannot tell whether the rename happened.
    db.stage_approval(&snapshot.id, previous_digest.as_deref())?;
    staged.commit()?;
    if let Err(error) = db.confirm_approval(&snapshot.id) {
        output::warn(&format!(
            "approved '{}' but could not record publication confirmation: {error}",
            snapshot.id
        ));
    }

    output::sluggrs_msg(&format!(
        "approved '{}' (commit {})",
        snapshot.id, git_info.commit,
    ));

    Ok(())
}

// ---------------------------------------------------------------------------
// Status command
// ---------------------------------------------------------------------------

pub(crate) fn status(project_root: &Path, sluggrs_config: &SluggrsConfig) -> Result<(), DevError> {
    let db = open_db_read_only(project_root)?;

    output::sluggrs_msg(&format!(
        "  {:<25} {:<11} {:<11} {:<9} {}",
        "Snapshot", "Approved", "Last Run", "Delta", "Status",
    ));
    output::sluggrs_msg(&format!("  {}", "\u{2500}".repeat(70)));

    let policy = sluggrs_config.comparison_policy();
    for snapshot in &sluggrs_config.snapshots {
        print_snapshot_status(
            snapshot,
            policy.regression_tolerance,
            &approved_baseline_path(project_root, &snapshot.id),
            &db,
        )?;
    }

    Ok(())
}

fn print_snapshot_status(
    snapshot: &SluggrsSnapshot,
    regression_tolerance: f64,
    approved_png: &Path,
    db: &SnapshotDb,
) -> Result<(), DevError> {
    let baseline = read_baseline(db, &snapshot.id, approved_png);
    let score = baseline
        .as_ref()
        .ok()
        .and_then(|value| value.as_ref().map(|(_, score)| *score));
    let latest = db.latest_result_for_snapshot(&snapshot.id)?;

    let approved_str = score
        .map(|score| format!("{score:.1}%"))
        .unwrap_or_else(|| "\u{2014}".into());
    let last_status = if baseline.is_err() {
        Some(status::Status::Error)
    } else {
        latest.as_ref().map(|row| row.status)
    };
    let columns = status::status_columns(
        last_status,
        latest.as_ref().and_then(|row| row.pixel_diff_pct),
        score,
        None,
        false,
        regression_tolerance,
    );
    let issue = baseline.err().map(|error| format!(" ({error})"));
    output::sluggrs_msg(&engine::format_status_row(
        &snapshot.id,
        &approved_str,
        &columns.pixel,
        &columns.delta,
        &columns.status,
        issue.as_deref().unwrap_or(&columns.annotation),
    ));

    Ok(())
}

// ---------------------------------------------------------------------------
// Report command
// ---------------------------------------------------------------------------

pub(crate) fn report(project_root: &Path, run_id: &str) -> Result<(), DevError> {
    let db = open_db_read_only(project_root)?;
    let report = db.report(run_id)?;
    if !engine::print_report_header(&report, output::sluggrs_msg) {
        return Ok(());
    }

    print_table_header();

    for row in &report.results {
        let device = db
            .render(&row.run_id, &row.subject_id)?
            .map(|render| {
                format!(
                    " (adapter: {}, backend: {})",
                    render.adapter, render.backend
                )
            })
            .unwrap_or_default();
        let px = format_pct(row.pixel_diff_pct, 1);
        output::sluggrs_msg(&format!(
            "  {:<25} {:<9} {}{device}",
            row.subject_id, px, row.status,
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use super::*;

    fn one_pixel_image() -> compare::DecodedPng {
        compare::DecodedPng {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
            text: Vec::new(),
        }
    }

    fn snapshot(id: &str) -> SluggrsSnapshot {
        SluggrsSnapshot {
            id: id.into(),
            description: format!("{id} snapshot"),
            fonts: Vec::new(),
            optional_fonts: None,
        }
    }

    fn config(snapshots: Vec<SluggrsSnapshot>) -> SluggrsConfig {
        SluggrsConfig {
            width: 800,
            height: 600,
            pixel_diff_threshold: 0.5,
            regression_tolerance: None,
            pixel_fuzz_percent: None,
            snapshots,
        }
    }

    #[test]
    fn snapshot_resolution_prefers_exact_ids_and_rejects_ambiguous_prefixes() {
        let cfg = config(vec![
            snapshot("mail-a"),
            snapshot("mail-b"),
            snapshot("other"),
        ]);

        assert_eq!(resolve_snapshot(&cfg, "mail-a").unwrap().id, "mail-a");
        assert_eq!(resolve_snapshot(&cfg, "other").unwrap().id, "other");
        let error = resolve_snapshot(&cfg, "mail-").unwrap_err().to_string();
        assert!(error.contains("ambiguous snapshot prefix 'mail-'"));
        assert!(error.contains("mail-a, mail-b"));
    }

    #[test]
    fn snapshot_selection_refuses_a_wide_run_when_a_selector_is_present() {
        let cfg = config(vec![snapshot("mail-a"), snapshot("mail-b")]);
        assert_eq!(resolve_snapshots(&cfg, None, true).unwrap().len(), 2);
        assert!(resolve_snapshots(&cfg, Some("mail-a"), true).is_err());
        assert!(resolve_snapshots(&cfg, None, false).is_err());
    }

    #[test]
    fn only_the_exact_approval_and_staging_paths_are_exempt() {
        for path in [
            "snapshots/id/approved.png",
            "snapshots/id/.approved.png.partial",
        ] {
            assert!(is_approved_baseline(Path::new(path)));
        }
        for path in [
            "other/id/.approved.png.partial",
            "snapshots/id/approved.png.partial",
        ] {
            assert!(!is_approved_baseline(Path::new(path)));
        }
    }

    #[test]
    fn approval_checks_bytes_against_the_render_record() {
        let render = SnapshotRender {
            output_digest: image_digest(b"scored image"),
            adapter: "GPU".into(),
            backend: "Vulkan".into(),
        };
        assert!(validate_output("snapshot", Some(&render), b"scored image").is_ok());
        assert!(validate_output("snapshot", Some(&render), b"replacement").is_err());
        assert!(validate_output("snapshot", None, b"scored image").is_err());
    }

    #[test]
    fn encoded_png_limit_refuses_an_oversized_file_before_buffering() -> Result<(), DevError> {
        let path = crate::test_scratch::scratch_path("sluggrs_cmd", "oversized.png");
        File::create(&path)?.set_len(compare::MAX_ENCODED_PNG_BYTES + 1)?;
        assert!(matches!(
            read_image(&path),
            Err(DevError::Verify(message)) if message.contains("file limit")
        ));
        std::fs::remove_file(&path)?;
        assert!(read_image(&path)?.is_none());
        Ok(())
    }

    #[test]
    fn approved_png_carries_its_record_without_the_local_store() {
        let dir = crate::test_scratch::scratch("sluggrs_cmd", "portable_approval");
        let db = open_db_read_only(&dir).unwrap();
        let path = dir.join("approved.png");
        let image = one_pixel_image();
        let bytes = encode_approval("snapshot", "commit", &image).unwrap();
        std::fs::write(&path, &bytes).unwrap();

        let (decoded, score) = read_baseline(&db, "snapshot", &path).unwrap().unwrap();
        assert_eq!(decoded.rgba, image.rgba);
        assert_eq!(score, 0.0);
        assert!(read_baseline(&db, "different-snapshot", &path).is_err());

        // Removing IEND leaves enough data to decode the pixels. It still
        // fails the full validation used before scoring or approval.
        let truncated = &bytes[..bytes.len() - 12];
        assert!(compare::decode_png_reader(Cursor::new(truncated), &path).is_err());
    }

    #[test]
    fn visual_run_remembers_valid_embedded_approvals() {
        let dir = crate::test_scratch::scratch("sluggrs_cmd", "observe_publication");
        let db = open_db(&dir).unwrap();
        db.stage_approval("pending", None).unwrap();
        let path = dir.join("approved.png");
        let image = one_pixel_image();

        for id in ["pending", "from-git"] {
            assert!(read_baseline(&db, id, &path).unwrap().is_none());
            std::fs::write(&path, encode_approval(id, "commit", &image).unwrap()).unwrap();

            // Reading through list or status does not record publication.
            assert!(read_baseline(&db, id, &path).unwrap().is_some());
            assert_eq!(db.baseline(id, None).unwrap(), SnapshotBaseline::Missing);
            assert!(read_baseline_for_run(&db, "wrong-id", &path).is_err());
            assert_eq!(
                db.baseline("wrong-id", None).unwrap(),
                SnapshotBaseline::Missing
            );
            assert!(read_baseline_for_run(&db, id, &path).unwrap().is_some());

            std::fs::remove_file(&path).unwrap();
            assert!(read_baseline(&db, id, &path).is_err());
        }
    }

    #[test]
    fn a_visual_run_keeps_legacy_png_pairs_readable() {
        use crate::clean::layout::ProjectState;
        use crate::visual::db::{DbSubject, VisualDb};

        let dir = crate::test_scratch::scratch("sluggrs_cmd", "legacy_approval");
        let legacy = VisualDb::open(&ProjectState::new(&dir), DbSubject::Sluggrs).unwrap();
        legacy
            .set_approval("snapshot", "commit", 1.5, None, None)
            .unwrap();
        drop(legacy);
        let db = open_db(&dir).unwrap();
        let path = dir.join("approved.png");

        for gray in [100, 110] {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[gray, gray, gray, 255]).unwrap();
            writer.finish().unwrap();
            std::fs::write(&path, bytes).unwrap();

            let (image, score) = read_baseline_for_run(&db, "snapshot", &path)
                .unwrap()
                .unwrap();
            assert_eq!(image.rgba[0], gray);
            assert_eq!(score, 1.5);
        }
    }

    #[test]
    fn metadata_ignores_logs_and_requires_one_complete_record() {
        let meta = parse_snapshot_metadata(
            br#"{broken log}
{"message":"starting"}
{"adapter":"GPU \"A\"","backend":"Vulkan"}
done"#,
        )
        .unwrap();
        assert_eq!(meta.adapter, "GPU \"A\"");
        assert_eq!(meta.backend, "Vulkan");
        assert!(parse_snapshot_metadata(br#"{"adapter":"GPU"}"#).is_err());
        assert!(parse_snapshot_metadata(br#"["GPU","Vulkan"]"#).is_err());
        assert!(parse_snapshot_metadata(br#"{"adapter":" ","backend":"Vulkan"}"#).is_err());
        assert!(
            parse_snapshot_metadata(
                br#"{"adapter":"GPU","backend":"Vulkan"}
{"adapter":"Other","backend":"Gl"}"#
            )
            .is_err()
        );
    }
}
