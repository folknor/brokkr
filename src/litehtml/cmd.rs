//! Command dispatch for litehtml visual reference testing.
//!
//! Runs the pipeline and the Chrome capture, whose `capture.js` is bundled
//! into the binary and written to the per-user runtime cache. One resolver,
//! `LitehtmlFixture::resolved_viewport_width`, feeds both the capture
//! viewport and the pipeline's `--width`, so a result is never scored at a
//! width other than its reference's.

use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};

use crate::build;
use crate::cli::{LitehtmlVisualArgs, VisualArgs};
use crate::config::project_config::litehtml::{
    ExpectedOutcome, LitehtmlConfig, LitehtmlFixture, PipelineMode,
};
use crate::error::DevError;
use crate::git;
use crate::output::{self, VisualConsole};
use crate::user_dirs;
use crate::visual::engine::{self, Subject, SubjectItem, SummaryOptions};
use crate::visual::failure::{Phase, VisualFailure, check_child, diagnostic_tail};
use crate::visual::status::StatusColumns;

use super::compare;
use super::db::{Approval, MechanicalDb, ReferenceStamp, recorded_width};
use super::inputs;
use super::reference::{self, Inspection, ReferenceFiles};

crate::policy::declare! {
    LITEHTML_CMD_POLICIES in "src/litehtml/cmd.rs" {
        /// Wall bound on installing the bundled scripts' package dependencies.
        const PNPM_INSTALL_DEADLINE: Seconds = 600;
        "Litehtml package install deadline";
        /// Wall bound on downloading Puppeteer's pinned Chrome build.
        const PUPPETEER_INSTALL_DEADLINE: Seconds = 600;
        "Litehtml browser install deadline";
        // Per invocation, so a slow fixture gets the same room in a full batch as
        // when run on its own. Prepare also spends time fetching images serially.
        const VISUAL_CHILD_DEADLINE: Seconds = 30 * 60;
        "Litehtml capture child deadline";
        const PREPARE_DEADLINE: Seconds = 60 * 60;
        "Litehtml prepare child deadline";
    }
}

fn open_db(project_root: &Path) -> Result<MechanicalDb, DevError> {
    engine::open_visual_db(project_root, MechanicalDb::open)
}

fn open_db_read_only(project_root: &Path) -> Result<MechanicalDb, DevError> {
    engine::open_visual_db(project_root, MechanicalDb::open_read_only)
}

struct FixtureOutcome {
    pixel_diff_pct: Option<f64>,
    element_match_pct: Option<f64>,
    status: compare::Status,
    /// Worst-first geometry offenders from the element comparison; empty
    /// when the comparison did not run or everything was in tolerance.
    offenders: Vec<compare::Offender>,
    /// An `expected = "fail"` fixture that came out `PASS`. Still a pass
    /// (it does not fail the run), but reported separately: the manifest
    /// entry is now stale, and a silent PASS would leave it that way.
    unexpected_pass: bool,
}

impl FixtureOutcome {
    fn error() -> Self {
        Self {
            pixel_diff_pct: None,
            element_match_pct: None,
            status: compare::Status::Error,
            offenders: Vec::new(),
            unexpected_pass: false,
        }
    }
}

/// The bundled capture script's path in the per-user runtime cache.
struct CaptureScript {
    path: PathBuf,
}

impl CaptureScript {
    fn write(console: &ConsoleSession, project_root: &Path) -> Result<Self, DevError> {
        ensure_pinned_chrome(console, project_root)?;
        Ok(Self {
            path: write_capture_script(console)?,
        })
    }
}

struct TestContext<'a> {
    binary: &'a Path,
    config: &'a LitehtmlConfig,
    project_root: &'a Path,
    build_root: &'a Path,
    db: &'a MechanicalDb,
    run_id: &'a str,
    capture_script: Option<&'a Path>,
}

struct FixtureRunner<'a> {
    console: ConsoleSession,
    ctx: TestContext<'a>,
    included_config_files: &'a [PathBuf],
    git_info: &'a git::GitInfo,
}

impl Subject for FixtureRunner<'_> {
    type Item = LitehtmlFixture;
    type Outcome = FixtureOutcome;

    fn run_item(&mut self, fixture: &Self::Item) -> Result<Self::Outcome, DevError> {
        let console = &self.console;
        run_fixture(console, &self.ctx, fixture)
    }

    fn status(outcome: &Self::Outcome) -> compare::Status {
        outcome.status
    }

    fn is_unexpected_pass(outcome: &Self::Outcome) -> bool {
        outcome.unexpected_pass
    }

    fn print_result(&mut self, fixture: &Self::Item, outcome: &Self::Outcome) {
        let console = &self.console;
        let px = engine::format_pct(outcome.pixel_diff_pct, 1);
        let el = engine::format_pct(outcome.element_match_pct, 0);
        let note = if outcome.unexpected_pass {
            " (unexpected pass: drop `expected = \"fail\"`)"
        } else {
            ""
        };
        console.litehtml_msg(&format!(
            "  {:<25} {:<9} {:<11} {}{note}",
            fixture.id, px, el, outcome.status,
        ));

        if matches!(
            outcome.status,
            compare::Status::FailThreshold | compare::Status::Regression
        ) {
            print_offenders(
                console,
                &fixture_dir(self.ctx.project_root, &fixture.id),
                &outcome.offenders,
                self.ctx.config.effective_offender_print_limit(),
            );
        }
    }

    fn finish(&mut self, tally: &compare::StatusTally) -> Result<(), DevError> {
        let console = &self.console;
        // Stamp before the summary: the summary errors when fixtures failed,
        // and a run whose every fixture ran is complete however it scored.
        let changed = engine::visual_checkout_changed(
            console,
            self.git_info,
            self.ctx.build_root,
            self.included_config_files,
            None,
        )?;
        self.ctx.db.finish_run(self.ctx.run_id, changed)?;
        print_run_summary(console, tally)
    }
}

impl SubjectItem for LitehtmlFixture {
    const KIND: &'static str = "fixture";

    fn id(&self) -> &str {
        &self.id
    }
}

// ---------------------------------------------------------------------------
// Pipeline execution
// ---------------------------------------------------------------------------

fn child_path(path: &Path) -> Result<&str, DevError> {
    // The subprocess interfaces here take strings. A lossy spelling could
    // name a different file from the native path brokkr inspected.
    path.to_str().ok_or_else(|| {
        DevError::Config(format!(
            "litehtml subprocess path is not UTF-8: {}",
            output::path(path)
        ))
    })
}

/// The pipeline's argv for one fixture. The width is always passed, even when
/// it is the pipeline's own default of 800: the Chrome reference is captured
/// at the same resolved width, and a comparison of two different widths
/// scores silently (the pixel diff pads the smaller image) rather than
/// failing. `--width` also drives the pipeline's media-query evaluation.
fn pipeline_args(html: &str, output_dir: &str, width: u32, mode: PipelineMode) -> Vec<String> {
    let mut args = vec![
        html.to_owned(),
        "--output-dir".to_owned(),
        output_dir.to_owned(),
        "--width".to_owned(),
        width.to_string(),
    ];
    if mode == PipelineMode::Ahem {
        args.push("--fixture".to_owned());
    }
    args
}

fn run_pipeline(
    console: &ConsoleSession,
    ctx: &TestContext<'_>,
    fixture: &LitehtmlFixture,
    fixture_html: &Path,
    artifact_dir: &Path,
) -> Result<(), DevError> {
    let width = fixture.resolved_viewport_width(ctx.config);
    let (binary_str, args) = output::with_absolute_paths(|| -> Result<_, DevError> {
        let args = pipeline_args(
            child_path(fixture_html)?,
            child_path(artifact_dir)?,
            width,
            fixture.resolved_mode(ctx.config),
        );
        Ok((child_path(ctx.binary)?, args))
    })?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    console.litehtml_msg(&format!("  rendering {} ({width}px)", fixture.id));

    // Output read limits apply after the render. The pipeline owns limits
    // on its DOM, layout dump and pixmap before it allocates them.
    let captured = output::child::run_captured_in_group(
        console,
        binary_str,
        &args,
        ctx.project_root,
        &[],
        VISUAL_CHILD_DEADLINE,
    )?;

    check_child(
        &captured.ending,
        "pipeline",
        &captured.stderr,
        &captured.stdout,
    )
}

// ---------------------------------------------------------------------------
// Per-fixture test
// ---------------------------------------------------------------------------

const OFFENDERS_FILE: &str = "offenders.txt";

