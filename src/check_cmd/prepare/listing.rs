//! Listing a lane's built binaries: the libtest argv a lane lists with, one
//! binary's listings, and the inventory of every resolution a lane built.
//!
//! What listing decides is per binary - which argv, whether a `harness =
//! false` target may be executed to ask, whether a failed listing fails the
//! lane or keeps the binary unlisted, whether the unfiltered existence
//! listing is taken. When it runs is the parent's decision: `prepare` lists
//! only after the lane's authoritative build and its snapshot, and accepts
//! the result only after the snapshot is rechecked.

use std::collections::BTreeSet;

use super::super::BinaryUnit;
use super::super::artifacts::{
    TestBinary, drop_excluded, filter_binaries, refuse_stale_exclusions,
};
use super::super::direct_runtime::{DirectRuntime, binary_list};
use super::super::selection::CargoTargetSelector;
use super::{
    BuiltResolutions, Digests, Existence, ExistenceFailure, PreparedBinary, PreparedResolution,
};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::PlannedSweep;
use crate::test_runner::{self, HashSite};

/// How a lane's binaries are listed, by the lane's kind and claim.
#[derive(Clone, Copy)]
pub(super) enum ListingPolicy {
    /// The parallel and isolated lanes. Every binary is listed by executing
    /// `--list`, a `harness = false` target included, exactly as these lanes
    /// did before preparation existed: a custom harness that answers with a
    /// valid libtest listing is enumerated and run, and one that does not
    /// fails the lane cleanly ([`binary_list`]). These lanes drive every
    /// binary through libtest's protocol and run only the names a listing
    /// returned, so keeping an unlistable binary as unlisted would skip the
    /// target silently. The sweep's exclusions are validated against the
    /// whole build, every resolution and every binary before the selectors
    /// narrow it, before anything is listed, then applied.
    Direct,
    /// A serial lane under a certifying claim. It cannot keep an
    /// unenumerable binary (its tests would be outside the claim): it lists
    /// every binary, a custom harness included, and a listing that is not a
    /// libtest one fails the lane. No existence listing: a certifying run
    /// judges filter liveness against its policy universe.
    CertifyingSerial,
    /// A serial lane that is not certifying ([`list_binary_or_unlisted`]).
    PartialSerial,
}

/// What one lane lists with, beside the build.
pub(super) struct ListingRequest<'a> {
    pub(super) sweep: &'a PlannedSweep,
    /// The forwarded libtest args, positional TESTNAME first.
    pub(super) libtest_extra: &'a [String],
    /// The sweep's and the forwarded target selectors.
    pub(super) target_filters: &'a [CargoTargetSelector],
    pub(super) env_refs: &'a [(&'a str, &'a str)],
    pub(super) runtime: &'a dyn Fn(&Option<String>) -> Result<&'a DirectRuntime, DevError>,
    /// Whether to take each binary's unfiltered listing ([`wants_existence`]).
    pub(super) existence: bool,
    pub(super) digests: Digests<'a>,
}

/// A lane's listed inventory, for the parent to record on the lane.
pub(super) struct Listed {
    /// Every binary built, before the selectors or exclusions narrowed it.
    pub(super) enumerated: usize,
    /// Tests dropped by a package-qualified skip.
    pub(super) pkg_skipped: usize,
    /// One per resolution in build order, an emptied one included: the lane's
    /// re-verification rebuilds each from its recorded selection.
    pub(super) resolutions: Vec<PreparedResolution>,
    /// The exclusions applied, for the re-verification to hold out the same
    /// binaries. Empty on a serial lane, whose selection cargo makes.
    pub(super) target_exclusions: Vec<crate::profile::TargetName>,
}

