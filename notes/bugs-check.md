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

## CHK-002 - Clustered Cargo package flags escape package mode

Reported from: check-core, check-lanes.

**High for scoped checks.** Package mode in `docs/commands/check.test-lanes.md` requires exactly one package per invocation and refuses forwarded package selectors. Complete profiles already refuse all trailing arguments.

Take a serial package-mode sweep selecting `a`, with another member `b`. Compare `check -- -p b` with `check -- -vp b` and `check -- -vpb`. In `selection::classify_cargo_args`, only a leading `-p` or a long package option creates a package argument. The helper `cargo_short_cluster_takes_operand` even recognizes the final p in `-vp`, but the caller stores both tokens as `Other`. The attached form also becomes `Other`.

Consequently `package_mode_selectors` is empty, `reject_forwarded_package_selectors` succeeds and the original cluster reaches both `prepare::build_serial` and `serial_lane::run_one_test_sweep` alongside the planned `-p a`. Cargo's verbose flag and second package flag produce the very multi-package invocation the refusal exists to prevent. The plan still calls the resolution a. The same misclassification leaves `narrows_package_selection` false when deciding whether to promote a bare parallel sweep to workspace unification.

Have the short-option parser return the first value-taking option's identity as well as its operand boundary. Test both spellings and a negative control such as `-vFpkg/feat`, where p belongs to the operand.

From check-lanes:

**Claim.** The Package mode section of docs/commands/check.test-lanes.md requires one package per resolution and rejects forwarded package selectors. Auto promotion also requires an unscoped whole-workspace selection.

**Path.** Use a package-mode entry for alpha and forward `-- -vp beta` to check in a workspace containing beta. In selection.rs, classify_cargo_args recognizes standalone -p and tokens beginning with -p. For -vp, cargo_short_cluster_takes_operand correctly consumes beta but the pair lands in Other. The attached form -vpbeta also lands in Other. Neither package_mode_selectors nor narrows_package_selection sees it. Both resolve_invocation_sweeps and direct_preflight consult that classification. The actual build retains the original tokens alongside -p alpha. Cargo sees verbose and a second package selection, so beta joins the resolution recorded as alpha. A bare auto parallel sweep can likewise get workspace promotion despite a package restriction.

**Correction and check.** Decode short clusters once, stopping at the first value-taking option and retaining that option's semantic class. Exercise -vp beta, -vpbeta and -vp=beta alongside -vF beta and -Fpkg/feature. Assert both the package-mode rejection and the promotion decision.

## CHK-003 - Independent package builds share one direct launch environment

Reported from: check-lanes, check-core.

**Claim.** The Direct execution and Package mode contracts require the Cargo launch environment for each binary under its own resolution. The ambiguity refusal in direct_runtime.rs applies when a build does not identify which build-script run belongs to the executable.

**Path.** In prepare.rs build_resolutions saves by_resolution, then merges the indexes. prepare_direct discards by_resolution and creates a single DirectRuntime. prepare_serial also lists against the merged index, even though it fingerprints each resolution separately. Let beta depend on alpha with a feature that alpha's own test build lacks. Have alpha's build script export a different rustc-env value for that feature. Each invocation can have exactly one answer for alpha. The merged index contains two, so DirectRuntime::envelope refuses alpha's harness as ambiguous. The resolution that disambiguated it was available at the merge.

Even without a conflict, all_linked_paths collects every resolution's link-search directories. Package mode deliberately shares an output root, so cargo_search_path's root check keeps unrelated directories from the other build. A test can load the other resolution's same-named shared library. The policy universe, built one resolution at a time, does not have that environment.

**Correction and check.** Own a runtime index and fingerprint per resolution, sharing only invariant metadata and the file digest cache. Use that index for listing and launch and compare it under the same resolution on rebuild. Swap two resolutions' link paths in a verification fixture. The current merged fingerprint cannot distinguish that swap.

From check-core:

**High.** Package mode promises the individual package graph at run time. Direct execution in `reference/check-internals.md` promises Cargo's loader path for each binary.

In a parallel package-mode sweep over unrelated packages a and b, let each build script emit a different native link-search directory below its own OUT_DIR. Both are under the same isolated profile output root. The two Cargo commands each report only their own directory. The prepared direct launches include both.

`prepare::build_resolutions` retains the indexes by resolution but also calls `BuildRuntimeIndex::merge` on all of them. `prepare_direct` discards the per-resolution indexes and constructs one `DirectRuntime` from the union. `artifacts::BuildRuntimeIndex::all_linked_paths` sorts paths across all packages. `direct_runtime::cargo_search_path` filters by output root, which is deliberately shared here. Both listing and execution use that runtime. A test inspecting its loader path can see this directly. Two builds supplying different versions of a library with the same filename can load the wrong one.

The same merge can produce a false refusal. Let a also depend on b with different features from b's own resolution, and let b emit a feature-dependent `rustc-env` value. The two runs for b are distinguishable by Cargo invocation. After the merge, `DirectRuntime::envelope` sees conflicting values for one package ID and refuses b's own test binary as ambiguous.

Carry the per-resolution index through listing, execution and drift verification. Retain the ambiguity check within each invocation. Test that reversing package order leaves each binary with the envelope from its own build.

## CHK-004 - Target projection depends on the execution lane and where the selector was written

Reported from: check-lanes, check-core.

**Claim.** The same Package mode section says only selectors present in each package reach its prebuild. The parallel section promises the union of forwarded and configured targets. The exclude_tests documentation relies on stale positive tests names failing.

**Path.** Take two package resolutions, alpha with integration target left and beta with right. Configure tests = ["left", "right"]. prepare.rs uses resolution_selection and package_selectors on the direct path. On the serial path both build_serial and serial_lane.rs run_one_test_sweep call cargo_selection_args with TestLane, which appends the entire sweep's target list to each package. Cargo gets a nonexistent right for alpha and vice versa. Losing the partial serial inventory does not help because the actual launch repeats it. On a direct lane forwarding `-- --test left --test right` also fails. build_direct appends forwarded.cargo() unchanged to every resolution, and does not even load target metadata when only forwarded selectors exist.

The direct path has the reverse failure as well. Configure tests = ["left", "deleted"] with a working left. package_selectors drops deleted in every resolution. No Cargo invocation or positive selector check sees the stale name. filter_binaries uses any-match, and list_resolutions validates only negative exclusions. A partial parallel check can stay green after the selected target disappears. Compare the domain check before projection in src/test_cmd/plan.rs.

**Correction and check.** Resolve and validate each positive selector over the selection domain once, then project the union per resolution. Carry the resulting Cargo argv into inventory, verification and serial execution. Distinguish a resolution with no applicable targets from an unrestricted one so serial execution cannot accidentally run the defaults. Test disjoint integration targets, a lib plus a bin-only member, a stale sibling of a live selector, and an explicitly selected test = false target.

From check-core:

**Medium.** Package mode in `docs/commands/check.test-lanes.md` says a named test or library selector reaches only a resolution that has that target. Use ordinary serial execution, `packages = ["a", "b"]`, `feature_unification = "package"` and `tests = ["a_cli", "b_cli"]`, each target present only in the corresponding package.

`selection::cargo_selection_args` with `TestLane` appends all of `sweep.lane_filters().cargo_args()`. Both `prepare::build_serial` and the serial execution call use that mode for every resolution. Cargo receives both integration targets for a and rejects b_cli. The direct build has a separate `resolution_selection` that projects configured selectors, but even there forwarded selectors are appended verbatim after projection. A forwarded `--test a_cli` can therefore fail on b as well.

Put effective target selection on the resolution request, including a distinct case for a resolution selecting no runnable targets. Preserve the no-widening rule when Cargo would otherwise default to all tests. Exercise the two-target example on serial and direct lanes, plus a bin-only sibling and a forwarded library selector.