/// Clear stale offenders and record the fixture failure with its diagnostic.
fn record_error(
    console: &ConsoleSession,
    ctx: &TestContext,
    fixture: &LitehtmlFixture,
    fixture_dir: &Path,
    failure: &VisualFailure,
) -> Result<FixtureOutcome, DevError> {
    clear_offenders_file(console, fixture_dir);
    VisualConsole::Litehtml.failure(console, &fixture.id, failure);
    ctx.db.insert_failure(ctx.run_id, &fixture.id, failure)?;
    Ok(FixtureOutcome::error())
}

fn fixture_dir(project_root: &Path, id: &str) -> PathBuf {
    project_root.join("fixtures").join(id)
}

/// Remove a file if present. Used to clear the previous run's pipeline
/// outputs before rendering, so a pipeline that stops writing one of them
/// cannot be scored against a stale copy.
fn remove_if_present(path: &Path) -> Result<(), DevError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn run_fixture(
    console: &ConsoleSession,
    ctx: &TestContext,
    fixture: &LitehtmlFixture,
) -> Result<FixtureOutcome, DevError> {
    let fixture_dir = fixture_dir(ctx.project_root, &fixture.id);
    let record_error =
        |failure: &VisualFailure| record_error(console, ctx, fixture, &fixture_dir, failure);
    if let Err(e) = std::fs::create_dir_all(&fixture_dir) {
        return record_error(&VisualFailure::from_error(
            Phase::Setup,
            &fixture_dir,
            e.into(),
        )?);
    }

    // Check here to record an ERROR for this fixture before starting its
    // capture. Chrome and the pipeline still own the actual HTML reads.
    let fixture_html = ctx.project_root.join(&fixture.path);
    match fixture_html.try_exists() {
        Ok(true) => {}
        Ok(false) => {
            return record_error(&VisualFailure::new(
                Phase::Input,
                &fixture_html,
                "fixture HTML not found".into(),
            ));
        }
        Err(error) => {
            return record_error(&VisualFailure::new(
                Phase::Input,
                &fixture_html,
                format!("cannot inspect fixture HTML: {error}"),
            ));
        }
    }

    let width = fixture.resolved_viewport_width(ctx.config);
    let input_digest = inputs::fingerprint(ctx.project_root, ctx.build_root, ctx.config, fixture);
    let reference_id = match ensure_reference(console, ctx, fixture, &fixture_dir, width)? {
        Ok(id) => id,
        Err(failure) => return record_error(&failure),
    };

    // Clear the previous run's outputs first: existence is the only signal
    // that the pipeline wrote them, so a leftover would be scored as fresh.
    for name in ["pipeline.png", "pipeline.json", "diff.png"] {
        let path = fixture_dir.join(name);
        if let Err(error) = remove_if_present(&path) {
            return record_error(&VisualFailure::new(
                Phase::Setup,
                &path,
                format!("cannot remove previous output: {error}"),
            ));
        }
    }

    // Run the pipeline to produce pipeline.png + pipeline.json.
    if let Err(e) = run_pipeline(console, ctx, fixture, &fixture_html, &fixture_dir) {
        return record_error(&VisualFailure::from_error(
            Phase::Pipeline,
            &fixture_dir,
            e,
        )?);
    }

    if !fixture_dir.join("pipeline.png").exists() || !fixture_dir.join("pipeline.json").exists() {
        let mut failure = VisualFailure::new(
            Phase::Pipeline,
            &fixture_dir,
            "pipeline exited 0 but did not write both pipeline.png and pipeline.json".into(),
        );
        failure.exit_code = Some(0);
        return record_error(&failure);
    }

    // Keep the scores when an input cannot be sampled or changed during
    // capture or render, but record no digest for them. Approval then
    // treats the result like one scored before digests existed.
    let input_digest = input_digest.filter(|before| {
        inputs::fingerprint(ctx.project_root, ctx.build_root, ctx.config, fixture).as_ref()
            == Some(before)
    });
    let stamp = ReferenceStamp {
        viewport_width: width,
        reference_id: &reference_id,
        input_digest: input_digest.as_deref(),
    };
    score_fixture(console, ctx, fixture, &fixture_dir, stamp)
}

/// Make sure `fixture_dir` holds a usable Chrome reference at `width` and
/// return its id, or the reason this fixture is an `ERROR` instead.
///
/// `--recapture` always captures. Otherwise an unusable reference (missing,
/// half-published, or captured at another width) is captured only for a
/// fixture with no approval at all - its first run. Once any approval exists,
/// its numbers were measured against the reference that is there, so silently
/// replacing it would swap the baseline's ground truth; that takes an explicit
/// `--recapture`. That holds for an approval measured at another width too:
/// the approval no longer ratchets this comparison, but it is the only record
/// of the reference it was measured against.
fn ensure_reference(
    console: &ConsoleSession,
    ctx: &TestContext,
    fixture: &LitehtmlFixture,
    fixture_dir: &Path,
    width: u32,
) -> Result<Result<String, VisualFailure>, DevError> {
    let fixture_html = ctx.project_root.join(&fixture.path);
    let capture =
        |script: &Path| capture_fixture(console, fixture, width, ctx.project_root, script);
    let (phase, result) = if let Some(script) = ctx.capture_script {
        (Phase::Capture, capture(script))
    } else {
        let inspect = output::with_absolute_paths(|| reference::inspect(fixture_dir, width));
        match inspect {
            Ok(Inspection::Usable { reference_id }) => return Ok(Ok(reference_id)),
            Ok(Inspection::Unidentified) => (
                Phase::Reference,
                output::with_absolute_paths(|| reference::adopt(console, fixture_dir, width))
                    .map(|id| (id, String::new())),
            ),
            Ok(Inspection::Unusable(reason)) => {
                // Without the approval record, a recapture could replace
                // an approved comparison's reference. Abort on a DB fault.
                if ctx.db.get_approval(&fixture.id)?.is_some() {
                    return Ok(Err(VisualFailure::new(
                        Phase::Reference,
                        fixture_dir,
                        format!(
                            "Chrome reference is not usable ({reason}) but the fixture has an approved \
                             baseline measured against the reference that is there - restore it, or \
                             rerun with --recapture"
                        ),
                    )));
                }
                let script =
                    output::with_absolute_paths(|| CaptureScript::write(console, ctx.project_root));
                let script = match script {
                    Ok(script) => script,
                    Err(error) => {
                        return Ok(Err(VisualFailure::from_error(
                            Phase::Capture,
                            fixture_dir,
                            error,
                        )?));
                    }
                };
                (Phase::Capture, capture(&script.path))
            }
            Err(error) => (Phase::Reference, Err(error)),
        }
    };
    match result {
        Ok((id, stderr)) => {
            // Successful stderr is advisory. Keep it in report so capture
            // progress does not gain extra console lines on successful runs.
            if !stderr.is_empty() {
                ctx.db
                    .record_capture_stderr(ctx.run_id, &fixture.id, &stderr)?;
            }
            Ok(Ok(id))
        }
        Err(error) => {
            let path = if matches!(phase, Phase::Capture) {
                &fixture_html
            } else {
                fixture_dir
            };
            Ok(Err(VisualFailure::from_error(phase, path, error)?))
        }
    }
}

