//! Command dispatch for sluggrs visual snapshot testing.

use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
use crate::output::table::Align;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use crate::build;
use crate::clean::layout::{ProjectState, VisualProject};
use crate::cli::VisualArgs;
use crate::config::project_config::sluggrs::{SluggrsConfig, SluggrsSnapshot};
use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::git;
use crate::output::{self, VisualConsole};
use crate::visual::artifacts::{self, Directory};
use crate::visual::db::{SnapshotBaseline, SnapshotRender};
use crate::visual::engine::{self, Subject, SubjectItem, SummaryOptions};
use crate::visual::failure::{Phase, VisualFailure, check_child};
use crate::visual::{compare, status};

use super::db::SnapshotDb;
use super::inputs::{FONT_SAMPLING_BUDGET, SamplingBudget, SnapshotFonts};
use super::receipt;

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

fn print_table_header(console: &ConsoleSession) {
    engine::print_result_header("Snapshot", false, |message| console.sluggrs_msg(message));
}

const OUTPUT_PNG: &str = "output.png";
const DIFF_PNG: &str = "diff.png";

fn snapshot_artifacts(project_root: &Path, run: &str, id: &str) -> PathBuf {
    artifacts::item_path(project_root, VisualProject::Sluggrs, run, id)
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
    let (mut file, metadata) = match open_regular(path, LeafSymlinks::Reject) {
        Ok(Some(opened)) => opened,
        Ok(None) => {
            return Err(DevError::Verify(format!(
                "expected a regular PNG file at {}",
                output::path(path)
            )));
        }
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
    if metadata.len() > limit {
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
const APPROVAL_TEXT_V2: &str = "brokkr-sluggrs-approval-v2";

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
    input_digest: Option<&str>,
) -> Result<Vec<u8>, DevError> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let pixels = approval_fingerprint(snapshot_id, image);
    let (keyword, record) = if let Some(inputs) = input_digest {
        let provenance = format!("{commit} {inputs}");
        let fingerprint = image_digest(format!("{provenance} {pixels}").as_bytes());
        (APPROVAL_TEXT_V2, format!("{provenance} {fingerprint}"))
    } else {
        (APPROVAL_TEXT, format!("{commit} {pixels}"))
    };
    let encode = || -> Result<(), png::EncodingError> {
        encoder.add_text_chunk(keyword.into(), record)?;
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&image.rgba)?;
        writer.finish()
    };
    encode().map_err(|error| DevError::Verify(format!("cannot encode approved.png: {error}")))?;
    Ok(bytes)
}

fn embedded_approval(image: &compare::DecodedPng) -> Option<&png::text_metadata::TEXtChunk> {
    image
        .text
        .iter()
        .find(|chunk| matches!(chunk.keyword.as_str(), APPROVAL_TEXT | APPROVAL_TEXT_V2))
}

fn approval_matches(
    record: &png::text_metadata::TEXtChunk,
    snapshot_id: &str,
    image: &compare::DecodedPng,
) -> bool {
    let Some((provenance, fingerprint)) = record.text.rsplit_once(' ') else {
        return false;
    };
    let pixels = approval_fingerprint(snapshot_id, image);
    if record.keyword == APPROVAL_TEXT {
        return !provenance.is_empty() && !provenance.contains(' ') && fingerprint == pixels;
    }
    let Some((commit, inputs)) = provenance.split_once(' ') else {
        return false;
    };
    commit.parse::<git::Commit>().is_ok()
        && inputs.len() == 32
        && inputs.bytes().all(|byte| byte.is_ascii_hexdigit())
        && fingerprint == image_digest(format!("{provenance} {pixels}").as_bytes())
}

fn read_image_under(root: &Path, path: &Path) -> Result<Option<Vec<u8>>, DevError> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(DevError::Internal("invalid sluggrs image path".into()));
    };
    match Directory::existing(root, parent)? {
        Some(dir) => read_image(&dir.access().join(name)),
        None => Ok(None),
    }
}

