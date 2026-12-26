//! Comparison logic for litehtml visual reference testing.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
// Both visual subjects use the shared status thresholds and column formatter;
// keep project tests on this surface rather than growing adapter-local copies.
pub(crate) use crate::visual::compare::compare_pixels;
pub(crate) use crate::visual::status::{
    ApprovedScores, ComparisonThresholds, Status, StatusInput, StatusTally, determine_status,
    status_columns,
};

pub(crate) struct ElementMatchResult {
    pub(crate) match_pct: f64,
    total_elements: usize,
    #[cfg(test)]
    pub(crate) passing_elements: usize,
    /// Missing boxes and geometry mismatches, sorted worst first.
    pub(crate) offenders: Vec<Offender>,
}

pub(crate) struct Offender {
    pub(crate) path: String,
    pub(crate) kind: OffenderKind,
}

pub(crate) enum OffenderKind {
    MissingFromPipeline,
    MissingFromReference,
    Geometry(GeometryDeltas),
}

impl Offender {
    fn max_delta(&self) -> f64 {
        match &self.kind {
            OffenderKind::Geometry(d) => d.dx.abs().max(d.dy.abs()).max(d.dw.abs()).max(d.dh.abs()),
            OffenderKind::MissingFromPipeline | OffenderKind::MissingFromReference => f64::INFINITY,
        }
    }

    #[cfg(test)]
    fn geometry(&self) -> &GeometryDeltas {
        match &self.kind {
            OffenderKind::Geometry(d) => d,
            _ => panic!("expected a geometry offender"),
        }
    }
}

// ---------------------------------------------------------------------------
// Element comparison
// ---------------------------------------------------------------------------

/// Geometry policy used by the scorer. The position and size tolerances come
/// from `[litehtml]` (`position_tolerance`, `size_tolerance`); the
/// zero-height cut is fixed by the reference dump format.
#[derive(Clone, Copy)]
pub(crate) struct ElementComparisonPolicy {
    position_tolerance: f64,
    size_tolerance: f64,
    zero_height_threshold: f64,
}

/// Below Chrome's 0.1px dump quantum: "the reference says this element has
/// no height at all". A property of the dump, not a tolerance, so it is not
/// configurable.
const ZERO_HEIGHT_THRESHOLD: f64 = 0.05;

// Both path indexes and the sorted offender list scale with the input.
// Bound the two encoded dumps before either can grow those allocations.
// Keep the full ranking for offenders.txt, including ties broken by path.
pub(super) const MAX_LAYOUT_BYTES: u64 = 32 * 1024 * 1024;

impl ElementComparisonPolicy {
    pub(crate) fn from_config(
        config: &crate::config::project_config::litehtml::LitehtmlConfig,
    ) -> Self {
        Self {
            position_tolerance: config.effective_position_tolerance(),
            size_tolerance: config.effective_size_tolerance(),
            zero_height_threshold: ZERO_HEIGHT_THRESHOLD,
        }
    }
}

#[cfg(test)]
pub(super) const DEFAULT_ELEMENT_POLICY: ElementComparisonPolicy = ElementComparisonPolicy {
    position_tolerance: crate::config::project_config::litehtml::DEFAULT_POSITION_TOLERANCE,
    size_tolerance: crate::config::project_config::litehtml::DEFAULT_SIZE_TOLERANCE,
    zero_height_threshold: ZERO_HEIGHT_THRESHOLD,
};