/// Compare pipeline output against the Chrome reference, persist the
/// result row and the offenders file. Split from [`run_fixture`] so the
/// capture/render orchestration and the scoring stay readable.
#[allow(
    clippy::too_many_lines,
    reason = "Keep reference scoring and result publication together."
)]
fn score_fixture(
    console: &ConsoleSession,
    ctx: &TestContext,
    fixture: &LitehtmlFixture,
    fixture_dir: &Path,
    stamp: ReferenceStamp<'_>,
) -> Result<FixtureOutcome, DevError> {
    let reference = ReferenceFiles::in_dir(fixture_dir);
    let (ref_png, ref_json) = (reference.png.as_path(), reference.json.as_path());
    let pipeline_png = fixture_dir.join("pipeline.png");
    let pipeline_json = fixture_dir.join("pipeline.json");
    let diff_png = fixture_dir.join("diff.png");

    let pixel_threshold = fixture.resolved_pixel_threshold(ctx.config);
    let element_threshold = if fixture.waive_element_threshold {
        None
    } else {
        Some(fixture.resolved_element_threshold(ctx.config))
    };
    let expected_fail = fixture.expected == ExpectedOutcome::Fail;
    // Keep the ratchet at the approved width across edits. The digest serves
    // as provenance, and older approvals continue to ratchet without one.
    let approval = ctx.db.get_approval(&fixture.id)?.filter(|approval| {
        let approved_width = recorded_width(approval.viewport_width);
        let applies = approved_width == stamp.viewport_width;
        if !applies {
            VisualConsole::Litehtml.note(
                console,
                &format!(
                    "{} was approved at {approved_width}px; at {}px that approval does not \
                 apply - approve a run at this width",
                    fixture.id, stamp.viewport_width,
                ),
            );
        }
        applies
    });
    let approved_pixel = approval.as_ref().map(|a| a.pixel_diff_pct);
    let approved_element = approval.as_ref().and_then(|a| a.element_match_pct);

    // Both comparisons are required. An element comparison that cannot run
    // (unreadable or malformed JSON) is an ERROR, not "no element score":
    // the latter enforced neither the element threshold nor the ratchet, and
    // approving it stored a NULL element baseline that disabled the element
    // ratchet for good.
    let policy = ctx.config.comparison_policy();
    let pixels = output::with_absolute_paths(|| {
        compare::compare_pixels(
            console,
            &pipeline_png,
            ref_png,
            &diff_png,
            policy.pixel_fuzz_percent,
        )
    });
    let px = match pixels {
        Ok(px) => px,
        Err(error) => {
            return record_error(
                console,
                ctx,
                fixture,
                fixture_dir,
                &VisualFailure::from_error(Phase::PixelComparison, fixture_dir, error)?,
            );
        }
    };
    let elements = output::with_absolute_paths(|| {
        compare::compare_elements(
            &pipeline_json,
            ref_json,
            compare::ElementComparisonPolicy::from_config(ctx.config),
        )
    });
    let em = match elements {
        Ok(em) => em,
        Err(error) => {
            return record_error(
                console,
                ctx,
                fixture,
                fixture_dir,
                &VisualFailure::from_error(Phase::ElementComparison, fixture_dir, error)?,
            );
        }
    };
    let offenders = em.offenders;
    if let Err(error) = write_offenders_file(console, fixture_dir, &offenders) {
        return record_error(
            console,
            ctx,
            fixture,
            fixture_dir,
            &VisualFailure::from_error(Phase::Offenders, &fixture_dir.join(OFFENDERS_FILE), error)?,
        );
    }

    let status = compare::determine_status(&compare::StatusInput {
        pixel_diff_pct: px.diff_pct,
        element_match_pct: Some(em.match_pct),
        thresholds: compare::ComparisonThresholds {
            pixel: pixel_threshold,
            element: element_threshold,
            regression_tolerance: policy.regression_tolerance,
        },
        expected_fail,
        approved: compare::ApprovedScores {
            pixel: approved_pixel,
            element: approved_element,
        },
    });
    let pixel_diff_pct = Some(px.diff_pct);
    let element_match_pct = Some(em.match_pct);

    ctx.db.insert_result(
        ctx.run_id,
        &fixture.id,
        pixel_diff_pct,
        element_match_pct,
        status,
        Some(stamp),
    )?;

    let unexpected_pass = expected_fail && matches!(status, compare::Status::Pass);
    Ok(FixtureOutcome {
        pixel_diff_pct,
        element_match_pct,
        status,
        offenders,
        unexpected_pass,
    })
}

/// Clear the previous list when this fixture produces no offenders. A
/// cleanup failure should preserve the comparison result and its diagnostic.
fn clear_offenders_file(console: &ConsoleSession, fixture_dir: &Path) {
    let path = fixture_dir.join(OFFENDERS_FILE);
    if let Err(e) = remove_if_present(&path) {
        console.warn(&format!("cannot clear {}: {e}", output::path(&path)));
    }
}

/// Persist the full offender list next to diff.png so triage survives the
/// run. Clear the previous list if the comparison finds no offenders.
fn write_offenders_file(
    console: &ConsoleSession,
    fixture_dir: &Path,
    offenders: &[compare::Offender],
) -> Result<(), DevError> {
    if offenders.is_empty() {
        clear_offenders_file(console, fixture_dir);
        return Ok(());
    }

    let mut file = BufWriter::new(std::fs::File::create(fixture_dir.join(OFFENDERS_FILE))?);
    file.write_all(
        b"# missing layout boxes and geometry mismatches, worst first\n\
          # deltas are pipeline-minus-reference; x/y parent-relative where possible\n",
    )?;
    for o in offenders {
        writeln!(file, "{}", format_offender(o))?;
    }
    file.flush()?;
    Ok(())
}

fn format_offender(o: &compare::Offender) -> String {
    match &o.kind {
        compare::OffenderKind::MissingFromPipeline => format!("missing from pipeline  {}", o.path),
        compare::OffenderKind::MissingFromReference => {
            format!("missing from reference  {}", o.path)
        }
        compare::OffenderKind::Geometry(d) => format!(
            "dx {:+7.1}  dy {:+7.1}  dw {:+7.1}  dh {:+7.1}  {}",
            d.dx, d.dy, d.dw, d.dh, o.path,
        ),
    }
}

/// Print at most `limit` offenders under a failing row (`[litehtml]
/// offender_print_limit`); the complete list is persisted separately.
fn print_offenders(
    console: &ConsoleSession,
    fixture_dir: &Path,
    offenders: &[compare::Offender],
    limit: usize,
) {
    for line in offender_messages(fixture_dir, offenders, limit) {
        console.litehtml_msg(&line);
    }
}

fn offender_messages(
    fixture_dir: &Path,
    offenders: &[compare::Offender],
    limit: usize,
) -> Vec<String> {
    let mut lines = offenders
        .iter()
        .take(limit)
        .map(|offender| format!("      {}", format_offender(offender)))
        .collect::<Vec<_>>();

    if offenders.len() > limit {
        lines.push(format!(
            "      ... and {} more ({})",
            offenders.len() - limit,
            output::path(&fixture_dir.join(OFFENDERS_FILE)),
        ));
    }
    lines
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn format_pct(v: Option<f64>, decimals: usize) -> String {
    engine::format_pct(v, decimals)
}

fn print_table_header(console: &ConsoleSession) {
    engine::print_result_header("Fixture", true, |message| console.litehtml_msg(message));
}

fn resolve_fixture<'a>(
    manifest: &'a LitehtmlConfig,
    id: &str,
) -> Result<&'a LitehtmlFixture, DevError> {
    engine::resolve_prefix(&manifest.fixtures, id)
}

fn approval_scores(
    fixture_id: &str,
    result: &super::db::ResultRow,
) -> Result<(f64, f64), DevError> {
    if result.status == compare::Status::Error {
        return Err(DevError::Verify(format!(
            "latest result for fixture '{fixture_id}' is ERROR - nothing to approve; fix it and \
             rerun `brokkr visual {fixture_id}`"
        )));
    }
    match (result.pixel_diff_pct, result.element_match_pct) {
        (Some(pixel), Some(element)) => Ok((pixel, element)),
        _ => Err(DevError::Verify(format!(
            "latest result for fixture '{fixture_id}' is {} without both a pixel and an element score \
             - nothing to approve; fix it and rerun `brokkr visual {fixture_id}`",
            result.status,
        ))),
    }
}

/// An approval pins the comparison its result measured, so that result must
/// be the comparison a run would make now: scored at the width the fixture
/// resolves to, against the reference that is published now. A result from
/// before results recorded their reference, or one scored before a later
/// `--recapture` replaced it (an interrupted run's rows are not the latest
/// result, so the replaced reference's scores still are), is refused.
fn approval_comparison(
    fixture_id: &str,
    result: &super::db::ResultRow,
    width: u32,
    current: &Inspection,
) -> Result<(), DevError> {
    let rerun = format!("rerun `brokkr visual {fixture_id}` and approve that");
    let measured = recorded_width(result.viewport_width);
    if measured != width {
        return Err(DevError::Verify(format!(
            "latest result for fixture '{fixture_id}' was measured at {measured}px but the \
             fixture now renders at {width}px - {rerun}"
        )));
    }
    match reference_mismatch(result, current) {
        None => Ok(()),
        Some(ReferenceMismatch::Unrecorded) => Err(DevError::Verify(format!(
            "latest result for fixture '{fixture_id}' does not record which Chrome reference it \
             was scored against - {rerun}"
        ))),
        Some(ReferenceMismatch::Replaced) => Err(DevError::Verify(format!(
            "the Chrome reference for fixture '{fixture_id}' was replaced after its latest \
             result was scored - {rerun}"
        ))),
        Some(ReferenceMismatch::Unusable(reason)) => Err(DevError::Verify(format!(
            "the Chrome reference for fixture '{fixture_id}' is not usable ({reason}) - restore \
             it and approve again, or run `brokkr visual {fixture_id} --recapture` and approve \
             that"
        ))),
    }
}

/// Why a scored result does not describe the comparison against the
/// published reference. `approve` refuses on it and `visual-status` shows the
/// row as STALE, so the two cannot disagree about which result is current.
#[derive(Debug, PartialEq, Eq)]
enum ReferenceMismatch {
    /// The row predates results recording their reference. A rerun records
    /// one, adopting an unidentified reference first.
    Unrecorded,
    /// The published reference is not the one the row was scored against,
    /// as after a `--recapture` whose run was cut before it scored.
    Replaced,
    /// No usable reference is published; the reason says why.
    Unusable(String),
}

