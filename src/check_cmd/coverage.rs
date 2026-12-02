// Policy coverage - the half of the `coverage` phase that makes
// `certifies = "complete"` mean every test the profile could run is either
// selected by some lane or legitimately excluded. Runs only under a complete
// profile, after the test phase, and reads nothing but the plan the `prepare`
// phase wrote (see accounting.rs for the other half, and prepare.rs for where
// the plan comes from).
//
// The unit of coverage is the pair - (build shape, resolution, binary, test) -
// not the test name: a pass under one feature graph is not evidence about
// another (feature unification changes with the package set), and two binaries of one package defining the
// same test path are two tests. Enumeration is ground truth, not
// reimplementation: the universe is each binary's `--list --include-ignored`
// with no filters, each lane's selection is `--list` under the lane's real
// filter argv, and libtest itself decides what each argv admits.
//
// The selection is what the profile CONFIGURES, from the plan - never what the
// test phase happened to reach. A lane a fail-fast never got to still selects
// its pairs; its unrun executions are unobserved in the execution accounting,
// not orphaned pairs here.
//
// Every non-selected pair must be one of:
//  - ignored:     `#[ignore]` at the source, lane runs without
//                 include_ignored - counted and reported, not fatal
//                 (lane policy, visible in the diff that adds the
//                 attribute);
//  - quarantined: matches a `[[quarantine]]` pattern, counted per entry;
//  - curated:     its shape's every lane is a `curated = true` entry;
//  - orphaned:    anything else - the check fails.
//
// Staleness is mechanical in both directions: a pattern entry justifying
// zero pairs fails the check (delete it when the bug closes), and the
// per-entry pair counts are printed so an entry silently growing (a new
// test riding an old substring) is visible in the trailer.

use std::collections::BTreeSet;

/// Aggregate pair counts from classification.
#[derive(Clone, Copy, Default, Debug)]
struct CoverageStats {
    /// Pairs in the universe of every shape that could be classified.
    pairs: usize,
    /// Pairs some lane is expected to execute.
    selected: usize,
    /// Non-selected pairs justified by a `[[quarantine]]` pattern.
    quarantined: usize,
    /// Non-selected pairs whose test is `#[ignore]`d at the source.
    ignored: usize,
    /// Non-selected pairs of shapes whose every sweep is `curated = true`.
    curated: usize,
    /// Non-selected, unjustified pairs. Any value above zero fails the check.
    orphaned: usize,
}

/// One shape resolution's sets, keyed by (binary, test).
struct ShapeCoverage {
    label: String,
    /// Every sweep producing this shape is `curated = true`, so its
    /// non-selected pairs are exempt by declaration. Keyed on the sweeps, not
    /// the shape: one non-curated sweep sharing the shape keeps it audited.
    curated: bool,
    universe: BTreeSet<(BinaryUnit, String)>,
    ignored: BTreeSet<(BinaryUnit, String)>,
    selected: BTreeSet<(BinaryUnit, String)>,
}

/// A declared `skip` / `only` filter that matched nothing in the lanes it was
/// declared on - the filter-side twin of a stale `[[quarantine]]` entry.
///
/// A dead `skip` is a name that drifted: whatever it excluded runs again under
/// a name nobody wrote down, or it will silently start catching an unrelated
/// test that grows into the substring later. A dead `only` is worse, because
/// the lane then evaluates nothing at all - a sweep declared to carry a
/// contract, whose filter no longer matches, is a gate that has stopped
/// existing while still appearing in the config as evidence the contract is
/// checked. Neither subtracts anything from the lane's selection, so the
/// orphan audit cannot see either.
struct DeadFilter {
    /// Every sweep it was judged against, rendered - a profile-level filter is
    /// judged against the union of them (see [`FilterLedger`]), so naming one
    /// would misreport where the check actually looked.
    sweeps: String,
    origin: String,
    label: String,
}