/// List every binary of every resolution a lane built, under `policy`.
pub(super) fn list_resolutions(
    console: &ConsoleSession,
    request: &ListingRequest<'_>,
    policy: ListingPolicy,
    built: BuiltResolutions,
) -> Result<Listed, DevError> {
    let sweep = request.sweep;
    let filter_args = lane_filter_args(sweep, request.libtest_extra);
    let target_exclusions = match policy {
        ListingPolicy::Direct => {
            refuse_stale_exclusions(
                &sweep.label,
                sweep.lane_filters(),
                built.iter().flat_map(|(_, _, binaries)| binaries.iter()),
            )?;
            sweep.lane_filters().exclude.clone()
        }
        ListingPolicy::CertifyingSerial | ListingPolicy::PartialSerial => Vec::new(),
    };
    let mut listed = Listed {
        enumerated: 0,
        pkg_skipped: 0,
        resolutions: Vec::new(),
        target_exclusions,
    };
    for (resolution, selection, binaries) in built {
        let runtime = (request.runtime)(&resolution)?;
        listed.enumerated += binaries.len();
        let selected = filter_binaries(&binaries, request.target_filters);
        let selected = match policy {
            ListingPolicy::Direct => drop_excluded(selected, sweep.lane_filters()),
            ListingPolicy::CertifyingSerial | ListingPolicy::PartialSerial => selected,
        };
        let mut out = Vec::new();
        for b in selected {
            let pkg_skipped = &mut listed.pkg_skipped;
            out.push(match policy {
                ListingPolicy::Direct => list_binary(
                    console,
                    sweep,
                    b,
                    &filter_args,
                    request.env_refs,
                    runtime,
                    pkg_skipped,
                    request.existence,
                    request.digests,
                )?,
                ListingPolicy::CertifyingSerial => list_binary(
                    console,
                    sweep,
                    b,
                    &filter_args,
                    request.env_refs,
                    runtime,
                    pkg_skipped,
                    false,
                    request.digests,
                )?,
                ListingPolicy::PartialSerial => list_binary_or_unlisted(
                    console,
                    sweep,
                    b,
                    &filter_args,
                    request.env_refs,
                    runtime,
                    pkg_skipped,
                    request.existence,
                    request.digests,
                )?,
            });
        }
        listed.resolutions.push(PreparedResolution {
            resolution,
            selection,
            binaries: out,
        });
    }
    Ok(listed)
}

/// The libtest argv that selects what a lane runs: its positional filters,
/// its `skip`/`include_ignored` args, and any forwarded ones.
pub(in crate::check_cmd) fn lane_filter_args(
    sweep: &PlannedSweep,
    libtest_extra: &[String],
) -> Vec<String> {
    let filters = sweep.lane_filters();
    let mut args = filters.name_filters();
    args.extend(filters.libtest_args());
    args.extend(libtest_extra.iter().cloned());
    args
}

/// The argv of a lane's ignored-only listing: its filter args with
/// `--ignored` added and `--include-ignored` taken out. libtest's `--list`
/// includes `#[ignore]`d names whatever the flags, so the ignored subset
/// comes from `--ignored`, which lists only them - and libtest refuses
/// `--ignored` beside `--include-ignored` outright, so a lane that lifts
/// `#[ignore]` would fail this listing, and with it its preparation. An
/// `--ignored` the lane already carries is replaced, not doubled: getopts
/// refuses a repeated flag. A flag-shaped operand such as `--skip --ignored`
/// stays with its option.
fn ignored_listing_args<'a>(filter_args: &[&'a str]) -> Vec<&'a str> {
    test_runner::LibtestArgs::ignored_listing_args(filter_args)
}

/// Whether a lane's binaries get the auxiliary unfiltered listing
/// ([`existence_listing`]) a non-certifying run judges filter liveness on.
///
/// Only where the judgement can be sound: a certifying run judges against its
/// policy universe instead; a sweep with no `skip`/`only` has nothing to judge;
/// and a run with a positional TESTNAME or forwarded libtest args is left
/// unjudged. The verdict is about the configured filters under libtest's
/// default substring rule.
pub(super) fn wants_existence(
    certifying: bool,
    sweep: &PlannedSweep,
    libtest_extra: &[String],
) -> bool {
    !certifying && !sweep.lane_filters().filters.is_empty() && libtest_extra.is_empty()
}