fn reference_mismatch(
    result: &super::db::ResultRow,
    current: &Inspection,
) -> Option<ReferenceMismatch> {
    if let Inspection::Unusable(reason) = current {
        return Some(ReferenceMismatch::Unusable(reason.clone()));
    }
    let Some(scored) = result.reference_id.as_deref() else {
        return Some(ReferenceMismatch::Unrecorded);
    };
    match current {
        Inspection::Usable { reference_id } if reference_id == scored => None,
        _ => Some(ReferenceMismatch::Replaced),
    }
}

fn resolve_fixtures<'a>(
    manifest: &'a LitehtmlConfig,
    fixture_id: Option<&str>,
    suite: Option<&str>,
    all: bool,
) -> Result<Vec<&'a LitehtmlFixture>, DevError> {
    // One selector, not a precedence order: `--all` used to win silently
    // over `--suite` and an ID, so a typo'd narrow run became a full one.
    let selectors =
        usize::from(all) + usize::from(suite.is_some()) + usize::from(fixture_id.is_some());
    if selectors > 1 {
        return Err(DevError::Config(
            "give exactly one of a fixture ID, --suite, or --all".into(),
        ));
    }
    if all {
        Ok(manifest.fixtures.iter().collect())
    } else if let Some(suite) = suite {
        let f = manifest.fixtures_for_suite(suite);
        if f.is_empty() {
            return Err(DevError::Config(format!("no fixtures tagged '{suite}'")));
        }
        Ok(f)
    } else if let Some(id) = fixture_id {
        Ok(vec![resolve_fixture(manifest, id)?])
    } else {
        Err(DevError::Config(
            "specify a fixture ID, --suite, or --all".into(),
        ))
    }
}

fn build_pipeline(
    console: &ConsoleSession,
    lock: &LockGuard,
    build_root: &Path,
) -> Result<PathBuf, DevError> {
    let config = build::BuildConfig::release(None);
    build::cargo_build(console, lock, &config, build_root).map(|artifact| artifact.path)
}

// ---------------------------------------------------------------------------
// Test command
// ---------------------------------------------------------------------------

/// `project_root` is the config dir (fixtures, `.brokkr/`, the visual store);
/// `build_root` is the code tree cargo and git run in. They differ only under
/// the one-level-up layout, where using `project_root` for the build and the
/// commit stamp built and described the wrong tree.
#[allow(clippy::too_many_arguments)]
pub(crate) fn test(
    console: &ConsoleSession,
    lock: &LockGuard,
    project_root: &Path,
    build_root: &Path,
    included_config_files: &[PathBuf],
    litehtml_config: &LitehtmlConfig,
    args: &VisualArgs,
    litehtml: &LitehtmlVisualArgs,
) -> Result<(), DevError> {
    let db = open_db(project_root)?;
    let git_info =
        git::collect_with_config_paths(console, build_root, included_config_files, None)?;
    let fixtures = resolve_fixtures(
        litehtml_config,
        args.fixture.as_deref(),
        litehtml.suite.as_deref(),
        args.all,
    )?;

    // Build the pipeline binary once.
    let binary = build_pipeline(console, lock, build_root)?;

    // Materialize the capture script once if --recapture was requested; it
    // stays in the versioned per-user cache for later runs.
    let recapture_script = if litehtml.recapture {
        Some(CaptureScript::write(console, project_root)?)
    } else {
        None
    };

    let run_id = crate::db::generate_uuid()?;
    let dirty = !git_info.is_clean;

    db.insert_run(&run_id, git_info.commit.as_str(), dirty)?;
    let report_id = db.report_selector(&run_id);

    let dirty_label = if dirty { ", dirty" } else { "" };
    console.litehtml_msg(&format!(
        "MECHANICAL TEST RESULTS  (run {report_id}, commit {}{dirty_label})",
        git_info.commit.short(),
    ));
    console.litehtml_msg("");
    print_table_header(console);

    let mut runner = FixtureRunner {
        console: console.clone(),
        ctx: TestContext {
            binary: &binary,
            config: litehtml_config,
            project_root,
            build_root,
            db: &db,
            run_id: &run_id,
            capture_script: recapture_script.as_ref().map(|s| s.path.as_path()),
        },
        included_config_files,
        git_info: &git_info,
    };
    engine::run(&mut runner, &fixtures)?;

    drop(recapture_script);
    Ok(())
}

/// An unexpected pass is reported but does not fail the run: the render got
/// better, and the only thing wrong is the manifest's stale expectation.
fn print_run_summary(
    console: &ConsoleSession,
    counts: &compare::StatusTally,
) -> Result<(), DevError> {
    engine::print_run_summary(
        counts,
        &SummaryOptions {
            divider_width: 60,
            show_unexpected_passes: true,
            no_baseline_hint: None,
        },
        |message| console.litehtml_msg(message),
    )
}

// ---------------------------------------------------------------------------
// List command
// ---------------------------------------------------------------------------