/// The per-issue breakdown of the ledger in descending pair order
/// (`#12 4, #7 1`). The breakdown is what carries the countdown and the
/// growth signal that the per-entry listing used to - an issue whose pair
/// count climbs is visible here too, without a line per entry. Issues are
/// first-seen ordered within a tie so the text is stable run to run.
fn quarantine_breakdown(quarantine: &[QuarantineEntry], per_entry: &[usize]) -> String {
    let mut issues: Vec<(&str, usize)> = Vec::new();
    for (entry, count) in quarantine.iter().zip(per_entry) {
        match issues.iter_mut().find(|(i, _)| *i == entry.issue) {
            Some((_, total)) => *total += count,
            None => issues.push((entry.issue.as_str(), *count)),
        }
    }
    issues.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    issues
        .iter()
        .map(|(issue, n)| format!("{issue} {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The ledger as a line of its own - entry count, total pairs, breakdown -
/// for a run whose green coverage line (which carries the breakdown inline)
/// will not print.
fn quarantine_rollup(quarantine: &[QuarantineEntry], per_entry: &[usize]) -> String {
    let pairs: usize = per_entry.iter().sum();
    format!(
        "quarantine: {} {}, {} - {}",
        quarantine.len(),
        if quarantine.len() == 1 {
            "entry"
        } else {
            "entries"
        },
        output::count(pairs, "pair"),
        quarantine_breakdown(quarantine, per_entry)
    )
}

/// The two declared narrowings of the universe, said out loud so a
/// narrowed claim never reads as a full one: package-level exclusion is
/// outside the pair audit entirely (the binaries cannot even build), and
/// curated sweeps have their shapes' non-selected pairs exempted by
/// declaration (`curated_pairs` is the audit's count of those).
///
/// Returned as clauses rather than printed: they ride on the coverage line
/// itself - the green summary or, on a failing audit, a line of their own
/// ahead of the findings - so `0 orphaned` can never be read apart from what
/// the universe left out.
fn declared_narrowing(sweeps: &[PlannedSweep], curated_pairs: usize) -> Vec<String> {
    let mut out = Vec::new();
    let excluding: Vec<String> = sweeps
        .iter()
        .filter(|s| !s.test_exclude_packages.is_empty())
        .map(|s| format!("{} ({})", s.label, s.test_exclude_packages.len()))
        .collect();

    if !excluding.is_empty() {
        out.push(format!(
            "packages excluded from tests in {}",
            excluding.join(", ")
        ));
    }
    let curated: Vec<&str> = sweeps
        .iter()
        .filter(|s| s.curated)
        .map(|s| s.label.as_str())
        .collect();

    if !curated.is_empty() {
        out.push(format!(
            "{curated_pairs} non-selected pairs of curated sweeps {}",
            curated.join(", ")
        ));
    }
    out
}

/// Doc-only sweeps sit outside the pair audit, and the narrowing is
/// reported like `test_exclude_packages`: visible on every run rather than
/// silently absent.
fn doc_only_exclusion(sweeps: &[PlannedSweep]) -> Option<String> {
    let doc_only = sweeps
        .iter()
        .filter(|s| matches!(s.lane_exec(), crate::profile::LaneExec::DocOnly { .. }))
        .count();
    (doc_only > 0).then(|| {
        format!(
            "{} (doctests are not enumerable)",
            output::count(doc_only, "doc-only sweep")
        )
    })
}

/// The shapes the plan can classify: each shape resolution whose universe was
/// enumerated and whose every lane was prepared, with the union of those
/// lanes' executions as its selection. A shape with an unprepared lane is left
/// out rather than classified on half its selection - its pairs would read as
/// orphaned only because the lane that selects them could not be prepared.
fn shapes_from_plan(plan: &AccountingPlan) -> Vec<ShapeCoverage> {
    plan.shapes
        .iter()
        .filter(|s| s.complete)
        .map(|s| {
            let selected: BTreeSet<(BinaryUnit, String)> = plan
                .lanes
                .iter()
                .filter(|l| l.shape == s.shape)
                .flat_map(|l| l.inventory.executions().iter())
                .filter(|p| p.resolution == s.resolution)
                .map(|p| (p.unit.clone(), p.test.as_str().to_owned()))
                .collect();
            ShapeCoverage {
                label: s.label.clone(),
                curated: s.curated,
                universe: s
                    .universe
                    .iter()
                    .map(|(unit, name)| (unit.clone(), name.as_str().to_owned()))
                    .collect(),
                ignored: s
                    .ignored
                    .iter()
                    .map(|(unit, name)| (unit.clone(), name.as_str().to_owned()))
                    .collect(),
                selected,
            }
        })
        .collect()
}

/// Classify the plan, print the worksheet, and return the policy block plus
/// whether policy failed. Findings print in full - orphans, stale entries and
/// dead filters at once, since each is a different edit in a different file.
///
/// An incomplete plan reports what it knows - the orphans of the shapes it
/// could classify, the dead filters whose every sweep was prepared - and is
/// never a pass. Stale quarantine entries are not judged there: an entry
/// matching nothing in the classified shapes may be matching in a shape that
/// could not be prepared.
#[allow(clippy::too_many_lines)]
pub(crate) fn report_policy(
    console: &ConsoleSession,
    plan: &AccountingPlan,
    sweeps: &[PlannedSweep],
    quarantine: &[QuarantineEntry],
) -> (PolicyCoverage, bool) {
    let shapes = shapes_from_plan(plan);
    let report = classify(&shapes, quarantine);
    let stats = report.stats;

    let mut outside: Vec<String> = doc_only_exclusion(sweeps).into_iter().collect();
    // The per-entry pair counts are the countdown the ledger exists for, and
    // the growth signal when a substring starts matching more than it used to -
    // but one line per entry is a page of them on a real ledger. Rolled up per
    // issue, which keeps both signals at the granularity a reader acts on. On
    // the green path the breakdown rides on the coverage line's `quarantined`
    // field (whose count is the same pair total); otherwise it is a line of
    // its own ahead of the findings.
    outside.extend(declared_narrowing(sweeps, stats.curated));
    let outside_clause = if outside.is_empty() {
        String::new()
    } else {
        format!(" (outside the audit: {})", outside.join("; "))
    };

    let stale: Vec<&str> = if plan.complete {
        quarantine
            .iter()
            .zip(&report.per_entry)
            .filter(|(q, n)| q.pattern.is_some() && **n == 0)
            .map(|(q, _)| q.issue.as_str())
            .collect()
    } else {
        Vec::new()
    };
    let dead = &plan.dead_filters;

    let failing = !report.orphans.is_empty() || !stale.is_empty() || !dead.is_empty();
    let green = !failing && plan.complete;
    if !green && !quarantine.is_empty() {
        console.run_msg(&quarantine_rollup(quarantine, &report.per_entry));
    }
    if (failing || !plan.complete) && !outside.is_empty() {
        console.run_msg(&format!("coverage:{outside_clause}"));
    }
    if !plan.complete {
        console.error(&format!(
            "coverage: the plan is incomplete - {}. Policy is reported for what was prepared, and \
             cannot pass.",
            plan.incomplete
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }

    if !report.orphans.is_empty() {
        for orphan in &report.orphans {
            console.error(&format!(
                "orphaned: {orphan} (selected nowhere, quarantined nowhere)"
            ));
        }
        console.error(&format!(
            "{}: every unselected test needs a [[quarantine]] \
             entry with an issue, or a lane that selects it under this build shape",
            output::count(report.orphans.len(), "orphaned pair")
        ));
    }

    if !stale.is_empty() {
        console.error(&format!(
            "stale [[quarantine]] entries ({}): every matching pair is selected (or no \
             pair matches). The ledger must shrink when a suppression is \
             removed - delete the entries.",
            stale.join(", ")
        ));
    }

    report_dead_filters(console, dead);

    if green {
        let curated_frag = if stats.curated > 0 {
            format!("{} curated, ", stats.curated)
        } else {
            String::new()
        };
        let quarantine_frag = if quarantine.is_empty() || stats.quarantined == 0 {
            String::new()
        } else {
            format!(" ({})", quarantine_breakdown(quarantine, &report.per_entry))
        };
        console.run_msg(&format!(
            "coverage: {} shapes, {} pairs - {} selected, {} quarantined{quarantine_frag}, \
             {} ignored, {curated_frag}0 orphaned{outside_clause}",
            shapes.len(),
            stats.pairs,
            stats.selected,
            stats.quarantined,
            stats.ignored,
        ));
    }

    let status = if !plan.complete {
        "incomplete"
    } else if failing {
        "failed"
    } else {
        "passed"
    };
    (
        PolicyCoverage {
            status,
            plan_complete: plan.complete,
            pairs: stats.pairs,
            selected: stats.selected,
            ignored: stats.ignored,
            quarantined: stats.quarantined,
            curated: stats.curated,
            orphaned: stats.orphaned,
            dead_filters: dead.len(),
        },
        failing || !plan.complete,
    )
}

/// Print each dead filter and the rollup that says why it fails the run.
/// Shared by the certifying audit and a non-certifying run's judgement.
pub(crate) fn report_dead_filters(console: &ConsoleSession, dead: &[DeadFilterRecord]) {
    for d in dead {
        console.error(&format!(
            "dead filter: {} in {} - matches no test in any sweep it applies \
             to ({})",
            d.label, d.origin, d.sweeps
        ));
    }
    if !dead.is_empty() {
        console.error(&format!(
            "{}: a filter that selects nothing is a \
             name that drifted, not a no-op - a dead `skip` no longer excludes \
             what it names, and a dead `only` leaves its lane evaluating \
             nothing while still reading as a gate. Fix the substring or delete \
             the filter.",
            output::count(dead.len(), "dead `skip`/`only` filter")
        ));
    }
}

/// Every filter on `sweep` that matched nothing it could have matched.
///
/// The two kinds are checked against different sets, because they are dead for
/// different reasons:
///
/// - a `skip` is dead when nothing it could remove EXISTS, so it is judged
///   against the lane's candidates before any filtering;
/// - an `only` is dead when the lane EVALUATES nothing under it, so the
///   qualified skips and (on a lane without `--include-ignored`) the ignored
///   names come out first. An `only` whose every match is skipped or ignored
///   satisfies "matched something" while selecting no work, which is precisely
///   the silently-vanished gate.
///
/// Each filter is asserted INDIVIDUALLY. libtest ORs positional filters, so a
/// lane with a live `only` and a dead one still runs tests - and folding the
/// assertion the way libtest folds the filters would let the live sibling
/// cover for the dead one. Both halves green, nothing evaluated: the failure
/// family this check exists for.
///
/// The post-skip set is computed here rather than read from a second listing.
/// libtest's skip and positional filters are plain substring matches (no
/// `--exact` is part of the typed profile filters), so the local computation
/// is exact, and a listing per binary per filter is not.
fn filter_liveness(
    sweep: &PlannedSweep,
    candidates: &[(String, String)],
    ignored: &BTreeSet<(String, String)>,
) -> Vec<(DeclaredFilter, bool)> {
    let filters = sweep.lane_filters();
    let name_skips: Vec<&DeclaredFilter> = filters.skips().collect();

    let evaluated: Vec<&(String, String)> = candidates
        .iter()
        .filter(|(pkg, test)| {
            if !filters.include_ignored && ignored.contains(&((*pkg).clone(), (*test).clone())) {
                return false;
            }
            !name_skips.iter().any(|f| f.matches(pkg, test))
        })
        .collect();

    filters
        .filters
        .iter()
        .map(|f| {
            let live = match f.kind {
                FilterKind::Skip => candidates.iter().any(|(pkg, test)| f.matches(pkg, test)),
                FilterKind::Only => evaluated.iter().any(|(pkg, test)| f.matches(pkg, test)),
            };
            (f.clone(), live)
        })
        .collect()
}

/// Liveness accumulated across every sweep a filter applies to.
///
/// THE REFERENCE SET IS THE FILTER'S SCOPE, NOT THE LANE'S. A `[[check]]`
/// filter belongs to one entry and a profile-level filter is declared once
/// against the profile's whole sweep list, so the author's claim differs:
/// "this test should not run in this sweep" versus "…in this profile". The
/// latter is satisfied by matching anywhere the profile runs.
///
/// Judging a profile filter per sweep was a real defect, not a strictness
/// setting. Any profile combining an unscoped sweep with a package-scoped one
/// reports a false death for essentially every entry - each skip names a test
/// outside the scoped sweep's packages, so it is necessarily dead there while
/// doing its job in the unscoped sweep. The only ways to silence it would be
/// to stop scoping sweeps or to stop skipping tests.
///
/// The scope key is the PROVENANCE, which makes the two cases one rule rather
/// than a branch: `origin` already names either the profile block or the
/// specific `[[check]]` entry, so unioning over every sweep that carries the
/// same `(origin, kind, pattern, package)` gives a profile filter the union
/// across the profile's sweeps and an entry filter the union across the lanes
/// running that entry - exactly the two intended reference sets.
///
/// Nothing is lost in the direction the feature is for: a filter dead in every
/// sweep it applies to still has no live sighting, and still reports. A filter
/// one of whose sweeps could not be prepared is unknown rather than dead: the
/// sweep nobody listed may be exactly where it matches.
#[derive(Default)]
struct FilterLedger {
    /// First-seen order, so the report follows declaration order rather than
    /// hash order. Linear lookup: a config carries filters in the tens.
    tallies: Vec<FilterTally>,
}

struct FilterTally {
    filter: DeclaredFilter,
    /// Matched something in at least one sweep it applies to.
    live: bool,
    /// Some sweep it applies to was never listed.
    unknown: bool,
    /// Every sweep it was judged against, for the report - a dead filter's
    /// remedy depends on which lanes were even looking.
    sweeps: Vec<String>,
}

impl FilterLedger {
    fn tally(&mut self, filter: &DeclaredFilter, sweep: &str) -> &mut FilterTally {
        let pos = match self.tallies.iter().position(|t| t.filter == *filter) {
            Some(p) => p,
            None => {
                self.tallies.push(FilterTally {
                    filter: filter.clone(),
                    live: false,
                    unknown: false,
                    sweeps: Vec::new(),
                });
                self.tallies.len() - 1
            }
        };
        let t = &mut self.tallies[pos];
        if !t.sweeps.iter().any(|s| s == sweep) {
            t.sweeps.push(sweep.to_owned());
        }
        t
    }

    fn record(&mut self, filter: &DeclaredFilter, live: bool, sweep: &str) {
        let t = self.tally(filter, sweep);
        t.live |= live;
    }

    /// Judge one listed lane, BINARY BY BINARY: each binary's candidates and
    /// `#[ignore]`d names are its own, because two binaries of one package may
    /// define the same test path with one copy ignored and the other not -
    /// pooled by `(package, name)`, the ignored copy would hide the runnable
    /// one from an `only`. Every filter of the sweep is registered first, so a
    /// lane that listed and holds no binary at all still reports its filters
    /// dead rather than dropping them.
    fn judge_lane(&mut self, sweep: &PlannedSweep, binaries: Vec<LaneBinaryNames>) {
        for filter in &sweep.lane_filters().filters {
            self.record(filter, false, &sweep.label);
        }
        for (candidates, ignored) in binaries {
            for (filter, live) in filter_liveness(sweep, &candidates, &ignored) {
                self.record(&filter, live, &sweep.label);
            }
        }
    }

    /// The filter applies to a sweep that could not be listed.
    fn record_unknown(&mut self, filter: &DeclaredFilter, sweep: &str) {
        self.tally(filter, sweep).unknown = true;
    }

    /// Every filter of a sweep whose lane could not be listed.
    fn record_all_unknown(&mut self, sweep: &PlannedSweep) {
        for filter in &sweep.lane_filters().filters {
            self.record_unknown(filter, &sweep.label);
        }
    }

    fn dead(self) -> Vec<DeadFilter> {
        self.tallies
            .into_iter()
            .filter(|t| !t.live && !t.unknown)
            .map(|t| DeadFilter {
                sweeps: t.sweeps.join(", "),
                origin: t.filter.origin.display(), // display-contract: filter origin label
                label: t.filter.label(),
            })
            .collect()
    }
}

/// `(package, test name)` pairs.
type TestPairs = Vec<(String, String)>;

/// One binary's test names and its `#[ignore]`d ones, as `(package, name)`.
type LaneBinaryNames = (TestPairs, BTreeSet<(String, String)>);

/// One binary's names, package-qualified.
fn binary_names<'a>(
    package: &str,
    all: impl IntoIterator<Item = &'a String>,
    ignored: impl IntoIterator<Item = &'a String>,
) -> LaneBinaryNames {
    (
        all.into_iter()
            .map(|name| (package.to_owned(), name.clone()))
            .collect(),
        ignored
            .into_iter()
            .map(|name| (package.to_owned(), name.clone()))
            .collect(),
    )
}

/// The test names each of a lane's binaries exposes in its shape's universe,
/// and which of them are `#[ignore]`d at the source - one entry per binary.
fn lane_candidates(
    prepared: &PreparedLane,
    shape: &ShapeId,
    universes: &BTreeMap<(ShapeId, Resolution), Option<Universe>>,
) -> Vec<LaneBinaryNames> {
    let mut out = Vec::new();
    for resolution in &prepared.resolutions {
        let resolution_id = Resolution::from_option(resolution.resolution.as_deref());
        let Some(Some(universe)) = universes.get(&(shape.clone(), resolution_id)) else {
            continue;
        };
        for binary in &resolution.binaries {
            for (unit, all, ignored_names) in &universe.binaries {
                if *unit == binary.unit {
                    out.push(binary_names(&unit.package, all, ignored_names));
                }
            }
        }
    }
    out
}

/// A non-certifying run's filter liveness, from each lane's own unfiltered
/// listings ([`PreparedBinary::existence`]) rather than a policy universe.
///
/// The result fails a green test phase, as a certifying audit's dead filters
/// do; it is not written to the plan, whose policy universe stays empty.
/// The rules are the certifying ones (scope union, `skip` against existence,
/// `only` against what would be evaluated, package-qualified skips scoped),
/// and a lane that cannot give sound evidence makes its filters unknown, not
/// dead: a lane the selection does not attempt, one that failed to prepare or
/// has no inventory, an engine (nextest) lane, a doc-only lane, a serial lane
/// that also carries doctests (its filters reach doctests nobody listed), a
/// lane run with forwarded libtest args, and any binary without an
/// unfiltered listing. [`wants_existence`] decides where the listing is taken.
pub(crate) fn advisory_dead_filters(
    console: &ConsoleSession,
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    lanes: &Lanes<Option<PreparedLane>>,
    runs_doctests: impl Fn(&PlannedSweep) -> bool,
) -> Vec<DeadFilterRecord> {
    let mut ledger = FilterLedger::default();
    for (lane_idx, sweep) in sweeps
        .iter()
        .enumerate()
        .map(|(i, sweep)| (LaneIdx::new(i), sweep))
    {
        let filters = sweep.lane_filters();
        if filters.filters.is_empty() {
            continue;
        }
        match advisory_candidates(sweep, selection, lanes, lane_idx, runs_doctests(sweep)) {
            Ok(binaries) => ledger.judge_lane(sweep, binaries),
            Err(gap) => {
                ledger.record_all_unknown(sweep);
                let labels: Vec<_> = filters
                    .filters
                    .iter()
                    .map(|f| format!("{} in {}", f.label(), f.origin.display())) // display-contract: filter origin label
                    .collect();
                console.detail(&format!(
                    "filter liveness for sweep '{}': unjudged ({})\n  {}",
                    sweep.label,
                    labels.join(", "),
                    gap.reason()
                ));
            }
        }
    }
    ledger
        .dead()
        .into_iter()
        .map(|dead| DeadFilterRecord {
            sweeps: dead.sweeps.into(),
            origin: dead.origin.into(),
            label: dead.label.into(),
        })
        .collect()
}

/// A lane whose evidence cannot establish whether its configured filters match.
enum FilterEvidenceGap<'a> {
    NotAttempted(Option<String>),
    NotPrepared,
    PreparationFailed(&'a DevError),
    Unavailable(&'a UnavailableReason),
    Nextest,
    Doctests,
    ForwardedLibtest,
    IncompleteListings(Vec<String>),
}

impl FilterEvidenceGap<'_> {
    fn reason(&self) -> String {
        match self {
            Self::NotAttempted(Some(reason)) => format!("lane was not attempted ({reason})"),
            Self::NotAttempted(None) => "lane was not attempted".into(),
            Self::NotPrepared => "lane was not prepared".into(),
            Self::PreparationFailed(message) => format!("preparation failed: {message}"),
            Self::Unavailable(reason) => reason.to_string(),
            Self::Nextest => "nextest's filtered inventory does not establish existence".into(),
            Self::Doctests => "the lane's filters also apply to unlisted doctests".into(),
            Self::ForwardedLibtest => {
                "forwarded libtest arguments can change filter matching".into()
            }
            Self::IncompleteListings(missing) => missing.join("\n  "),
        }
    }
}

fn advisory_candidates<'a>(
    sweep: &PlannedSweep,
    selection: &PhaseSelection,
    lanes: &'a Lanes<Option<PreparedLane>>,
    lane_idx: LaneIdx,
    runs_doctests: bool,
) -> Result<Vec<LaneBinaryNames>, FilterEvidenceGap<'a>> {
    if selection.attempt(lane_idx).is_none() {
        return Err(FilterEvidenceGap::NotAttempted(
            selection.entry(lane_idx).and_then(LaneEntry::skip_reason),
        ));
    }
    let prepared = lanes
        .get(lane_idx)
        .and_then(Option::as_ref)
        .ok_or(FilterEvidenceGap::NotPrepared)?;
    if let Some(failure) = &prepared.prepare_failed {
        return Err(FilterEvidenceGap::PreparationFailed(&failure.error));
    }
    if let Some(reason) = &prepared.unavailable {
        return Err(FilterEvidenceGap::Unavailable(reason));
    }
    // Nextest's filtered listing can omit the testcases in a skipped suite.
    // Libtest's default substring rule also cannot judge unlisted doctests or
    // arbitrary forwarded arguments. Keep these lanes unknown in the ledger.
    match lane_kind(sweep) {
        LaneKind::Nextest => return Err(FilterEvidenceGap::Nextest),
        LaneKind::DocOnly => return Err(FilterEvidenceGap::Doctests),
        LaneKind::Serial | LaneKind::Parallel | LaneKind::Isolated => {}
    }
    if runs_doctests {
        return Err(FilterEvidenceGap::Doctests);
    }
    if !prepared.libtest_extra.is_empty() {
        return Err(FilterEvidenceGap::ForwardedLibtest);
    }

    let mut binaries = Vec::new();
    let mut missing = Vec::new();
    for resolution in &prepared.resolutions {
        for binary in &resolution.binaries {
            let reason = match (&binary.unlisted, &binary.existence) {
                (Some(why), _) => format!("harness could not be listed: {why}"),
                (None, Some(Ok(e))) => {
                    binaries.push(binary_names(&binary.unit.package, &e.all, &e.ignored));
                    continue;
                }
                (None, Some(Err(failure))) => {
                    format!("{} --list failed: {}", failure.flag, failure.detail)
                }
                (None, None) => "unfiltered listing was not attempted".into(),
            };
            let id = binary.unit.id();
            let scope = resolution.resolution.as_ref().map_or_else(
                || "combined resolution".to_owned(),
                |pkg| format!("package resolution '{pkg}'"),
            );
            missing.push(format!("{id} ({scope}): {reason}"));
        }
    }
    if missing.is_empty() {
        Ok(binaries)
    } else {
        Err(FilterEvidenceGap::IncompleteListings(missing))
    }
}

/// One `ShapeRecord` per enumerated shape resolution, in first-seen order.
fn push_shape_records(
    sweeps: &[PlannedSweep],
    plan: &mut AccountingPlan,
    shape_order: Vec<(ShapeId, Resolution, LaneIdx)>,
    universes: &BTreeMap<(ShapeId, Resolution), Option<Universe>>,
) {
    for (shape, resolution, first) in shape_order {
        let members: Vec<&LaneRecord> = plan
            .lanes
            .iter()
            .filter(|lane| lane.shape == shape && lane.kind != LaneKind::DocOnly)
            .collect();
        let universe = universes
            .get(&(shape.clone(), resolution.clone()))
            .and_then(Option::as_ref);
        let sweep = &sweeps[first.get()];
        let record = ShapeRecord {
            shape: shape.clone(),
            label: match resolution.as_option() {
                Some(package) => format!("{}/{package}", sweep.label),
                None => sweep.label.clone(),
            },
            resolution,
            curated: members.iter().all(|lane| {
                sweeps
                    .get(lane.lane.get())
                    .is_some_and(|sweep| sweep.curated)
            }),
            complete: universe.is_some() && members.iter().all(|lane| lane.inventory.is_known()),
            universe: universe
                .map(|universe| {
                    universe
                        .binaries
                        .iter()
                        .flat_map(|(unit, all, _)| {
                            all.iter()
                                .map(move |name| (unit.clone(), name.clone().into()))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            ignored: universe
                .map(|universe| {
                    universe
                        .binaries
                        .iter()
                        .flat_map(|(unit, _, ignored)| {
                            ignored
                                .iter()
                                .map(move |name| (unit.clone(), name.clone().into()))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };
        plan.shapes.push(record);
    }
}

/// Second prepare pass: enumerate policy universes by shape, then judge
/// filter liveness from the per-lane inventories. The first pass has already
/// fixed every lane's executable selection and artifact record.
#[allow(clippy::too_many_lines)]
fn prepare_policy_universes(
    console: &ConsoleSession,
    sweeps: &[PlannedSweep],
    selection: &PhaseSelection,
    plan: &mut AccountingPlan,
    lanes: &Lanes<Option<PreparedLane>>,
    preparer: &mut dyn Preparer,
    error: &mut Option<DevError>,
) {
    let mut universes: BTreeMap<(ShapeId, Resolution), Option<Universe>> = BTreeMap::new();
    let mut shape_order: Vec<(ShapeId, Resolution, LaneIdx)> = Vec::new();
    let mut ledger = FilterLedger::default();
    let mut stopped = false;

    for (lane_idx, sweep) in sweeps
        .iter()
        .enumerate()
        .map(|(i, sweep)| (LaneIdx::new(i), sweep))
    {
        let kind = lane_kind(sweep);
        if kind == LaneKind::DocOnly {
            continue;
        }
        let prepared = lanes
            .get(lane_idx)
            .and_then(Option::as_ref)
            .filter(|p| p.unavailable.is_none());
        let attempt = selection.attempt(lane_idx);
        let (Some(prepared), Some(attempt)) = (prepared, attempt) else {
            ledger.record_all_unknown(sweep);
            continue;
        };
        if stopped || crate::shutdown::should_unwind() {
            ledger.record_all_unknown(sweep);
            continue;
        }

        let shape = shape_id(sweep);
        let mut lane_ok = true;
        for resolution in &prepared.resolutions {
            let resolution_id = Resolution::from_option(resolution.resolution.as_deref());
            let key = (shape.clone(), resolution_id.clone());
            if !universes.contains_key(&key) {
                shape_order.push((shape.clone(), resolution_id.clone(), lane_idx));
                let planned = attempt
                    .run_for(resolution.resolution.as_deref())
                    .ok_or_else(|| {
                        DevError::Build(format!(
                            "sweep '{}': no planned request for resolution {:?}",
                            sweep.label, resolution.resolution
                        ))
                    });
                let universe = match planned
                    .and_then(|run| preparer.universe(console, sweep, run, &prepared.env))
                {
                    Ok(universe) => Some(universe),
                    Err(e) => {
                        let reason = if matches!(e.original(), DevError::ReportedDiagnostic(_)) {
                            "could not enumerate the universe".to_owned()
                        } else {
                            format!("universe: {e}")
                        };
                        plan.incomplete
                            .push(format!("sweep '{}': {reason}", sweep.label).into());
                        if matches!(e, DevError::Interrupted) || crate::shutdown::should_unwind() {
                            stopped = true;
                        }
                        if error.is_none() {
                            *error = Some(e);
                        }
                        None
                    }
                };
                universes.insert(key.clone(), universe);
            }
            let Some(Some(universe)) = universes.get(&key) else {
                lane_ok = false;
                continue;
            };
            for binary in &resolution.binaries {
                if !universe
                    .binaries
                    .iter()
                    .any(|(unit, _, _)| *unit == binary.unit)
                {
                    lane_ok = false;
                    plan.incomplete.push(
                        format!(
                            "sweep '{}': {} is not in its shape's universe",
                            sweep.label,
                            binary.unit.id()
                        )
                        .into(),
                    );
                }
            }
        }

        if lane_ok {
            ledger.judge_lane(sweep, lane_candidates(prepared, &shape, &universes));
        } else {
            ledger.record_all_unknown(sweep);
        }
    }

    push_shape_records(sweeps, plan, shape_order, &universes);

    plan.dead_filters = ledger
        .dead()
        .into_iter()
        .map(|dead| DeadFilterRecord {
            sweeps: dead.sweeps.into(),
            origin: dead.origin.into(),
            label: dead.label.into(),
        })
        .collect();
}

/// The enumeration build's selection: the lint allows first, then the shape
/// resolution's selection.
///
/// Prepended rather than appended, matching the process-isolated lane, and a
/// named function rather than two lines at the call site so the property is
/// testable without spawning cargo: the enumeration is assembled from exactly
/// one selection, so an allow that lives in it cannot be dropped on the way.
/// Not optional: enumeration COMPILES (`cargo test --no-run`), and a lint the
/// project's `-Dwarnings` turns into an error kills the build before any
/// diagnostic exists to filter.
///
/// One call per cargo resolution: under package mode the lane runs one cargo
/// command per package and the universe must be enumerated the same way - a
/// batched `-p a -p b` listing would catalogue binaries from a graph no run
/// produced.
fn shape_enumeration_args(
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    config_args: Vec<String>,
) -> Vec<String> {
    let mut args = config_args;
    args.extend(cargo_selection_args(
        sweep,
        run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::Shape,
    ));
    args
}

struct CoverageReport {
    stats: CoverageStats,
    /// Pair count justified per `[[quarantine]]` entry, index-aligned.
    per_entry: Vec<usize>,
    /// `shape-label/binary-id/test-name` for every unjustified non-selected
    /// pair.
    orphans: Vec<String>,
}

/// Pure pair classification: universe minus selected, partitioned into
/// curated / ignored / quarantined / orphaned per shape. A quarantine entry
/// with a `package` field justifies only that package's pairs - every binary
/// of it - and a name-only pattern written for one package must not absorb
/// same-named pairs in every other.
fn classify(shapes: &[ShapeCoverage], quarantine: &[QuarantineEntry]) -> CoverageReport {
    let mut stats = CoverageStats::default();
    let mut per_entry = vec![0usize; quarantine.len()];
    let mut orphans: Vec<String> = Vec::new();
    for shape in shapes {
        for pair in &shape.universe {
            let (unit, test) = pair;
            stats.pairs += 1;

            if shape.selected.contains(pair) {
                stats.selected += 1;
                continue;
            }
            // A curated shape's non-selected pairs are exempt by declaration -
            // counted before ignored/quarantine so a curated shape never
            // credits (or stales) a `[[quarantine]]` entry.
            if shape.curated {
                stats.curated += 1;
                continue;
            }

            if shape.ignored.contains(pair) {
                stats.ignored += 1;
                continue;
            }
            // Most-specific match wins: the longest matching pattern, ties
            // broken by declaration order. First-match-wins misattributed a
            // pair to a broad entry (`test_bar`) that a narrower one
            // (`test_bar_roundtrip`) was written for, leaving the narrower
            // entry crediting zero pairs and failing the stale check.
            let hit = quarantine
                .iter()
                .enumerate()
                .filter(|(_, q)| {
                    q.pattern.as_deref().is_some_and(|p| test.contains(p))
                        && q.package.as_deref().is_none_or(|pkg| pkg == unit.package)
                })
                .max_by_key(|(i, q)| {
                    (
                        q.pattern.as_deref().map_or(0, str::len),
                        std::cmp::Reverse(*i),
                    )
                })
                .map(|(i, _)| i);
            match hit {
                Some(i) => {
                    per_entry[i] += 1;
                    stats.quarantined += 1;
                }
                None => {
                    stats.orphaned += 1;
                    // The binary id, not the package: it is the finer,
                    // actionable address (and it carries the package).
                    orphans.push(format!("{}/{}/{test}", shape.label, unit.id()));
                }
            }
        }
    }
    CoverageReport {
        stats,
        per_entry,
        orphans,
    }
}

#[cfg(test)]
mod coverage_tests {
    #![allow(clippy::unwrap_used)]

    use super::{
        BinaryUnit, CoverageStats, DeclaredFilter, FeatureOracle, FilterKind, FilterLedger,
        LaneIdx, PhaseSelection, PlannedSweep, QuarantineEntry, ResolutionRun, SelectionPhase,
        ShapeCoverage, classify, filter_liveness, shape_enumeration_args,
    };
    use crate::config::FeatureUnification;
    use crate::profile::{FilterOrigin, LaneFilters, SweepDecl};
    use std::collections::BTreeSet;

    fn planned(declaration: SweepDecl) -> PlannedSweep {
        PlannedSweep::resolve(declaration, false)
    }

    #[test]
    fn enumeration_selection_carries_the_lint_allows() {
        let console = &crate::output::ConsoleSession::new();
        // The universe's `cargo test --no-run` compiles, so it is in the test
        // phase's class: a lint the project's `-Dwarnings` turns into an error
        // kills the build before any diagnostic exists to filter.
        let sweep = planned(SweepDecl {
            packages: vec!["pkg".into()],
            ..SweepDecl::default()
        });
        let allows = vec![
            "--config".to_owned(),
            "target.\"cfg(all())\".rustflags=[\"-A\",\"deprecated\"]".to_owned(),
        ];
        let run = planned_run(console, &sweep, None);
        let args = shape_enumeration_args(&sweep, &run, allows.clone());
        // Prepended, and the shape survives intact behind it.
        assert_eq!(args[..2], allows[..]);
        assert_eq!(&args[2..], &["-p".to_owned(), "pkg".to_owned()][..]);
        // An env-sink project passes none, and the selection is then the shape
        // alone - no empty-arg residue for cargo to choke on.
        assert_eq!(
            shape_enumeration_args(&sweep, &run, Vec::new()),
            vec!["-p".to_owned(), "pkg".to_owned()]
        );
    }

    /// The lane's planned request for `resolution`, as the test selection
    /// builds it with no invocation override (a complete claim refuses `-p`).
    fn planned_run(
        console: &crate::output::ConsoleSession,
        sweep: &PlannedSweep,
        resolution: Option<&str>,
    ) -> ResolutionRun {
        let sel = PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            std::slice::from_ref(sweep),
            &[],
            &FeatureOracle::fixed(super::features::fixture::piners()),
        )
        .unwrap();
        sel.attempt(LaneIdx::new(0))
            .unwrap()
            .run_for(resolution)
            .unwrap()
            .clone()
    }

    /// Package mode enumerates one universe per package, each from the
    /// package's own request: its `-p` alone and only the tokens it routes -
    /// the same features its prebuild compiled.
    #[test]
    fn a_package_mode_universe_is_enumerated_from_the_planned_request() {
        let console = &crate::output::ConsoleSession::new();
        let sweep = planned(SweepDecl {
            packages: vec!["piners-vm".into(), "piners-strategy".into()],
            features: crate::profile::FeatureConfig {
                tokens: vec![
                    "piners-vm/opcode-counts".into(),
                    "piners-strategy/hotpath".into(),
                ],
                ..Default::default()
            },
            feature_unification: FeatureUnification::Package,
            ..SweepDecl::default()
        });
        let vm = shape_enumeration_args(
            &sweep,
            &planned_run(console, &sweep, Some("piners-vm")),
            Vec::new(),
        );
        assert!(vm.ends_with(&[
            "-p".to_owned(),
            "piners-vm".to_owned(),
            "--features".to_owned(),
            "piners-vm/opcode-counts".to_owned()
        ]));
        let strategy = shape_enumeration_args(
            &sweep,
            &planned_run(console, &sweep, Some("piners-strategy")),
            Vec::new(),
        );
        assert!(strategy.ends_with(&[
            "--features".to_owned(),
            "piners-vm/opcode-counts,piners-strategy/hotpath".to_owned()
        ]));
    }

    fn filter(kind: FilterKind, pattern: &str) -> DeclaredFilter {
        DeclaredFilter {
            kind,
            pattern: pattern.into(),
            package: None,
            origin: FilterOrigin::Profile("tier1".into()),
        }
    }

    fn sweep_with_filters(
        label: &str,
        filters: Vec<DeclaredFilter>,
        include_ignored: bool,
    ) -> PlannedSweep {
        planned(SweepDecl {
            label: label.into(),
            filters: LaneFilters {
                filters,
                include_ignored,
                ..Default::default()
            },
            ..SweepDecl::default()
        })
    }

    fn candidates(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
            .collect()
    }

    /// The verdict over a whole profile: every sweep's liveness recorded, then
    /// the ledger asked. Mirrors `prepare_profile`, which cannot decide inside
    /// its per-lane loop.
    fn dead_over(lanes: &[(&PlannedSweep, &[(String, String)])]) -> Vec<String> {
        let ignored = BTreeSet::new();
        let mut ledger = FilterLedger::default();
        for (sweep, cands) in lanes {
            for (f, live) in filter_liveness(sweep, cands, &ignored) {
                ledger.record(&f, live, &sweep.label);
            }
        }
        ledger.dead().into_iter().map(|d| d.label).collect()
    }

    /// Two binaries of one package defining the same test path, one copy
    /// ignored: judged per binary, the runnable copy keeps an `only` live.
    /// Pooled by `(package, name)`, the ignored copy hid it.
    #[test]
    fn an_ignored_copy_in_one_binary_does_not_hide_a_runnable_copy_in_another() {
        let sweep = sweep_with_filters("lane", vec![filter(FilterKind::Only, "slow_case")], false);
        let names = candidates(&[("core", "tests::slow_case")]);
        let ignored: BTreeSet<(String, String)> = names.iter().cloned().collect();
        let mut ledger = FilterLedger::default();
        ledger.judge_lane(
            &sweep,
            vec![(names.clone(), ignored), (names, BTreeSet::new())],
        );
        assert!(ledger.dead().is_empty());
    }

    /// A lane that listed and holds no binary still reports its filters,
    /// rather than dropping them for want of a binary to judge against.
    #[test]
    fn a_listed_lane_with_no_binary_reports_its_filters_dead() {
        let sweep = sweep_with_filters("lane", vec![filter(FilterKind::Skip, "gone_test")], false);
        let mut ledger = FilterLedger::default();
        ledger.judge_lane(&sweep, Vec::new());
        assert_eq!(ledger.dead().len(), 1);
    }

    /// A non-certifying lane with one binary's unfiltered listing.
    fn advisory_lane(
        sweep: &PlannedSweep,
        existence: Option<&[&str]>,
        libtest_extra: &[&str],
    ) -> super::Lanes<Option<super::PreparedLane>> {
        let b = super::test_binary_for_tests("core", "test", "suite");
        let mut p = super::PreparedLane::bare(super::LaneEnv::default());
        p.libtest_extra = libtest_extra.iter().map(|a| (*a).to_owned()).collect();
        p.resolutions.push(super::PreparedResolution {
            resolution: None,
            selection: Vec::new(),
            binaries: vec![super::PreparedBinary {
                unit: BinaryUnit::of(&b),
                binary: b,
                hash: "h".into(),
                unlisted: None,
                selected: Vec::new(),
                ignored: BTreeSet::new(),
                benchmarks: Vec::new(),
                existence: existence.map(|all| {
                    Ok(super::Existence {
                        all: all.iter().map(|n| (*n).to_owned()).collect(),
                        ignored: BTreeSet::new(),
                    })
                }),
            }],
        });
        let mut lanes = super::Lanes::from_sweeps(std::slice::from_ref(sweep), |_, _| None);
        *lanes.get_mut(LaneIdx::new(0)).unwrap() = Some(p);
        lanes
    }

    fn advisory(
        console: &crate::output::ConsoleSession,
        sweep: &PlannedSweep,
        lanes: &super::Lanes<Option<super::PreparedLane>>,
        doctests: bool,
    ) -> Vec<String> {
        let sel = PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            std::slice::from_ref(sweep),
            &[],
            &FeatureOracle::unavailable(),
        )
        .unwrap();
        super::advisory_dead_filters(console, std::slice::from_ref(sweep), &sel, lanes, |s| {
            super::lane_runs_doctests(s, doctests)
        })
        .into_iter()
        .map(|d| d.label.to_string())
        .collect()
    }

    /// brokkr#48: a non-certifying run judges its skips from the lane's own
    /// unfiltered listing - the renamed test's skip reports, the live one
    /// does not, and an `#[ignore]`d name counts as existing.
    #[test]
    fn a_partial_run_reports_a_skip_that_matches_no_listed_test() {
        let console = &crate::output::ConsoleSession::new();
        let sweep = sweep_with_filters(
            "all",
            vec![
                filter(FilterKind::Skip, "renamed_away"),
                filter(FilterKind::Skip, "still_here"),
            ],
            false,
        );
        let dead = advisory(
            console,
            &sweep,
            &advisory_lane(&sweep, Some(&["mod::still_here_test"]), &[]),
            false,
        );
        assert_eq!(dead.len(), 1, "{dead:?}");
        assert!(dead[0].contains("renamed_away"), "{dead:?}");
    }

    /// Where the evidence is not sound the filters are unknown, never dead:
    /// no unfiltered listing, forwarded libtest args (a forwarded `--exact`
    /// changes what a skip removes), or a serial lane carrying doctests its
    /// filters also reach.
    #[test]
    fn a_partial_run_leaves_filters_unknown_without_sound_evidence() {
        let console = &crate::output::ConsoleSession::new();
        let sweep =
            sweep_with_filters("all", vec![filter(FilterKind::Skip, "renamed_away")], false);
        assert!(advisory(console, &sweep, &advisory_lane(&sweep, None, &[]), false).is_empty());
        assert!(
            advisory(
                console,
                &sweep,
                &advisory_lane(&sweep, Some(&["other"]), &["--exact"]),
                false
            )
            .is_empty()
        );
        assert!(
            advisory(
                console,
                &sweep,
                &advisory_lane(&sweep, Some(&["other"]), &[]),
                true
            )
            .is_empty()
        );
        let unprepared = super::Lanes::from_sweeps(std::slice::from_ref(&sweep), |_, _| None);
        assert!(advisory(console, &sweep, &unprepared, false).is_empty());
    }

    fn dead_labels(
        sweep: &PlannedSweep,
        cands: &[(String, String)],
        ignored: &BTreeSet<(String, String)>,
    ) -> Vec<String> {
        let mut ledger = FilterLedger::default();
        for (f, live) in filter_liveness(sweep, cands, ignored) {
            ledger.record(&f, live, &sweep.label);
        }
        ledger.dead().into_iter().map(|d| d.label).collect()
    }

    #[test]
    fn a_profile_filter_lives_if_it_matches_in_any_sweep_it_applies_to() {
        // The false-death shape: a profile declares one skip list and runs an
        // unscoped sweep plus a package-scoped one. `server_only` names a test
        // outside the scoped sweep's packages, so it is NECESSARILY dead there
        // while doing its job in the unscoped sweep.
        let profile_skip = DeclaredFilter {
            kind: FilterKind::Skip,
            pattern: "server_only".into(),
            package: None,
            origin: FilterOrigin::Profile("gate".into()),
        };
        let workspace = sweep_with_filters("workspace", vec![profile_skip.clone()], false);
        let instrumented = sweep_with_filters("instrumented", vec![profile_skip], false);
        let wide = candidates(&[("mogwai-server", "server_only_probe")]);
        let scoped = candidates(&[("mogwai-data", "unrelated")]);

        assert!(dead_over(&[(&workspace, &wide), (&instrumented, &scoped)]).is_empty());
        // Order of sweeps cannot matter: a live sighting anywhere settles it.
        assert!(dead_over(&[(&instrumented, &scoped), (&workspace, &wide)]).is_empty());

        // Nothing is lost in the direction the check exists for: dead in every
        // sweep is still dead.
        let elsewhere = candidates(&[("mogwai-server", "renamed")]);
        assert_eq!(
            dead_over(&[(&workspace, &elsewhere), (&instrumented, &scoped)]),
            vec!["skip \"server_only\""]
        );
    }

    /// A filter one of whose sweeps could not be prepared is unknown, not
    /// dead: the unlisted sweep may be exactly where it matches.
    #[test]
    fn a_filter_with_an_unlisted_sweep_is_not_reported_dead() {
        let skip = filter(FilterKind::Skip, "renamed_away");
        let listed = sweep_with_filters("listed", vec![skip.clone()], false);
        let cands = candidates(&[("core", "plain")]);
        let mut ledger = FilterLedger::default();
        for (f, live) in filter_liveness(&listed, &cands, &BTreeSet::new()) {
            ledger.record(&f, live, &listed.label);
        }
        ledger.record_unknown(&skip, "unprepared");
        assert!(ledger.dead().is_empty());
    }

    #[test]
    fn an_entry_filter_unions_only_over_its_own_entrys_lanes() {
        // Provenance is the scope key, so the same union rule gives an entry
        // filter a narrower reference set: two `[[check]]` entries carrying the
        // same pattern are two filters, and one living cannot cover the other.
        let live_entry = sweep_with_filters(
            "workspace",
            vec![DeclaredFilter {
                kind: FilterKind::Skip,
                pattern: "shared_name".into(),
                package: None,
                origin: FilterOrigin::Entry("workspace".into()),
            }],
            false,
        );
        let dead_entry = sweep_with_filters(
            "instrumented",
            vec![DeclaredFilter {
                kind: FilterKind::Skip,
                pattern: "shared_name".into(),
                package: None,
                origin: FilterOrigin::Entry("instrumented".into()),
            }],
            false,
        );
        let wide = candidates(&[("core", "shared_name_test")]);
        let scoped = candidates(&[("data", "unrelated")]);
        assert_eq!(
            dead_over(&[(&live_entry, &wide), (&dead_entry, &scoped)]),
            vec!["skip \"shared_name\""]
        );
    }

    #[test]
    fn a_skip_matching_nothing_is_dead_and_a_matching_one_is_not() {
        let sweep = sweep_with_filters(
            "default",
            vec![
                filter(FilterKind::Skip, "serial_tests::"),
                filter(FilterKind::Skip, "renamed_away"),
            ],
            false,
        );
        let cands = candidates(&[("core", "serial_tests::a"), ("core", "plain")]);
        assert_eq!(
            dead_labels(&sweep, &cands, &BTreeSet::new()),
            vec!["skip \"renamed_away\""]
        );
    }

    #[test]
    fn a_filter_is_judged_against_the_lanes_binaries_not_the_shapes_universe() {
        // The shape's universe carries `tape::budget`, but this lane narrows to
        // one target with `--test`, so the skip removes nothing HERE. Judged
        // against the wider universe it would read as alive.
        let sweep = sweep_with_filters(
            "default",
            vec![filter(FilterKind::Skip, "tape::budget")],
            false,
        );
        let lane_only = candidates(&[("core", "unit::a")]);
        assert_eq!(
            dead_labels(&sweep, &lane_only, &BTreeSet::new()),
            vec!["skip \"tape::budget\""]
        );

        let whole_shape = candidates(&[("core", "unit::a"), ("core", "tape::budget")]);
        assert!(dead_labels(&sweep, &whole_shape, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn each_only_is_asserted_individually() {
        // libtest ORs positional filters, so this lane runs tests and looks
        // healthy. Folding the assertion the way libtest folds the filters
        // would let the live sibling cover for the dead one.
        let sweep = sweep_with_filters(
            "default",
            vec![
                filter(FilterKind::Only, "read_market_latency"),
                filter(FilterKind::Only, "write_market_latency"),
            ],
            false,
        );
        let cands = candidates(&[("core", "read_market_latency_p99")]);
        assert_eq!(
            dead_labels(&sweep, &cands, &BTreeSet::new()),
            vec!["only \"write_market_latency\""]
        );
    }

    #[test]
    fn an_only_whose_every_match_is_skipped_or_ignored_is_dead() {
        // "Matched something" is satisfied here and the lane still evaluates
        // nothing - the vanished gate.
        let sweep = sweep_with_filters(
            "default",
            vec![
                filter(FilterKind::Skip, "_slow"),
                filter(FilterKind::Only, "latency"),
            ],
            false,
        );
        let cands = candidates(&[("core", "latency_slow"), ("core", "other")]);
        assert_eq!(
            dead_labels(&sweep, &cands, &BTreeSet::new()),
            vec!["only \"latency\""]
        );

        // Same shape via `#[ignore]` rather than a skip.
        let sweep = sweep_with_filters("default", vec![filter(FilterKind::Only, "latency")], false);
        let ignored: BTreeSet<(String, String)> = candidates(&[("core", "latency_manual")])
            .into_iter()
            .collect();
        let cands = candidates(&[("core", "latency_manual")]);
        assert_eq!(
            dead_labels(&sweep, &cands, &ignored),
            vec!["only \"latency\""]
        );

        // ...and alive again once the lane lifts the ignore.
        let lifted = sweep_with_filters("default", sweep.filters.filters.clone(), true);
        assert!(dead_labels(&lifted, &cands, &ignored).is_empty());
    }

    #[test]
    fn a_qualified_skip_is_dead_when_its_package_has_no_match() {
        let mut scoped = filter(FilterKind::Skip, "serial_tests::");
        scoped.package = Some("nautilus-infrastructure".into());
        let sweep = sweep_with_filters("default", vec![scoped], false);
        let cands = candidates(&[("nautilus-backtest", "serial_tests::t")]);
        assert_eq!(
            dead_labels(&sweep, &cands, &BTreeSet::new()),
            vec!["skip \"serial_tests::\" (package nautilus-infrastructure)"]
        );

        let cands = candidates(&[("nautilus-infrastructure", "serial_tests::t")]);
        assert!(dead_labels(&sweep, &cands, &BTreeSet::new()).is_empty());
    }

    fn unit(package: &str, kind: &str, target: &str) -> BinaryUnit {
        BinaryUnit {
            package_id: format!("path+file:///x/{package}#{package}@0.1.0"),
            package: package.into(),
            kind: kind.into(),
            target: target.into(),
        }
    }

    fn lib(package: &str) -> BinaryUnit {
        unit(package, "lib", package)
    }

    fn set(pairs: &[(BinaryUnit, &str)]) -> BTreeSet<(BinaryUnit, String)> {
        pairs
            .iter()
            .map(|(u, t)| (u.clone(), (*t).to_owned()))
            .collect()
    }

    fn entry(pattern: &str, issue: &str) -> QuarantineEntry {
        QuarantineEntry {
            pattern: Some(pattern.into()),
            package: None,
            category: None,
            issue: issue.into(),
            reason: "test".into(),
        }
    }

    fn stats_of(shapes: &[ShapeCoverage], q: &[QuarantineEntry]) -> CoverageStats {
        classify(shapes, q).stats
    }

    #[test]
    fn pairs_are_per_shape_not_per_name() {
        // The serial_tests:: hole: selected in the default shape's serial lane,
        // skipped in the ffi shape - name-level accounting would call it
        // covered, pair-level accounting reports the ffi pair.
        let core = lib("core");
        let shapes = vec![
            ShapeCoverage {
                curated: false,
                label: "tier1/default".into(),
                universe: set(&[(core.clone(), "serial_tests::a"), (core.clone(), "plain")]),
                ignored: set(&[]),
                selected: set(&[(core.clone(), "serial_tests::a"), (core.clone(), "plain")]),
            },
            ShapeCoverage {
                curated: false,
                label: "tier1/ffi".into(),
                universe: set(&[(core.clone(), "serial_tests::a"), (core.clone(), "plain")]),
                ignored: set(&[]),
                selected: set(&[(core, "plain")]),
            },
        ];
        let report = classify(&shapes, &[]);
        assert_eq!(report.stats.orphaned, 1);
        assert_eq!(report.orphans, vec!["tier1/ffi/core/serial_tests::a"]);

        // A quarantine entry justifies exactly that pair.
        let q = vec![entry("serial_tests::", "B14")];
        let report = classify(&shapes, &q);
        assert_eq!(report.stats.orphaned, 0);
        assert_eq!(report.per_entry, vec![1]);
    }

    #[test]
    fn ignored_pairs_count_separately() {
        let core = lib("core");
        let shapes = vec![ShapeCoverage {
            curated: false,
            label: "default".into(),
            universe: set(&[(core.clone(), "a"), (core.clone(), "slow_manual")]),
            ignored: set(&[(core.clone(), "slow_manual")]),
            selected: set(&[(core, "a")]),
        }];
        let stats = stats_of(&shapes, &[]);
        assert_eq!(stats.ignored, 1);
        assert_eq!(stats.orphaned, 0);
        assert_eq!(stats.selected, 1);
    }

    #[test]
    fn most_specific_entry_gets_the_credit() {
        let core = lib("core");
        let shapes = vec![ShapeCoverage {
            curated: false,
            label: "default".into(),
            universe: set(&[(core, "test_bar_roundtrip")]),
            ignored: set(&[]),
            selected: set(&[]),
        }];
        // "roundtrip" (9) is longer than "test_bar" (8): credit index 1.
        let q = vec![entry("test_bar", "B50"), entry("roundtrip", "B99")];
        let report = classify(&shapes, &q);
        assert_eq!(report.per_entry, vec![0, 1]);
    }

    #[test]
    fn narrower_nested_pattern_is_not_starved() {
        // A broad `test_bar` entry declared before a narrower
        // `test_bar_roundtrip` used to absorb the roundtrip pair.
        let core = lib("core");
        let shapes = vec![ShapeCoverage {
            curated: false,
            label: "default".into(),
            universe: set(&[
                (core.clone(), "test_bar_basic"),
                (core, "test_bar_roundtrip"),
            ]),
            ignored: set(&[]),
            selected: set(&[]),
        }];
        let q = vec![entry("test_bar", "B50"), entry("test_bar_roundtrip", "B51")];
        let report = classify(&shapes, &q);
        assert_eq!(report.per_entry, vec![1, 1]);
        assert_eq!(report.stats.orphaned, 0);
    }

    #[test]
    fn curated_shape_exempts_non_selected_pairs_without_touching_quarantine() {
        let live = lib("live");
        let shapes = vec![ShapeCoverage {
            curated: true,
            label: "sim/sim-live".into(),
            universe: set(&[
                (live.clone(), "targeted"),
                (live.clone(), "rest_a"),
                (live.clone(), "rest_b"),
            ]),
            ignored: set(&[]),
            selected: set(&[(live, "targeted")]),
        }];
        let q = vec![entry("rest_", "B60")];
        let report = classify(&shapes, &q);
        assert_eq!(report.stats.selected, 1);
        assert_eq!(report.stats.curated, 2);
        assert_eq!(report.stats.orphaned, 0);
        assert_eq!(report.per_entry, vec![0]);
    }

    #[test]
    fn non_curated_shape_gets_no_exemption() {
        let common = lib("common");
        let shapes = vec![ShapeCoverage {
            curated: false,
            label: "sim/sim-common".into(),
            universe: set(&[(common.clone(), "a"), (common.clone(), "b")]),
            ignored: set(&[]),
            selected: set(&[(common, "a")]),
        }];
        let report = classify(&shapes, &[]);
        assert_eq!(report.stats.curated, 0);
        assert_eq!(report.stats.orphaned, 1);
        assert_eq!(report.orphans, vec!["sim/sim-common/common/b"]);
    }

    // The collision shape measured on nautilus-infrastructure: two
    // binaries in one package define the same test path. Two pairs, and one
    // package-scoped quarantine entry spans both.
    #[test]
    fn a_test_path_shared_by_two_binaries_is_two_pairs_one_entry() {
        let redis = unit("nautilus-infrastructure", "test", "test_cache_redis");
        let postgres = unit("nautilus-infrastructure", "test", "test_cache_postgres");
        let shapes = vec![ShapeCoverage {
            curated: false,
            label: "serial/default".into(),
            universe: set(&[(redis, "serial_tests::t"), (postgres, "serial_tests::t")]),
            ignored: set(&[]),
            selected: set(&[]),
        }];
        let mut scoped = entry("serial_tests::", "B51");
        scoped.package = Some("nautilus-infrastructure".into());
        let report = classify(&shapes, &[scoped]);
        assert_eq!(report.stats.pairs, 2);
        assert_eq!(report.per_entry, vec![2]);
        assert_eq!(report.stats.orphaned, 0);
    }

    #[test]
    fn package_scoped_entry_does_not_absorb_other_packages() {
        // A pattern written for infrastructure must not justify a same-named
        // pair in backtest, or a test that later stops running lands as
        // accounted instead of orphaned. The scope compares the package, never
        // the whole binary id.
        let shapes = vec![ShapeCoverage {
            curated: false,
            label: "serial/default".into(),
            universe: set(&[
                (
                    unit("nautilus-infrastructure", "test", "test_cache_redis"),
                    "serial_tests::t",
                ),
                (
                    unit("nautilus-backtest", "test", "regress"),
                    "serial_tests::t",
                ),
            ]),
            ignored: set(&[]),
            selected: set(&[]),
        }];
        let mut scoped = entry("serial_tests::", "B51");
        scoped.package = Some("nautilus-infrastructure".into());
        let report = classify(&shapes, &[scoped]);
        assert_eq!(report.per_entry, vec![1]);
        assert_eq!(
            report.orphans,
            vec!["serial/default/nautilus-backtest::regress/serial_tests::t"]
        );
    }
}
