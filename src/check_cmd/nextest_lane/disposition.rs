//! The nextest lane's coverage accounting: what a listing means, and which
//! non-run pairs the ledger is allowed to accept.
//!
//! brokkr links nextest (see Cargo.toml) and reads `list::TestList` directly,
//! so nothing here parses JSON. What it does own is the mapping from nextest's
//! per-testcase verdict to the ledger buckets `coverage` already speaks in
//! (selected / ignored / quarantined / orphaned), and that mapping is a policy
//! decision rather than a transcription - see `Disposition`.
//!
//! The enumeration-is-ground-truth rule from `coverage` is unchanged and is the
//! reason this is a thin classifier: brokkr does not re-derive which tests a
//! lane selects, it asks nextest and reads the answer. The one predicate brokkr
//! evaluated itself (`QualifiedSkip`, because libtest has no package scoping)
//! becomes `package(X) & test(~Y)` and stops being ours.
//!
//! THE UNIVERSE MUST COME FROM ITS OWN LISTING, never from a lane's.
//!
//! It looks like it comes free: a listing under a test-only filterset carries
//! EVERY testcase, marking the unselected ones `mismatch/expression`, so one
//! listing per lane appears to yield both the lane's selection and the shape's
//! universe. It does, right up until a lane's expression scopes by package -
//! and `package(X) & test(~Y)` is precisely what `QualifiedSkip` ports into.
//!
//! Measured against cargo-nextest 0.9.143 on a two-package workspace:
//! `-E 'test(~shared_name)'` lists all 7 testcases (`test-count: 7`), while
//! `-E 'package(pkg-a) & test(~shared_name)'` reports pkg-b's suite as
//! `status: "skipped"` with an EMPTY testcase map and `test-count: 4`. The
//! universe silently shrinks by a whole binary, and every pair in it would read
//! as accounted-for rather than orphaned.
//!
//! So: one unfiltered per-binary listing per build shape resolution
//! establishes the universe (the `prepare` phase's `list_universe`), and
//! lane listings - the engine's included - are only ever read for their
//! selections, and for whether an empty one is a wrong run ([`LaneInventory`]).
//!
//! Default filters do not exist in this model. The engine runs under a
//! brokkr-synthesized config (see the parent module and its `engine_config`) that declares none, and
//! every listing passes `FilterBound::All` - so a `default-filter` verdict
//! reaching the classifier means a foreign config got a vote it must not
//! have, and it is refused (`Unclassified`), never bucketed. An earlier
//! design honoured the checkout's `.config/nextest.toml` and grew a
//! pin/bless/drift apparatus to police it; that whole layer died when the
//! lane moved to the synthesized config, because brokkr.toml is the only
//! authority over what a gate runs and claims.

use nextest_metadata::{FilterMatch, MismatchReason};

// The pair a nextest lane's testcase becomes is the same as every other
// lane's - (shape, resolution, binary unit, test), see accounting.rs - with
// the engine's `RustBinaryId` mapped onto the binary unit through the lane's
// artifact index. A package with several test targets has one binary per
// target, so two integration binaries that both define `serial_tests::test_x`
// are two pairs (nautilus' B51 entry covers five binaries inside
// `nautilus-infrastructure`, four `tests/` binaries plus the lib).

/// What the ledger does with one testcase under one lane's listing.
///
/// Only [`Disposition::Selected`] and [`Disposition::Ignored`] are terminal on
/// their own; everything else has to be justified by another lane selecting
/// the pair, or by a `[[quarantine]]` entry, or it orphans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Disposition {
    /// The lane runs this pair.
    Selected,
    /// `#[ignore]` at the source and the lane does not lift it. Counted and
    /// reported, never fatal - the same lane policy the libtest path applies.
    Ignored,
    /// The lane's filterset does not select it. An orphan unless some other
    /// lane runs it or a quarantine entry justifies it.
    Unmatched,
    /// A reason the ledger has no policy for: a default-filter verdict (which
    /// cannot occur under the brokkr-synthesized config and would mean a
    /// foreign config got a vote), benchmark-mode filtering, partitioning,
    /// rerun-already-passed, string filters, or a variant added to nextest's
    /// `#[non_exhaustive]` enum after this was written. Refused rather than
    /// bucketed - see `classify`.
    Unclassified,
}