pub(crate) fn list(
    console: &ConsoleSession,
    project_root: &Path,
    litehtml_config: &LitehtmlConfig,
) -> Result<(), DevError> {
    let db = open_db_read_only(project_root)?;

    console.litehtml_msg(&format!(
        "  {:<25} {:<30} {:<10} {}",
        "ID", "Tags", "Expected", "Approved",
    ));
    console.litehtml_msg(&format!("  {}", "\u{2500}".repeat(75)));

    for fixture in &litehtml_config.fixtures {
        let tags = fixture.tags.join(", ");
        let approved = match db.get_approval(&fixture.id)? {
            Some(a) => format!("{:.1}%", a.pixel_diff_pct),
            None => "\u{2014}".into(),
        };
        console.litehtml_msg(&format!(
            "  {:<25} {:<30} {:<10} {}",
            fixture.id, tags, fixture.expected, approved,
        ));
        if let Some(notes) = fixture.notes.as_deref().filter(|notes| !notes.is_empty()) {
            VisualConsole::Litehtml.note(console, notes);
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Chrome capture script, bundled as a source asset
// ---------------------------------------------------------------------------

pub(crate) const CAPTURE_POLICY: &str = include_str!("capture-policy.json");
const CAPTURE_JS: &str = include_str!("capture.js");
const CAPTURE_PHASE_PREFIX: &str = "brokkr capture phase: ";

fn write_capture_script(console: &ConsoleSession) -> Result<PathBuf, DevError> {
    let dir = runtime_scripts_dir(console)?;
    let script_key = xxhash_rust::xxh3::xxh3_128(CAPTURE_JS.as_bytes());
    let script_path = dir.join(format!("capture-{script_key:032x}.js"));
    write_cached_file(console, &script_path, CAPTURE_JS)?;
    Ok(script_path)
}

/// Capture the Chrome reference at `width` and publish it into the fixture's
/// directory, returning its new id. The capture lands in a staging directory
/// under `.brokkr/` first, so a failed or interrupted capture never touches
/// the published reference; see `reference.rs` for the publication order.
/// The command lock spans capture, rendering and scoring because a second
/// writer could otherwise replace the fixed artifact paths mid-comparison.
fn capture_fixture(
    console: &ConsoleSession,
    fixture: &LitehtmlFixture,
    width: u32,
    project_root: &Path,
    capture_script: &Path,
) -> Result<(String, String), DevError> {
    let fixture_dir = fixture_dir(project_root, &fixture.id);
    std::fs::create_dir_all(&fixture_dir)?;

    console.litehtml_msg(&format!("  capturing {} ({width}px)", fixture.id));

    let fixture_html = project_root.join(&fixture.path);
    if !fixture_html.exists() {
        return Err(DevError::Config("fixture HTML not found".into()));
    }

    let state = crate::clean::layout::ProjectState::new(project_root);
    let staging_root = state.litehtml().capture_staging().to_path_buf();
    let staging = staging_root.join(&fixture.id);
    // Vet the chain before deleting: through a linked `litehtml-capture` the
    // removal would take a same-named directory in another tree.
    state.store_dir(staging.parent().unwrap_or(&staging_root))?;
    match std::fs::remove_dir_all(&staging) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    // Claimed exclusively, so the capture starts in a directory it made.
    std::fs::create_dir(&staging)?;
    let staged = ReferenceFiles::in_dir(&staging);

    let vp_str = width.to_string();
    let layout_limit = compare::MAX_LAYOUT_BYTES.to_string();
    let Some(cache_dir) = capture_script.parent() else {
        return Err(DevError::Internal(
            "capture script has no parent directory".into(),
        ));
    };
    let browser_cache = cache_dir.join("puppeteer");
    let (args, browser_cache) = output::with_absolute_paths(|| -> Result<_, DevError> {
        let args = [
            child_path(capture_script)?,
            child_path(&fixture_html)?,
            child_path(&staged.png)?,
            // capture.js writes chrome.meta.json beside the JSON path it is given.
            child_path(&staged.json)?,
            &vp_str,
            &layout_limit,
        ];
        Ok((args, child_path(&browser_cache)?))
    })?;

    let captured = output::child::run_captured_in_group_with_options(
        console,
        "node",
        &args,
        project_root,
        &[("PUPPETEER_CACHE_DIR", browser_cache)],
        VISUAL_CHILD_DEADLINE,
        output::child::ChildOptions {
            cleanup_group_on_exit: true,
            ..output::child::ChildOptions::DEFAULT
        },
    )?;

    let stderr = String::from_utf8_lossy(&captured.stderr);
    let phase = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(CAPTURE_PHASE_PREFIX))
        .unwrap_or("starting Node");
    // Puppeteer pins a browser build per version. Keep the existing remedy
    // visible even when the error appears before the retained stderr tail.
    if !captured.success()
        && !captured.ending.is_deadline()
        && stderr.contains("Could not find Chrome")
    {
        console.litehtml_msg(
            "  puppeteer's pinned Chrome is not installed (a puppeteer bump changes the pinned build)",
        );
        console.litehtml_msg(&format!(
            "  from {}, run `PUPPETEER_CACHE_DIR=puppeteer pnpm exec puppeteer browsers install chrome`",
            output::path(cache_dir)
        ));
    }
    let diagnostics: String = stderr
        .split_inclusive('\n')
        .filter(|line| !line.starts_with(CAPTURE_PHASE_PREFIX))
        .collect();
    check_child(
        &captured.ending,
        &format!("Chrome capture ({phase})"),
        diagnostics.as_bytes(),
        &captured.stdout,
    )?;
    let tail = diagnostic_tail(diagnostics.as_bytes());

    let reference_id =
        output::with_absolute_paths(|| reference::publish(console, &staging, &fixture_dir, width))
            .map_err(|e| DevError::Verify(format!("Chrome capture for {}: {e}", fixture.id)))?;
    // Publication copies the staged capture. The next capture clears any
    // leftover, so a cleanup failure cannot invalidate the published files.
    drop(std::fs::remove_dir_all(&staging));

    console.litehtml_msg(&format!("    \u{2192} {}", output::path(&fixture_dir)));
    Ok((reference_id, tail))
}

// ---------------------------------------------------------------------------
// Approve command
// ---------------------------------------------------------------------------

/// `build_root` is the code tree whose cleanliness and commit the approval
/// is pinned to; `project_root` holds the visual store. See [`test()`].
pub(crate) fn approve(
    console: &ConsoleSession,
    project_root: &Path,
    build_root: &Path,
    included_config_files: &[PathBuf],
    litehtml_config: &LitehtmlConfig,
    fixtures: &[&LitehtmlFixture],
) -> Result<(), DevError> {
    if fixtures.is_empty() {
        return Ok(());
    }
    let git_info = engine::collect_clean_approval(
        console,
        "litehtml",
        build_root,
        included_config_files,
        None,
    )?;
    let db = open_db(project_root)?;
    let mut approvals = Vec::with_capacity(fixtures.len());
    for fixture in fixtures {
        approvals.push(prepare_approval(
            project_root,
            build_root,
            &db,
            git_info.commit.as_str(),
            litehtml_config,
            fixture,
        )?);
    }

    if git::head(console, build_root, git::ReadDeadline::Standard)? != git_info.commit {
        return Err(DevError::Verify(
            "the checkout moved while preparing litehtml approvals; retry approval".into(),
        ));
    }
    db.set_approvals(git_info.commit.as_str(), &approvals)?;
    for approval in approvals {
        let id = approval.subject_id;
        let pixel_pct = approval.pixel_diff_pct;
        let element_pct = format_pct(approval.element_match_pct, 0);
        let width = recorded_width(approval.viewport_width);
        console.litehtml_msg(&format!(
            "approved '{id}' at pixel={pixel_pct:.1}%, elements={element_pct}, {width}px (commit {})",
            git_info.commit.short(),
        ));
    }
    Ok(())
}

fn prepare_approval(
    project_root: &Path,
    build_root: &Path,
    db: &MechanicalDb,
    commit: &str,
    config: &LitehtmlConfig,
    fixture: &LitehtmlFixture,
) -> Result<Approval, DevError> {
    let result = db.latest_result_for_fixture(&fixture.id)?.ok_or_else(|| {
        DevError::Verify(format!(
            "no test results for fixture '{}' \u{2014} run `brokkr visual {}` first",
            fixture.id, fixture.id,
        ))
    })?;

    // Both scores or nothing. An error row is never an approval candidate,
    // and a missing element score would disable the element ratchet for good.
    let (pixel_pct, element_pct) = approval_scores(&fixture.id, &result)?;
    let run = db.run_summary(&result.run_id)?;
    engine::validate_approval_origin("litehtml", &result.run_id, run.as_ref(), commit)?;
    let width = fixture.resolved_viewport_width(config);
    let fixture_dir = fixture_dir(project_root, &fixture.id);
    let current = reference::inspect(&fixture_dir, width).map_err(|e| {
        DevError::Verify(format!(
            "cannot read the Chrome reference for fixture '{id}': {e} - restore it and approve \
             again, or run `brokkr visual {id} --recapture` and approve that",
            id = fixture.id
        ))
    })?;
    approval_comparison(&fixture.id, &result, width, &current)?;

    // A missing digest preserves approval of stored results. Old rows and
    // new rows with unverifiable samples share that value. Enforcing
    // receipts for future runs needs a distinct producer record.
    let input_digest = match result.input_digest {
        None => None,
        Some(recorded) => {
            let current_inputs = inputs::fingerprint(project_root, build_root, config, fixture);
            if current_inputs.as_ref() != Some(&recorded) {
                return Err(DevError::Verify(format!(
                    "latest result for fixture '{id}' was scored against different render \
                     inputs. Rerun `brokkr visual {id}` with readable regular input files \
                     before approval",
                    id = fixture.id,
                )));
            }
            Some(recorded)
        }
    };
    Ok(Approval {
        subject_id: fixture.id.clone(),
        pixel_diff_pct: pixel_pct,
        element_match_pct: Some(element_pct),
        viewport_width: Some(width),
        input_digest,
    })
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
    if !engine::print_report_header(&report, |message| console.litehtml_msg(message)) {
        return Ok(());
    }
    print_table_header(console);

    for row in &report.results {
        let px = format_pct(row.pixel_diff_pct, 1);
        let el = format_pct(row.element_match_pct, 0);
        console.litehtml_msg(&format!(
            "  {:<25} {:<9} {:<11} {}",
            row.subject_id, px, el, row.status,
        ));
        if row.pixel_diff_pct.is_some() {
            let width = recorded_width(row.viewport_width);
            let reference = row.reference_id.as_deref().unwrap_or("unrecorded");
            console.litehtml_msg(&format!("    {width}px, reference {reference}"));
        }
        if let Some(failure) = &row.failure {
            VisualConsole::Litehtml.failure(console, &row.subject_id, failure);
        }
        if let Some(stderr) = &row.capture_stderr {
            VisualConsole::Litehtml.note(console, &format!("Chrome capture stderr:\n{stderr}"));
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Status command
// ---------------------------------------------------------------------------

pub(crate) fn status(
    console: &ConsoleSession,
    project_root: &Path,
    litehtml_config: &LitehtmlConfig,
) -> Result<(), DevError> {
    let db = open_db_read_only(project_root)?;
    let approvals = db.all_approvals()?;
    let fixtures_root = project_root.join("fixtures");

    console.litehtml_msg(&format!(
        "  {:<25} {:<11} {:<11} {:<9} {}",
        "Fixture", "Approved", "Last Run", "Delta", "Status",
    ));
    console.litehtml_msg(&format!("  {}", "\u{2500}".repeat(70)));

    let policy = litehtml_config.comparison_policy();
    for fixture in &litehtml_config.fixtures {
        let width = fixture.resolved_viewport_width(litehtml_config);
        print_fixture_status(
            console,
            fixture,
            width,
            policy.regression_tolerance,
            &approvals,
            &db,
            &fixtures_root,
        )?;
    }

    Ok(())
}

/// A delta needs the approval, the latest result and the configuration to
/// agree on the width; anything measured at another width is shown with its
/// width and never compared, since a config edit alone does not make an old
/// result describe the current comparison. Likewise a scored result is STALE
/// unless it was scored against the Chrome reference published now, by the
/// same rule `approve` refuses on.
fn print_fixture_status(
    console: &ConsoleSession,
    fixture: &LitehtmlFixture,
    width: u32,
    regression_tolerance: f64,
    approvals: &[super::db::Approval],
    db: &MechanicalDb,
    fixtures_root: &Path,
) -> Result<(), DevError> {
    let approval = approvals.iter().find(|a| a.subject_id == fixture.id);
    let latest = db.latest_result_for_fixture(&fixture.id)?;
    let approved_width = approval.map(|a| recorded_width(a.viewport_width));
    // An ERROR row scored nothing and records no width, so it is never stale:
    // it is the current state at whatever width the run attempted.
    let latest_width = latest
        .as_ref()
        .filter(|row| row.status != compare::Status::Error)
        .map(|row| recorded_width(row.viewport_width));

    let approved_str = match (approval, approved_width) {
        (Some(a), Some(w)) if w != width => format!("{:.1}% {w}px", a.pixel_diff_pct),
        (Some(a), _) => format!("{:.1}%", a.pixel_diff_pct),
        _ => "\u{2014}".into(),
    };
    let applicable_approval = approval.filter(|_| approved_width == Some(width));

    // A scored row at this width is current only against the reference it was
    // scored against, by the rule `approve` applies.
    let reference_stale = match (latest.as_ref(), latest_width) {
        (Some(row), Some(measured)) if measured == width => {
            let id = &fixture.id;
            match reference::inspect(&fixtures_root.join(id), width) {
                Err(e) => Some(format!(
                    " (could not read the published reference: {e} - resolve it, then rerun)"
                )),
                Ok(current) => reference_mismatch(row, &current).map(|mismatch| match mismatch {
                    ReferenceMismatch::Unrecorded => {
                        " (last run records no reference id - rerun)".to_owned()
                    }
                    ReferenceMismatch::Replaced => {
                        " (reference replaced since the last run - rerun)".to_owned()
                    }
                    ReferenceMismatch::Unusable(reason) => format!(
                        " (reference not usable: {reason} - restore it, or rerun with \
                         --recapture)"
                    ),
                }),
            }
        }
        _ => None,
    };

    let element_delta = latest
        .as_ref()
        .and_then(|row| row.element_match_pct)
        .zip(applicable_approval.and_then(|entry| entry.element_match_pct))
        .map(|(current, approved)| current - approved);

    let columns = match (latest_width, reference_stale) {
        (Some(measured), _) if measured != width => StatusColumns::stale(format!(
            " (last run at {measured}px, fixture renders at {width}px - rerun)"
        )),
        (_, Some(annotation)) => StatusColumns::stale(annotation),
        _ => compare::status_columns(
            latest.as_ref().map(|row| row.status),
            latest.as_ref().and_then(|row| row.pixel_diff_pct),
            applicable_approval.map(|entry| entry.pixel_diff_pct),
            element_delta,
            true,
            regression_tolerance,
        ),
    };
    console.litehtml_msg(&engine::format_status_row(
        &fixture.id,
        &approved_str,
        &columns.pixel,
        &columns.delta,
        &columns.status,
        &columns.annotation,
    ));

    Ok(())
}

// ---------------------------------------------------------------------------
// Script infrastructure
// ---------------------------------------------------------------------------

pub(crate) const PREPARE_POLICY: &str = include_str!("../../scripts/litehtml-prepare/prepare-policy.json");
const PREPARE_JS: &str = include_str!("../../scripts/litehtml-prepare/prepare.js");
const PREPARE_PACKAGE_JSON: &str = include_str!("../../scripts/litehtml-prepare/package.json");
const PREPARE_PNPM_LOCK: &str = include_str!("../../scripts/litehtml-prepare/pnpm-lock.yaml");

/// `$XDG_CACHE_HOME/brokkr/litehtml-prepare`: one subdirectory per bundled
/// script version. Regenerable - a swept cache costs one reinstall.
fn script_cache_root() -> Result<PathBuf, DevError> {
    user_dirs::litehtml_scripts_dir().ok_or_else(|| {
        DevError::Config("cannot resolve an XDG cache directory for litehtml scripts".into())
    })
}

/// The cache key of the scripts this binary carries.
fn script_cache_key() -> String {
    let cache_material =
        format!("{PREPARE_PACKAGE_JSON}\0{PREPARE_PNPM_LOCK}\0{PREPARE_JS}\0{CAPTURE_JS}\0{PREPARE_POLICY}\0{CAPTURE_POLICY}");
    format!(
        "{:032x}",
        xxhash_rust::xxh3::xxh3_128(cache_material.as_bytes())
    )
}

/// Cache directories left by other brokkr builds' scripts, for `brokkr
/// clean`. Only 32-hex-digit names are candidates (the names this module
/// constructs); anything else under the root is not ours to remove. A
/// listing failure goes to the caller's `scan`, which reports it.
pub(crate) fn stale_script_cache_dirs(scan: &mut crate::maintenance::ScanErrors) -> Vec<PathBuf> {
    let Ok(root) = script_cache_root() else {
        return Vec::new();
    };
    let Some(entries) = scan.read_dir(&root, &root) else {
        return Vec::new();
    };
    let current = script_cache_key();
    let mut stale = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                scan.entry(&root, error);
                continue;
            }
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let ours = name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit());
        if !ours || name == current {
            continue;
        }
        // Follow a symlink, as the cache's earlier eligibility check did.
        let path = entry.path();
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => stale.push(path),
            Ok(_) => {}
            Err(error) => scan.entry(&path, error),
        }
    }
    stale
}

/// Private script/dependency cache keyed by the bundled package, lockfile,
/// and script contents. An installed brokkr binary therefore carries its
/// Node entry points instead of reaching back into its source checkout.
fn runtime_scripts_dir(console: &ConsoleSession) -> Result<PathBuf, DevError> {
    let dir = script_cache_root()?.join(script_cache_key());
    child_path(&dir)?;
    std::fs::create_dir_all(&dir)?;
    write_cached_file(console, &dir.join("package.json"), PREPARE_PACKAGE_JSON)?;
    write_cached_file(console, &dir.join("pnpm-lock.yaml"), PREPARE_PNPM_LOCK)?;
    write_cached_file(console, &dir.join("prepare.js"), PREPARE_JS)?;
    write_cached_file(console, &dir.join("prepare-policy.json"), PREPARE_POLICY)?;
    write_cached_file(console, &dir.join("capture-policy.json"), CAPTURE_POLICY)?;
    Ok(dir)
}

fn write_cached_file(
    console: &ConsoleSession,
    path: &Path,
    contents: &str,
) -> Result<(), DevError> {
    // The cache owns its leaves: compare without following a link or waiting
    // on a FIFO, read no more than the expected bytes, and replace whatever
    // entry differs rather than its target. A directory there fails the rename.
    let limit = contents.len() as u64;
    let current = crate::fs_probe::read_regular(path, crate::fs_probe::LeafSymlinks::Reject, limit);
    if current.is_ok_and(|old| old.as_deref() == Some(contents.as_bytes())) {
        return Ok(());
    }
    crate::atomic_write::replace_no_follow(console, path, contents.as_bytes(), None)?;
    Ok(())
}

/// Ensure package dependencies for the bundled litehtml scripts are installed
/// in the per-user cache, then return the prepare path.
fn ensure_litehtml_scripts(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<PathBuf, DevError> {
    let dir = runtime_scripts_dir(console)?;
    let script = dir.join("prepare.js");
    let node_modules = dir.join("node_modules");
    let ready = dir.join(".pnpm-deps-ready");
    let installed = || ready.is_file() && node_modules.is_dir();
    if installed() {
        return Ok(script);
    }

    // The cache is per user, not per project, so two brokkr runs in different
    // trees can reach here at once. An exclusive lock on a file in the
    // version's own dir serialises the install; the loser re-checks and finds
    // it done. Released when `install_lock` drops.
    let install_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".install.lock"))?;
    install_lock.lock()?;
    if installed() {
        return Ok(script);
    }

    console.litehtml_msg("installing litehtml script dependencies...");
    let dir_str = child_path(&dir)?;
    let install = output::run_captured_with_env_and_deadline(
        console,
        "pnpm",
        &["install", "--frozen-lockfile", "--dir", dir_str],
        project_root,
        &[("PUPPETEER_SKIP_DOWNLOAD", "true")],
        PNPM_INSTALL_DEADLINE,
        None,
        crate::shutdown::ChildIsolation::Inherit,
    );
    let install = install.and_then(|run| {
        check_child(
            &run.captured.ending,
            &format!("pnpm install in {}", output::path(&dir)),
            &run.captured.stderr,
            &run.captured.stdout,
        )
    });
    if let Err(error) = install {
        drop(std::fs::remove_dir_all(&node_modules));
        return Err(error);
    }

    crate::atomic_write::replace(console, &ready, b"ready\n")?;
    drop(install_lock);

    Ok(script)
}

