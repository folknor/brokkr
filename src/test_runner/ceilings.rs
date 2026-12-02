//! Time bounds for test preparation and execution, from child clocks to the
//! outer watchdogs. Compile-time assertions check budget ordering. The
//! per-test cap bounds progress even when missing events blur attribution.
use std::time::Duration;

brokkr_policy::declare! {
    pub(crate) CEILING_POLICIES in "src/test_runner/ceilings.rs" {
        pub(crate) const TEST_TIMEOUT: Seconds = 20;
            "Per-test watchdog cap" => "brokkr test --timeout SECS";
        pub(crate) const MAX_TEST_TIMEOUT: Seconds = 280;
            "Maximum focused test timeout override";
        pub(crate) const LISTING_WALL_TIMEOUT: Seconds = 20;
            "Direct harness listing wall ceiling, including startup";
        pub(crate) const CARGO_OUTPUT_IDLE_TIMEOUT: Seconds = 5 * 60;
            "Cargo test preparation output idle ceiling";
        pub(crate) const IDLE_TIMEOUT: Seconds = 5 * 60;
            "Libtest idle ceiling with no stricter active clock";
        pub(crate) const SOURCE_PHASE_TIMEOUT: Seconds = 2 * 60;
            "Source phase ceiling";
        pub(crate) const BUILD_PHASE_TIMEOUT: Seconds = 5 * 60;
            "Build phase ceiling";
        pub(crate) const TEST_PHASE_TIMEOUT: Seconds = 15 * 60;
            "Test phase ceiling";
        pub(crate) const CHECK_CEILING: Seconds = 25 * 60;
            "Whole-check ceiling from lock acquisition";
        pub(crate) const SWEEP_WALL_TIMEOUT: Seconds = 30 * 60;
            "Shared harness wall backstop";
        pub(super) const WATCHDOG_POLL: Milliseconds = 250;
            "Test runner watchdog and harness shim poll interval";
        pub(crate) const UNWIND_GRACE: Seconds = 20;
            "Check watchdog unwind grace after firing a ceiling";
    }
}

/// Shorter source phases contain no tests; build phases can contain listings
/// and prebuilds. The timeout override must expire before the idle bound.
const _: () = {
    assert!(TEST_TIMEOUT.as_secs() < SOURCE_PHASE_TIMEOUT.as_secs());
    assert!(TEST_TIMEOUT.as_secs() < MAX_TEST_TIMEOUT.as_secs());
    assert!(MAX_TEST_TIMEOUT.as_secs() < IDLE_TIMEOUT.as_secs());
    assert!(LISTING_WALL_TIMEOUT.as_secs() < TEST_PHASE_TIMEOUT.as_secs());
    assert!(CARGO_OUTPUT_IDLE_TIMEOUT.as_secs() < TEST_PHASE_TIMEOUT.as_secs());
    assert!(IDLE_TIMEOUT.as_secs() <= BUILD_PHASE_TIMEOUT.as_secs());
    assert!(BUILD_PHASE_TIMEOUT.as_secs() < TEST_PHASE_TIMEOUT.as_secs());
    assert!(TEST_PHASE_TIMEOUT.as_secs() < CHECK_CEILING.as_secs());
    assert!(CHECK_CEILING.as_secs() < SWEEP_WALL_TIMEOUT.as_secs());
};

pub(crate) const fn phase_ceiling(phase: crate::cargo_env::Phase) -> Duration {
    use crate::cargo_env::Phase;
    match phase {
        // The gate-priced compiles cover a whole workspace of per-member
        // resolves, or a fixture's cold dependency build: test-phase sized.
        // CHECK_CEILING still bounds the whole run.
        Phase::Prepare | Phase::Test | Phase::MemberCheck | Phase::FixtureLint => {
            TEST_PHASE_TIMEOUT
        }
        Phase::Clippy | Phase::Rustdoc | Phase::Coverage | Phase::ScriptCheck => {
            BUILD_PHASE_TIMEOUT
        }
        _ => SOURCE_PHASE_TIMEOUT,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn documented_per_test_bound_matches_the_runner() {
        let manual = include_str!("../../reference/check-internals.md");
        assert!(manual.contains(&format!(
            "| `check` parallel sweep | {}s |",
            super::TEST_TIMEOUT.as_secs()
        )));
    }
}
