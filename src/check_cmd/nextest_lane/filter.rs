//! A sweep's filters as the engine's own filters. Every skip and test
//! exclusion is one subtraction that must hold, so they compile to one
//! conjunction, and the values interpolated into filterset text are held to a
//! charset rather than escaped.

use guppy::graph::PackageGraph;
use nextest_filtering::{Filterset, FiltersetKind, KnownGroups, ParseContext};
use nextest_runner::run_mode::NextestRunMode;
use nextest_runner::test_filter::{RunIgnored, TestFilter, TestFilterPatterns};

use crate::error::DevError;
use crate::profile::PlannedSweep;

/// The sweep's filters compiled onto the engine's own surfaces - the one
/// place a sweep's selection is translated for the engine, so preparation and
/// execution (which runs the prepared list) cannot disagree. Filtersets parse
/// against `graph`, the same package graph the lane's profile was loaded from.
pub(super) fn sweep_engine_filter(
    sweep: &PlannedSweep,
    test_name: Option<&str>,
    graph: &PackageGraph,
    known_groups: &KnownGroups,
) -> Result<TestFilter, DevError> {
    let pcx = &ParseContext::new(graph);
    let mut patterns = TestFilterPatterns::new(
        sweep
            .filters
            .only()
            .map(|filter| filter.pattern.clone())
            .chain(test_name.map(str::to_owned))
            .collect(),
    );
    let run_ignored = if sweep.filters.include_ignored {
        RunIgnored::All
    } else {
        RunIgnored::default()
    };
    for filter in sweep
        .filters
        .skips()
        .filter(|filter| filter.package.is_none())
    {
        patterns.add_skip_pattern(filter.pattern.clone());
    }
    // ONE filterset: the engine ORs the filtersets it is handed (a test runs if
    // any of them admits it), so one filterset per skip made disjoint skips
    // admit everything - `not A` admits what `not B` excludes. The skips are
    // subtractions that must all hold, so they are one conjunction.
    let mut filtersets: Vec<Filterset> = Vec::new();
    // `exclude_tests` joins the same conjunction: each excluded target is one
    // more subtraction every admitted test must clear. Explicit matcher
    // prefixes (`=` equality, `#` glob), as nextest asks of generated
    // expressions; the names were held to a filterset-safe charset when the
    // config loaded, and to a live target before this filter is compiled -
    // the engine refuses a `binary()` matcher no binary answers to.
    let exclusions: Vec<String> = sweep
        .filters
        .exclude
        .iter()
        .map(|t| format!("not (kind(=test) & binary(#{}))", t.as_str()))
        .collect();
    let skips = qualified_skips_filterset(sweep.filters.skips())?;
    let conjunction: Vec<String> = skips
        .into_iter()
        .chain(exclusions.into_iter().map(|e| format!("({e})")))
        .collect();
    if !conjunction.is_empty() {
        let expr = conjunction.join(" & ");
        let parsed = Filterset::parse(expr.clone(), pcx, FiltersetKind::Test, known_groups)
            .map_err(|e| {
                DevError::Config(format!(
                    "qualified skips and test exclusions `{expr}` did not compile: {e:?}"
                ))
            })?;
        filtersets.push(parsed);
    }
    TestFilter::new(NextestRunMode::Test, run_ignored, patterns, filtersets)
        .map_err(|e| DevError::Config(format!("nextest test filter: {e}")))
}

/// Every package-qualified skip as one filterset: the conjunction of their
/// negations, `None` when there are none.
fn qualified_skips_filterset<'a>(
    skips: impl IntoIterator<Item = &'a crate::profile::Filter>,
) -> Result<Option<String>, DevError> {
    let mut terms = Vec::new();
    for skip in skips {
        let Some(package) = skip.package.as_deref() else {
            continue;
        };
        terms.push(format!(
            "({})",
            qualified_skip_filterset(package, &skip.pattern)?
        ));
    }
    Ok((!terms.is_empty()).then(|| terms.join(" & ")))
}

/// The filterset for one package-qualified skip: exclude tests matching the
/// pattern *within that package only*, exactly the semantics brokkr's own
/// evaluator gives the libtest lanes.
///
/// Values are interpolated into filterset source text, so the charset is
/// restricted to what a test path or package name can contain - anything
/// else is refused rather than escaped, because a wrongly-escaped filter
/// silently changes which tests run.
fn qualified_skip_filterset(package: &str, pattern: &str) -> Result<String, DevError> {
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'))
    };
    if !ok(package) || !ok(pattern) {
        return Err(DevError::Config(format!(
            "qualified skip {{ package = \"{package}\", pattern = \"{pattern}\" }} contains characters the \
             nextest filterset translation does not interpolate; use a libtest entry for this \
             shape."
        )));
    }
    Ok(format!("not (package({package}) & test(~{pattern}))"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// The engine ORs the filtersets it is given (nextest-runner's
    /// `BinaryFilter::check_match` folds them with `logic_or`), so disjoint
    /// qualified skips given one filterset each admit everything: a test
    /// excluded by one skip is admitted by the other's negation. They must be
    /// ONE filterset, the conjunction of the negations.
    #[test]
    fn qualified_skips_are_one_conjunction_of_negations() {
        use crate::profile::{Filter, FilterKind, FilterOrigin};
        let skip = |package: &str, pattern: &str| Filter {
            kind: FilterKind::Skip,
            pattern: pattern.into(),
            package: Some(package.into()),
            origin: FilterOrigin::Entry("e".into()),
        };
        let empty: [Filter; 0] = [];
        assert_eq!(qualified_skips_filterset(empty.iter()).unwrap(), None);
        let one = [skip("a", "slow")];
        assert_eq!(
            qualified_skips_filterset(one.iter()).unwrap().as_deref(),
            Some("(not (package(a) & test(~slow)))")
        );
        let both = [skip("a", "slow"), skip("b", "flaky")];
        let both = qualified_skips_filterset(both.iter()).unwrap().unwrap();
        assert_eq!(
            both,
            "(not (package(a) & test(~slow))) & (not (package(b) & test(~flaky)))"
        );
        assert!(
            !both.contains('|'),
            "no alternative: every skip must hold: {both}"
        );
        // The interpolation rule still holds for every entry.
        let invalid = [skip("a", "slow"), skip("b", "has space")];
        assert!(qualified_skips_filterset(invalid.iter()).is_err());
    }
}