#[derive(serde::Deserialize)]
struct LayoutElement {
    path: String,
    tag: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// Whether `path` is `head` or sits under it. Matches whole path segments:
/// a substring probe for `head[` also matched every `thead[N]`, silently
/// dropping whole table-header subtrees from scoring.
fn is_head_path(path: &str) -> bool {
    path.split('>')
        .any(|seg| seg == "head" || seg.starts_with("head["))
}

/// The element's tag: the dumped `tag` when present, else derived from
/// the path's leaf segment (`html>body[0]>span[2]` -> `span`).
fn leaf_tag(el: &LayoutElement) -> &str {
    if let Some(tag) = el.tag.as_deref() {
        return tag;
    }

    let leaf = el
        .path
        .rsplit_once('>')
        .map_or(el.path.as_str(), |(_, leaf)| leaf);
    leaf.split_once('[').map_or(leaf, |(tag, _)| tag)
}

/// Chrome emits `br` boxes; the pipeline folds line breaks into
/// rich-text leaves and never will emit them. Without this filter every
/// `br` lands in the chrome-only bucket and drags the score down for a
/// divergence that is pure convention.
fn is_br(el: &LayoutElement) -> bool {
    leaf_tag(el) == "br"
}

/// CSS-inline tags the pipeline folds into rich-text leaves when they
/// are plain inline. Mirror of litehtml-rs `is_inline_tag`
/// (src/style.rs) - keep in sync. `INLINE_ELEMENTS` in
/// `scripts/litehtml-prepare/prepare.js` must be a superset of this list.
///
/// Chrome emits boxes for visible inline elements. A Chrome-only path on
/// this list can be a rich-text fold. Matched boxes keep their geometry
/// comparison, including display:inline-block.
const INLINE_TAGS: &[&str] = &[
    "span", "a", "strong", "em", "b", "i", "u", "small", "big", "sub", "sup", "code", "kbd",
    "samp", "var", "cite", "abbr", "mark", "del", "ins", "s", "q", "dfn", "ruby", "rt", "rp",
    "bdi", "bdo", "wbr", "time", "data", "output", "font",
];

fn is_inline_tag(tag: &str) -> bool {
    INLINE_TAGS.contains(&tag)
}

pub(crate) fn compare_elements(
    pipeline_json: &Path,
    reference_json: &[u8],
    policy: ElementComparisonPolicy,
) -> Result<ElementMatchResult, DevError> {
    let pipeline_elems = read_layout(pipeline_json)?;
    let reference_elems = read_reference_layout(reference_json)?;
    let result = compare_element_sets_with_policy(&pipeline_elems, &reference_elems, policy)?;
    if result.total_elements == 0 {
        return Err(DevError::Verify("no layout boxes to score".into()));
    }
    Ok(result)
}

pub(super) fn validate_reference_layout(file: &[u8], path: &Path) -> Result<(), DevError> {
    let elements = read_layout_file(file, file.len() as u64, path)?;
    if !elements
        .iter()
        .any(|e| !is_head_path(&e.path) && !is_br(e) && e.h.abs() >= ZERO_HEIGHT_THRESHOLD)
    {
        return Err(DevError::Verify(format!(
            "{} contains no scorable reference boxes",
            crate::output::path(path)
        )));
    }
    Ok(())
}

fn read_reference_layout(bytes: &[u8]) -> Result<Vec<LayoutElement>, DevError> {
    read_layout_file(bytes, bytes.len() as u64, Path::new("chrome.json"))
}

fn read_layout(path: &Path) -> Result<Vec<LayoutElement>, DevError> {
    let (file, metadata) = open_regular(path, LeafSymlinks::Follow)
        .map_err(|e| DevError::Verify(format!("cannot read {}: {e}", crate::output::path(path))))?
        .ok_or_else(|| {
            DevError::Verify(format!(
                "expected a regular layout file at {}",
                crate::output::path(path)
            ))
        })?;
    read_layout_file(file, metadata.len(), path)
}

fn read_layout_file(
    file: impl Read,
    bytes: u64,
    path: &Path,
) -> Result<Vec<LayoutElement>, DevError> {
    let size_error = || {
        DevError::Verify(format!(
            "layout {} exceeds the {MAX_LAYOUT_BYTES}-byte file limit",
            crate::output::path(path)
        ))
    };
    if bytes > MAX_LAYOUT_BYTES {
        return Err(size_error());
    }
    // Also bound a file that grows after the metadata read. The extra byte
    // distinguishes an exact-limit file from a prefix of a larger file.
    let mut reader = std::io::BufReader::new(file.take(MAX_LAYOUT_BYTES + 1));
    let elements = serde_json::from_reader::<_, Vec<LayoutElement>>(&mut reader);
    if reader.get_ref().limit() == 0 {
        return Err(size_error());
    }
    let elements = elements.map_err(|e| {
        DevError::Verify(format!("invalid layout {}: {e}", crate::output::path(path)))
    })?;
    let mut paths = HashSet::new();
    for element in &elements {
        crate::visual::engine::check_stop()?;
        if element.path.is_empty() || !paths.insert(element.path.as_str()) {
            return Err(DevError::Verify(format!(
                "{} has an empty or duplicate layout path: {:?}",
                crate::output::path(path),
                element.path
            )));
        }
    }
    Ok(elements)
}

/// The comparison core at the default policy, for tests that feed
/// synthetic element sets directly.
#[cfg(test)]
#[allow(clippy::expect_used)]
fn compare_element_sets(
    pipeline_elems: &[LayoutElement],
    reference_elems: &[LayoutElement],
) -> ElementMatchResult {
    compare_element_sets_with_policy(pipeline_elems, reference_elems, DEFAULT_ELEMENT_POLICY)
        .expect("score")
}

/// The comparison core, split from the file I/O.
fn compare_element_sets_with_policy(
    pipeline_elems: &[LayoutElement],
    reference_elems: &[LayoutElement],
    policy: ElementComparisonPolicy,
) -> Result<ElementMatchResult, DevError> {
    let pipeline_by_path: HashMap<&str, &LayoutElement> = pipeline_elems
        .iter()
        .filter(|e| !is_head_path(&e.path) && !is_br(e))
        .map(|e| (e.path.as_str(), e))
        .collect();

    let reference_by_path: HashMap<&str, &LayoutElement> = reference_elems
        .iter()
        .filter(|e| !is_head_path(&e.path) && !is_br(e))
        .map(|e| (e.path.as_str(), e))
        .collect();

    let mut scored = 0usize;
    let mut passing = 0usize;
    let mut offenders: Vec<Offender> = Vec::new();

    for (path, ref_el) in &reference_by_path {
        crate::visual::engine::check_stop()?;
        // Zero-height reference elements (empty tbody/tr) differ only in
        // an invisible convention: Chrome reports container width at
        // h=0, the pipeline reports 0x0. Skip them from scoring; they
        // stay in the map so they can still anchor a child's frame.
        if ref_el.h.abs() < policy.zero_height_threshold {
            continue;
        }

        let Some(pipe_el) = pipeline_by_path.get(path) else {
            // The dumps lack the computed display style. Use the tag as
            // a proxy for a possible rich-text fold on the Chrome side.
            if !is_inline_tag(leaf_tag(ref_el)) {
                scored += 1;
                offenders.push(Offender {
                    path: (*path).to_owned(),
                    kind: OffenderKind::MissingFromPipeline,
                });
            }
            continue;
        };
        scored += 1;

        let d = geometry_deltas(ref_el, pipe_el, &reference_by_path, &pipeline_by_path);
        if d.within_tolerance(policy, ref_el, pipe_el) {
            passing += 1;
        } else {
            offenders.push(Offender {
                path: (*path).to_owned(),
                kind: OffenderKind::Geometry(d),
            });
        }
    }

    // The pipeline emitted these boxes, so rich-text folding cannot explain
    // a missing path in Chrome's dump.
    for (path, pipe_el) in &pipeline_by_path {
        crate::visual::engine::check_stop()?;
        if !reference_by_path.contains_key(path) && pipe_el.h.abs() >= policy.zero_height_threshold
        {
            scored += 1;
            offenders.push(Offender {
                path: (*path).to_owned(),
                kind: OffenderKind::MissingFromReference,
            });
        }
    }

    // The full order is written to offenders.txt. Each path occurs once
    // across the two indexes, so the path tie-break needs no stable sort.
    offenders.sort_unstable_by(|a, b| {
        b.max_delta()
            .total_cmp(&a.max_delta())
            .then_with(|| a.path.cmp(&b.path))
    });

    #[allow(clippy::cast_precision_loss)]
    let match_pct = (passing as f64 * 100.0) / scored.max(1) as f64;

    Ok(ElementMatchResult {
        match_pct,
        total_elements: scored,
        #[cfg(test)]
        passing_elements: passing,
        offenders,
    })
}

pub(crate) struct GeometryDeltas {
    pub(crate) dx: f64,
    pub(crate) dy: f64,
    pub(crate) dw: f64,
    pub(crate) dh: f64,
}

impl GeometryDeltas {
    fn within_tolerance(
        &self,
        policy: ElementComparisonPolicy,
        reference: &LayoutElement,
        pipeline: &LayoutElement,
    ) -> bool {
        use crate::visual::status::exceeds;

        let within =
            |delta: f64, limit, a: f64, b: f64| !exceeds(delta.abs(), limit, a.abs().max(b.abs()));
        within(self.dx, policy.position_tolerance, reference.x, pipeline.x)
            && within(self.dy, policy.position_tolerance, reference.y, pipeline.y)
            && within(self.dw, policy.size_tolerance, reference.w, pipeline.w)
            && within(self.dh, policy.size_tolerance, reference.h, pipeline.h)
    }
}

/// Position deltas are parent-relative when the parent resolves on BOTH
/// sides: cumulative document drift (integer-vs-fractional line-height
/// rounding accumulates ~6px per 10,000px email) cancels out, and the
/// 2px tolerance means "this element sits wrong inside its parent", not
/// "everything below the drift point is wrong". Roots and elements whose
/// parent is missing from either map fall back to absolute coordinates.
/// Sizes are frame-independent and always compared absolutely.
fn geometry_deltas(
    ref_el: &LayoutElement,
    pipe_el: &LayoutElement,
    reference_by_path: &HashMap<&str, &LayoutElement>,
    pipeline_by_path: &HashMap<&str, &LayoutElement>,
) -> GeometryDeltas {
    let parent_path = ref_el.path.rsplit_once('>').map(|(parent, _)| parent);
    let frame =
        parent_path.and_then(|pp| Some((*reference_by_path.get(pp)?, *pipeline_by_path.get(pp)?)));

    let (dx, dy) = match frame {
        Some((ref_parent, pipe_parent)) => (
            (pipe_el.x - pipe_parent.x) - (ref_el.x - ref_parent.x),
            (pipe_el.y - pipe_parent.y) - (ref_el.y - ref_parent.y),
        ),
        None => (pipe_el.x - ref_el.x, pipe_el.y - ref_el.y),
    };

    GeometryDeltas {
        dx,
        dy,
        dw: pipe_el.w - ref_el.w,
        dh: pipe_el.h - ref_el.h,
    }
}

// ---------------------------------------------------------------------------
// Status determination
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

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
    use std::collections::HashSet;