/// One binary's unfiltered listing, the same two listings a certifying
/// universe takes (`--include-ignored --list`, `--ignored --list`). Auxiliary:
/// a failure is held back as evidence for the lane's unknown liveness. The
/// execution inventory stays usable. An interrupt still propagates.
fn existence_listing(
    console: &ConsoleSession,
    binary: &TestBinary,
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
) -> Result<Result<Existence, ExistenceFailure>, DevError> {
    let list = |flag: &'static str| {
        let (listed, mut held) =
            console.capture_errors(|| binary_list(console, binary, &[flag], env_refs, runtime));
        match listed {
            Ok(listing) => return Ok(Ok(listing)),
            Err(DevError::Interrupted) => return Err(DevError::Interrupted),
            _ if crate::shutdown::should_unwind() => return Err(DevError::Interrupted),
            Err(DevError::ReportedDiagnostic(_)) if !held.is_empty() => {}
            Err(error) => held.push(error.to_string()),
        }
        if held.is_empty() {
            held.push("no complete listing returned".into());
        }
        Ok(Err(ExistenceFailure {
            flag,
            detail: held.join("\n"),
        }))
    };
    let all = match list("--include-ignored")? {
        Ok(listing) => listing,
        Err(failure) => return Ok(Err(failure)),
    };
    Ok(list("--ignored")?.map(|ignored| Existence {
        all: all.tests,
        ignored: ignored.tests.into_iter().collect(),
    }))
}

/// List one binary under a lane's filters: its selected names (qualified skips
/// out) and its ignored ones, plus its unfiltered listing when `existence`.
#[allow(clippy::too_many_arguments)]
fn list_binary(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    binary: &TestBinary,
    filter_args: &[String],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
    pkg_skipped: &mut usize,
    existence: bool,
    digests: Digests<'_>,
) -> Result<PreparedBinary, DevError> {
    let args: Vec<&str> = filter_args.iter().map(String::as_str).collect();
    let start = std::time::Instant::now();
    let listed = binary_list(console, binary, &args, env_refs, runtime)?;
    let ignored_args = ignored_listing_args(&args);
    let ignored = binary_list(console, binary, &ignored_args, env_refs, runtime)?;
    if binary.selector_kind() == "test"
        && filter_args.is_empty()
        && sweep.lane_filters().filters.is_empty()
        && listed.tests.is_empty()
        && listed.benchmarks.is_empty()
        && ignored.tests.is_empty()
        && ignored.benchmarks.is_empty()
    {
        crate::recording::interval("empty_listing", start, start.elapsed(), || {
            serde_json::json!({
                "lane": crate::recording::label(&sweep.label),
                "program": BinaryUnit::of(binary).id(),
                "executable": crate::recording::identity(&binary.executable)
            })
        });
    }
    let mut selected = Vec::new();
    let filters = sweep.lane_filters();
    for t in listed.tests {
        if filters
            .skips()
            .filter(|skip| skip.package.is_some())
            .any(|skip| skip.matches(&binary.package, &t))
        {
            *pkg_skipped += 1;
            continue;
        }
        selected.push(t);
    }
    let hash = digests.of(&binary.executable, HashSite::Listing)?;
    let existence = if existence {
        Some(existence_listing(console, binary, env_refs, runtime)?)
    } else {
        None
    };
    Ok(PreparedBinary {
        unit: BinaryUnit::of(binary),
        binary: binary.clone(),
        hash,
        unlisted: None,
        selected,
        ignored: ignored.tests.into_iter().collect(),
        benchmarks: listed.benchmarks,
        existence,
    })
}