## CHK-005 - Phase expiry can disappear between polls

Reported from: check-core, check-lanes.

**Medium.** Time ceilings in `docs/commands/check.hygiene.md` give each phase its own bound and assign exit 124 to a ceiling stop.

`watchdog::wait_for_check_deadline` polls at one-second intervals. Suppose a phase has 100 ms left at a poll and finishes 200 ms later. `PhaseGuard::drop` calls `CheckRun::leave_phase`, which clears the clock when no expiry bit has been published. It never checks the time. The next poll sees an empty clock or a new phase. Even the final foreground `seal_verdict` can only recover a still-visible deadline. A check below its whole-run ceiling can pass despite the phase overrun. Worker starvation extends the window beyond one poll.

The standalone Clippy path also reads only `watchdog_fired()`, then prints its result while the worker is still armed. A worker publishing expiry during that output can print a ceiling failure alongside a clean verdict. Drop calls `finish` and discards the published deadline. The early returns during planning bypass the check entirely. The command also lacks the final cooperative shutdown sample used by `cmd_check` and `test_cmd::run`, so a signal after the last child returns can leave a clean result.

Close or replace a phase atomically with an expiry check against its outgoing clock. Seal the standalone verdict on every return path before result output. Test with the existing injected clock, including a deadline crossed between polls and a worker publishing as the foreground finishes.

From check-lanes:

**Claim.** docs/commands/check.hygiene.md gives each phase a ceiling and makes expiry decisive. The reference describes expiry as surviving phase teardown.

**Path.** watchdog.rs wait_for_check_deadline parks for CHECK_CLOCK_POLL (one second). Suppose the last poll precedes the test deadline by 300 ms and the phase returns 100 ms after its 15 minutes, still within the whole-run limit. PhaseGuard::drop calls leave_phase, which clears the phase word whenever STOP_MASK is clear. It never samples the time. The next poll and seal_verdict have lost the deadline. Even a watchdog that has computed expiry can lose the compare_exchange to teardown and retry against an empty clock. enter_phase_with_clock can similarly replace a due clock, and finish disarms before clearing it. A delayed watchdog thread makes the lost interval longer than a poll.

**Correction and check.** Make phase close, replacement and final disarm evaluate the outgoing deadline in the same atomic transition that retires it. Preserve the expired phase and wake the watchdog. Use the existing injected timing approach to close immediately before, at and after expiry without an intervening poll, then enter another phase and seal. Only the first case should pass.

## CHK-006 - Rustdoc stamps the ambient target directory for a shared sweep with a different target root

Reported from: check-core.

**High for freshness correctness.** The rustdoc command documentation and Doc unit freshness in `reference/check-internals.md` place stamps in the sweep's own doc directory.

Use a shared sweep with a distinct Cargo home whose config sets `build.target-dir`, or use `CARGO_BUILD_TARGET_DIR` with no higher-priority setting. These inputs are supported by `build_purpose::environment::check_target_base`. The scheduler calls it via `concurrency::target_dir_key_with_env`. The job discards that answer. In `diagnostics::run_per_build_shape`, the optional directory passed to the worker is always the ambient metadata directory when any lane is isolated. Otherwise it is absent. On success `run_one_diagnostic_cargo` takes either that ambient directory for a shared lane or queries `build::project_info` again without the sweep env.

With lint-only rustdoc and a non-fresh doc artifact reporting empty filenames, `rustdoc_check::stamp_outputs` consequently infers a path under the wrong root. If that root exists it can create or touch another build's page. A reported path under the real root can instead be ignored because it is outside the supplied root. The actual unit stays dirty. Two separately scheduled directories can also have workers stamping the same ambient directory. This case needs neither host proc macros nor an ambient target triple, the uncertainties already documented for inference.