fn read_baseline(
    db: &SnapshotDb,
    snapshot_id: &str,
    root: &Path,
    path: &Path,
) -> Result<Option<(compare::DecodedPng, f64)>, DevError> {
    let mut bytes = read_image_under(root, path)?;
    if bytes.is_none() {
        if db.baseline(snapshot_id, None)? == SnapshotBaseline::Missing {
            return Ok(None);
        }
        // A lock-free reader can miss the PNG just before the first rename
        // and see SQLite's confirmation just after it. Retry the file read
        // once after SQLite says a baseline is expected.
        bytes = read_image_under(root, path)?;
    }
    if let Some(bytes) = bytes {
        // Legacy scores have no historical fingerprint. Ordinary reads keep
        // their pairs usable. Approval only pins the old bytes for replacement.
        let digest = image_digest(&bytes);
        let image = compare::decode_png_reader(Cursor::new(bytes), path)?;
        if let Some(record) = embedded_approval(&image) {
            if approval_matches(record, snapshot_id, &image) {
                return Ok(Some((image, 0.0)));
            }
        } else if let SnapshotBaseline::Approved(score) = db.baseline(snapshot_id, Some(&digest))? {
            return Ok(Some((image, score)));
        }
    }
    Err(DevError::Verify(format!(
        "{snapshot_id} has unmatched approval metadata and approved.png. Restore the matching baseline."
    )))
}