/// [`list_binary`] for a serial lane that is not certifying: a binary that cannot be
/// listed is kept, with no tests and the reason, rather than costing the lane
/// its whole inventory. The error `list_binary` would print is held back and
/// becomes the reason; the lane itself runs the binary through cargo as ever.
#[allow(clippy::too_many_arguments)]
fn list_binary_or_unlisted(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    binary: &TestBinary,
    filter_args: &[String],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
    pkg_skipped: &mut usize,
    existence: bool,
    digests: Digests<'_>,
) -> Result<PreparedBinary, DevError> {
    // The one place preparation executes binaries where nothing listed them
    // before: a serial lane under a partial profile ran them through cargo
    // only. A target whose manifest says `harness = false` is arbitrary code
    // that may ignore `--list` and run its real workload, so here it is never
    // executed to ask - the manifest already answers the question. (Every
    // lane that listed binaries before preparation existed still does.)
    if let Some(why) = custom_harness_reason(binary) {
        return unlisted_binary(binary, why, digests);
    }
    let (listed, held) = console.capture_errors(|| {
        list_binary(
            console,
            sweep,
            binary,
            filter_args,
            env_refs,
            runtime,
            pkg_skipped,
            existence,
            digests,
        )
    });
    match listed {
        Err(DevError::ReportedDiagnostic(report)) => {
            unlisted_binary(binary, report.message().trim_end().to_owned(), digests)
        }
        Err(error) => {
            for line in &held {
                console.error(line);
            }
            Err(error)
        }
        Ok(binary) => Ok(binary),
    }
}

/// Why `binary` is known not to be a libtest harness from its manifest alone,
/// without running it: `harness = false` (`check_cmd::harness`), or a
/// manifest that cannot be read to tell - an unknown is not run on the chance
/// that it lists.
fn custom_harness_reason(binary: &TestBinary) -> Option<String> {
    match crate::check_cmd::harness::eligibility(std::slice::from_ref(binary)) {
        Ok(e) if e.excluded.is_empty() => None,
        Ok(_) => Some(
            "its manifest declares `harness = false`, so it is arbitrary code with no libtest listing; \
             it was not run to ask"
                .to_owned(),
        ),
        Err(e) => Some(format!("{e}; it was not run to ask")),
    }
}

/// A binary kept in the inventory with no tests and the reason: its identity
/// (content hash) is still recorded.
fn unlisted_binary(
    binary: &TestBinary,
    why: String,
    digests: Digests<'_>,
) -> Result<PreparedBinary, DevError> {
    let hash = digests.of(&binary.executable, HashSite::Listing)?;
    Ok(PreparedBinary {
        unit: BinaryUnit::of(binary),
        binary: binary.clone(),
        hash,
        unlisted: Some(why),
        selected: Vec::new(),
        ignored: BTreeSet::new(),
        benchmarks: Vec::new(),
        existence: None,
    })
}

#[cfg(test)]
mod listing_tests {
    #![allow(clippy::unwrap_used)]

    use super::super::fixtures::{listing_harness, marker_harness, planned};
    use super::super::verify::Snapshot;
    use super::*;
    use crate::check_cmd::test_binary_for_tests;

    /// libtest refuses `--ignored` beside `--include-ignored`, so the
    /// ignored-only listing of a lane that lifts `#[ignore]` must drop the
    /// latter - or the lane cannot be prepared at all.
    #[test]
    fn the_ignored_listing_never_carries_include_ignored() {
        let args = ignored_listing_args(&["tests::", "--skip", "slow", "--include-ignored"]);
        assert_eq!(args, vec!["tests::", "--skip", "slow", "--ignored"]);
        assert_eq!(ignored_listing_args(&[]), vec!["--ignored"]);
        // A forwarded `--ignored` is replaced, not doubled: getopts refuses a
        // repeated flag, which failed the listing and so the preparation.
        assert_eq!(
            ignored_listing_args(&["--ignored", "t::"]),
            vec!["t::", "--ignored"]
        );
    }

    /// One resolution's build of `target`.
    fn built(target: &TestBinary) -> BuiltResolutions {
        vec![(
            None,
            vec!["-p".to_owned(), "core".to_owned()],
            vec![target.clone()],
        )]
    }