Resolve the effective output root once per job, independently of whether scheduling is serial. Keep the original path for stamping and use the canonical key for grouping. If the real root is unknown, skip the optional stamp with a warning. Test both the empty and explicit filenames cases with a sentinel page in the ambient root.

## CHK-007 - Failed tests move the coverage audit outside its clock

Reported from: check-core.

**Medium.** The coverage phase has a five-minute ceiling and a phase wall in runtime history. In `phase::finish_build_phases`, a complete run with green tests executes the audit under `in_phase(Phase::Coverage)`. When a test failed, the same closure runs directly after the test phase guard has dropped. It still replays the journal twice, reconciles, classifies policy, builds continuation and prints the worksheets. It has only the whole-run bound, no coverage timer or phase activity, and no coverage phase start in the log. A large failed gate can spend substantially more than five minutes here.

Use the same phase scope on both paths while preserving the original failure for an ordinary completed audit. Test a red lane with a slow replay and verify the phase clock, history row and deadline attribution.

## CHK-008 - Reconciliation scans every stream for each expected execution

Reported from: check-core.

This matters for scale. In `accounting/reconcile.rs::reconcile_records` each expected execution collects all matching streams by scanning every stream, even for an already resolved passing terminal. Process isolation can give N tests N streams and quadratic work. Index by lane, resolution, binary and optional single-test name once, and defer fallback queries until the terminal lookup fails. This is a reading of the cost, not a benchmark.

## CHK-009 - A later stop rewrites earlier stream evidence

Reported from: check-core.

**Medium.** Termination rules and Anomalies in `reference/check-internals.md` distinguish what killed an execution from what prevented later starts. An unexplained EOF with an open suite is an anomaly.

Consider a harness that starts a test and exits by signal with its suite open. Its stream records EOF, the process exit and no kill. Later the run stops, for example when a deadline hits while processing the failed run. A watchdog marker can even add that stop immediately before the journal close. In `reconcile_records` the missing-closure and unclean-exit passes treat *any* run termination or matching lane termination as an explanation, regardless of its position relative to EOF. The started-without-terminal branch likewise selects `wider()` ahead of the stream's read error, truncation or signal. The earlier crash can turn into an interruption attributed to the later deadline. A one-test crash can move from failed to unresolved. A later stop can also suppress the anomaly for a harness that exited badly after reporting every test green.

The carrier logic already snapshots stop state at lane finish. Preserve the corresponding ordering for streams and executions, preferring recorded stream kills and facts at exit. Replay the same failed stream with and without a subsequent run stop. Its original cause and anomalies should agree, while later queued work should reflect the stop.

## CHK-010 - An early prepare error drops the three promised JSON blocks

Reported from: check-core.

**Medium.** Summary objects in `docs/commands/check.test-lanes.md` explicitly requires all three blocks whenever prepare ran, including on a failed gate. The hygiene page says a prepare ceiling leaves an incomplete plan.

A complete run can pass Clippy and then have a pre-test script leave the root manifest unreadable to Cargo. `run_build_phases` enters prepare, logs the phase and starts its timer. The initial `build::project_info(...)?` in `run_prepare_phase` returns early. Another path is a background check failure at `a.background.join(console)?` after the preparation builds. Neither reaches `prepare_profile`. The outer question mark skips `finish_build_phases`, the sole path to `RunReport::record_accounting`. `verdict::check_summary` serializes three nulls. The first case can therefore have `failed_phase = "prepare"` and the same missing evidence as a run that never started preparation.

Create an incomplete preparation result at phase entry and finalize it on operational failures as well as listing failures. Preserve the actual error and distinguish unavailable evidence from an empty successful plan. Cover the metadata error and the background join separately since the latter is ultimately attributed to script_check.

## CHK-011 - The reach ledger counts work cancelled before invocation

Reported from: check-core.

**Medium.** The schema-2 sweeps field and Reached sweeps in `reference/check-internals.md` count sweeps that started work, including a failed attempt.