    use super::*;
    use crate::visual::policy::DEFAULT_REGRESSION_TOLERANCE;

    const PREPARE_JS: &str = include_str!("../../scripts/litehtml-prepare/prepare.js");

    #[test]
    fn prepare_inline_tags_cover_every_scored_inline_tag() {
        let (_, declaration) = PREPARE_JS
            .split_once("const INLINE_ELEMENTS = new Set([")
            .expect("prepare.js declares its inline element set");
        let (list, _) = declaration
            .split_once("]);")
            .expect("prepare.js closes its inline element set");
        let prepare_tags: HashSet<_> = list
            .lines()
            .filter_map(|line| {
                line.trim()
                    .trim_end_matches(',')
                    .strip_prefix('"')
                    .and_then(|tag| tag.strip_suffix('"'))
            })
            .collect();

        for tag in INLINE_TAGS {
            assert!(
                prepare_tags.contains(tag),
                "prepare.js inline set is missing scorer tag {tag}"
            );
        }
        assert!(prepare_tags.contains("br"));
        assert!(prepare_tags.contains("img"));
    }

    fn el(path: &str, x: f64, y: f64, w: f64, h: f64) -> LayoutElement {
        LayoutElement {
            path: path.into(),
            tag: None,
            x,
            y,
            w,
            h,
        }
    }