/// Install Puppeteer's pinned Chrome build into this version of the script
/// cache. Preparation uses the same package cache without downloading Chrome.
fn ensure_pinned_chrome(console: &ConsoleSession, project_root: &Path) -> Result<(), DevError> {
    let dir = runtime_scripts_dir(console)?;
    ensure_litehtml_scripts(console, project_root)?;

    let browser_cache = dir.join("puppeteer");
    let ready = dir.join(".puppeteer-browser-ready");
    let installed = || ready.is_file() && browser_cache.is_dir();
    if installed() {
        return Ok(());
    }

    let install_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".browser-install.lock"))?;
    install_lock.lock()?;
    if installed() {
        return Ok(());
    }

    console.litehtml_msg("installing Puppeteer's pinned Chrome build...");
    let dir_str = child_path(&dir)?;
    let browser_cache_str = child_path(&browser_cache)?;
    let browser = output::run_captured_with_env_and_deadline(
        console,
        "pnpm",
        &[
            "--dir",
            dir_str,
            "exec",
            "puppeteer",
            "browsers",
            "install",
            "chrome",
        ],
        project_root,
        &[("PUPPETEER_CACHE_DIR", browser_cache_str)],
        PUPPETEER_INSTALL_DEADLINE,
        None,
        crate::shutdown::ChildIsolation::Inherit,
    )?;
    check_child(
        &browser.captured.ending,
        &format!("Puppeteer's Chrome install in {}", output::path(&dir)),
        &browser.captured.stderr,
        &browser.captured.stdout,
    )?;
    crate::atomic_write::replace(console, &ready, b"ready\n")?;
    drop(install_lock);

    Ok(())
}