In `concurrency::run_grouped`, a chain observing shutdown before calling `work` pushes `Err(Interrupted)` for its next job and breaks. Saving that result sets the slot to Some. `diagnostics::run_per_build_shape` credits every Some slot before propagating the interruption. Interrupt a serial chain between jobs, or hold a second worker off CPU until the first receives a stop. A sweep whose closure never ran is credited. With several chains this can add one phantom sweep per chain.

Carry cancellation separately from attempted job results, or mark reach at closure entry. Check the trailer against a list of actual closure entries, including a closure that itself returns Interrupted.

## CHK-012 - The missing-bin waiver accepts unrelated stderr

Reported from: check-core.

**Medium.** Member check's zero-target refusal in `docs/commands/check.test-lanes.md` requires Cargo's own named required-features refusal and says anything else fails closed.

`member_check::probe_missing_bin` accepts any failed process with no parsed stdout errors and the two independent stderr substrings `requires the features` and the backtick-quoted bin name. No Cargo error header, target kind, common block or normal exit is required. A tool emitting a warning mentioning the bin and a separate message about a feature requirement, then failing for another reason, is enough. For a deterministic fixture, supply a successful initial stream with a library but no bin, then a failing probe with stderr lines "warning: inspecting `tool`" and "error: helper requires the features database". This returns Ineligible. The library keeps the all-waived check from firing, so the phase can go green without proving why tool was absent.

Recognize the specific Cargo refusal as one diagnostic, with the expected bin in its target position, and reject unrelated failure endings. Include a genuine required-features case and the two-line counterexample. Separately, `member_counts` counts every declared expected bin even after waivers. A library and one waived bin still produce an ok summary counting one bin. When all members are skipped by configuration, the empty admission line blames `-p` even when none was supplied.

## CHK-013 - The zero-test warning misstates what ran

Reported from: check-core.

**Low.** Usage in `docs/commands/check.md` reserves the zero-test spot-check warning for hand-typed package scope. `report::EmptyUnit::of` uses `resolution.is_some() || matches!(selection, Selection::Override { .. })`. A configured package-mode serial sweep with an empty lib harness passes a resolution and `Selection::Explicit`, so it warns on an unscoped run. The fixed text also claims Clippy passed when a partial profile skipped Clippy, and says doctests are excluded even when they were enabled. Use selection provenance and actual phase facts. Test an unscoped package-mode sweep and a scoped partial profile skipping Clippy.

## CHK-014 - Quarantine specificity ignores package scope

Reported from: check-core.

**Medium for overlapping entries.** Policy coverage in `docs/commands/check.test-lanes.md` says the most specific match gets the pair so a narrower entry cannot be starved. Give a and b one non-ignored unselected test each named `tests::roundtrip`. Declare a global pattern `roundtrip` first, then the same pattern scoped to a. Each entry has a distinct issue. The second matches a strict subset of the first. `coverage::classify` filters by package but ranks solely by pattern length and reverse declaration index. It gives both pairs to the global entry and fails the scoped one as stale. Reversing declaration order passes. The source comment explicitly defines that tie rule, which misses the additional specificity supplied by package scope. Test both orders and distinguish identical predicates from strict containment.

## CHK-015 - The sweep guide promises per-entry quarantine counts that are aggregated by issue

Reported from: check-core.

There is also a documentation conflict independent of overlap. The quarantine section of `docs/brokkr.toml.sweeps.md` promises per-entry counts on every complete run. `quarantine_breakdown` deliberately aggregates by issue, as described in the test-lanes guide. Two patterns for one issue can exchange counts invisibly. The JSON block contains just the total. Align the configuration guide with the implemented issue-level reporting.

## CHK-016 - Workspace-wide Clippy is overstated in the sweep guide

Reported from: check-core.