fn read_baseline_for_run(
    console: &ConsoleSession,
    db: &SnapshotDb,
    snapshot_id: &str,
    root: &Path,
    path: &Path,
) -> Result<Option<(compare::DecodedPng, f64)>, DevError> {
    let baseline = read_baseline(db, snapshot_id, root, path)?;
    if let Some((image, _)) = &baseline
        && embedded_approval(image).is_some()
        && let Err(error) = db.remember_publication(snapshot_id)
    {
        console.warn(&format!(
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
            "{OUTPUT_PNG} does not match the latest completed render of '{snapshot_id}' - \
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

fn build_snapshot_binary(
    console: &ConsoleSession,
    lock: &LockGuard,
    build_root: &Path,
) -> Result<PathBuf, DevError> {
    let config = build::BuildConfig {
        package: None,
        bin: None,
        example: Some("snapshot".into()),
        features: Vec::new(),
        default_features: true,
        all_features: false,
        profile: crate::build::RustProfile::Release,
    };
    build::cargo_build(console, lock, &config, build_root, None).map(|artifact| artifact.path)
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
    // The labels of the selected adapter that the run records. The record
    // also carries its vendor, device and driver, which the receipt holds.
    adapter: String,
    backend: String,
}

fn receipt_expectation<'a>(
    snapshot: &'a SluggrsSnapshot,
    config: &SluggrsConfig,
    adapter: &'a str,
    backend: &'a str,
    fonts: &'a SnapshotFonts,
) -> receipt::Expected<'a> {
    receipt::Expected {
        id: &snapshot.id,
        width: config.width,
        height: config.height,
        adapter,
        backend,
        fonts,
    }
}

// ---------------------------------------------------------------------------
// Per-snapshot test
// ---------------------------------------------------------------------------

/// Wall limit for one snapshot render; its process group stops there.
const SNAPSHOT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

#[allow(clippy::too_many_lines)]
fn run_snapshot(
    console: &ConsoleSession,
    binary: &Path,
    snapshot: &SluggrsSnapshot,
    config: &SluggrsConfig,
    project_root: &Path,
    db: &SnapshotDb,
    run_id: &str,
) -> Result<SnapshotOutcome, DevError> {
    let snap_dir = snapshot_artifacts(project_root, run_id, &snapshot.id);
    let record_error = |failure: &VisualFailure| -> Result<SnapshotOutcome, DevError> {
        VisualConsole::Sluggrs.failure(console, &snapshot.id, failure);
        db.insert_failure(run_id, &snapshot.id, failure)?;
        Ok(SnapshotOutcome {
            pixel_diff_pct: None,
            status: status::Status::Error,
        })
    };
    let directory = match Directory::create_new(project_root, &snap_dir) {
        Ok(directory) => directory,
        Err(error) => {
            return record_error(&VisualFailure::from_error(
                Phase::Setup,
                &snap_dir,
                error.into(),
            )?);
        }
    };
    let output_png = directory.access().join(OUTPUT_PNG);
    let output_path = directory.path().join(OUTPUT_PNG);
    let approved_png = approved_baseline_path(project_root, &snapshot.id);
    let diff_png = directory.access().join(DIFF_PNG);

    let width_str = config.width.to_string();
    let height_str = config.height.to_string();

    // The renderer reads path arguments with args_os. Keep those bytes
    // intact through exec and font sampling.
    let mut args = vec![
        OsStr::new("--id"),
        OsStr::new(&snapshot.id),
        OsStr::new("--output"),
        output_png.as_os_str(),
        OsStr::new("--width"),
        OsStr::new(&width_str),
        OsStr::new("--height"),
        OsStr::new(&height_str),
    ];

    let fonts = SnapshotFonts::resolve(project_root, snapshot);
    for font in &fonts.required {
        args.push(OsStr::new("--font"));
        args.push(font.as_os_str());
    }

    for font in &fonts.optional {
        args.push(OsStr::new("--optional-font"));
        args.push(font.as_os_str());
    }

    // The comparison budget bounds the requested image. GPU texture and
    // padded readback limits depend on the device selected by the renderer.
    if let Err(error) = compare::validate_fixed_png_request(config.width, config.height) {
        return record_error(&VisualFailure::from_error(Phase::Setup, &snap_dir, error)?);
    }

    console.sluggrs_msg(&format!("  rendering {}", snapshot.id));
    // The samples share one budget apart from the renderer's limit, and
    // the time the render takes between them is not charged to it.
    let mut sampling = SamplingBudget::new(FONT_SAMPLING_BUDGET);
    let input_sample = fonts.sample(&mut sampling);
    let captured = match output::child::run_captured_in_group(
        console,
        binary,
        &args,
        project_root,
        &[],
        SNAPSHOT_DEADLINE,
    ) {
        Ok(captured) => captured,
        Err(error) => {
            // The supervisor rejects incomplete streams. Record the fault
            // for this snapshot and never parse partial renderer metadata.
            return record_error(&VisualFailure::from_error(Phase::Renderer, binary, error)?);
        }
    };

    if let Err(error) = check_child(
        &captured.ending,
        "renderer",
        &captured.stderr,
        &captured.stdout,
    ) {
        return record_error(&VisualFailure::from_error(Phase::Renderer, binary, error)?);
    }

    let record_child_output_error = |mut failure: VisualFailure| {
        failure.exit_code = captured.code();
        record_error(&failure)
    };
    let meta = match parse_snapshot_metadata(&captured.stdout) {
        Ok(meta) => meta,
        Err(error) => {
            return record_child_output_error(VisualFailure::from_error(
                Phase::RendererMetadata,
                binary,
                error,
            )?);
        }
    };
    let bytes = match output::with_absolute_paths(|| read_image(&output_png)) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return record_child_output_error(VisualFailure::new(
                Phase::RendererOutput,
                &output_path,
                format!("{OUTPUT_PNG} is missing"),
            ));
        }
        Err(error) => {
            return record_child_output_error(VisualFailure::new(
                Phase::RendererOutput,
                &output_path,
                format!("cannot read {OUTPUT_PNG}: {error}"),
            ));
        }
    };
    let output_digest = image_digest(&bytes);
    let image = output::with_absolute_paths(|| {
        compare::decode_png_reader(Cursor::new(bytes), &output_path)
    });
    let image = match image {
        Ok(image) => image,
        Err(error) => {
            return record_child_output_error(VisualFailure::from_error(
                Phase::RendererOutput,
                &output_path,
                error,
            )?);
        }
    };
    if (image.width, image.height) != (config.width, config.height) {
        return record_child_output_error(VisualFailure::new(
            Phase::RendererOutput,
            &output_path,
            format!(
                "{OUTPUT_PNG} is {}x{}, requested {}x{}",
                image.width, image.height, config.width, config.height
            ),
        ));
    }
    // The child opens the font files itself and reports what it loaded in
    // its receipt. The digest binds that receipt, and only when brokkr's
    // own reads before and after the render agree with it, so a font that
    // changed across the render or that the two sides read differently
    // leaves the result scored but not approvable.
    let receipt =
        match output::with_absolute_paths(|| receipt::read(&receipt::receipt_path(&output_png))) {
            Ok(Some(receipt)) => {
                let expected =
                    receipt_expectation(snapshot, config, &meta.adapter, &meta.backend, &fonts);
                match receipt.validate(&expected) {
                    Ok(()) => Some(receipt),
                    Err(error) => {
                        console.warn(&format!(
                            "{}: {error}; the render is not approvable",
                            snapshot.id
                        ));
                        None
                    }
                }
            }
            Ok(None) => {
                console.warn(&format!(
                    "{}: the renderer wrote no receipt; the render is not approvable",
                    snapshot.id
                ));
                None
            }
            Err(error) => {
                console.warn(&format!(
                    "{}: {error}; the render is not approvable",
                    snapshot.id
                ));
                None
            }
        };
    let input_digest = receipt.as_ref().and_then(|receipt| {
        let before = input_sample?;
        if fonts.sample(&mut sampling)? != before {
            return None;
        }
        fonts.input_digest(config, &before, receipt)
    });

    let policy = config.comparison_policy();
    let comparison = output::with_absolute_paths(|| -> Result<_, DevError> {
        let Some((baseline, approved)) =
            read_baseline_for_run(console, db, &snapshot.id, project_root, &approved_png)?
        else {
            return Ok(None);
        };
        let pixels = compare::compare_decoded(
            console,
            &image,
            &baseline,
            &diff_png,
            policy.pixel_fuzz_percent,
        )?;
        Ok(Some((pixels.diff_pct, approved)))
    });

    let (pixel_diff_pct, status, failure) = match comparison {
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
            (Some(diff), status, None)
        }
        Ok(None) => {
            console.sluggrs_msg(&format!(
                "    no approved baseline for {} - run `brokkr approve {}`",
                snapshot.id, snapshot.id
            ));
            (None, status::Status::NoBaseline, None)
        }
        Err(error) => {
            let failure = VisualFailure::from_error(Phase::PixelComparison, &approved_png, error)?;
            VisualConsole::Sluggrs.failure(console, &snapshot.id, &failure);
            (None, status::Status::Error, Some(failure))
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
            input_digest,
        },
        failure.as_ref(),
    )?;
    Ok(SnapshotOutcome {
        pixel_diff_pct,
        status,
    })
}

