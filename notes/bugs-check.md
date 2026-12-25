# Defects in brokkr check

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

Paths in the `check-core` text that begin `check_cmd/` are relative to `src/`.
Paths in the `check-lanes` text are relative to `src/check_cmd/` unless it says
otherwise, and its nextest observations refer to nextest-runner 0.131.0.

## CHK-001 - A complete check can miss newly enabled doctests

Reported from: check-core.

**High.** The doctests section of `docs/brokkr.toml.sweeps.md` requires a pass for every non-curated tested build reaching a doctested library. Invocation selection in `reference/check-internals.md` explicitly allows a pre-clippy script to edit the workspace manifest.

Start with one workspace library, a passing unit test, a failing documentation example and `[lib] doctest = false`. Use one ordinary workspace sweep in a complete profile, no configured doc-only lane and no quarantine. Have a passing pre-clippy script enable doctests in the manifest. This can be a root manifest edit, so this example does not depend on a metadata cache miss being overlooked.

- `check_plan::plan_check` derives zero carriers from the initial metadata. It discards even the workspace obligation by filtering `ambient_doc_metadata` into `workspace_doctests` based on the initial `any_doctestable()`.
- After the script, `phase::cmd_check` calls `CheckPlan::doc_refusal`. With no saved obligation it returns immediately. Even when called, the supplied fresh check asks only whether the defaults cover the workspace. It never compares the builds that now owe doctests with the carriers in the plan.
- Complete mode turns off inline doctests. `selection::serial_target_args` supplies `--tests`. Preparation computes required rustdoc streams for existing carriers. Reconciliation iterates only the planned carriers. With none, the carrier condition in `Reconciliation::green` succeeds.

The check can therefore say complete on the new tree without running the failing example. A pre-test edit is later still. The same issue can hide behind an existing workspace carrier if a second package-scoped feature build acquires an obligation.

Member edits have a second source of stale evidence. `cargo::metadata::ProbeContext::metadata_inputs` tracks ancestor manifests, not child manifests or newly discovered targets. The comment on `metadata::load` explicitly directs callers to `load_fresh` after such changes. Both `prepare/doc_facts.rs::workspace_doc_metadata` and `build::project_info` use `load`. A second call with the same key need not observe a changed member at all.

Revalidate the facts behind the plan after scripts, including the per-environment selection and doctest obligations. Refuse a changed plan with a rerun diagnostic if the necessary phases have already passed. Merely checking default membership again will miss this example.

## CHK-015 - The sweep guide promises per-entry quarantine counts that are aggregated by issue

Reported from: check-core.

There is also a documentation conflict independent of overlap. The quarantine section of `docs/brokkr.toml.sweeps.md` promises per-entry counts on every complete run. `quarantine_breakdown` deliberately aggregates by issue, as described in the test-lanes guide. Two patterns for one issue can exchange counts invisibly. The JSON block contains just the total. Align the configuration guide with the implemented issue-level reporting.

## CHK-016 - Workspace-wide Clippy is overstated in the sweep guide

Reported from: check-core.

**Documentation.** The `test_exclude_packages` description in `docs/brokkr.toml.sweeps.md` says Clippy still runs workspace-wide. `Selection::configured` returns Bare outside the test phase when packages is empty. No workspace flag is emitted. In a workspace with default members a and b, another member c and a test exclusion of b, tests select a and c but Clippy selects only a. An independent c can be tested without being linted. The same default-members qualification is missing in the virtual-workspace description of `docs/commands/clippy.md`. The check command guide and reference describe the actual bare selection correctly. Correct the wording without changing existing sweep semantics.

## CHK-021 - Cargo-threaded execution enables no-fail-fast without harness isolation

Reported from: check-lanes.

**Claim.** The No fail fast section of reference/check-internals.md explains why a shared stream must stop at the first failed harness. A crash leaves the previous suite's test clock live. docs/commands/check.test-lanes.md promises the fallback warning and removal of --no-fail-fast.

**Path.** Set test_threads = 2 on a plain partial profile. test_phase.rs chooses SerialShim::CargoThreaded. In serial_lane.rs this gives shim_host = None and ShimMode::Off, but also shim_reason = None. The latter enables automatic --no-fail-fast, preserves a caller's copy and suppresses the warning. If the first harness aborts after a start event, Cargo can start a second harness on the still-open stream. The reference's cross-harness attribution failure is reachable by ordinary configuration.