// ---------------------------------------------------------------------------
// Prepare command
// ---------------------------------------------------------------------------

/// Check the path before setup. Node opens it later and handles stream inputs.
fn check_script_input(path: &Path, label: &str) -> Result<(), DevError> {
    let shown = output::path(path);
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {
            Err(DevError::Config(format!("{label} is a directory: {shown}")))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(DevError::Config(format!("{label} not found: {shown}")))
        }
        Err(error) => Err(DevError::Config(format!(
            "cannot inspect {label} {shown}: {error}"
        ))),
    }
}

pub(crate) fn prepare(
    console: &ConsoleSession,
    project_root: &Path,
    litehtml_config: &LitehtmlConfig,
    input: &str,
    output_path: &str,
) -> Result<(), DevError> {
    let input_path = project_root.join(input);
    check_script_input(&input_path, "input file")?;
    let input_str = child_path(&input_path)?;

    // Prepare embeds fixtures/Ahem.ttf from the directory with brokkr.toml.
    // The sibling litehtml-rs owns renderer font lookup. Its fixture mode uses
    // the renderer's compile-time CARGO_MANIFEST_DIR, which can differ here.
    let ahem_path = project_root.join("fixtures").join("Ahem.ttf");
    check_script_input(&ahem_path, "Ahem font")?;
    let ahem_str = child_path(&ahem_path)?;

    let output_resolved = project_root.join(output_path);
    let output_str = child_path(&output_resolved)?;

    let state = crate::clean::layout::ProjectState::new(project_root);
    let cache_dir = state.litehtml().prepare_cache().to_path_buf();
    let cache_str = child_path(&cache_dir)?;
    let script = ensure_litehtml_scripts(console, project_root)?;
    state.store_dir(&cache_dir)?;

    let ratio_str = litehtml_config
        .effective_fallback_aspect_ratio()
        .to_string();

    let args = vec![
        child_path(&script)?,
        "prepare",
        input_str,
        output_str,
        "--cache-dir",
        cache_str,
        "--ahem-font",
        ahem_str,
        "--fallback-aspect-ratio",
        &ratio_str,
    ];

    console.litehtml_msg(&format!("preparing {input}"));

    let captured = output::child::run_captured_in_group(
        console,
        "node",
        &args,
        project_root,
        &[],
        PREPARE_DEADLINE,
    )?;

    // Print warnings from stderr.
    let stderr = String::from_utf8_lossy(&captured.stderr);
    for line in stderr.lines() {
        if !line.is_empty() {
            console.litehtml_msg(&format!("  {line}"));
        }
    }

    if captured.ending.is_deadline() {
        return captured.check_success(&format!("prepare for {input}"));
    }
    if !captured.success() {
        return Err(DevError::Verify(format!("prepare failed for {input}",)));
    }

    console.litehtml_msg(&format!("wrote {output_path}"));
    Ok(())
}

// ---------------------------------------------------------------------------
// Extract command
// ---------------------------------------------------------------------------

pub(crate) fn extract(
    console: &ConsoleSession,
    project_root: &Path,
    input: &str,
    selector: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    output_path: &str,
) -> Result<(), DevError> {
    let input_path = project_root.join(input);
    check_script_input(&input_path, "input file")?;
    let input_str = child_path(&input_path)?;

    let output_resolved = project_root.join(output_path);
    let output_str = child_path(&output_resolved)?;
    let script = ensure_litehtml_scripts(console, project_root)?;

    let mut args = vec![child_path(&script)?, "extract", input_str, output_str];

    let label: String;
    if let Some(sel) = selector {
        args.push("--selector");
        args.push(sel);
        label = format!("extracting '{sel}' from {input}");
    } else if let (Some(f), Some(t)) = (from, to) {
        args.push("--from");
        args.push(f);
        args.push("--to");
        args.push(t);
        label = format!("extracting range from {input}");
    } else {
        return Err(DevError::Config("specify --selector or --from/--to".into()));
    }

    console.litehtml_msg(&label);

    let captured = output::child::run_captured_in_group(
        console,
        "node",
        &args,
        project_root,
        &[],
        VISUAL_CHILD_DEADLINE,
    )?;

    let stderr = String::from_utf8_lossy(&captured.stderr);
    for line in stderr.lines() {
        if !line.is_empty() {
            console.litehtml_msg(&format!("  {line}"));
        }
    }

    if captured.ending.is_deadline() {
        return captured.check_success(&format!("extract for {input}"));
    }
    if !captured.success() {
        return Err(DevError::Verify(format!("extract failed for {input}",)));
    }

    console.litehtml_msg(&format!("wrote {output_path}"));
    Ok(())
}

// ---------------------------------------------------------------------------
// Outline command
// ---------------------------------------------------------------------------