**Documentation.** The `test_exclude_packages` description in `docs/brokkr.toml.sweeps.md` says Clippy still runs workspace-wide. `Selection::configured` returns Bare outside the test phase when packages is empty. No workspace flag is emitted. In a workspace with default members a and b, another member c and a test exclusion of b, tests select a and c but Clippy selects only a. An independent c can be tested without being linted. The same default-members qualification is missing in the virtual-workspace description of `docs/commands/clippy.md`. The check command guide and reference describe the actual bare selection correctly. Correct the wording without changing existing sweep semantics.

## CHK-017 - An all-ignored isolated sweep passes without starting a test

Reported from: check-lanes.

**Claim.** docs/commands/check.md explicitly permits all-ignored units on serial and nextest and requires parallel and process-isolated lanes to refuse a selection with nothing to run. The diagnostic in isolate.rs makes the same promise.

**Path.** Give a process-isolated profile one integration test marked #[ignore], leave include_ignored off and use no filters. prepare/listing.rs keeps its name in selected and also puts it in ignored. In isolate.rs, run_isolated_sweep constructs cases from selected. plan_runnable clones all those cases and checks only whether the vector is empty. The launch loop skips the one case, leaving failed and ran both zero. The success branch records zero passed, one ignored and returns Ok(true). There is no missing expected execution to rescue the verdict. prepare_profile put the name in ignored_selected.

**Correction and check.** Partition the cases before deciding whether there is work. Keep the SKIP roll-call, but require a nonempty executing partition. Test the all-ignored example, a qualified skip removing the last ordinary case, and the same inputs with include_ignored enabled.

## CHK-018 - An isolated test that reports itself ignored counts as a pass

Reported from: check-lanes.

There is a second false pass in the same loop. run_one_isolated_test explicitly accepts TestResult::Ignored as a pass for a case it actually launched, prints PASS and increments the passed total by counting launches minus pre-launch skips. A custom harness can list an ordinary case and then report it ignored in a complete, successful suite. The runtime recorder excludes that terminal from observed executions. A complete claim can catch the discrepancy later, but the lane already reports a pass. Require Ok for the selected name and take its own duration, instead of completed.first().

## CHK-019 - Nextest can silently omit or replace a configured host runner

Reported from: check-lanes.

**Claim.** The nextest Division of labour section promises that Cargo's runner is honoured and a resolution failure stops the lane. Host runners retain their usual treatment under docs/brokkr.toml.sweeps.md.

**Path.** On an x86_64 GNU Linux host set CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER only in a nextest sweep's env, with no explicit target and no runner in the parent process or files. prepare/lane_env.rs resolves a host runner, but refuse_target_runner checks only the separate explicit target runner. nextest_lane.rs constructs TargetRunner from engine_cargo_configs. The generated file in nextest_lane/engine_config.rs puts the variable under [env]. In the pinned engine's src/target_runner.rs, PlatformRunner::find_config checks target tables and from_env reads std::env::var_os in the embedding process. A child [env] entry cannot affect that lookup. The engine launches directly even though the variable reaches the child.

There is also a precedence reversal. engine_cargo_configs passes discovered project files as CLI files. The engine's src/cargo_config/discovery.rs places those ahead of process environment. A committed host runner can therefore beat an inherited runner override that brokkr's own CargoLaunchConfig resolves first.

**Correction and check.** Give the engine an explicit runner resolved from the effective lane inputs, or refuse a mismatch before listing. Use distinct marker wrappers for file, parent and sweep settings and check both listing and execution. Include a missing sweep runner that must fail.

## CHK-020 - Complete nextest coverage runs a second set of listings outside the runner

Reported from: check-lanes.

**Claim.** The same runner guarantee covers the binaries nextest is supposed to wrap. The Direct execution reference requires a refusal before bypassing a configured runner. The independent policy universe is required for complete claims.