impl Disposition {
    /// Does this disposition settle the pair without needing another lane or a
    /// quarantine entry? Read by the classifier's tests, which pin the policy.
    #[cfg(test)]
    fn is_terminal(self) -> bool {
        matches!(self, Disposition::Selected | Disposition::Ignored)
    }
}

/// Classify one testcase's filter verdict.
///
/// TWO POLICY NOTES, both load-bearing, both measured against cargo-nextest
/// 0.9.143 rather than read off the docs:
///
/// 1. `MismatchReason` is PRIORITY-ORDERED, not a partition. A test that is
///    both `#[ignore]`d and unmatched by the lane's filterset reports
///    `Ignored`, never `Expression` - so on a single listing it lands in the
///    legitimate terminal bucket and CANNOT be detected as an orphan. The
///    libtest path has the same effective policy (ignored is credited before
///    orphaning), so this is not a regression, but it stops being brokkr's
///    ordering to change. That credit comes from the shape's universe, where
///    the test is ignored at the source: the lane itself re-checks the name
///    filters and leaves a rejected ignored test out of its selection.
///
///    DECIDED: one listing, inheriting nextest's precedence. A second listing
///    under `--run-ignored all` would report that same test as `Expression` and
///    hand the precedence back, but the only thing it buys is detecting a test
///    that is both `#[ignore]`d and matched by no lane - and there is nothing to
///    do with that. The remedy for an orphan is "cover it or quarantine it";
///    an ignored test needs neither, and its own attribute says so in-tree.
///
///    What settles it is that the single-listing scheme self-heals exactly when
///    the information starts to matter: delete the `#[ignore]` and the verdict
///    flips from `Ignored` to `Expression`, the pair orphans, and the gate
///    fails. nextest's precedence hides the condition only while it is
///    harmless.
///
///    Residual, stated: someone can `#[ignore]` a test to get it out of the
///    audit undetectably. That is true of the libtest path today (ignored is
///    credited before orphaning), so it is not a regression, and it is a
///    source-visible act rather than a config one.
///
/// 2. Unknown reasons are [`Disposition::Unclassified`] rather than folded into
///    the nearest bucket. `MismatchReason` is `#[non_exhaustive]`, and the
///    failure mode of guessing is a pair silently accounted as justified. A
///    ledger that cannot say why a test did not run has not audited it.
///
/// Feeds the nextest lane's preparation (`prepare_nextest`), whose selection
/// `coverage`'s `classify` reads from the plan; this only says what one
/// testcase's verdict means.
pub(super) fn classify(filter_match: &FilterMatch) -> Disposition {
    match filter_match {
        FilterMatch::Matches => Disposition::Selected,
        FilterMatch::Mismatch { reason } => match reason {
            MismatchReason::Ignored => Disposition::Ignored,
            // `Expression` is a filterset mismatch (brokkr's qualified
            // skips); `String` is a pattern mismatch (brokkr's `skip`/`only`
            // riding nextest's libtest pattern emulation). Both are brokkr's
            // own filter surfaces, so both are the ordinary
            // needs-another-lane-or-a-quarantine verdict.
            MismatchReason::Expression | MismatchReason::String => Disposition::Unmatched,
            // Cannot occur under the brokkr-synthesized config (which
            // declares no default-filter) - so if it does, a foreign config
            // got a vote, and refusing is the only honest reading.
            MismatchReason::DefaultFilter
            | MismatchReason::NotBenchmark
            | MismatchReason::Partition
            | MismatchReason::RerunAlreadyPassed => Disposition::Unclassified,
            _ => Disposition::Unclassified,
        },
    }
}

/// What one lane's build and listing hold, counted from the engine's
/// verdicts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LaneInventory {
    /// Test binaries the build produced.
    pub(super) binaries: usize,
    /// Binaries the filterset ruled out whole. The engine never lists one, so
    /// what it holds is unknown.
    pub(super) skipped_binaries: usize,
    /// Tests and benchmark functions the lane runs.
    pub(super) runnable: usize,
    /// `#[ignore]`d tests the lane's name filters admit and it doesn't lift.
    pub(super) ignored: usize,
    /// Tests that would run without the lane's filters. Exactly those: the
    /// engine reports an ignored test as ignored whatever else rejects it.
    pub(super) unmatched: usize,
    /// `#[ignore]`d tests the name filters reject too, which libtest counts
    /// as filtered out.
    pub(super) unmatched_ignored: usize,
}

