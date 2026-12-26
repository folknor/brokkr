# Defects in the test runner and brokkr test

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.

These come from hunters who read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

## TST-008 - Repeated sweep names overwrite preparation failures

Reported from: test-runner.

`profile.rs::resolve` calls `unique_labels` only when composing `lanes`.
An ordinary profile with `sweeps = ["all", "all"]` passes
`config_parts/check.rs::validate_check_against_test`, which checks that
each reference exists. `resolve_single` returns two declarations labelled
`all`. This also applies to an inherited list.

The check test phase uses `Dedupe::Never` in `check_cmd/selection.rs`.
`check_cmd/prepare.rs::build_profile` runs both warm-ups, then inserts
their outcomes into `ProfileBuilds::lanes` by label. The later insert
overwrites the earlier result and held diagnostics. Preparation removes
the single entry on the first lookup. A transient failure followed by
success can disappear, and a later failure can be charged to the first
occurrence. This breaks the warm-up contract that a failed lane is reported
without retrying it. It also explains why the resolver already reserves
unique labels for composed profiles.

Use the lane index for handing off results and apply collision numbering
to every resolved list at its final display boundary. Preserve both
occurrences in existing configs. Check the two opposite warm-up outcomes
in both orders.

## TST-018 - The qualified-skip rule gives nextest profiles an impossible instruction

Reported from: test-runner.

The profile filter documentation in `docs/brokkr.toml.sweeps.md` says
qualified skips require process isolation. `LaneExec::applies_qualified_skips`
also accepts nextest, and `LaneExec::resolve` rejects adding process
isolation to nextest. The standalone filter rule gives an impossible
instruction for a nextest-only profile.

## TST-020 - A bench rounds test fails while a real server is running

Reported from: a reviewer.

`rounds_report_every_refusing_bench_and_commit` in
`src/bench/runner/run_tests.rs` reaches the check for live serves, which reads
the host's real serve registry. With a `brokkr serve` generation up on the
machine, the test fails for a reason unrelated to what it covers. Isolate the
serve state it reads, and check the neighbouring runner tests for the same
dependency.