pub(crate) fn outline(
    console: &ConsoleSession,
    project_root: &Path,
    input: &str,
    depth: usize,
    full: bool,
    selectors: bool,
) -> Result<(), DevError> {
    let input_path = project_root.join(input);
    check_script_input(&input_path, "input file")?;
    let input_str = child_path(&input_path)?;

    let script = ensure_litehtml_scripts(console, project_root)?;
    let depth_str = depth.to_string();

    let mut args = vec![
        child_path(&script)?,
        "outline",
        input_str,
        "--depth",
        &depth_str,
    ];
    if full {
        args.push("--full");
    }
    if selectors {
        args.push("--selectors");
    }

    let captured = output::child::run_captured_in_group(
        console,
        "node",
        &args,
        project_root,
        &[],
        VISUAL_CHILD_DEADLINE,
    )?;

    if captured.ending.is_deadline() {
        return captured.check_success(&format!("outline for {input}"));
    }

    // The outline owns stdout. Keep the script's line endings and report
    // a failed write, including a broken pipe.
    let stdout = String::from_utf8_lossy(&captured.stdout);
    if !stdout.is_empty() {
        console.write_stdout(&stdout)?;
    }

    let stderr = String::from_utf8_lossy(&captured.stderr);
    for line in stderr.lines() {
        if !line.is_empty() {
            console.litehtml_msg(&format!("  {line}"));
        }
    }

    if !captured.success() {
        return Err(DevError::Verify(format!("outline failed for {input}",)));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp, clippy::panic, clippy::unwrap_used)]

    use super::*;

    fn fixture(id: &str) -> LitehtmlFixture {
        LitehtmlFixture {
            id: id.into(),
            path: format!("fixtures/{id}.html"),
            tags: Vec::new(),
            viewport_width: None,
            mode: None,
            pixel_diff_threshold: None,
            element_match_threshold: None,
            expected: ExpectedOutcome::Pass,
            waive_element_threshold: false,
            notes: None,
        }
    }

    fn config(fixtures: Vec<LitehtmlFixture>) -> LitehtmlConfig {
        LitehtmlConfig {
            viewport_width: 800,
            mode: PipelineMode::Default,
            pixel_diff_threshold: 0.5,
            element_match_threshold: 95.0,
            fallback_aspect_ratio: None,
            regression_tolerance: None,
            pixel_fuzz_percent: None,
            position_tolerance: None,
            size_tolerance: None,
            offender_print_limit: None,
            fixtures,
        }
    }

    fn result(
        status: compare::Status,
        pixel: Option<f64>,
        element: Option<f64>,
    ) -> crate::litehtml::db::ResultRow {
        crate::litehtml::db::ResultRow {
            run_id: "run".into(),
            subject_id: "fixture".into(),
            pixel_diff_pct: pixel,
            element_match_pct: element,
            status,
            viewport_width: Some(800),
            reference_id: Some("reference".into()),
            input_digest: None,
            failure: None,
            capture_stderr: None,
        }
    }

    #[test]
    fn fixture_resolution_prefers_exact_ids_and_rejects_ambiguous_prefixes() {
        let cfg = config(vec![fixture("alpha"), fixture("alphabet"), fixture("beta")]);

        assert_eq!(resolve_fixture(&cfg, "alpha").unwrap().id, "alpha");
        assert_eq!(resolve_fixture(&cfg, "beta").unwrap().id, "beta");
        let error = resolve_fixture(&cfg, "alph").unwrap_err().to_string();
        assert!(error.contains("ambiguous fixture prefix 'alph'"));
        assert!(error.contains("alpha, alphabet"));
    }

    #[test]
    fn approval_requires_a_non_error_result_with_both_scores() {
        let scored = result(compare::Status::Pass, Some(1.5), Some(98.0));
        assert_eq!(approval_scores("fixture", &scored).unwrap(), (1.5, 98.0));

        let error_with_scores = result(compare::Status::Error, Some(0.0), Some(100.0));
        assert!(approval_scores("fixture", &error_with_scores).is_err());

        let missing_element = result(compare::Status::Pass, Some(1.5), None);
        assert!(approval_scores("fixture", &missing_element).is_err());
    }

    /// The pipeline is always told the width, so it renders the comparison
    /// the Chrome reference was captured for.
    #[test]
    fn pipeline_argv_carries_the_resolved_width() {
        let mut narrow = fixture("narrow");
        narrow.viewport_width = Some(720);
        let cfg = config(vec![narrow.clone(), fixture("plain")]);

        let args = pipeline_args(
            "a.html",
            "out",
            narrow.resolved_viewport_width(&cfg),
            PipelineMode::Ahem,
        );
        assert_eq!(
            args,
            [
                "a.html",
                "--output-dir",
                "out",
                "--width",
                "720",
                "--fixture"
            ]
        );
        let args = pipeline_args(
            "b.html",
            "out",
            cfg.fixtures[1].resolved_viewport_width(&cfg),
            PipelineMode::Default,
        );
        assert_eq!(args, ["b.html", "--output-dir", "out", "--width", "800"]);
    }

    #[test]
    fn approval_needs_the_current_width_and_the_published_reference() {
        let scored = result(compare::Status::Pass, Some(1.5), Some(98.0));
        let current = Inspection::Usable {
            reference_id: "reference".into(),
        };
        assert!(approval_comparison("f", &scored, 800, &current).is_ok());

        let error = approval_comparison("f", &scored, 720, &current).unwrap_err();
        assert!(error.to_string().contains("measured at 800px"), "{error}");

        let replaced = Inspection::Usable {
            reference_id: "other".into(),
        };
        let error = approval_comparison("f", &scored, 800, &replaced).unwrap_err();
        assert!(error.to_string().contains("was replaced"), "{error}");
        assert!(approval_comparison("f", &scored, 800, &Inspection::Unidentified).is_err());
        assert!(
            approval_comparison("f", &scored, 800, &Inspection::Unusable("gone".into())).is_err()
        );

        let mut legacy = result(compare::Status::Pass, Some(1.5), Some(98.0));
        legacy.viewport_width = None;
        legacy.reference_id = None;
        let error = approval_comparison("f", &legacy, 800, &current).unwrap_err();
        assert!(error.to_string().contains("does not record"), "{error}");
    }

    #[test]
    fn a_result_is_current_only_against_the_reference_it_was_scored_against() {
        let scored = result(compare::Status::Pass, Some(1.5), Some(98.0));
        let usable = |id: &str| Inspection::Usable {
            reference_id: id.into(),
        };
        assert_eq!(reference_mismatch(&scored, &usable("reference")), None);
        // An interrupted --recapture published a new reference without
        // scoring against it: the old pass is no longer the comparison.
        assert_eq!(
            reference_mismatch(&scored, &usable("other")),
            Some(ReferenceMismatch::Replaced)
        );
        assert_eq!(
            reference_mismatch(&scored, &Inspection::Unidentified),
            Some(ReferenceMismatch::Replaced)
        );
        assert_eq!(
            reference_mismatch(&scored, &Inspection::Unusable("gone".into())),
            Some(ReferenceMismatch::Unusable("gone".into()))
        );

        let mut legacy = result(compare::Status::Pass, Some(1.5), Some(98.0));
        legacy.reference_id = None;
        assert_eq!(
            reference_mismatch(&legacy, &Inspection::Unidentified),
            Some(ReferenceMismatch::Unrecorded)
        );
        // An unusable reference names the recovery that works with an
        // approval present, whatever the row recorded.
        assert_eq!(
            reference_mismatch(&legacy, &Inspection::Unusable("gone".into())),
            Some(ReferenceMismatch::Unusable("gone".into()))
        );
    }

    #[test]
    fn scoring_errors_clear_previous_offenders() {
        let console = &crate::output::ConsoleSession::new();
        const VALID_LAYOUT: &str = r#"[{"path":"html","x":0,"y":0,"w":1,"h":1}]"#;

        let project_root = crate::test_scratch::scratch("litehtml_cmd", "scoring_errors");
        let cfg = config(vec![fixture("sample")]);
        let fixture = &cfg.fixtures[0];
        let fixture_dir = project_root.join("fixtures").join(&fixture.id);
        std::fs::create_dir_all(&fixture_dir).unwrap();
        let reference = ReferenceFiles::in_dir(&fixture_dir);
        std::fs::write(&reference.json, VALID_LAYOUT).unwrap();
        let mut encoder = png::Encoder::new(std::fs::File::create(&reference.png).unwrap(), 1, 1);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0, 0, 0]).unwrap();
        writer.finish().unwrap();

        let db = open_db(&project_root).unwrap();
        let pipeline_png = fixture_dir.join("pipeline.png");
        let offenders = fixture_dir.join(OFFENDERS_FILE);
        for (run_id, valid_png, layout) in [("pixel", false, VALID_LAYOUT), ("element", true, "{")]
        {
            if valid_png {
                std::fs::copy(&reference.png, &pipeline_png).unwrap();
            } else {
                std::fs::write(&pipeline_png, "invalid PNG").unwrap();
            }
            std::fs::write(fixture_dir.join("pipeline.json"), layout).unwrap();
            std::fs::write(&offenders, "previous run's offenders\n").unwrap();

            db.insert_run(run_id, "abc", false).unwrap();
            let ctx = TestContext {
                binary: Path::new("unused"),
                config: &cfg,
                project_root: &project_root,
                build_root: &project_root,
                db: &db,
                run_id,
                capture_script: None,
            };
            let stamp = ReferenceStamp {
                viewport_width: 800,
                reference_id: "reference",
                input_digest: None,
            };
            let outcome = score_fixture(console, &ctx, fixture, &fixture_dir, stamp).unwrap();
            assert_eq!(outcome.status, compare::Status::Error, "{run_id}");
            assert_eq!(
                fixture_dir.join("diff.png").is_file(),
                valid_png,
                "{run_id}"
            );
            assert_eq!(
                std::fs::symlink_metadata(&offenders).unwrap_err().kind(),
                std::io::ErrorKind::NotFound,
                "{run_id}"
            );
            let rows = db.run_results(run_id).unwrap();
            assert_eq!(rows.len(), 1, "{run_id}");
            assert_eq!(rows[0].status, compare::Status::Error, "{run_id}");
        }
    }

    #[test]
    fn offender_display_limit_is_injectable() {
        let offenders = [
            compare::Offender {
                path: "html>body[0]>a[0]".into(),
                kind: compare::OffenderKind::Geometry(compare::GeometryDeltas {
                    dx: 3.0,
                    dy: 0.0,
                    dw: 0.0,
                    dh: 0.0,
                }),
            },
            compare::Offender {
                path: "html>body[0]>b[0]".into(),
                kind: compare::OffenderKind::Geometry(compare::GeometryDeltas {
                    dx: 0.0,
                    dy: 4.0,
                    dw: 0.0,
                    dh: 0.0,
                }),
            },
        ];

        let lines = offender_messages(Path::new("fixtures/sample"), &offenders, 1);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("html>body[0]>a[0]"));
        assert!(lines[1].contains("... and 1 more (fixtures/sample/offenders.txt)"));
    }
}