    /// `list_resolutions` over `built` with no selectors and no forwarded
    /// args.
    fn list(
        label: &str,
        built: BuiltResolutions,
        runtime: &DirectRuntime,
        policy: ListingPolicy,
        digests: Digests<'_>,
    ) -> Result<Listed, DevError> {
        let sweep = planned(crate::profile::SweepDecl {
            label: label.into(),
            ..Default::default()
        });
        list_as(&sweep, built, runtime, policy, false, digests)
    }

    /// [`list`] for a given sweep, taking existence listings when asked.
    fn list_as(
        sweep: &PlannedSweep,
        built: BuiltResolutions,
        runtime: &DirectRuntime,
        policy: ListingPolicy,
        existence: bool,
        digests: Digests<'_>,
    ) -> Result<Listed, DevError> {
        let console = &crate::output::ConsoleSession::new();
        let request = ListingRequest {
            sweep,
            libtest_extra: &[],
            target_filters: &[],
            env_refs: &[],
            runtime: &|_| Ok(runtime),
            existence,
            digests,
        };
        list_resolutions(console, &request, policy, built)
    }

    /// A direct sweep excluding `pattern`.
    fn excluding(pattern: &str) -> PlannedSweep {
        planned(crate::profile::SweepDecl {
            label: "par".into(),
            filters: crate::profile::LaneFilters {
                exclude: vec![crate::profile::TargetName::new(pattern)],
                ..Default::default()
            },
            ..Default::default()
        })
    }

    /// A direct lane's exclusions are judged against its whole build: one
    /// that matches only a later resolution's binary is live, and that
    /// binary is held out of the listing and recorded for the
    /// re-verification. The emptied resolution is still recorded.
    #[test]
    fn a_direct_exclusion_is_judged_over_every_resolution() {
        let (_dir, _calls, target, runtime) = listing_harness("exclusion_later_resolution");
        let slow = test_binary_for_tests("core", "test", "slow");
        let built = vec![
            (Some("a".to_owned()), Vec::new(), vec![target]),
            (Some("b".to_owned()), Vec::new(), vec![slow]),
        ];
        let listed = list_as(
            &excluding("slow"),
            built,
            &runtime,
            ListingPolicy::Direct,
            false,
            Digests::READ,
        )
        .unwrap();
        assert_eq!(listed.enumerated, 2);
        assert_eq!(listed.resolutions.len(), 2);
        assert_eq!(listed.resolutions[0].binaries.len(), 1);
        assert!(listed.resolutions[1].binaries.is_empty());
        assert_eq!(listed.target_exclusions.len(), 1);
    }

    /// A stale exclusion fails a direct lane before any binary is executed.
    #[test]
    fn a_stale_exclusion_refuses_before_listing() {
        let (_dir, marker, target, runtime) = marker_harness("stale_exclusion");
        let result = list_as(
            &excluding("nothing_matches"),
            built(&target),
            &runtime,
            ListingPolicy::Direct,
            false,
            Digests::READ,
        );
        assert!(result.is_err());
        assert!(!marker.exists(), "a binary was listed before the refusal");
    }

    /// Validation case: preparation runs on every partial check, so it must
    /// not execute a `harness = false` target to ask whether it lists. The
    /// executable here would leave a marker if it were run.
    #[test]
    fn a_harness_false_target_is_never_executed_to_list_it() {
        let (_dir, marker, target, runtime) = marker_harness("no_harness_listing");
        let listed = list(
            "ser",
            built(&target),
            &runtime,
            ListingPolicy::PartialSerial,
            Digests::READ,
        )
        .unwrap();
        assert!(!marker.exists(), "the harness = false executable was run");
        let p = &listed.resolutions[0].binaries[0];
        let why = p.unlisted.as_deref().expect("kept as unlisted");
        assert!(
            why.contains("harness = false") && why.contains("not run"),
            "{why}"
        );
        assert!(
            p.selected.is_empty() && !p.hash.is_empty(),
            "still in the inventory by identity"
        );
    }