    #[test]
    fn head_paths_filtered() {
        assert!(is_head_path("html>head[0]>meta[0]"));
        assert!(is_head_path("html>head"));
        assert!(!is_head_path("html>body[0]>div[0]"));
    }

    #[test]
    fn thead_is_not_head() {
        assert!(!is_head_path("html>body[0]>table[0]>thead[0]"));
        assert!(!is_head_path("html>body[0]>table[0]>thead[0]>tr[0]>th[1]"));
        // And a thead subtree is actually scored.
        let reference = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>table[0]>thead[0]", 0.0, 0.0, 600.0, 20.0),
        ];
        let r = compare_element_sets(&reference, &reference);
        assert_eq!(r.total_elements, 2);
    }

    #[test]
    fn br_detected_by_tag_or_path() {
        let mut by_tag = el("html>body[0]>p[0]>span[3]", 0.0, 0.0, 0.0, 16.0);
        by_tag.tag = Some("br".into());
        assert!(is_br(&by_tag));
        assert!(is_br(&el("html>body[0]>p[0]>br[2]", 0.0, 0.0, 0.0, 16.0)));
        assert!(!is_br(&el("html>body[0]>p[0]>b[0]", 0.0, 0.0, 0.0, 16.0)));
        // Path-derived tags must match `br` exactly, so a lookalike such as
        // `broken` stays in the comparison.
        assert!(!is_br(&el("html>body[0]>broken[0]", 0.0, 0.0, 0.0, 16.0)));
    }

    #[test]
    fn br_excluded_from_denominator() {
        // Reference has a br the pipeline will never emit; score should
        // still be 100%.
        let reference = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>br[0]", 0.0, 20.0, 0.0, 16.0),
        ];
        let pipeline = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 100.0),
        ];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.total_elements, 2);
        assert_eq!(r.match_pct, 100.0);
    }

    #[test]
    fn zero_height_reference_skipped() {
        // Empty tbody: Chrome says container width at h=0, pipeline says
        // 0x0. Must not be scored - but the parent stays usable.
        let reference = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>table[0]>tbody[0]", 0.0, 50.0, 600.0, 0.0),
        ];
        let pipeline = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>table[0]>tbody[0]", 0.0, 0.0, 0.0, 0.0),
        ];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.total_elements, 1);
        assert_eq!(r.match_pct, 100.0);
    }

    #[test]
    fn fractional_positions_include_the_boundary_in_both_directions() {
        let reference = [el("html", 2.4, 0.0, 800.0, 100.0)];
        for (x, passing) in [(4.4, 1), (4.400001, 0)] {
            let pipeline = [el("html", x, 0.0, 800.0, 100.0)];
            assert_eq!(
                compare_element_sets(&pipeline, &reference).passing_elements,
                passing
            );
            assert_eq!(
                compare_element_sets(&reference, &pipeline).passing_elements,
                passing
            );
        }
    }

    #[test]
    fn geometry_thresholds_are_injected_into_the_comparison() {
        let reference = vec![el("html", 0.0, 0.0, 800.0, 100.0)];
        let pipeline = vec![el("html", 1.0, 0.0, 803.0, 100.0)];

        let ordinary = compare_element_sets(&pipeline, &reference);
        assert_eq!(ordinary.passing_elements, 1);

        let strict = compare_element_sets_with_policy(
            &pipeline,
            &reference,
            ElementComparisonPolicy {
                position_tolerance: 0.5,
                size_tolerance: 1.0,
                zero_height_threshold: 0.0,
            },
        )
        .unwrap();
        assert_eq!(strict.passing_elements, 0);
        assert_eq!(strict.offenders.len(), 1);
        assert_eq!(strict.offenders[0].geometry().dx, 1.0);
        assert_eq!(strict.offenders[0].geometry().dw, 3.0);
    }

    #[test]
    fn status_columns_render_missing_values_and_delta_annotations() {
        let tol = DEFAULT_REGRESSION_TOLERANCE;
        let missing = status_columns(None, None, None, None, true, tol);
        assert_eq!(missing.pixel, "\u{2014}");
        assert_eq!(missing.delta, "\u{2014}");
        assert_eq!(missing.status, "\u{2014}");
        assert_eq!(missing.annotation, "");

        let improved = status_columns(Some(Status::Pass), Some(1.0), Some(1.6), None, true, tol);
        assert_eq!(improved.pixel, "1.0%");
        assert_eq!(improved.delta, "-0.6%");
        assert_eq!(improved.status, "PASS");
        assert_eq!(improved.annotation, " (improved)");

        let small_delta =
            status_columns(Some(Status::Pass), Some(1.0), Some(1.04), None, false, tol);
        assert_eq!(small_delta.delta, "\u{2014}");
        assert_eq!(small_delta.annotation, "");

        // An approved pass that did not improve is not "unapproved"; only a
        // pass with no approval behind it is.
        let approved = status_columns(Some(Status::Pass), Some(1.0), Some(1.04), None, true, tol);
        assert_eq!(approved.annotation, "");
        let unapproved = status_columns(Some(Status::Pass), Some(1.0), None, None, true, tol);

        // A wider configured tolerance stops calling the same drop improved.
        let wide = status_columns(Some(Status::Pass), Some(1.0), Some(1.6), None, true, 1.0);
        assert_eq!(wide.annotation, "");
        assert_eq!(unapproved.annotation, " (unapproved)");
    }

    #[test]
    fn parent_relative_immune_to_document_drift() {
        // The pipeline's whole subtree sits 6px lower (cumulative
        // line-height drift). Absolute comparison would fail the child;
        // parent-relative must pass it.
        let reference = vec![
            el("html", 0.0, 0.0, 800.0, 10000.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 10000.0),
            el("html>body[0]>div[0]", 0.0, 5000.0, 800.0, 100.0),
            el("html>body[0]>div[0]>p[0]", 10.0, 5010.0, 780.0, 20.0),
        ];
        let pipeline = vec![
            el("html", 0.0, 0.0, 800.0, 10004.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 10004.0),
            el("html>body[0]>div[0]", 0.0, 5006.0, 800.0, 100.0),
            el("html>body[0]>div[0]>p[0]", 10.0, 5016.0, 780.0, 20.0),
        ];
        let r = compare_element_sets(&pipeline, &reference);
        // div is 6px off within body (a real local offset), but p sits
        // perfectly inside div. html/body/p pass; div is the offender.
        assert_eq!(r.total_elements, 4);
        assert_eq!(r.passing_elements, 3);
        assert_eq!(r.offenders.len(), 1);
        assert_eq!(r.offenders[0].path, "html>body[0]>div[0]");
        assert_eq!(r.offenders[0].geometry().dy, 6.0);
    }

    #[test]
    fn root_falls_back_to_absolute() {
        let reference = vec![el("html", 0.0, 0.0, 800.0, 100.0)];
        let pipeline = vec![el("html", 0.0, 10.0, 800.0, 100.0)];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.passing_elements, 0);
        assert_eq!(r.offenders[0].geometry().dy, 10.0);
    }

    #[test]
    fn offenders_sorted_worst_first() {
        let reference = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>a[0]", 0.0, 10.0, 100.0, 20.0),
            el("html>body[0]>b[0]", 0.0, 40.0, 100.0, 20.0),
        ];
        let pipeline = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>a[0]", 0.0, 14.0, 100.0, 20.0),
            el("html>body[0]>b[0]", 0.0, 40.0, 170.0, 20.0),
        ];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.offenders.len(), 2);
        assert_eq!(r.offenders[0].path, "html>body[0]>b[0]");
        assert_eq!(r.offenders[0].geometry().dw, 70.0);
        assert_eq!(r.offenders[1].path, "html>body[0]>a[0]");
        assert_eq!(r.offenders[1].geometry().dy, 4.0);
    }

    #[test]
    fn chrome_only_inline_leaves_denominator() {
        // Chrome emits the folded span/a; the pipeline folded them into
        // a rich-text leaf. Representation choice, not a defect.
        let reference = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>p[0]>span[0]", 10.0, 10.0, 80.0, 16.0),
            el("html>body[0]>p[0]>a[0]", 90.0, 10.0, 40.0, 16.0),
        ];
        let pipeline = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 100.0),
        ];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.total_elements, 2);
        assert_eq!(r.match_pct, 100.0);
    }

    #[test]
    fn pipeline_only_inline_box_counts_against_score() {
        let reference = [el("html", 0.0, 0.0, 800.0, 100.0)];
        let pipeline = [
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>span[0]", 10.0, 10.0, 80.0, 16.0),
        ];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.total_elements, 2);
        assert_eq!(r.match_pct, 50.0);
        assert_eq!(r.offenders.len(), 1);
        assert_eq!(r.offenders[0].path, "html>span[0]");
        assert!(matches!(
            r.offenders[0].kind,
            OffenderKind::MissingFromReference
        ));
    }

    #[test]
    fn matched_inline_still_scored() {
        // display:inline-block spans ARE emitted by the pipeline; when
        // both sides have one, the comparison must run - these catch
        // real bugs.
        let reference = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>span[0]", 10.0, 10.0, 80.0, 16.0),
        ];
        let pipeline = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]>span[0]", 10.0, 10.0, 30.0, 16.0),
        ];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.total_elements, 2);
        assert_eq!(r.offenders.len(), 1);
        assert_eq!(r.offenders[0].path, "html>body[0]>span[0]");
        assert_eq!(r.offenders[0].geometry().dw, -50.0);
    }

    #[test]
    fn leaf_tag_falls_back_to_path() {
        assert_eq!(
            leaf_tag(&el("html>body[0]>span[2]", 0.0, 0.0, 0.0, 0.0)),
            "span"
        );
        assert_eq!(leaf_tag(&el("html", 0.0, 0.0, 0.0, 0.0)), "html");
        let mut tagged = el("html>body[0]>span[2]", 0.0, 0.0, 0.0, 0.0);
        tagged.tag = Some("a".into());
        assert_eq!(leaf_tag(&tagged), "a");
    }

    #[test]
    fn chrome_only_counts_against_score() {
        let reference = vec![
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>body[0]", 0.0, 0.0, 800.0, 50.0),
        ];
        let pipeline = vec![el("html", 0.0, 0.0, 800.0, 100.0)];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.total_elements, 2);
        assert_eq!(r.passing_elements, 1);
        assert_eq!(r.match_pct, 50.0);
        assert_eq!(r.offenders[0].path, "html>body[0]");
        assert!(matches!(
            r.offenders[0].kind,
            OffenderKind::MissingFromPipeline
        ));
    }

    #[test]
    fn missing_boxes_count_on_both_sides_and_tie_break_by_path() {
        let reference = [
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>div[1]", 0.0, 0.0, 10.0, 10.0),
        ];
        let pipeline = [
            el("html", 0.0, 0.0, 800.0, 100.0),
            el("html>div[0]", 0.0, 0.0, 10.0, 10.0),
            el("html>div[2]", 0.0, 0.0, 0.0, 0.0),
        ];
        let r = compare_element_sets(&pipeline, &reference);
        assert_eq!(r.total_elements, 3);
        assert_eq!(r.passing_elements, 1);
        assert_eq!(r.offenders.len(), 2);
        assert_eq!(r.offenders[0].path, "html>div[0]");
        assert!(matches!(
            r.offenders[0].kind,
            OffenderKind::MissingFromReference
        ));
        assert_eq!(r.offenders[1].path, "html>div[1]");
    }

    #[test]
    fn layout_requires_all_coordinates_and_unique_paths() {
        let dir = crate::test_scratch::SCRATCH.dir("litehtml_compare", "layout_validation");
        let path = dir.join("layout.json");
        for json in [
            r#"[{"path":"html","y":0,"w":1,"h":1}]"#,
            r#"[{"path":"html","x":null,"y":0,"w":1,"h":1}]"#,
            r#"[{"path":"html","x":0,"y":0,"w":1,"h":1},{"path":"html","x":0,"y":0,"w":1,"h":1}]"#,
        ] {
            std::fs::write(&path, json).unwrap();
            assert!(read_layout(&path).is_err(), "{json}");
        }
    }

    #[test]
    fn no_scorable_boxes_is_an_error() {
        let dir = crate::test_scratch::SCRATCH.dir("litehtml_compare", "empty_layout");
        let path = dir.join("layout.json");
        std::fs::write(&path, r#"[{"path":"html","x":0,"y":0,"w":1,"h":0}]"#).unwrap();
        let error = compare_elements(&path, b"[]", DEFAULT_ELEMENT_POLICY)
            .err()
            .expect("empty comparison must fail");
        assert!(error.to_string().contains("no layout boxes to score"));
    }

    #[test]
    fn determine_status_pass() {
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 5.0,
            element_match_pct: Some(90.0),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: None,
                element: None,
            },
        });
        assert_eq!(s.as_str(), "PASS");
    }

    #[test]
    fn determine_status_fail_pixel() {
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 15.0,
            element_match_pct: Some(90.0),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: None,
                element: None,
            },
        });
        assert_eq!(s.as_str(), "FAIL_THRESHOLD");
    }

    #[test]
    fn determine_status_fail_element() {
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 5.0,
            element_match_pct: Some(70.0),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: None,
                element: None,
            },
        });
        assert_eq!(s.as_str(), "FAIL_THRESHOLD");
    }

    #[test]
    fn determine_status_expected_fail() {
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 15.0,
            element_match_pct: Some(70.0),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: true,
            approved: ApprovedScores {
                pixel: None,
                element: None,
            },
        });
        assert_eq!(s.as_str(), "EXPECTED_FAIL");
    }

    #[test]
    fn determine_status_regression() {
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 6.0,
            element_match_pct: Some(90.0),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: Some(4.0),
                element: None,
            },
        });
        assert_eq!(s.as_str(), "REGRESSION");
    }

    #[test]
    fn determine_status_within_regression_tolerance() {
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 4.3,
            element_match_pct: Some(90.0),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: Some(4.0),
                element: None,
            },
        });
        assert_eq!(s.as_str(), "PASS");
    }

    #[test]
    fn determine_status_element_regression() {
        // Pixels fine, element match dropped below the approved value.
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 1.0,
            element_match_pct: Some(88.0),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: Some(1.0),
                element: Some(95.0),
            },
        });
        assert_eq!(s.as_str(), "REGRESSION");
    }

    #[test]
    fn determine_status_element_within_ratchet_tolerance() {
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 1.0,
            element_match_pct: Some(94.8),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: Some(1.0),
                element: Some(95.0),
            },
        });
        assert_eq!(s.as_str(), "PASS");
    }

    #[test]
    fn determine_status_element_improvement_passes() {
        let s = determine_status(&StatusInput {
            pixel_diff_pct: 1.0,
            element_match_pct: Some(97.0),
            thresholds: ComparisonThresholds {
                pixel: 10.0,
                element: Some(80.0),
                regression_tolerance: DEFAULT_REGRESSION_TOLERANCE,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: Some(1.0),
                element: Some(95.0),
            },
        });
        assert_eq!(s.as_str(), "PASS");
    }
}