**Correction and check.** Tie the flag and warning to actual isolation. Test the rendered Cargo invocation for all three SerialShim variants with and without a forwarded flag. Exercise a crashing first harness and a second harness that records whether it started.

## CHK-025 - The parallel log's build duration measures scheduling work

Reported from: check-lanes.

**Claim.** The parallel lane reference explicitly separates compile and fan-out times for tuning.

**Path.** run_parallel_sweep starts sweep_started after preparation and any rebuild in run_test_lane have returned. It samples build_elapsed after loading history, selecting names and allocating slots. report_runs labels this interval "built in". A cold minute-long build can therefore appear to have taken milliseconds. A slow timing-store read increases the alleged build time. The runtime recorder's separate prepare measurements do not feed this line.

**Correction and check.** Carry the measured build intervals with the lane or label this interval as allocation time and point to the prepare measurements. Keep warm-up, authoritative build and drift rebuild distinguishable. Delay only the build in a fixture and check which reported interval grows.

## CHK-026 - Runtime history keeps the old expected count after a lane is superseded

Reported from: check-lanes.

**Runtime history after supersession.** phase.rs calls runtime_budget::inventory once with the original plan. LaneObservations::observe resets the test observations on LaneSuperseded, but the expected count in Measurements.lanes survives. test_phase.rs explicitly says the old inventory is unavailable and can prepare a replacement with a different count. History and describe_growth still use the old expected value alongside replacement observations. Mark expected unknown on supersession or supply the replacement count. A one-case plan replaced by two passing cases exposes this in check-history --details.

## CHK-028 - A silent custom harness lists as empty under nextest

Reported from: check-lanes.

**Nextest's empty listing has weaker evidence than the reference claims.** The reference's Which binaries are listed section says a custom harness without a valid listing fails cleanly on nextest too. The pinned engine's TestList::parse and parse_list_lines consume terse rows with no tally. Two successful silent --list invocations yield an empty list. With one built harness, no skipped binaries and no mismatches, LaneInventory::work returns Empty and run_nextest_sweep passes without starting the engine. This affects a partial run with a silent harness = false executable. Complete coverage has the separate stricter universe check. The terse protocol cannot distinguish genuine emptiness from silence. Require affirmative evidence for that ambiguous case or qualify the documented guarantee.

## CHK-030 - The serialized-claims warning is unreachable

Reported from: check-lanes.

**Unreachable serialization warning.** For budget greater than one, two positive weights cannot each take the whole budget under allocate's proportional floor division. With no history the parallel caller has already removed empty name lists. With history every weight is at least one. The count cap only reduces claims. warn_serialized_claims therefore cannot diagnose actual serialization under ordinary inputs. Measuring overlap from the start and finish intervals would expose it, including the admission race in CHK-023.

## CHK-031 - The isolated lane passes a dash-prefixed test name as an option

Reported from: a reviewer.

`isolated_args` in `src/check_cmd/isolate.rs` puts the test name before libtest's `--`. A custom harness test whose name starts with `-` is then read as an option on the process-isolated lane. From reading, the likely result is a failed test, not a false pass. `brokkr test` had the same problem, and `append_selection` in `src/test_cmd/plan.rs` now places such names after the separator.

## CHK-032 - A lint inside a macro expansion is reported at the standard library

Reported from: a green agent, observed in a real run.

Clippy's `cloned_ref_to_slice_refs` fired on an argument inside `assert_eq!` in `src/worktree.rs`. `brokkr check` printed its location as `rust/library/core/src/macros/mod.rs:45:24`, with no pointer to the calling line, so the site had to be found by searching the source. When the primary span is inside a macro expansion outside the workspace, the line should name the workspace call site from the span's expansion.

## CHK-033 - A replaced shared library is invisible to rebuild verification

Reported from: a fixer working on per-resolution launch environments.

Independent package-mode builds share an output root and can overwrite each other's files at the same path. Verification reads the final executables after every build, and Cargo's artifact stream names loader directories without naming the libraries in them. If one resolution's build replaces another's shared library at an unchanged path, the fingerprints cannot see it, and a test loads the wrong library. If brokkr cannot detect this, `reference/check-internals.md` should state the limit where it describes the fingerprints.

## CHK-034 - The audit reads as an empty plan when preparation failed

Reported from: a reconciler working on early preparation errors.

When preparation fails before listing, the coverage audit prints "0 expected executions not attempted", which reads as if nothing was planned. The JSON summary correctly calls the plan incomplete. The console line should say the plan is unavailable instead of counting it.