struct SnapshotRunner<'a> {
    console: ConsoleSession,
    binary: &'a Path,
    config: &'a SluggrsConfig,
    project_root: &'a Path,
    db: &'a SnapshotDb,
    run_id: &'a str,
    build_root: &'a Path,
    included_config_files: &'a [PathBuf],
    git_info: &'a git::GitInfo,
}

impl Subject for SnapshotRunner<'_> {
    type Item = SluggrsSnapshot;
    type Outcome = SnapshotOutcome;

    fn run_item(&mut self, snapshot: &Self::Item) -> Result<Self::Outcome, DevError> {
        let console = &self.console;
        run_snapshot(
            console,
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
        let console = &self.console;
        let pixels = engine::format_pct(outcome.pixel_diff_pct, 1);
        console.sluggrs_msg(&format!(
            "  {} {:<9} {}",
            Align::Left.pad(&snapshot.id, 25),
            pixels,
            outcome.status,
        ));
    }

    fn finish(&mut self, tally: &status::StatusTally) -> Result<(), DevError> {
        let console = &self.console;
        let changed = engine::visual_checkout_changed(
            console,
            self.git_info,
            self.build_root,
            self.included_config_files,
            Some(self.project_root),
        )?;
        self.db.finish_run(self.run_id, changed)?;
        engine::print_run_summary(
            tally,
            &SummaryOptions {
                divider_width: 50,
                show_unexpected_passes: false,
                no_baseline_hint: Some("  approve new snapshots with `brokkr approve --all`"),
            },
            |message| console.sluggrs_msg(message),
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
    console: &ConsoleSession,
    lock: &LockGuard,
    project_root: &Path,
    build_root: &Path,
    included_config_files: &[PathBuf],
    sluggrs_config: &SluggrsConfig,
    args: &VisualArgs,
) -> Result<(), DevError> {
    let db = open_db(project_root)?;
    let git_info = git::collect_with_config_paths(
        console,
        build_root,
        included_config_files,
        Some(project_root),
    )?;
    let snapshots = resolve_snapshots(sluggrs_config, args.fixture.as_deref(), args.all)?;

    let binary = build_snapshot_binary(console, lock, build_root)?;

    let run_id = crate::uuid::generate_uuid()?;
    let dirty = !git_info.is_clean;
    let state = ProjectState::new(project_root);
    Directory::create(
        project_root,
        &state.visual_runs(VisualProject::Sluggrs).join(&run_id),
    )?;

    db.insert_run(&run_id, git_info.commit.as_str(), dirty, None)?;
    let report_id = db.report_selector(&run_id);

    let dirty_label = if dirty { ", dirty" } else { "" };
    console.sluggrs_msg(&format!(
        "SNAPSHOT TEST RESULTS  (run {report_id}, commit {}{dirty_label})",
        git_info.commit.short(),
    ));
    console.sluggrs_msg("");
    print_table_header(console);

    let mut runner = SnapshotRunner {
        console: console.clone(),
        binary: &binary,
        config: sluggrs_config,
        project_root,
        db: &db,
        run_id: &run_id,
        build_root,
        included_config_files,
        git_info: &git_info,
    };
    engine::run(&mut runner, &snapshots)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// List command
// ---------------------------------------------------------------------------

pub(crate) fn list(
    console: &ConsoleSession,
    project_root: &Path,
    sluggrs_config: &SluggrsConfig,
) -> Result<(), DevError> {
    let db = open_db_read_only(project_root)?;

    console.sluggrs_msg(&format!(
        "  {:<25} {:<40} {}",
        "ID", "Description", "Approved",
    ));
    console.sluggrs_msg(&format!("  {}", "\u{2500}".repeat(75)));

    for snapshot in &sluggrs_config.snapshots {
        let path = approved_baseline_path(project_root, &snapshot.id);
        let approved = match read_baseline(&db, &snapshot.id, project_root, &path) {
            Ok(Some((_, score))) => format!("{score:.1}%"),
            Ok(None) => "\u{2014}".into(),
            Err(_) => "ERROR".into(),
        };
        console.sluggrs_msg(&format!(
            "  {} {} {}",
            Align::Left.pad(&snapshot.id, 25),
            Align::Left.pad(&snapshot.description, 40),
            approved,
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
    console: &ConsoleSession,
    project_root: &Path,
    build_root: &Path,
    included_config_files: &[PathBuf],
    sluggrs_config: &SluggrsConfig,
    snapshots: &[&SluggrsSnapshot],
) -> Result<(), DevError> {
    if snapshots.is_empty() {
        return Ok(());
    }
    let git_info = engine::collect_clean_approval(
        console,
        "sluggrs",
        build_root,
        included_config_files,
        Some(project_root),
    )?;
    let db = open_db(project_root)?;
    let mut paths = HashSet::new();
    let mut prepared = Vec::with_capacity(snapshots.len());
    for snapshot in snapshots {
        prepared.push(prepare_approval(
            console,
            project_root,
            &db,
            git_info.commit.as_str(),
            sluggrs_config,
            snapshot,
            &mut paths,
        )?);
    }

    // Recheck HEAD after preparing the Git-visible stages.
    // Accept the initial cleanliness sample. Another scan cannot pin edits through publication.
    if git::head(console, build_root, git::ReadDeadline::Standard)? != git_info.commit {
        return Err(DevError::Verify(
            "the checkout moved while preparing sluggrs approvals; retry approval".into(),
        ));
    }

    // The per-snapshot paths are tracked, self-contained baselines and may
    // resolve onto different filesystems. An atomic batch would need a new
    // shared publication point and a migration of the Git-visible layout.
    // Rollback could undo a concurrent Git or filesystem edit. Stage the
    // whole batch, then report the published count if a rename fails.
    let total = prepared.len();
    for (published, approval) in prepared.into_iter().enumerate() {
        let id = approval.id;
        let publish = || -> Result<(), DevError> {
            if let Some(previous_digest) = approval.previous_digest.as_deref() {
                db.stage_approval(id, Some(previous_digest))?;
            }
            approval.staged.commit()?;
            Ok(())
        };
        if let Err(error) = publish() {
            engine::report_partial_approval(console, "sluggrs", id, published, total);
            return Err(error);
        }
        // The rename is authoritative. The same absent PNG is possible
        // after interruption before rename or deletion before confirmation.
        // Only a successful rename or a read of the PNG can confirm it.
        if let Err(error) = db.confirm_approval(id) {
            console.warn(&format!(
                "approved '{id}' but could not record publication confirmation: {error}"
            ));
        }
        console.sluggrs_msg(&format!(
            "approved '{id}' (commit {})",
            git_info.commit.short(),
        ));
    }
    Ok(())
}

fn approval_destination(path: &Path) -> Result<PathBuf, DevError> {
    match path.canonicalize() {
        Ok(target) => Ok(target),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(DevError::Internal("invalid sluggrs approval path".into()));
            };
            Ok(parent.canonicalize()?.join(name))
        }
        Err(error) => Err(error.into()),
    }
}

/// The input digest the render's receipt and today's fonts give, or `None`
/// when the receipt is missing or invalid, or the fonts no longer match it.
fn current_input_digest(
    project_root: &Path,
    config: &SluggrsConfig,
    snapshot: &SluggrsSnapshot,
    render: &SnapshotRender,
    artifacts: &Path,
) -> Option<String> {
    let receipt_path = receipt::receipt_path(&artifacts.join(OUTPUT_PNG));
    let (Some(parent), Some(name)) = (receipt_path.parent(), receipt_path.file_name()) else {
        return None;
    };
    let dir = Directory::existing(project_root, parent).ok()??;
    let receipt = receipt::read(&dir.access().join(name)).ok()??;
    let fonts = SnapshotFonts::resolve(project_root, snapshot);
    let expected = receipt_expectation(snapshot, config, &render.adapter, &render.backend, &fonts);
    receipt.validate(&expected).ok()?;
    let mut sampling = SamplingBudget::new(FONT_SAMPLING_BUDGET);
    let sample = fonts.sample(&mut sampling)?;
    fonts.input_digest(config, &sample, &receipt)
}

struct StagedApproval<'a> {
    id: &'a str,
    previous_digest: Option<String>,
    staged: crate::atomic_write::Staged,
}

fn prepare_approval<'a>(
    console: &ConsoleSession,
    project_root: &Path,
    db: &SnapshotDb,
    commit: &str,
    config: &SluggrsConfig,
    snapshot: &'a SluggrsSnapshot,
    paths: &mut HashSet<PathBuf>,
) -> Result<StagedApproval<'a>, DevError> {
    let snap_dir = snapshot_dir(project_root, &snapshot.id);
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
    engine::validate_approval_origin("sluggrs", &result.run_id, run.as_ref(), commit)?;

    let render = db.render(&result.run_id, &snapshot.id)?;
    let artifacts = snapshot_artifacts(project_root, &result.run_id, &snapshot.id);
    let input_digest = render.as_ref().and_then(|render| {
        let stored = render.input_digest.as_deref()?;
        let current = current_input_digest(project_root, config, snapshot, render, &artifacts)?;
        (current == stored).then_some(current)
    });
    let Some(input_digest) = input_digest else {
        return Err(DevError::Verify(format!(
            "latest completed render of '{}' has different or unrecorded render inputs. \
             Rerun it with readable regular font files before approval.",
            snapshot.id
        )));
    };

    // Renders from before the per-run layout carry no receipt, so they never
    // reach this point with an input digest.
    let output_png = artifacts.join(OUTPUT_PNG);
    let bytes = read_image_under(project_root, &output_png)?.ok_or_else(|| {
        DevError::Verify(format!(
            "no {OUTPUT_PNG} for snapshot '{}'. Rerun it before approval.",
            snapshot.id,
        ))
    })?;
    let path = output_png;
    validate_output(&snapshot.id, render.as_ref(), &bytes)?;
    let image = compare::decode_png_reader(Cursor::new(bytes), &path)?;
    let baseline_dir = Directory::create(project_root, &snap_dir)?;
    let layout_path = approved_baseline_path(project_root, &snapshot.id);
    let approved_name = layout_path
        .file_name()
        .ok_or_else(|| DevError::Internal("invalid sluggrs approval path".into()))?;
    let approved_png = baseline_dir.access().join(approved_name);
    let bytes = encode_approval(&snapshot.id, commit, &image, Some(&input_digest))?;
    if !paths.insert(approval_destination(&approved_png)?) {
        return Err(DevError::Verify(format!(
            "multiple snapshots share the approval destination {}",
            output::path(&layout_path)
        )));
    }

    let previous_digest = read_image(&approved_png)?.and_then(|bytes| {
        let image = compare::decode_png_reader(Cursor::new(&bytes), &approved_png).ok()?;
        // An embedded record supersedes the legacy row. Pin only the image
        // that actually needed the legacy row for its approval.
        embedded_approval(&image)
            .is_none()
            .then(|| image_digest(&bytes))
    });

    let mut staged = crate::atomic_write::Staged::stable(
        console,
        &approved_png,
        crate::atomic_write::Leaf::RefuseSymlink,
    )?;
    staged.file().write_all(&bytes)?;
    Ok(StagedApproval {
        id: &snapshot.id,
        previous_digest,
        staged,
    })
}

// ---------------------------------------------------------------------------
// Status command
// ---------------------------------------------------------------------------

pub(crate) fn status(
    console: &ConsoleSession,
    project_root: &Path,
    sluggrs_config: &SluggrsConfig,
) -> Result<(), DevError> {
    let db = open_db_read_only(project_root)?;

    console.sluggrs_msg(&format!(
        "  {:<25} {:<11} {:<11} {:<9} {}",
        "Snapshot", "Approved", "Last Run", "Delta", "Status",
    ));
    console.sluggrs_msg(&format!("  {}", "\u{2500}".repeat(70)));

    let policy = sluggrs_config.comparison_policy();
    for snapshot in &sluggrs_config.snapshots {
        print_snapshot_status(
            console,
            snapshot,
            policy.regression_tolerance,
            project_root,
            &db,
        )?;
    }

    Ok(())
}

fn print_snapshot_status(
    console: &ConsoleSession,
    snapshot: &SluggrsSnapshot,
    regression_tolerance: f64,
    project_root: &Path,
    db: &SnapshotDb,
) -> Result<(), DevError> {
    let approved_png = approved_baseline_path(project_root, &snapshot.id);
    let baseline = read_baseline(db, &snapshot.id, project_root, &approved_png);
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
    console.sluggrs_msg(&engine::format_status_row(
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

pub(crate) fn report(
    console: &ConsoleSession,
    project_root: &Path,
    run_id: &str,
) -> Result<(), DevError> {
    let db = open_db_read_only(project_root)?;
    let report = db.report(run_id)?;
    if !engine::print_report_header(&report, |message| console.sluggrs_msg(message)) {
        return Ok(());
    }

    print_table_header(console);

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
        console.sluggrs_msg(&format!(
            "  {} {:<9} {}{device}",
            Align::Left.pad(&row.subject_id, 25),
            px,
            row.status,
        ));
        if let Some(failure) = &row.failure {
            VisualConsole::Sluggrs.failure(console, &row.subject_id, failure);
        }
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
            input_digest: None,
        };
        assert!(validate_output("snapshot", Some(&render), b"scored image").is_ok());
        assert!(validate_output("snapshot", Some(&render), b"replacement").is_err());
        assert!(validate_output("snapshot", None, b"scored image").is_err());
    }

    #[test]
    fn encoded_png_limit_refuses_an_oversized_file_before_buffering() -> Result<(), DevError> {
        let path = crate::test_scratch::SCRATCH.path("sluggrs_cmd", "oversized.png");
        std::fs::File::create(&path)?.set_len(compare::MAX_ENCODED_PNG_BYTES + 1)?;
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
        let dir = crate::test_scratch::SCRATCH.dir("sluggrs_cmd", "portable_approval");
        let db = open_db_read_only(&dir).unwrap();
        let path = dir.join("approved.png");
        let image = one_pixel_image();
        let bytes = encode_approval("snapshot", "commit", &image, None).unwrap();
        std::fs::write(&path, &bytes).unwrap();

        let (decoded, score) = read_baseline(&db, "snapshot", &dir, &path)
            .unwrap()
            .unwrap();
        assert_eq!(decoded.rgba, image.rgba);
        assert_eq!(score, 0.0);
        assert!(read_baseline(&db, "different-snapshot", &dir, &path).is_err());

        // Removing IEND leaves enough data to decode the pixels. It still
        // fails the full validation used before scoring or approval.
        let truncated = &bytes[..bytes.len() - 12];
        assert!(compare::decode_png_reader(Cursor::new(truncated), &path).is_err());
    }

    #[test]
    fn visual_run_remembers_valid_embedded_approvals() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("sluggrs_cmd", "observe_publication");
        let db = open_db(&dir).unwrap();
        db.stage_approval("pending", None).unwrap();
        let path = dir.join("approved.png");
        let image = one_pixel_image();

        for id in ["pending", "from-git"] {
            assert!(read_baseline(&db, id, &dir, &path).unwrap().is_none());
            std::fs::write(&path, encode_approval(id, "commit", &image, None).unwrap()).unwrap();

            // Reading through list or status does not record publication.
            assert!(read_baseline(&db, id, &dir, &path).unwrap().is_some());
            assert_eq!(db.baseline(id, None).unwrap(), SnapshotBaseline::Missing);
            assert!(read_baseline_for_run(console, &db, "wrong-id", &dir, &path).is_err());
            assert_eq!(
                db.baseline("wrong-id", None).unwrap(),
                SnapshotBaseline::Missing
            );
            assert!(
                read_baseline_for_run(console, &db, id, &dir, &path)
                    .unwrap()
                    .is_some()
            );

            std::fs::remove_file(&path).unwrap();
            assert!(read_baseline(&db, id, &dir, &path).is_err());
        }
    }

    #[test]
    fn a_visual_run_keeps_legacy_png_pairs_readable() {
        let console = &crate::output::ConsoleSession::new();
        use crate::clean::layout::ProjectState;
        use crate::visual::db::{DbSubject, VisualDb};

        let dir = crate::test_scratch::SCRATCH.dir("sluggrs_cmd", "legacy_approval");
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

            let (image, score) = read_baseline_for_run(console, &db, "snapshot", &dir, &path)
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