**Path.** Use a complete nextest lane with a host runner in .cargo/config.toml and no doctest obligation, for example a bin-only package. Even if the engine resolves the correct wrapper, CargoPreparer::universe invokes prepare/universe.rs list_universe, which creates DirectRuntime without direct_preflight. universe_from_binaries calls binary_list twice per harness, and binary_list launches the executable itself. Neither DirectRuntime::load_with_config nor envelope refuses a runner. This can fail a valid wrapped suite or enumerate a different universe if the wrapper supplies required state. A wrapper logging each launch will miss the two universe listings.

**Correction and check.** Preserve the independent, unfiltered universe but apply the same resolved runner to it. If that cannot be represented, refuse before executing any unwrapped harness. Test a harness that requires a marker provided by the runner during discovery.

## CHK-021 - Cargo-threaded execution enables no-fail-fast without harness isolation

Reported from: check-lanes.

**Claim.** The No fail fast section of reference/check-internals.md explains why a shared stream must stop at the first failed harness. A crash leaves the previous suite's test clock live. docs/commands/check.test-lanes.md promises the fallback warning and removal of --no-fail-fast.

**Path.** Set test_threads = 2 on a plain partial profile. test_phase.rs chooses SerialShim::CargoThreaded. In serial_lane.rs this gives shim_host = None and ShimMode::Off, but also shim_reason = None. The latter enables automatic --no-fail-fast, preserves a caller's copy and suppresses the warning. If the first harness aborts after a start event, Cargo can start a second harness on the still-open stream. The reference's cross-harness attribution failure is reachable by ordinary configuration.

**Correction and check.** Tie the flag and warning to actual isolation. Test the rendered Cargo invocation for all three SerialShim variants with and without a forwarded flag. Exercise a crashing first harness and a second harness that records whether it started.

## CHK-022 - Parallel sibling cancellation waits for the timed-out worker's cleanup

Reported from: check-lanes.

**Claim.** Stopping per lane in docs/commands/check.hygiene.md says the first overrun stops queued work and running siblings see cancellation within one watchdog poll.

**Path.** In parallel.rs the only writer of aborted is the worker after run_one_binary returns with hung set. The reference passed to src/test_runner/run.rs is read by wait_child for cancellation. The deadline owner does not publish the lane abort there. Before the worker sets it, run_libtest must finish diagnosis, process teardown, drains and result collection. A sibling finishing during this interval can immediately dequeue and launch another binary while the timeout is already decided. A post-timeout error returning Err also bypasses the hung check entirely.

**Correction and check.** Publish cancellation from the first deadline decision, with the winning binary and cause retained separately for reporting. Keep the worker join for output. With budget two, hold the timed-out worker in cleanup, release the second worker and assert a third binary never launches. Also exercise a cleanup error after expiry.

## CHK-023 - The parallel scheduler orders dequeues, but admission can invert them

Reported from: check-lanes.

**Claim.** The allocation section of docs/brokkr.toml.sweeps.md promises largest-claim-first admission while the pool is whole.

**Path.** binary_timings.rs sorts correctly. In parallel.rs the queue mutex is released before Budget::acquire_until takes a different mutex. With budget four and test-count weights 9, 1, 1, 1 the claims are 3, 1, 1, 1. Deschedule the first worker after dequeue. Two one-slot workers can acquire first, blocking the largest claim. The semaphore in src/test_runner/budget.rs has no waiter ordering. Even without that initial race, a queue of small jobs can keep overtaking a blocked claimant.

**Correction and check.** Reserve slots and advance the queue in one scheduler decision. Test admission order with a barrier between reservation and worker execution. Distinguish admission order from OS scheduling after a reservation.

## CHK-024 - Timing history can overwrite valid, unexpired observations after a read failure

Reported from: check-lanes.

**Claim.** The parallel allocation and retention rules say an unobserved name survives until 30-day expiry and failed writes preserve the previous file.