    /// The parallel and isolated lanes' preparation lists a `harness = false`
    /// target exactly as before preparation existed - a custom harness with a
    /// valid listing is enumerated and its tests are the lane's selection.
    /// The listing does not depend on whether the lane certifies.
    #[test]
    fn direct_preparation_lists_a_harness_false_target_with_a_valid_listing() {
        let (_dir, _calls, target, runtime) = listing_harness("direct_valid_harness_listing");
        let listed = list(
            "par",
            built(&target),
            &runtime,
            ListingPolicy::Direct,
            Digests::READ,
        )
        .unwrap();
        assert_eq!(listed.enumerated, 1);
        let b = &listed.resolutions[0].binaries[0];
        assert_eq!(b.selected, vec!["alpha".to_owned()]);
        assert!(b.unlisted.is_none() && b.executed(false).count() == 1);
    }

    /// On the checked route a listed binary's identity is the snapshot's
    /// digest, not a fresh read, and a binary outside the snapshot is refused:
    /// its digest would be one no check covers.
    #[test]
    fn a_checked_listing_records_the_snapshots_digest_and_refuses_an_uncovered_binary() {
        let (_dir, _calls, target, runtime) = listing_harness("checked_listing_digest");
        let snapshot =
            Snapshot::from_pairs([(target.executable.clone(), "from-the-snapshot".to_owned())]);
        let listed = list(
            "par",
            built(&target),
            &runtime,
            ListingPolicy::Direct,
            Digests::from_snapshot(&snapshot),
        )
        .unwrap();
        assert_eq!(listed.resolutions[0].binaries[0].hash, "from-the-snapshot");

        let elsewhere = Snapshot::from_pairs([("/elsewhere".to_owned(), "h".to_owned())]);
        let Err(err) = list(
            "par",
            built(&target),
            &runtime,
            ListingPolicy::Direct,
            Digests::from_snapshot(&elsewhere),
        ) else {
            panic!("a binary outside the snapshot was listed");
        };
        let err = err.to_string();
        assert!(err.contains("not in the lane's snapshot"), "{err}");
    }

    /// A custom harness that does not answer `--list` with a libtest listing
    /// fails the direct lane's preparation cleanly, as enumeration always has.
    #[test]
    fn direct_preparation_fails_cleanly_on_a_harness_false_target_without_a_listing() {
        let (_dir, marker, target, runtime) = marker_harness("direct_invalid_harness_listing");
        let Err(err) = list(
            "par",
            built(&target),
            &runtime,
            ListingPolicy::Direct,
            Digests::READ,
        ) else {
            panic!("an invalid listing was accepted");
        };
        let err = err.to_string();
        assert!(marker.exists(), "it was asked, as before");
        assert!(err.contains("failing command:"), "{err}");
        assert!(
            err.contains("did not produce a complete libtest listing"),
            "{err}"
        );
    }

    /// A certifying serial lane lists a custom harness like any binary.
    #[test]
    fn a_certifying_serial_lane_lists_a_harness_false_target() {
        let (_dir, _calls, target, runtime) = listing_harness("serial_certifying_harness_listing");
        let sweep = planned(crate::profile::SweepDecl {
            label: "ser".into(),
            ..Default::default()
        });
        // Asked for existence listings, a certifying lane still takes none:
        // its policy universe judges filter liveness.
        let listed = list_as(
            &sweep,
            built(&target),
            &runtime,
            ListingPolicy::CertifyingSerial,
            true,
            Digests::READ,
        )
        .unwrap();
        let p = &listed.resolutions[0].binaries[0];
        assert_eq!(p.selected, vec!["alpha".to_owned()]);
        assert!(p.unlisted.is_none());
        assert!(p.existence.is_none());
        assert!(listed.target_exclusions.is_empty());
    }
}