/// What a lane's inventory gives it to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LaneWork {
    Runnable,
    /// The suite is empty, or everything the lane admits is ignored at the
    /// source: a pass that ran nothing, reported as one.
    Empty,
    /// The lane's own filters left it nothing: a wrong run.
    FilteredOut,
    /// Nothing was built to run: a wrong run.
    NoBinaries,
}

impl LaneInventory {
    /// Tests libtest would count as filtered out.
    pub(super) fn filtered_out(&self) -> usize {
        self.unmatched + self.unmatched_ignored
    }

    pub(super) fn work(&self) -> LaneWork {
        if self.runnable > 0 {
            return LaneWork::Runnable;
        }
        if self.binaries == 0 {
            return LaneWork::NoBinaries;
        }
        let admits_nothing = self.ignored == 0 && self.unmatched_ignored > 0;
        if self.unmatched > 0 || self.skipped_binaries > 0 || admits_nothing {
            return LaneWork::FilteredOut;
        }
        LaneWork::Empty
    }
}

#[cfg(test)]
mod lane_work_tests {
    use super::{LaneInventory, LaneWork};

    #[test]
    fn only_a_lane_whose_filters_removed_nothing_may_be_empty() {
        let one = LaneInventory {
            binaries: 1,
            ..LaneInventory::default()
        };
        assert_eq!(one.work(), LaneWork::Empty);
        assert_eq!(LaneInventory { ignored: 2, ..one }.work(), LaneWork::Empty);
        assert_eq!(LaneInventory::default().work(), LaneWork::NoBinaries);
        for filtered in [
            LaneInventory {
                unmatched: 1,
                ..one
            },
            LaneInventory {
                unmatched: 1,
                ignored: 1,
                ..one
            },
            LaneInventory {
                unmatched_ignored: 1,
                ..one
            },
            LaneInventory {
                skipped_binaries: 1,
                ..one
            },
        ] {
            assert_eq!(filtered.work(), LaneWork::FilteredOut, "{filtered:?}");
            let running = LaneInventory {
                runnable: 1,
                ..filtered
            };
            assert_eq!(running.work(), LaneWork::Runnable);
        }
    }
}

#[cfg(test)]
mod nextest_classify_tests {
    use super::*;

    fn mismatch(reason: MismatchReason) -> FilterMatch {
        FilterMatch::Mismatch { reason }
    }

    #[test]
    fn matches_is_selected_and_terminal() {
        assert_eq!(classify(&FilterMatch::Matches), Disposition::Selected);
        assert!(Disposition::Selected.is_terminal());
    }

    #[test]
    fn ignored_is_terminal_but_unmatched_is_not() {
        assert_eq!(
            classify(&mismatch(MismatchReason::Ignored)),
            Disposition::Ignored
        );
        assert!(Disposition::Ignored.is_terminal());

        // Both of brokkr's own filter surfaces: filtersets (qualified
        // skips) report `Expression`, pattern filters (`skip`/`only`)
        // report `String`.
        for reason in [MismatchReason::Expression, MismatchReason::String] {
            assert_eq!(classify(&mismatch(reason)), Disposition::Unmatched);
        }
        assert!(!Disposition::Unmatched.is_terminal());
    }

    // The bucket that must never be silently absorbed: an unrun pair whose
    // reason the ledger has no policy for is not an audited pair. That now
    // includes `DefaultFilter`: under the brokkr-synthesized config the
    // verdict cannot occur, so its appearance means a foreign config voted.
    #[test]
    fn reasons_without_a_policy_are_unclassified_and_not_terminal() {
        for reason in [
            MismatchReason::DefaultFilter,
            MismatchReason::NotBenchmark,
            MismatchReason::Partition,
            MismatchReason::RerunAlreadyPassed,
        ] {
            let d = classify(&mismatch(reason));
            assert_eq!(d, Disposition::Unclassified, "reason {reason:?}");
            assert!(!d.is_terminal(), "reason {reason:?}");
        }
    }
}