**Path.** binary_timings.rs limits reads to 16 MiB but write_timings serializes and publishes without that limit. A valid accumulated store can grow beyond the reader's cap. On the next small filtered run, timings_record uses TimingHistory::read(...).or_empty(...), merges into an empty map and atomically replaces the large file with the small subset. All other entries disappear. A transient read error with a writable parent has the same effect. Atomic rename protects the replacement operation, not the read/merge decision.

**Correction and check.** Separate the allocation fallback from permission to replace history. Preserve an unreadable existing file and reject publication of a result the reader cannot consume, or use a store with incremental updates. Test crossing the byte limit followed by a one-name run and a read failure followed by a successful write opportunity.

## CHK-025 - The parallel log's build duration measures scheduling work

Reported from: check-lanes.

**Claim.** The parallel lane reference explicitly separates compile and fan-out times for tuning.

**Path.** run_parallel_sweep starts sweep_started after preparation and any rebuild in run_test_lane have returned. It samples build_elapsed after loading history, selecting names and allocating slots. report_runs labels this interval "built in". A cold minute-long build can therefore appear to have taken milliseconds. A slow timing-store read increases the alleged build time. The runtime recorder's separate prepare measurements do not feed this line.

**Correction and check.** Carry the measured build intervals with the lane or label this interval as allocation time and point to the prepare measurements. Keep warm-up, authoritative build and drift rebuild distinguishable. Delay only the build in a fixture and check which reported interval grows.

## CHK-026 - Runtime history keeps the old expected count after a lane is superseded

Reported from: check-lanes.

**Runtime history after supersession.** phase.rs calls runtime_budget::inventory once with the original plan. LaneObservations::observe resets the test observations on LaneSuperseded, but the expected count in Measurements.lanes survives. test_phase.rs explicitly says the old inventory is unavailable and can prepare a replacement with a different count. History and describe_growth still use the old expected value alongside replacement observations. Mark expected unknown on supersession or supply the replacement count. A one-case plan replaced by two passing cases exposes this in check-history --details.

## CHK-027 - Loader paths containing an equals sign are truncated

Reported from: check-lanes.

**Loader paths containing equals signs.** artifacts.rs ArtifactStream::artifact strips everything through the first '=' from every linked_paths entry. A bare absolute link-search directory such as /work/target/debug/build/foo/out/lib=v2 becomes v2, which direct_runtime.rs then discards as outside the output root. Strip only a recognized search-kind prefix. Test both bare and native=-prefixed spellings of the same directory.

## CHK-028 - A silent custom harness lists as empty under nextest

Reported from: check-lanes.

**Nextest's empty listing has weaker evidence than the reference claims.** The reference's Which binaries are listed section says a custom harness without a valid listing fails cleanly on nextest too. The pinned engine's TestList::parse and parse_list_lines consume terse rows with no tally. Two successful silent --list invocations yield an empty list. With one built harness, no skipped binaries and no mismatches, LaneInventory::work returns Empty and run_nextest_sweep passes without starting the engine. This affects a partial run with a silent harness = false executable. Complete coverage has the separate stricter universe check. The terse protocol cannot distinguish genuine emptiness from silence. Require affirmative evidence for that ambiguous case or qualify the documented guarantee.

## CHK-029 - The documented nextest generated filenames do not exist

Reported from: check-lanes.

**Nextest generated filenames.** docs/commands/check.test-lanes.md describes fixed nextest-synth.toml and nextest-sweep-env.toml files rewritten per run. GeneratedEngineConfig uses fresh PID and counter names and removes them after eager reads. Those fixed paths are unsuitable for inspecting a run.

## CHK-030 - The serialized-claims warning is unreachable

Reported from: check-lanes.

**Unreachable serialization warning.** For budget greater than one, two positive weights cannot each take the whole budget under allocate's proportional floor division. With no history the parallel caller has already removed empty name lists. With history every weight is at least one. The count cap only reduces claims. warn_serialized_claims therefore cannot diagnose actual serialization under ordinary inputs. Measuring overlap from the start and finish intervals would expose it, including the admission race in CHK-023.
